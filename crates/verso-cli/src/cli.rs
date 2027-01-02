use anyhow::{bail, Context, Result};
use clap::{CommandFactory, Parser, Subcommand};
use percent_encoding::{percent_decode_str, utf8_percent_encode, NON_ALPHANUMERIC};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process;

use crate::consent;
use crate::daemon;
use crate::error_code::ErrorCode;
use crate::heading_links;
use crate::index;
use crate::ops::{
    self, asset_scope, collect_commit_assets, format_contributor_display,
    format_contributor_record, replace_working_copy, resolve_asset_file, write_commit_asset_blobs,
    AnchorState, AnchorTarget, LogEntry, Notice, NoticeKind,
};
use crate::owner_keys::{self, OwnerKey, Saved};
use crate::remote_api::{self, Operation};
use crate::search::{self, command::SearchArgs};
use crate::serve;
use crate::sync::SyncTarget;
use crate::terminal::{printable, printable_path};
use verso_core::annotations::to_storage_json;
use verso_core::assets::{references, without_dot_segments};
use verso_core::canon;
use verso_core::config_edit::ConfigEdit;
use verso_core::graph;
use verso_core::merge;
use verso_core::objects::{self, is_reserved_contributor, Contributor, Revision};
use verso_core::record_json::{check_record_json, json_has_reserved_key, RESERVED_KEY};
use verso_core::store::Store;

pub(crate) const DEFAULT_SERVER_URL: &str = "https://vso.pub";

// ---------------------------------------------------------------------------
// User config (~/.verso/config.toml)
// ---------------------------------------------------------------------------

/// The per-user config file, `~/.verso/config.toml` (CLI reference §9). Shared by
/// every document; unlike `.verso.<stem>/config.toml` it is not part of any
/// document.
#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
pub(crate) struct UserConfig {
    /// Server `verso share` uses when nothing more specific is given. A URL
    /// or a name from `[servers]`.
    pub(crate) default_server: Option<String>,
    #[serde(default)]
    pub(crate) servers: BTreeMap<String, String>,
    pub(crate) author: Option<UserAuthor>,
    /// `[[author_rules]]`, read by [`crate::author_rules`]. Any value, so that a
    /// bad rule doesn't make the whole file unparseable.
    pub(crate) author_rules: Option<toml::Value>,
    #[serde(default)]
    pub(crate) defaults: UserDefaults,
    #[serde(default)]
    pub(crate) daemon: UserDaemonConfig,
}

/// `[daemon]`: what the local daemon keeps in sync.
#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
pub(crate) struct UserDaemonConfig {
    /// How many of the most recently used documents are Active.
    pub(crate) max_active_sync: Option<usize>,
    /// Absolute paths (or `~/...`) of documents that always are.
    pub(crate) pinned: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
pub(crate) struct UserDefaults {
    pub(crate) home: Option<String>,
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub(crate) struct UserAuthor {
    // Optional so a half-filled table is ignored rather than making the
    // whole file unparseable; both must be set for it to be used.
    pub(crate) name: Option<String>,
    pub(crate) email: Option<String>,
}

/// Loads the user config on demand, so commands only read the file when a
/// value actually needs it (CLI reference §9: errors apply to commands that consult
/// the file). `load_user_config` in production; a fixed config in tests.
type UserConfigLoader<'a> = &'a dyn Fn() -> Result<UserConfig>;

/// Display form of the user config path, for messages.
const USER_CONFIG_DISPLAY: &str = "~/.verso/config.toml";

pub(crate) fn user_config_path() -> Option<PathBuf> {
    crate::home::config_path()
}

/// Load the user config. A missing file (or no home directory) is an empty
/// config; a file that can't be read or parsed is an error, so a typo never
/// silently sends `verso share` to a different server.
pub(crate) fn load_user_config() -> Result<UserConfig> {
    let Some(path) = user_config_path() else {
        return Ok(UserConfig::default());
    };
    load_user_config_from(&path)
}

/// `[daemon]` in `content`, what reading the user config gave.
pub(crate) fn parse_daemon_config(
    content: &std::result::Result<Vec<u8>, std::io::ErrorKind>,
) -> Result<UserDaemonConfig> {
    let content = match content {
        Ok(content) => content,
        Err(std::io::ErrorKind::NotFound) => return Ok(UserDaemonConfig::default()),
        Err(e) => return Err(std::io::Error::from(*e)).context("failed to read the user config"),
    };
    let config: UserConfig = toml::from_slice(content).with_context(|| {
        let path = user_config_path().unwrap_or_default();
        format!("invalid user config {}", path.display())
    })?;
    Ok(config.daemon)
}

fn load_user_config_from(path: &Path) -> Result<UserConfig> {
    match std::fs::read_to_string(path) {
        Ok(content) => toml::from_str(&content)
            .with_context(|| format!("invalid user config {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(UserConfig::default()),
        Err(e) => Err(anyhow::Error::new(e))
            .with_context(|| format!("failed to read user config {}", path.display())),
    }
}

impl UserConfig {
    /// Resolve a server argument: a value containing `://` is a URL and is
    /// returned as-is; anything else must name an entry in `[servers]`.
    /// Returns the URL and, for a name, the name.
    fn resolve_server(&self, value: &str) -> Result<(String, Option<String>)> {
        let value = value.trim();
        if value.contains("://") {
            if !is_verso_url(value) {
                bail!("server URL must start with http:// or https://: {}", value);
            }
            return Ok((value.to_string(), None));
        }
        let Some(url) = self.servers.get(value) else {
            let known = if self.servers.is_empty() {
                format!("no servers are defined in {}", USER_CONFIG_DISPLAY)
            } else {
                format!(
                    "servers defined in {}: {}",
                    USER_CONFIG_DISPLAY,
                    self.servers.keys().cloned().collect::<Vec<_>>().join(", ")
                )
            };
            bail!(
                "unknown server '{}': not a URL and not a name under [servers] ({}). \
                 Use a full URL such as http://localhost:3894, or add `{} = \"<url>\"` under [servers]",
                value,
                known,
                value
            );
        };
        let url = url.trim();
        if !is_verso_url(url) {
            bail!(
                "server '{}' in {} must be an http:// or https:// URL, got {:?}",
                value,
                USER_CONFIG_DISPLAY,
                url
            );
        }
        Ok((url.to_string(), Some(value.to_string())))
    }
}

/// Returns the verso home directory (defaults to `~/verso/`).
/// Configurable via `~/.verso/config.toml` under `[defaults] home`.
fn verso_home() -> Result<PathBuf> {
    let cfg = load_user_config()?;
    verso_home_in(&cfg)
}

pub(crate) fn verso_home_in(cfg: &UserConfig) -> Result<PathBuf> {
    if let Some(home) = &cfg.defaults.home {
        return Ok(PathBuf::from(home));
    }
    crate::home::user_home_dir()
        .map(|h| h.join("verso"))
        .ok_or_else(|| anyhow::anyhow!("cannot determine home directory; set $HOME"))
}

// ---------------------------------------------------------------------------
// URL utilities
// ---------------------------------------------------------------------------

/// Returns true if `s` looks like an HTTP/HTTPS URL.
pub(crate) fn is_verso_url(s: &str) -> bool {
    s.starts_with("http://") || s.starts_with("https://")
}

/// Parse a verso share URL into `(server_base_url, doc_id, optional_slug)`.
/// Accepts `{scheme}://{host}[:{port}]/d/{doc_id}[/{slug}]`.
/// Query strings and fragments are stripped before parsing. The slug is
/// returned as-is; callers must pass it through `sanitize_slug` before
/// using it as a filename or path component.
pub(crate) fn parse_verso_url(url: &str) -> Result<(String, String, Option<String>)> {
    let parts = split_verso_url(url)?;
    reject_misleading_url(&parts.0, "the URL")?;
    validate_doc_id(&parts.1)?;
    Ok(parts)
}

/// Reject a document ID that no server may assign (protocol §3.1). IDs go
/// into share links and file names as they are.
pub(crate) fn validate_doc_id(doc_id: &str) -> Result<()> {
    let valid = !doc_id.is_empty()
        && doc_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
    if !valid {
        bail!(
            "invalid document ID {:?}: IDs may only contain ASCII letters, digits, `_` and `-`",
            doc_id
        );
    }
    // `…/d/d/<name>` reads as the document `<name>` on the server `…/d`.
    if doc_id == "d" {
        bail!("invalid document ID \"d\": links to it would be ambiguous");
    }
    Ok(())
}

/// `parse_verso_url` without the check of the document ID, for
/// telling a link with a bad ID from a URL that isn't a document link.
fn split_verso_url(url: &str) -> Result<(String, String, Option<String>)> {
    let (scheme, rest) = if let Some(r) = url.strip_prefix("https://") {
        ("https", r)
    } else if let Some(r) = url.strip_prefix("http://") {
        ("http", r)
    } else {
        bail!("URL must start with http:// or https://: {}", url);
    };

    let (host, path) = rest
        .split_once('/')
        .ok_or_else(|| anyhow::anyhow!("URL has no path component: {}", url))?;

    // Strip query string and fragment from the path before further parsing.
    let path = path.split(&['?', '#'][..]).next().unwrap_or(path);

    // The server base may itself have a path (`https://host/base`), so the
    // document part is the trailing `d/<doc_id>[/<slug>]`: `d` is the
    // second- or third-to-last segment. The slugless form (the last `/d/`)
    // is tried first, so `https://host/d/d/abc` reads as base
    // `https://host/d` with doc `abc`, not doc `d` with slug `abc`.
    let segments: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    let n = segments.len();
    let (d_at, slug) = if n >= 2 && segments[n - 2] == "d" {
        (n - 2, None)
    } else if n >= 3 && segments[n - 3] == "d" {
        (n - 3, Some(segments[n - 1]))
    } else if segments[n - 1] == "d" {
        bail!("URL is missing doc_id in /d/<doc_id>: {}", url);
    } else if segments.contains(&"d") {
        bail!(
            "URL must end with /d/<doc_id> or /d/<doc_id>/<slug>, with nothing after the slug: {}",
            url
        );
    } else {
        bail!("URL must contain /d/<doc_id>: {}", url);
    };
    let doc_id = segments[d_at + 1];
    if doc_id.is_empty() || slug.is_some_and(str::is_empty) {
        bail!("URL is missing doc_id in /d/<doc_id>: {}", url);
    }

    let base_path = segments[..d_at].join("/");
    let server_url = if base_path.is_empty() {
        format!("{}://{}", scheme, host)
    } else {
        format!("{}://{}/{}", scheme, host, base_path)
    };
    Ok((server_url, doc_id.to_string(), slug.map(str::to_string)))
}

/// Sanitize a slug decoded from a URL into a safe local filename stem.
/// Rejects slugs that contain path separators, `..`, or start with `.`
/// to prevent path traversal from a server-controlled value.
///
/// `..` is rejected even mid-filename (e.g. `a..b`) as a conservative
/// rule — no verso slug legitimately contains it, and the check guards
/// against edge cases in OS-specific path resolution.
fn sanitize_slug(raw: &str) -> Result<String> {
    let raw = raw.trim();
    if raw.is_empty()
        || raw.starts_with('.')
        || raw.contains('/')
        || raw.contains('\\')
        || raw.contains("..")
    {
        bail!("URL contains an unsafe slug: {:?}", raw);
    }
    // Strip .md extension to get the document stem.
    Ok(raw.strip_suffix(".md").unwrap_or(raw).to_string())
}

/// Extract just the server base URL from any HTTP/HTTPS URL.
/// Strips any path, query string, or fragment after the scheme+host
/// (e.g. `/d/abc123/slug` → `https://vso.pub`, `?ref=x` → stripped).
fn server_url_from_arg(url: &str) -> Result<String> {
    let (scheme, rest) = if let Some(r) = url.strip_prefix("https://") {
        ("https", r)
    } else if let Some(r) = url.strip_prefix("http://") {
        ("http", r)
    } else {
        bail!("URL must start with http:// or https://: {}", url);
    };
    // Split on /, ?, or # — whichever comes first — to isolate the host.
    let host = rest.split(&['/', '?', '#'][..]).next().unwrap_or(rest);
    Ok(format!("{}://{}", scheme, host))
}

/// Find an existing remote in the store that already points to `doc_id`.
/// If found, updates its URL if it changed and returns its name.
/// If not found, creates a remote. Uses "origin" if it is unconfigured or
/// already points at this `doc_id`; otherwise picks a name based on the
/// short `doc_id` to avoid silently overwriting an unrelated "origin".
fn ensure_remote_for_doc(store: &Store, server_url: &str, doc_id: &str) -> Result<String> {
    // Without the write lock first, as nothing changes for a known remote, and the
    // store may be read-only.
    let config = store.read_config()?;
    let mut remotes = config.remotes.iter();
    if let Some((name, _)) = remotes.find(|(_, r)| r.doc_id == doc_id && r.url == server_url) {
        return Ok(name.clone());
    }
    // Another command can't take the name between the check and the write.
    let _guard = store.lock()?;
    let config = store.read_config()?;
    for (name, remote) in &config.remotes {
        if remote.doc_id == doc_id {
            if remote.url != server_url {
                write_remote(
                    store,
                    name,
                    &verso_core::store::RemoteConfig {
                        url: server_url.to_string(),
                        doc_id: doc_id.to_string(),
                        ..Default::default()
                    },
                )?;
            }
            return Ok(name.clone());
        }
    }
    // No existing remote matches. Prefer "origin" but don't clobber it if it
    // already points at a different document.
    let origin_occupied = config
        .remotes
        .get("origin")
        .map(|r| !r.doc_id.is_empty() && r.doc_id != doc_id)
        .unwrap_or(false);
    let name = if origin_occupied {
        format!("remote-{}", &doc_id[..8.min(doc_id.len())])
    } else {
        "origin".to_string()
    };
    write_remote(
        store,
        &name,
        &verso_core::store::RemoteConfig {
            url: server_url.to_string(),
            doc_id: doc_id.to_string(),
            ..Default::default()
        },
    )?;
    Ok(name)
}

/// Choose a local path in verso home for a document with the given slug and doc_id.
/// If `<home>/<slug>.md` doesn't exist, returns it directly.
/// If it exists and belongs to the same doc_id (checked via remote config), reuses it.
/// Otherwise returns `<home>/<slug>-<short_id>/<slug>.md`.
fn choose_local_path_in_home(home: &Path, slug_stem: &str, doc_id: &str) -> PathBuf {
    let candidate = home.join(format!("{}.md", slug_stem));
    if !candidate.exists() {
        return candidate;
    }
    // Check if the existing file belongs to the same document
    let existing_doc_id = Store::open_for_file(&candidate)
        .ok()
        .and_then(|s| s.read_config().ok())
        .and_then(|c| {
            c.remotes
                .values()
                .find(|r| !r.doc_id.is_empty())
                .map(|r| r.doc_id.clone())
        });
    if existing_doc_id.as_deref() == Some(doc_id) {
        return candidate;
    }
    // Collision — use <slug>-<short_id>/<slug>.md subdirectory
    let short_id = &doc_id[..8.min(doc_id.len())];
    home.join(format!("{}-{}", slug_stem, short_id))
        .join(format!("{}.md", slug_stem))
}

#[derive(Parser)]
#[command(
    name = "verso",
    version,
    about = "A portable, Markdown-native document format"
)]
pub struct Cli {
    /// Verbose output
    #[arg(long, global = true)]
    verbose: bool,

    /// Suppress non-error output
    #[arg(long, global = true)]
    quiet: bool,

    /// Name of the agent running this command for you, such as `claude`
    ///
    /// Revisions, comments and suggestions are recorded as made by the agent
    /// for the configured author. Overrides `VERSO_AGENT`; an empty name means
    /// no agent. `verso serve` and the daemon ignore it.
    #[arg(long, global = true, value_name = "NAME")]
    agent: Option<String>,

    #[command(subcommand)]
    command: Command,
}

/// `--agent` or `VERSO_AGENT` as given, set once by [`run`]. Only
/// [`current_agent`] reads it. The HTTP servers must not: a browser edit isn't
/// the work of the agent that started the server.
static AGENT: std::sync::OnceLock<std::ffi::OsString> = std::sync::OnceLock::new();

#[derive(Subcommand)]
enum Command {
    /// Create a new verso document, or start tracking an existing Markdown file
    ///
    /// If the file exists, its text is kept and becomes the first revision,
    /// with the images it uses from `assets/`. Only a byte order mark, line
    /// endings (including the final newline), trailing whitespace, extra blank
    /// lines, and Unicode form are normalized, as on every commit. If it
    /// doesn't exist, an empty one is created. Fails if the document already
    /// has a verso store (`.verso.<stem>/`), leaving the file and the store
    /// untouched.
    New {
        /// Document stem or .md path (e.g. `notes` or `notes.md`)
        file: PathBuf,
    },
    /// Create a new revision from the working copy
    Commit {
        /// Path to the .md file (inferred when the current directory contains exactly one verso document)
        file: Option<PathBuf>,
        /// Commit message (optional)
        #[arg(short, long)]
        message: Option<String>,
    },
    /// Show current document status
    Status {
        /// Path to the .md file (inferred when the current directory contains exactly one verso document)
        file: Option<PathBuf>,
    },
    /// Display revision history
    Log {
        /// Path to the .md file (inferred when the current directory contains exactly one verso document)
        file: Option<PathBuf>,
        /// Show at most n revisions
        #[arg(long)]
        limit: Option<usize>,
        /// One revision per line
        #[arg(long)]
        oneline: bool,
    },
    /// Show differences between revisions
    Diff {
        /// Path to the .md file (inferred when the current directory contains exactly one verso document)
        file: Option<PathBuf>,
        /// First revision (default: HEAD)
        rev_a: Option<String>,
        /// Second revision (default: working copy)
        rev_b: Option<String>,
    },
    /// Print the current document, or some of its blocks
    ///
    /// Reads the working copy. Without options, prints the file as it is. A
    /// block is a heading, paragraph, list item, code block, table row, HTML
    /// block or front matter.
    Read {
        /// Path to the .md file (inferred when the current directory contains exactly one verso document)
        file: Option<PathBuf>,
        /// Print each block's token, in brackets, on a line before the block. The
        /// token works until the block's text changes or an identical block is
        /// added or removed
        #[arg(long)]
        anchors: bool,
        /// Skip the first N blocks (of those containing TEXT, with --grep)
        #[arg(long, value_name = "N", default_value_t = 0, hide_default_value = true)]
        offset: usize,
        /// Print at most N blocks
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
        /// Cut the text of blocks longer than N characters, and mark the cut
        #[arg(long, value_name = "N")]
        max_block_chars: Option<usize>,
        /// Print only blocks that contain TEXT, ignoring case. A space also
        /// matches a line break
        #[arg(long, value_name = "TEXT", allow_hyphen_values = true)]
        grep: Option<String>,
        /// Print JSON: the HEAD revision, whether there are uncommitted changes,
        /// block counts, and the blocks with their tokens
        #[arg(long)]
        json: bool,
    },
    /// Display a revision's content and metadata
    Show {
        /// Usage: `[<file>] <rev_id>`. File is inferred when the current
        /// directory contains exactly one verso document.
        #[arg(required = true, num_args = 1..=2, value_name = "[FILE] REV_ID")]
        args: Vec<std::ffi::OsString>,
        /// Extract the revision's recorded assets instead of showing content
        #[arg(long)]
        assets: bool,
        /// Directory to extract assets into (with --assets); defaults to a
        /// new temporary directory
        #[arg(long, requires = "assets", value_name = "DIR")]
        out: Option<PathBuf>,
    },
    /// Merge a revision, or another copy of the document, into HEAD
    #[command(
        override_usage = "verso merge [OPTIONS] [FILE] <REV_ID>\n       verso merge [OPTIONS] [FILE] --from <BUNDLE_OR_DIR>"
    )]
    Merge {
        /// The .md file to merge into, and the revision to merge (not with
        /// --from). The file is inferred when the current directory contains
        /// exactly one verso document.
        #[arg(required_unless_present = "from", num_args = 1..=2, value_name = "[FILE] REV_ID")]
        args: Vec<std::ffi::OsString>,
        /// Merge another copy of the document: a .verso bundle, or a directory
        /// that holds the copy. Also brings in its comments, suggestions,
        /// contributors and assets
        #[arg(long, value_name = "BUNDLE_OR_DIR")]
        from: Option<PathBuf>,
        /// Disable automatic conflict resolution
        #[arg(long)]
        no_auto_resolve: bool,
        /// Merge even if the two histories share no common ancestor
        #[arg(long)]
        allow_unrelated: bool,
    },
    /// Manage comments on the document
    Comment {
        /// Path to the .md file (inferred when the current directory contains exactly one verso document)
        file: Option<PathBuf>,
        #[command(subcommand)]
        action: CommentAction,
    },
    /// Create, list, apply, or reject suggestions
    Suggest {
        /// Path to the .md file (inferred when the current directory contains exactly one verso document)
        file: Option<PathBuf>,
        #[command(subcommand)]
        action: SuggestAction,
    },
    /// Apply a batch of edits and commit them as one revision, or change nothing
    ///
    /// The edits are a JSON array of at most 100 objects. Each has a
    /// `replacement` (empty to delete the text), and says what to replace with
    /// either `anchor`, a token from `verso read --anchors`, or `exact`, text
    /// that must occur exactly once unless `occurrence` (1-based) picks a match.
    /// If any edit can't be applied, or two overlap, nothing is changed. Refuses
    /// to run while there are uncommitted changes.
    #[command(override_usage = "verso apply [OPTIONS] [FILE] <EDITS_JSON>")]
    Apply {
        /// The .md file (inferred when the current directory contains exactly one
        /// verso document), and the JSON file with the edits, or `-` for stdin
        #[arg(required = true, num_args = 1..=2, value_name = "[FILE] EDITS_JSON")]
        args: Vec<std::ffi::OsString>,
        /// Commit message (optional)
        #[arg(short, long)]
        message: Option<String>,
        /// Fail if HEAD is no longer this revision
        #[arg(long, value_name = "REV")]
        base: Option<String>,
        /// Print the diff, and change nothing
        #[arg(long)]
        dry_run: bool,
        /// Print JSON: the new revision, and the lines each edit is on
        #[arg(long)]
        json: bool,
    },
    /// Prune asset blobs not referenced by any retained revision
    Gc {
        /// Path to the .md file (inferred when the current directory contains exactly one verso document)
        file: Option<PathBuf>,
        /// Prune asset blobs (the only supported target)
        #[arg(long)]
        assets: bool,
        /// Retain blobs referenced by the N revisions nearest HEAD, instead of only HEAD
        #[arg(long, value_name = "N")]
        keep_recent: Option<usize>,
        /// Skip the confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Pack the document into a portable .verso bundle
    Pack {
        /// Path to the .md file (inferred when the current directory contains exactly one verso document)
        file: Option<PathBuf>,
        /// Write the bundle to this path instead of <stem>.verso next to the
        /// document
        #[arg(long, value_name = "PATH")]
        output: Option<PathBuf>,
        /// Pack even if the working copy has uncommitted changes
        #[arg(long)]
        force: bool,
        /// Asset transfer scope: all (default), recent:<N>, or head
        #[arg(long, value_parser = parse_assets_mode, default_value = "all")]
        assets: AssetsMode,
    },
    /// Unpack a .verso bundle into a new document
    Unpack {
        /// Path to the .verso bundle file
        bundle: PathBuf,
        /// Overwrite existing store if present
        #[arg(long)]
        force: bool,
    },
    /// Share the document to a remote server
    Share {
        /// Path to the .md file
        file: PathBuf,
        /// Server as a positional argument: a base URL (e.g. https://vso.pub)
        /// or a name from [servers] in ~/.verso/config.toml.
        /// Mutually exclusive with --server.
        #[arg(required = false)]
        url: Option<String>,
        /// Server URL, or a name from [servers] in ~/.verso/config.toml.
        /// Resolution order: --server or positional > remote config >
        /// VERSO_SERVER > default_server in ~/.verso/config.toml > https://vso.pub.
        /// Publishing to either default asks for confirmation (or --yes).
        #[arg(long)]
        server: Option<String>,
        /// Remote name (default: origin). Takes a name, not a URL; use
        /// --server to publish to a server URL.
        #[arg(long, default_value = "origin")]
        remote: String,
        /// Publish to the default server (default_server, else https://vso.pub)
        /// without asking for confirmation. Required when stdin is not a terminal and
        /// no server is given explicitly.
        #[arg(short = 'y', long)]
        yes: bool,
        /// Share without an owner key, the secret in ~/.verso/owner-keys.jsonl
        /// that `verso unshare` needs. Nobody can delete the document from the
        /// server with verso then, not even you.
        #[arg(long)]
        no_owner_key: bool,
    },
    /// Delete a document that you shared from its server
    ///
    /// Your file and its history stay. So do the copies that other people have
    /// pulled. This needs the document's owner key, which `verso share` saved in
    /// ~/.verso/owner-keys.jsonl on the computer it was shared from.
    Unshare {
        /// Path to the .md file, or the document's share URL (https://...)
        target: String,
        /// Remote name (default: origin). Not with a URL.
        #[arg(long)]
        remote: Option<String>,
        /// Delete without asking for confirmation. Required when stdin is not a
        /// terminal.
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Push new revisions to a remote server
    Push {
        /// Path to the .md file
        file: PathBuf,
        /// Remote name or verso URL (e.g. https://vso.pub/d/<doc-id>/slug).
        /// Defaults to 'origin'. Cannot combine a URL with a named remote.
        #[arg(required = false)]
        remote: Option<String>,
    },
    /// Pull revisions from a remote server
    Pull {
        /// Path to the .md file, or a verso share URL (https://...).
        /// When a URL is given the file is located via the index or downloaded
        /// to verso home; the remote argument must not be used.
        target: String,
        /// Remote name — cannot be used with a URL target. Defaults to 'origin'.
        #[arg(required = false)]
        remote: Option<String>,
        /// Asset download scope: all (default), recent:<N>, or head
        #[arg(long, value_parser = parse_assets_mode, default_value = "all")]
        assets: AssetsMode,
    },
    /// Manage remote servers
    Remote {
        /// Path to the .md file (inferred when the current directory contains exactly one verso document)
        file: Option<PathBuf>,
        #[command(subcommand)]
        action: RemoteAction,
    },
    /// Show the settings in effect and where they come from, or set the author of documents
    Config {
        /// Path to the .md file (inferred when the current directory contains exactly one verso document)
        file: Option<PathBuf>,
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Migrate a legacy .verso/ store to the per-file format
    Migrate {
        /// Path to the .md file
        file: PathBuf,
    },
    /// Validate a verso document's integrity and check its content
    ///
    /// Checks the store (structure, config, objects, HEAD, assets, comments)
    /// and the working copy's content. Every asset HEAD lists must have its
    /// blob in the store; a missing one is an integrity error.
    ///
    /// Content rules V-01 and V-03 warn about referenced assets that are
    /// missing from disk: V-01 when HEAD doesn't list the asset, V-03 when
    /// its content can be copied back from the store.
    ///
    /// Content rule V-02 warns about links to `#fragment` that match no
    /// heading ID, suggesting the closest heading when one is near. Heading
    /// IDs follow the reader view: GitHub-style slugs, with -1, -2, ...
    /// appended to repeated headings.
    ///
    /// Exits 1 on integrity errors. Warnings alone exit 0 unless --strict.
    Validate {
        /// Path to the .md file
        file: PathBuf,
        /// Exit non-zero when there are warnings, not only errors
        #[arg(long)]
        strict: bool,
        /// Print findings as a JSON array of {rule, severity, line, message, suggestion?}
        #[arg(long)]
        json: bool,
    },
    /// Start local viewer/editor server
    Serve {
        /// Port to serve on
        #[arg(short, long, default_value = "3773")]
        port: u16,
        /// Fail immediately if the requested port is in use (no scanning)
        #[arg(long)]
        strict_port: bool,
        /// Don't auto-open browser
        #[arg(long)]
        no_open: bool,
        /// Path to verso document (default: current directory)
        #[arg(conflicts_with = "workspace")]
        path: Option<PathBuf>,
        /// Workspace root directory (serves all verso documents under this path)
        #[arg(long, conflicts_with = "path")]
        workspace: Option<PathBuf>,
        /// Sync with the configured remote periodically and after each commit.
        /// With several documents (a folder or --workspace), only the default
        /// document (first path alphabetically) is synced
        #[arg(long)]
        sync: bool,
        /// Interval between sync polls (e.g. 30s, 2m, 1h). Default: 30s
        #[arg(long, value_name = "DURATION", default_value = "30s")]
        sync_interval: String,
        /// Require a token, or a browser opened with the link printed at startup
        #[arg(long)]
        auth: bool,
        /// Accept requests from pages of this origin too, e.g.
        /// http://localhost:5174 (repeatable)
        #[arg(long, value_name = "ORIGIN", value_parser = crate::guard::parse_origin)]
        allow_origin: Vec<String>,
    },
    /// Open a document in the browser, starting the local daemon if needed
    ///
    /// Every document opens in one background server on port 3773, whatever
    /// directory it is in. Without a path, opens the list of known documents.
    /// Control the server with `verso daemon`.
    Open {
        /// Path to a .md file, or a directory of documents
        path: Option<PathBuf>,
        /// Print a link to open yourself, which works once, instead of opening
        /// a browser
        #[arg(long)]
        no_open: bool,
    },
    /// Control the local daemon that `verso open` uses
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
    /// Show recently accessed documents
    Recent,
    /// Search the text of the documents used on this machine
    ///
    /// Finds documents with any of the words, best match first, in their
    /// title, headings, text or path. Uncommitted edits are searched too. The
    /// index is kept in ~/.verso/search/ and updated by each search.
    Search(SearchArgs),
    /// Run an MCP server, for AI apps to create, read, review and edit documents
    ///
    /// Speaks the Model Context Protocol on stdin and stdout; the app starts it.
    /// Its tools create and read documents, comment, suggest changes, accept or reject
    /// them, and commit edits. See `verso guide mcp`.
    Mcp {
        /// Who changes, comments and decisions are by, if not the configured author
        #[arg(long, value_name = "NAME <EMAIL>")]
        author: Option<String>,
    },
    /// Print workflow notes for a topic (run with no topic to list them)
    Guide {
        /// Topic name; omit to list the topics
        topic: Option<String>,
    },
    /// Print verso's license, and those of the other projects' code in it
    Licenses,
    // Generate shell completions (hidden; not shown in --help)
    #[command(hide = true)]
    Completions {
        #[arg(value_enum, value_name = "SHELL")]
        shell: clap_complete::Shell,
    },
}

#[derive(Subcommand)]
enum DaemonAction {
    /// Start the daemon in the background
    Start,
    /// Stop the daemon
    Stop,
    /// Show the daemon's PID, version, port, uptime and documents
    ///
    /// Exits 1 when the daemon isn't running.
    Status,
    /// Stop and start the daemon, replacing its token
    Restart,
    /// Run the daemon in this terminal until interrupted
    Run {
        /// Stay in the foreground (the default; accepted for clarity)
        #[arg(long, conflicts_with = "detached")]
        foreground: bool,
        /// Port to serve on; anything but 3773 requires VERSO_HOME to be set
        #[arg(short, long)]
        port: Option<u16>,
        // How the CLI starts the background process.
        #[arg(long, hide = true)]
        detached: bool,
        #[arg(long, hide = true)]
        rotate_token: bool,
        /// Let any program on this machine use the documents without a token,
        /// for development
        #[arg(long, conflicts_with = "detached")]
        no_auth: bool,
        /// Accept requests from pages of this origin too, e.g.
        /// http://localhost:5174 (repeatable)
        #[arg(long, value_name = "ORIGIN", value_parser = crate::guard::parse_origin)]
        allow_origin: Vec<String>,
    },
    /// Print the running daemon's Bearer token, for scripts
    Token,
    /// Sync a document with its remote now, through the daemon
    ///
    /// Brings in the remote's changes where that is safe and pushes committed
    /// ones. Uncommitted edits are never pushed or overwritten. Starts the
    /// daemon if it isn't running. Exits 1 if the remote's changes need a
    /// manual `verso merge`.
    Sync {
        /// Path to the .md file (optional if the directory has one document)
        file: Option<PathBuf>,
    },
    /// Stop the daemon from syncing a document
    ///
    /// Lasts until `verso daemon include`. `verso push` and `verso pull` still
    /// work. Works whether or not the daemon is running.
    Exclude {
        /// Path to the .md file (optional if the directory has one document)
        file: Option<PathBuf>,
    },
    /// Let the daemon sync a document again after `verso daemon exclude`
    Include {
        /// Path to the .md file (optional if the directory has one document)
        file: Option<PathBuf>,
    },
    /// Say where a document is now that was moved or renamed
    ///
    /// It keeps its address in the browser, and whether it is pinned or
    /// archived. Moves no files: do that first, with the `.verso.<name>/`
    /// directory beside it. Works whether or not the daemon is running.
    Relocate {
        /// Where the .md file was
        old: PathBuf,
        /// Where it is now
        new: PathBuf,
    },
    /// Let the daemon upload documents to their remotes
    ///
    /// Needed once for each document that got its remote any other way than by
    /// `verso share`, or before the daemon first ran, even if it is up to date.
    /// Works whether or not the daemon is running.
    Allow {
        /// Paths to .md files (optional if the directory has one document)
        #[arg(value_name = "FILE")]
        files: Vec<PathBuf>,
        /// All documents that wait for this
        #[arg(long, conflicts_with = "files")]
        all: bool,
    },
    /// Don't let the daemon upload documents, and don't ask about them
    ///
    /// Changes on the remote are still brought in, if it was used from this
    /// machine. `verso push` still works. `verso daemon allow` undoes this.
    KeepLocal {
        /// Paths to .md files (optional if the directory has one document)
        #[arg(value_name = "FILE")]
        files: Vec<PathBuf>,
        /// All documents that wait for a decision
        #[arg(long, conflicts_with = "files")]
        all: bool,
    },
}

#[derive(Subcommand)]
enum CommentAction {
    /// Add a comment to the document
    Add {
        /// Comment text
        body: String,
        /// Line number to attach the comment to (1-based)
        #[arg(short, long, conflicts_with_all = ["reply_to", "quote", "anchor"])]
        line: Option<usize>,
        /// Anchor the comment to the block with this token, as printed by
        /// `verso read --anchors`
        #[arg(long, value_name = "TOKEN", conflicts_with_all = ["reply_to", "quote"])]
        anchor: Option<String>,
        /// Anchor the comment to the span of the committed (HEAD) content that
        /// matches TEXT. TEXT must occur exactly once unless --occurrence picks a
        /// match; it may span paragraphs. If TEXT doesn't occur, a span that
        /// differs from it only in whitespace, such as line wrapping, matches.
        #[arg(
            short,
            long,
            value_name = "TEXT",
            conflicts_with = "reply_to",
            allow_hyphen_values = true
        )]
        quote: Option<String>,
        /// With --quote, anchor to the Nth match (1-based) when TEXT occurs more
        /// than once in HEAD
        #[arg(long, value_name = "N", requires = "quote", conflicts_with_all = ["line", "anchor", "reply_to"])]
        occurrence: Option<usize>,
        /// Override comment author (format: "Name <email>")
        #[arg(long)]
        author: Option<String>,
        /// Override comment timestamp (RFC 3339, e.g. "2026-03-03T19:34:00Z")
        #[arg(long)]
        timestamp: Option<String>,
        /// Reply to an existing comment (comment ID or unique prefix). Replies MUST
        /// have a null anchor (spec §15.3), so --line, --anchor and --quote are not
        /// allowed with --reply-to.
        #[arg(long)]
        reply_to: Option<String>,
    },
    /// List active comments (use --all to include resolved threads)
    List {
        /// Include resolved threads and their replies
        #[arg(long)]
        all: bool,
    },
    /// Resolve a comment
    Resolve {
        /// Comment ID (or unique prefix)
        comment_id: String,
    },
}

#[derive(Subcommand)]
enum SuggestAction {
    /// Suggest a replacement for a line, a block or quoted text
    #[command(
        name = "create",
        alias = "new",
        group(clap::ArgGroup::new("target").required(true).args(["line", "anchor", "quote"]))
    )]
    Create {
        /// Line number to suggest a replacement for (1-based)
        #[arg(short, long)]
        line: Option<usize>,
        /// Suggest a replacement for the block with this token, as printed by
        /// `verso read --anchors`
        #[arg(long, value_name = "TOKEN")]
        anchor: Option<String>,
        /// Suggest a replacement for the span of the committed (HEAD) content that
        /// matches TEXT. TEXT must occur exactly once unless --occurrence picks a
        /// match; it may span lines. If TEXT doesn't occur, a span that differs
        /// from it only in whitespace, such as line wrapping, matches.
        #[arg(short, long, value_name = "TEXT", allow_hyphen_values = true)]
        quote: Option<String>,
        /// With --quote, use the Nth match (1-based) when TEXT occurs more than
        /// once in HEAD
        #[arg(long, value_name = "N", requires = "quote", conflicts_with_all = ["line", "anchor"])]
        occurrence: Option<usize>,
        /// Replacement text (omit when using --delete)
        #[arg(required_unless_present = "delete")]
        replacement: Option<String>,
        /// Suggest deleting the anchored text (mutually exclusive with replacement)
        #[arg(long, conflicts_with = "replacement")]
        delete: bool,
    },
    /// List pending suggestions (use --all to include accepted/rejected)
    List {
        /// Show all suggestions, not just pending
        #[arg(long)]
        all: bool,
    },
    /// Apply a suggestion (modifies the working copy)
    Apply {
        /// Suggestion ID (or unambiguous prefix, minimum 8 chars)
        suggestion_id: String,
        /// Auto-commit after applying
        #[arg(long)]
        commit: bool,
    },
    /// Reject/dismiss a suggestion
    Reject {
        /// Suggestion ID (or unambiguous prefix, minimum 8 chars)
        suggestion_id: String,
        /// Why it was rejected, recorded with the suggestion
        #[arg(long, value_name = "TEXT")]
        reason: Option<String>,
    },
}

#[derive(Subcommand)]
enum RemoteAction {
    /// Add a remote server
    Add {
        /// Remote name
        name: String,
        /// Server URL
        url: String,
        /// Document ID on the server
        #[arg(long)]
        doc_id: Option<String>,
    },
    /// List configured remotes
    List,
    /// Remove a remote
    Remove {
        /// Remote name
        name: String,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// List the settings in effect, where each comes from, and what it overrides
    ///
    /// Without a document, these are the user's own settings.
    List {
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Change a setting of the document
    Set {
        #[command(subcommand)]
        setting: ConfigSetting,
    },
    /// Switch documents to the author that `[[author_rules]]` in ~/.verso/config.toml give
    ///
    /// Lists the documents used on this machine whose saved author is another one,
    /// and asks before changing any. Without a terminal, it only lists them. Past
    /// revisions keep their author.
    Authors {
        /// Only these documents
        #[arg(value_name = "FILE")]
        files: Vec<PathBuf>,
        /// Only the documents in this folder, at any depth
        #[arg(long, value_name = "DIR", conflicts_with = "files")]
        under: Option<PathBuf>,
        /// Switch them without asking
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum ConfigSetting {
    /// Set who the document's next revisions, comments and suggestions are by
    ///
    /// Past revisions keep their author.
    Author {
        /// Name and email (format: "Name <email>")
        #[arg(value_name = "NAME <EMAIL>")]
        author: String,
    },
}

pub fn parse() -> Cli {
    Cli::parse()
}

/// Record in the global index that a command just wrote to the document at
/// `file`. A running daemon watches the index, so this is also how it learns
/// of the change. `ops`, `share`, `push` and `pull` do this themselves.
fn record_write(file: &Path) {
    if let Ok(store) = Store::open_for_file(file) {
        index::upsert(&store.working_copy_path(), &store.stem, None, None);
    }
}

/// `files`, or without any and without `all`, the current directory's only
/// document.
fn documents_or_inferred(
    files: Vec<PathBuf>,
    all: bool,
    command: &'static str,
) -> Result<Vec<PathBuf>> {
    if all || !files.is_empty() {
        return Ok(files);
    }
    Ok(vec![resolve_document(None, DocUsage::new(command))?])
}

/// The path of a document's config, for messages: relative if the document is
/// in the current directory.
pub(crate) fn config_display(file: &Path) -> String {
    let stem = file.file_stem().unwrap_or_default().to_string_lossy();
    let config = file
        .with_file_name(format!(".verso.{stem}"))
        .join("config.toml");
    let cwd = std::env::current_dir().unwrap_or_default();
    // An empty prefix changes nothing.
    crate::terminal::printable_path(config.strip_prefix(cwd).unwrap_or(&config))
}

/// Where the author of `file` comes from, for messages.
fn author_source(file: &Path, source: &ops::AuthorSource) -> String {
    // Not `USER_CONFIG_DISPLAY`: with VERSO_HOME, it is somewhere else.
    let user_config = user_config_path().unwrap_or_default();
    let user_config = crate::terminal::printable_path(&user_config);
    source.display(&config_display(file), &user_config)
}

/// Say who the next commit to `file` will be by. A bundle has no author, so on
/// the user's other computer it can be another one than before.
fn note_next_author(file: &Path) {
    let next = Store::open_for_file(file).and_then(|s| ops::next_author(&s, current_agent()));
    let next = match next {
        Ok(next) => next,
        Err(e) => {
            // One for a config has several lines.
            let problem = format!("{e:#}");
            let lines: Vec<_> = problem.lines().map(crate::terminal::printable).collect();
            eprintln!(
                "note: you can't commit to this document yet: {}",
                lines.join("\n")
            );
            return;
        }
    };
    let source = author_source(file, &next.source);
    let how = ops::set_author_template(file);
    println!(
        "The next commit will be by {} (from {source})\n  \
         hint: to use another author for this document, {how}",
        crate::terminal::printable(&next.display)
    );
}

/// Unpack `bundle`, and record the document in the index. Its remote comes from
/// whoever made the bundle, so unless this machine has used that one, the
/// daemon leaves it alone until the user says otherwise ([`crate::consent`]).
fn unpack(bundle: PathBuf, force: bool, quiet: bool) -> Result<()> {
    let file = bundle.with_extension("md");
    cmd_unpack(bundle, force, quiet)?;
    record_write(&file);
    if !quiet {
        note_next_author(&file);
    }
    let Some(target) = SyncTarget::at(&file).filter(|_| !quiet) else {
        return Ok(());
    };
    if index::is_path_excluded(&file).unwrap_or(false) {
        eprintln!(
            "note: this document is excluded from background sync\n  hint: to allow it, run `{}`",
            verso_command(
                &["daemon", "include"],
                &[&file.to_string_lossy()],
                cfg!(windows)
            )
        );
    }
    crate::daemon::note_if_archived(&file);
    let consent = consent::of(&target.url, &target.doc_id).unwrap_or_default();
    if consent == consent::Consent::default() {
        eprintln!(
            "note: the bundle came with its own remote ({}), so the daemon won't sync this \
             document by itself\n  hint: to allow it, run `{}`",
            crate::serve::redact_url_userinfo(&target.url).escape_debug(),
            verso_command(
                &["daemon", "allow"],
                &[&file.to_string_lossy()],
                cfg!(windows)
            )
        );
    }
    Ok(())
}

pub async fn run(cli: Cli) -> Result<()> {
    if cli.verbose && cli.quiet {
        eprintln!("error: --verbose and --quiet are mutually exclusive");
        process::exit(2);
    }

    let agent = cli.agent.map(std::ffi::OsString::from);
    if let Some(agent) = agent.or_else(|| std::env::var_os("VERSO_AGENT")) {
        let _ = AGENT.set(agent);
    }
    // The MCP server must not wait for its client to read stderr.
    if !matches!(cli.command, Command::Mcp { .. }) {
        let show = |warning: &Notice| show_notices(std::slice::from_ref(warning), false);
        let _ = ops::AUTHOR_WARNING_SINK.set(show);
    }

    match cli.command {
        Command::New { file } => cmd_new(&file, cli.quiet),
        Command::Commit { file, message } => cmd_commit(
            resolve_document(file, DocUsage::new("commit"))?,
            message.as_deref(),
            cli.quiet,
        ),
        Command::Status { file } => cmd_status(resolve_document(file, DocUsage::new("status"))?),
        Command::Log {
            file,
            limit,
            oneline,
        } => cmd_log(
            resolve_document(file, DocUsage::new("log"))?,
            limit,
            oneline,
        ),
        Command::Diff { file, rev_a, rev_b } => {
            cmd_diff(resolve_document(file, DocUsage::new("diff"))?, rev_a, rev_b)
        }
        Command::Read {
            file,
            anchors,
            offset,
            limit,
            max_block_chars,
            grep,
            json,
        } => {
            let options = ops::ReadOptions {
                grep: grep.as_deref(),
                offset,
                limit,
                max_block_chars,
            };
            let file = resolve_document(file, DocUsage::new("read"))?;
            cmd_read(file, &options, anchors, json, cli.quiet)
        }
        Command::Show { args, assets, out } => {
            let (file, rev_id) = split_file_and_required(args, "show")?;
            let file = resolve_document(file, DocUsage::with_suffix("show", " <rev_id>"))?;
            if assets {
                cmd_show_assets(file, rev_id, out)
            } else {
                cmd_show(file, rev_id)
            }
        }
        Command::Comment { file, action } => {
            let action_name = match &action {
                CommentAction::Add { .. } => "add",
                CommentAction::List { .. } => "list",
                CommentAction::Resolve { .. } => "resolve",
            };
            let file = resolve_document(
                file,
                DocUsage::with_suffix("comment", &format!(" {}", action_name)),
            )?;
            match action {
                CommentAction::Add {
                    body,
                    line,
                    anchor,
                    quote,
                    occurrence,
                    author,
                    timestamp,
                    reply_to,
                } => {
                    let target = anchor_target(line, anchor, quote, occurrence);
                    cmd_comment_add(file, &body, target, author, timestamp, reply_to, cli.quiet)?;
                }
                CommentAction::List { all } => return cmd_comment_list(file, all),
                CommentAction::Resolve { comment_id } => {
                    cmd_comment_resolve(file, &comment_id, cli.quiet)?;
                }
            }
            Ok(())
        }
        Command::Suggest { file, action } => {
            let action_name = match &action {
                SuggestAction::Create { .. } => "create",
                SuggestAction::List { .. } => "list",
                SuggestAction::Apply { .. } => "apply",
                SuggestAction::Reject { .. } => "reject",
            };
            let file = resolve_document(
                file,
                DocUsage::with_suffix("suggest", &format!(" {}", action_name)),
            )?;
            cmd_suggest(file, action, cli.quiet)
        }
        Command::Apply {
            args,
            message,
            base,
            dry_run,
            json,
        } => {
            let (file, edits) = apply_args(args).unwrap_or_else(|e| e.exit());
            let file = resolve_document(file, DocUsage::with_suffix("apply", " <edits.json>"))?;
            let options = ops::ApplyOptions {
                base: base.as_deref(),
                message: message.as_deref(),
                dry_run,
                expected_head: None,
            };
            cmd_apply(file, &edits, options, json, cli.quiet)
        }
        Command::Merge {
            args,
            from,
            no_auto_resolve,
            allow_unrelated,
        } => {
            let (file, source) = merge_args(args, from).unwrap_or_else(|e| e.exit());
            let suffix = match source {
                MergeSource::Revision(_) => " <rev_id>",
                MergeSource::Copy(_) => " --from <bundle-or-dir>",
            };
            let file = resolve_document(file, DocUsage::with_suffix("merge", suffix))?;
            cmd_merge(
                file.clone(),
                source,
                MergeOptions {
                    no_auto_resolve,
                    allow_unrelated,
                },
                cli.quiet,
            )?;
            record_write(&file);
            Ok(())
        }
        Command::Gc {
            file,
            assets,
            keep_recent,
            yes,
        } => cmd_gc(
            resolve_document(file, DocUsage::new("gc"))?,
            assets,
            keep_recent,
            yes,
        ),
        Command::Pack {
            file,
            output,
            force,
            assets,
        } => cmd_pack(
            resolve_document(file, DocUsage::new("pack"))?,
            output,
            force,
            assets,
            cli.quiet,
        ),
        Command::Unpack { bundle, force } => unpack(bundle, force, cli.quiet),
        Command::Share {
            file,
            url,
            server,
            remote,
            yes,
            no_owner_key,
        } => {
            let effective_server = share_server_override(url, server)?;
            validate_remote_name(&remote, "--remote", REMOTE_FLAG_URL_HINT)?;
            cmd_share(
                file,
                effective_server,
                &remote,
                yes,
                !no_owner_key,
                cli.quiet,
            )
            .await
        }
        Command::Unshare {
            target,
            remote,
            yes,
        } => crate::unshare::run(&target, remote.as_deref(), yes, cli.quiet).await,
        Command::Push { file, remote } => cmd_server_push(file, remote, cli.quiet).await,
        Command::Pull {
            target,
            remote,
            assets,
        } => {
            if is_verso_url(&target) {
                if remote.is_some() {
                    bail!("cannot specify both a URL and a remote name");
                }
                cmd_pull_from_url(&target, &assets, cli.quiet).await
            } else {
                let file = PathBuf::from(target);
                let remote_name = remote.as_deref().unwrap_or("origin");
                cmd_server_pull(file, remote_name, &assets, cli.quiet).await
            }
        }
        Command::Remote { file, action } => {
            let action_usage = match &action {
                RemoteAction::Add { .. } => " add <name> <url>",
                RemoteAction::List => " list",
                RemoteAction::Remove { .. } => " remove <name>",
            };
            let file = resolve_document(file, DocUsage::with_suffix("remote", action_usage))?;
            match action {
                RemoteAction::Add { name, url, doc_id } => {
                    validate_remote_name(
                        &name,
                        "`remote add`",
                        "pass the name first and the URL second: `verso remote add <name> <url>`",
                    )?;
                    cmd_remote_add(file.clone(), &name, &url, doc_id.as_deref(), cli.quiet)?;
                }
                RemoteAction::List => return cmd_remote_list(file),
                RemoteAction::Remove { name } => {
                    cmd_remote_remove(file.clone(), &name, cli.quiet)?;
                }
            }
            record_write(&file);
            Ok(())
        }
        Command::Config { file, action } => match action {
            ConfigAction::List { json } => {
                let cwd = std::env::current_dir().context("failed to get current directory")?;
                let file = match file {
                    None if document_stems(&cwd)?.is_empty() => None,
                    file => Some(resolve_document(
                        file,
                        DocUsage::with_suffix("config", " list"),
                    )?),
                };
                crate::settings::list(file.as_deref(), json)
            }
            ConfigAction::Set {
                setting: ConfigSetting::Author { author },
            } => {
                let usage = DocUsage::with_suffix("config", " set author \"<name> <<email>>\"");
                crate::settings::set_author(&resolve_document(file, usage)?, &author, cli.quiet)
            }
            ConfigAction::Authors { files, under, yes } => {
                // One before the action is named too, as for the other actions.
                let files: Vec<_> = file.into_iter().chain(files).collect();
                if under.is_some() && !files.is_empty() {
                    let message = "--under can't be used with the names of documents";
                    let kind = clap::error::ErrorKind::ArgumentConflict;
                    Cli::command().error(kind, message).exit();
                }
                crate::settings::authors::run(files, under.as_deref(), yes, cli.quiet)
            }
        },
        Command::Migrate { file } => {
            cmd_migrate(file.clone(), cli.quiet)?;
            // Like `new`, it takes the name without `.md` too.
            record_write(&file.with_extension("md"));
            Ok(())
        }
        Command::Validate { file, strict, json } => cmd_validate(file, strict, json).map(|_| ()),
        Command::Serve {
            port,
            strict_port,
            no_open,
            path,
            workspace,
            sync,
            sync_interval,
            auth,
            allow_origin,
        } => {
            let sync_config = if sync {
                let dur = parse_duration(&sync_interval).with_context(|| {
                    format!("invalid --sync-interval value: {:?}", sync_interval)
                })?;
                Some(serve::SyncConfig { interval: dur })
            } else {
                None
            };
            let access = serve::Access {
                auth,
                allow_origins: allow_origin,
            };
            serve::start(
                port,
                strict_port,
                no_open,
                path,
                workspace,
                sync_config,
                access,
            )
            .await
        }
        Command::Open { path, no_open } => daemon::open(path, no_open, cli.quiet).await,
        Command::Daemon { action } => match action {
            DaemonAction::Start => daemon::start(cli.quiet).await,
            DaemonAction::Stop => daemon::stop(cli.quiet).await,
            DaemonAction::Status => daemon::status().await,
            DaemonAction::Restart => daemon::restart(cli.quiet).await,
            DaemonAction::Run {
                port,
                detached,
                rotate_token,
                foreground: _,
                no_auth,
                allow_origin,
            } => {
                daemon::run(daemon::RunOptions {
                    port,
                    detached,
                    rotate_token,
                    no_auth,
                    allow_origins: allow_origin,
                })
                .await
            }
            DaemonAction::Token => daemon::token().await,
            DaemonAction::Sync { file } => {
                let file = resolve_document(file, DocUsage::new("daemon sync"))?;
                daemon::sync(file, cli.quiet).await
            }
            DaemonAction::Exclude { file } => {
                let file = resolve_document(file, DocUsage::new("daemon exclude"))?;
                daemon::set_excluded(file, true, cli.quiet)
            }
            DaemonAction::Include { file } => {
                let file = resolve_document(file, DocUsage::new("daemon include"))?;
                daemon::set_excluded(file, false, cli.quiet)
            }
            DaemonAction::Relocate { old, new } => daemon::relocate(&old, &new, cli.quiet),
            DaemonAction::Allow { files, all } => {
                let files = documents_or_inferred(files, all, "daemon allow")?;
                daemon::set_upload(files, all, true, cli.quiet)
            }
            DaemonAction::KeepLocal { files, all } => {
                let files = documents_or_inferred(files, all, "daemon keep-local")?;
                daemon::set_upload(files, all, false, cli.quiet)
            }
        },
        Command::Recent => cmd_recent(),
        Command::Search(args) => search::command::run(args, cli.quiet).await,
        Command::Mcp { author } => {
            let agent = current_agent();
            let quiet = cli.quiet;
            crate::mcp::run(crate::mcp::Identity {
                author,
                agent,
                quiet,
            })
            .await
        }
        Command::Guide { topic } => crate::guide::run(topic.as_deref()),
        Command::Licenses => crate::licenses::run(),
        Command::Completions { shell } => {
            let mut command = Cli::command();
            let bin_name = command.get_name().to_owned();
            let stdout = std::io::stdout();
            let mut handle = stdout.lock();
            clap_complete::generate(shell, &mut command, bin_name, &mut handle);
            Ok(())
        }
    }
}

/// The target given by `--line`, `--anchor` or `--quote`. Clap allows only one.
fn anchor_target(
    line: Option<usize>,
    anchor: Option<String>,
    quote: Option<String>,
    occurrence: Option<usize>,
) -> Option<AnchorTarget> {
    line.map(AnchorTarget::Line)
        .or(anchor.map(AnchorTarget::Token))
        .or(quote.map(|text| AnchorTarget::Quote { text, occurrence }))
}

pub(crate) fn abbreviate(rev_id: &str) -> &str {
    &rev_id[..12.min(rev_id.len())]
}

/// Quote a path so a printed command can be copied straight into a POSIX shell.
///
/// Left unquoted when the path contains only characters a shell treats
/// literally, so the ordinary `doc.md` case stays readable, and single-quoted
/// otherwise. Embedded single quotes are escaped with the usual `'\''` form,
/// which is the only sequence single-quoting cannot express directly.
pub(crate) fn shell_quote(s: &str) -> String {
    let needs_quoting = s.is_empty()
        || !s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | '@' | '+'));
    if needs_quoting {
        format!("'{}'", s.replace('\'', r"'\''"))
    } else {
        s.to_string()
    }
}

/// Parse a simple duration string like "30s", "5m", "2h", "500ms".
/// Accepts bare integers as seconds ("30" == "30s").
pub(crate) fn parse_duration(s: &str) -> Result<std::time::Duration> {
    let s = s.trim();
    if s.is_empty() {
        bail!("empty duration");
    }
    let (num_part, unit) = if let Some(rest) = s.strip_suffix("ms") {
        (rest, "ms")
    } else {
        let split_at = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
        let (num, unit) = s.split_at(split_at);
        (num, unit)
    };
    let n: u64 = num_part
        .parse()
        .with_context(|| format!("not a number: {:?}", num_part))?;
    let secs_from_unit = |mult: u64| -> Result<std::time::Duration> {
        let s = n
            .checked_mul(mult)
            .with_context(|| format!("duration {}{} overflows u64 seconds", n, unit))?;
        Ok(std::time::Duration::from_secs(s))
    };
    let dur = match unit {
        "" | "s" => std::time::Duration::from_secs(n),
        "ms" => std::time::Duration::from_millis(n),
        "m" => secs_from_unit(60)?,
        "h" => secs_from_unit(3600)?,
        other => bail!("unknown duration unit: {:?}", other),
    };
    if dur.is_zero() {
        bail!("duration must be > 0");
    }
    Ok(dur)
}

// Commands like `show` and `merge` accept `[<file>] <rev_id>` as a single
// clap positional list because clap forbids an optional positional before a
// required one. With one arg the file is inferred; with two the first is
// the explicit file.
fn split_file_and_required(
    args: Vec<std::ffi::OsString>,
    subcommand: &str,
) -> Result<(Option<PathBuf>, String)> {
    let mut iter = args.into_iter();
    let first = iter
        .next()
        .ok_or_else(|| anyhow::anyhow!("missing required argument"))?;
    match iter.next() {
        None => {
            // A lone arg ending in `.md` (case-insensitive) is almost certainly
            // a file path, not a rev id — surface a clear error instead of a
            // confusing "revision not found" downstream.
            let first_display = first.to_string_lossy();
            if first_display.to_ascii_lowercase().ends_with(".md") {
                bail!(
                    "missing <rev_id>: got {:?} which looks like a file path\n  hint: pass the revision id too, e.g. `verso {} {} <rev_id>`",
                    first_display,
                    subcommand,
                    first_display
                );
            }
            // rev_id must be valid UTF-8 (it's a hex digest or ASCII prefix).
            let rev_id = first.into_string().map_err(|os| {
                anyhow::anyhow!(
                    "revision id must be valid UTF-8, got: {:?}",
                    os.to_string_lossy()
                )
            })?;
            Ok((None, rev_id))
        }
        Some(second) => {
            let rev_id = second.into_string().map_err(|os| {
                anyhow::anyhow!(
                    "revision id must be valid UTF-8, got: {:?}",
                    os.to_string_lossy()
                )
            })?;
            Ok((Some(PathBuf::from(first)), rev_id))
        }
    }
}

/// What `verso merge` merges into HEAD.
#[derive(Debug, PartialEq)]
pub(crate) enum MergeSource {
    /// A revision in the document's own store, by ID or unique prefix.
    Revision(String),
    /// Another copy of the document: a `.verso` bundle, or the directory
    /// that holds the copy.
    Copy(PathBuf),
}

/// Whether `path` is named like a Markdown file, whatever is there.
fn is_md_path(path: &Path) -> bool {
    let path = path.to_string_lossy().to_ascii_lowercase();
    path.ends_with(".md")
}

/// The document and the file with the edits that `verso apply`'s arguments name.
/// The error is a usage error (exit code 2).
fn apply_args(
    mut args: Vec<std::ffi::OsString>,
) -> std::result::Result<(Option<PathBuf>, PathBuf), clap::Error> {
    let edits = args.pop().map(PathBuf::from).unwrap_or_default();
    if is_md_path(&edits) {
        let mut cli = Cli::command();
        cli.build();
        let apply = cli.find_subcommand_mut("apply");
        return Err(apply.expect("apply is a subcommand").error(
            clap::error::ErrorKind::MissingRequiredArgument,
            format!(
                "the last argument must be the JSON file with the edits, or `-` for stdin, got: {}",
                edits.display()
            ),
        ));
    }
    Ok((args.pop().map(PathBuf::from), edits))
}

/// The document and the source that `verso merge`'s arguments name. What a
/// positional argument means never depends on which files exist. Every error
/// is a usage error (exit code 2).
fn merge_args(
    args: Vec<std::ffi::OsString>,
    from: Option<PathBuf>,
) -> std::result::Result<(Option<PathBuf>, MergeSource), clap::Error> {
    use clap::error::ErrorKind;
    let usage_error = |kind, message: String| {
        let mut cli = Cli::command();
        cli.build();
        let merge = cli.find_subcommand_mut("merge");
        merge.expect("merge is a subcommand").error(kind, message)
    };

    if let Some(from) = from {
        let mut args = args.into_iter();
        let file = args.next().map(PathBuf::from);
        if args.next().is_some() || !file.as_deref().is_none_or(is_md_path) {
            return Err(usage_error(
                ErrorKind::ArgumentConflict,
                "give either <REV_ID> or --from, not both (with --from, the only other \
                 argument is the .md file to merge into)"
                    .to_string(),
            ));
        }
        return Ok((file, MergeSource::Copy(from)));
    }

    let (file, rev_id) = split_file_and_required(args, "merge")
        .map_err(|e| usage_error(ErrorKind::MissingRequiredArgument, e.to_string()))?;
    if let Some(file) = file.as_deref().filter(|f| !is_md_path(f)) {
        return Err(usage_error(
            ErrorKind::InvalidValue,
            format!("expected a .md file, got: {}", file.display()),
        ));
    }
    if rev_id.is_empty() || !rev_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(usage_error(
            ErrorKind::InvalidValue,
            format!(
                "{rev_id:?} is not a revision ID\n  hint: to merge a .verso bundle or a \
                 directory with another copy of the document, use --from"
            ),
        ));
    }
    Ok((file, MergeSource::Revision(rev_id.to_ascii_lowercase())))
}

fn resolve_document(file: Option<PathBuf>, usage: DocUsage<'_>) -> Result<PathBuf> {
    if let Some(path) = file {
        return Ok(path);
    }
    let cwd = std::env::current_dir().context("failed to get current directory")?;
    resolve_document_in_dir(&cwd, usage)
}

/// Describes how `<file>` appears in a given subcommand's usage line, so the
/// multi-doc error can render runnable command templates like
/// `verso show notes.md <rev_id>` or `verso comment notes.md <action>`.
#[derive(Clone, Copy)]
struct DocUsage<'a> {
    subcommand: &'a str,
    /// Trailing placeholder after the file (e.g. " <rev_id>", " <action>"), or
    /// empty when the file is the final positional.
    suffix: &'a str,
}

impl<'a> DocUsage<'a> {
    fn new(subcommand: &'a str) -> Self {
        Self {
            subcommand,
            suffix: "",
        }
    }
    fn with_suffix(subcommand: &'a str, suffix: &'a str) -> Self {
        Self { subcommand, suffix }
    }
}

/// The stems of the `.verso.<stem>/` stores in `dir` with a sibling `<stem>.md`
/// file, sorted.
fn document_stems(dir: &Path) -> Result<Vec<String>> {
    let entries = fs::read_dir(dir)
        .with_context(|| format!("failed to read directory: {}", dir.display()))?;

    let mut stems: Vec<String> = Vec::new();
    for entry in entries {
        let entry = entry
            .with_context(|| format!("failed to read directory entry in {}", dir.display()))?;
        if !entry.path().is_dir() {
            continue;
        }
        let name = entry.file_name();
        let name = match name.to_str() {
            Some(s) => s,
            None => continue,
        };
        let stem = match name.strip_prefix(".verso.") {
            Some(s) => s,
            None => continue,
        };
        if stem.is_empty()
            || stem.contains('/')
            || stem.contains('\\')
            || stem == "."
            || stem == ".."
        {
            continue;
        }
        if dir.join(format!("{}.md", stem)).is_file() {
            stems.push(stem.to_string());
        }
    }

    stems.sort();
    Ok(stems)
}

/// `<stem>.md` if `dir` has exactly one document ([`document_stems`]); errors
/// otherwise. `usage` is used to render runnable command templates in the
/// multi-doc error.
fn resolve_document_in_dir(dir: &Path, usage: DocUsage<'_>) -> Result<PathBuf> {
    let stems = document_stems(dir)?;
    match stems.len() {
        1 => Ok(dir.join(format!("{}.md", stems[0]))),
        0 => bail!("no verso document in this directory — run `verso new <name>` or cd to one"),
        _ => {
            let mut msg = String::from("multiple verso documents in this directory:\n");
            for stem in &stems {
                msg.push_str(&format!(
                    "  verso {} {}.md{}\n",
                    usage.subcommand, stem, usage.suffix
                ));
            }
            msg.push_str("  (specify the file explicitly)");
            bail!(msg)
        }
    }
}

use crate::time::now_iso8601;

/// Validate that all comments and suggestions in `objects` have contributor
/// IDs that are either reserved (Section 5.5) or present in `known_ids`.
///
/// Returns an error naming the first offending object and contributor ID.
/// This is used as a defence-in-depth check on the client side after pulling
/// from the server (the server already validates on push).
fn validate_pulled_contributor_ids(
    objects: &[serde_json::Value],
    known_ids: &std::collections::HashSet<String>,
    object_kind: &str,
) -> Result<()> {
    for obj in objects {
        if let Some(contributor) = obj.get("contributor").and_then(|v| v.as_str()) {
            if !is_reserved_contributor(contributor) && !known_ids.contains(contributor) {
                bail!(
                    "pull rejected: {} {} has unknown contributor ID '{}'",
                    object_kind,
                    obj.get("id").and_then(|v| v.as_str()).unwrap_or("?"),
                    contributor
                );
            }
        }
    }
    Ok(())
}

/// The agent this command acts for, if any (CLI reference §8). `ops` checks the
/// name when it records something.
fn current_agent() -> ops::Agent<'static> {
    ops::Agent(AGENT.get().map(|name| name.as_os_str()))
}

/// Show what `ops` had to say on stderr. `quiet` hides all but what the user
/// has to know. Write errors (e.g. closed stderr) are ignored rather than
/// panicking, as the operation has already taken effect.
pub(crate) fn show_notices(notices: &[Notice], quiet: bool) {
    use std::io::Write as _;
    for Notice { kind, message } in notices {
        let label = match kind {
            NoticeKind::Asset | NoticeKind::Anchor | NoticeKind::Uncommitted if quiet => continue,
            NoticeKind::Identity | NoticeKind::Uncommitted => "note",
            _ => "warning",
        };
        let _ = writeln!(std::io::stderr(), "{label}: {message}");
    }
}

/// Show an operation's notices, and unwrap its result.
fn finish<T>(result: ops::OpResult<T>, quiet: bool) -> Result<T> {
    let (mut notices, result) = match result {
        Ok(outcome) => (outcome.notices, Ok(outcome.value)),
        Err(e) => (e.notices, Err(e.cause)),
    };
    if ops::AUTHOR_WARNING_SINK.get().is_some() {
        notices.retain(|notice| notice.kind != NoticeKind::Author);
    }
    show_notices(&notices, quiet);
    result
}

fn open_document(file: &Path) -> Result<Store> {
    ops::open(file).map_err(|e| e.cause)
}

fn cmd_new(file: &Path, quiet: bool) -> Result<()> {
    // Reject non-.md extensions per CLI reference §4 (`verso new`).
    if let Some(ext) = file.extension().filter(|ext| *ext != "md") {
        eprintln!("error: unsupported file type: .{}", ext.to_string_lossy());
        process::exit(2);
    }
    let new = finish(ops::new_document(file, None, current_agent().into()), quiet)?;
    if !quiet {
        let action = if new.created {
            "Created"
        } else {
            "Now tracking existing file"
        };
        let name = new.path.file_name().unwrap_or_default().to_string_lossy();
        println!("{action} {name}: {}", abbreviate(&new.rev_id));
        if new.changed_meanwhile {
            eprintln!("{}", changed_meanwhile_note(&new.path, "`verso new`"));
        }
    }
    Ok(())
}

/// Asset list for a new single-parent revision of `canonical` on a HEAD
/// carrying `head_assets`, the same list `verso commit` records. Writes the
/// blobs of freshly read assets, so call it only once the commit will
/// proceed. Used by `verso serve`'s commit paths. Warnings go to
/// stderr once per document per process: the UI saves on every blur, and a
/// missing image would otherwise repeat its warning on each save.
pub(crate) fn commit_assets(
    store: &Store,
    canonical: &str,
    head_assets: &[objects::AssetEntry],
) -> Result<Vec<objects::AssetEntry>> {
    let collected = collect_commit_assets(store, canonical, head_assets)?;
    commit_collected_assets(store, collected)
}

/// [`commit_assets`], for assets that were collected before.
pub(crate) fn commit_collected_assets(
    store: &Store,
    (pending, warnings): (Vec<ops::PendingAsset>, Vec<String>),
) -> Result<Vec<objects::AssetEntry>> {
    static WARNED: std::sync::Mutex<std::collections::BTreeSet<(PathBuf, String)>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    if !warnings.is_empty() {
        let doc = store.root.join(format!("{}.md", store.stem));
        let mut warned = WARNED.lock().unwrap_or_else(|e| e.into_inner());
        for w in warnings {
            if warned.insert((doc.clone(), w.clone())) {
                eprintln!("warning: {}: {}", doc.display(), w);
            }
        }
    }
    write_commit_asset_blobs(store, &pending)?;
    Ok(pending.into_iter().map(|p| p.entry).collect())
}

/// The note for a file that changed while `doing` recorded a revision of it
/// (see [`ops::canonicalize_working_copy`]). A deletion counts as a change.
fn changed_meanwhile_note(file: &Path, doing: &str) -> String {
    let outcome = if file.exists() {
        "the newer text is kept there, uncommitted"
    } else {
        "the file is gone, but the revision holds its text"
    };
    format!("note: {} changed during {doing}; {outcome}", file.display())
}

fn cmd_commit(file: PathBuf, message: Option<&str>, quiet: bool) -> Result<()> {
    let store = open_document(&file)?;
    let commit = finish(ops::commit(&store, message, current_agent()), quiet)?;
    if !quiet {
        print_commit(&file, &commit);
        // The daemon learns of the commit from the index, updated by now.
        if let Some(notice) = daemon::commit_notice(&store).filter(|_| commit.committed) {
            eprintln!("{notice}");
        }
    }
    Ok(())
}

fn cmd_apply(
    file: PathBuf,
    edits: &Path,
    options: ops::ApplyOptions,
    json: bool,
    quiet: bool,
) -> Result<()> {
    let store = open_document(&file)?;
    let (name, input) = if edits == Path::new("-") {
        (
            "stdin".to_string(),
            std::io::read_to_string(std::io::stdin()),
        )
    } else {
        (edits.display().to_string(), fs::read_to_string(edits))
    };
    let input = input.with_context(|| format!("failed to read edits from {name}"))?;
    let edits: Vec<ops::BatchEdit> =
        serde_json::from_str(&input).with_context(|| format!("invalid edits in {name}"))?;

    let applied = ops::apply_edits(&store, &edits, options, current_agent());
    let applied = finish(applied, quiet)?;
    if json {
        write_stdout(&(serde_json::to_string_pretty(&applied)? + "\n"))?;
    } else if let Some(diff) = &applied.diff {
        write_stdout(diff)?;
    } else if !quiet {
        print_new_revision(&applied.rev_id, options.message, applied.author.as_deref());
    }
    if applied.committed && !quiet {
        if let Some(notice) = daemon::commit_notice(&store) {
            eprintln!("{notice}");
        }
    }
    Ok(())
}

/// `author` is `None` if there is no new revision. It goes after the first line
/// of the message, so that it doesn't look like part of the rest.
fn print_new_revision(rev_id: &str, message: Option<&str>, author: Option<&str>) {
    let Some(author) = author.map(printable) else {
        println!("no changes");
        return;
    };
    let rev_id = abbreviate(rev_id);
    match message.map(|msg| msg.split_once('\n').unwrap_or((msg, ""))) {
        Some((subject, "")) => println!("[{rev_id}] {subject} (as {author})"),
        Some((subject, body)) => println!("[{rev_id}] {subject} (as {author})\n{body}"),
        None => println!("[{rev_id}] (as {author})"),
    }
}

fn print_commit(file: &Path, commit: &ops::Commit) {
    print_new_revision(
        &commit.rev_id,
        commit.message.as_deref(),
        commit.author.as_deref(),
    );
    if commit.changed_meanwhile {
        eprintln!("{}", changed_meanwhile_note(file, "the commit"));
    }
}

fn cmd_status(file: PathBuf) -> Result<()> {
    let store = open_document(&file)?;
    let status = finish(ops::status(&store), false)?;

    println!("On revision: {}", abbreviate(&status.head));
    println!("Contributor: {}", status.author);
    println!(
        "Message: {}",
        status.message.as_deref().unwrap_or("(no message)")
    );
    println!();
    match ops::next_author(&store, current_agent()) {
        Ok(next) => {
            show_notices(next.warning.as_slice(), false);
            println!(
                "Next commit as: {} (from {})",
                printable(&next.display),
                author_source(&file, &next.source)
            );
        }
        // Not a failure: the rest is still true.
        Err(e) => {
            let problem = format!("{e:#}");
            let lines: Vec<_> = problem.lines().map(printable).collect();
            println!("Next commit as: (none: {})", lines.join("\n"));
        }
    }
    let working_copy = match &status.assets_error {
        _ if status.modified => "modified",
        Some(_) => "unknown",
        None if (status.assets.iter()).any(|assets| !assets.not_recorded.is_empty()) => {
            "nothing to commit, but asset files differ from HEAD (see below)"
        }
        None => "clean",
    };
    println!("Working copy: {working_copy}");
    println!(
        "Comments: {} active, {} resolved",
        status.open_threads, status.resolved_threads
    );
    println!(
        "Suggestions: {} pending, {} applied",
        status.pending_suggestions, status.accepted_suggestions
    );
    println!("{}", crate::sync_line::of(&store, &file));

    if let Some(e) = status.assets_error {
        return Err(e);
    }
    let assets = status.assets.unwrap_or_default();
    if !assets.new.is_empty()
        || !assets.modified.is_empty()
        || !assets.dereferenced.is_empty()
        || !assets.missing.is_empty()
        || !assets.not_recorded.is_empty()
    {
        println!();
        let not_recorded = match assets.not_recorded.len() {
            0 => String::new(),
            n => format!(", {n} not recorded by a commit"),
        };
        println!(
            "Assets: {} new, {} modified, {} de-referenced, {} missing{not_recorded}",
            assets.new.len(),
            assets.modified.len(),
            assets.dereferenced.len(),
            assets.missing.len()
        );
        for f in &assets.new {
            println!("  new: {}", printable(f));
        }
        for f in &assets.modified {
            println!("  modified: {}", printable(f));
        }
        for f in &assets.dereferenced {
            println!("  de-referenced: {}", printable(f));
        }
        for f in &assets.missing {
            println!("  missing: {}", printable(f));
        }
        for f in &assets.not_recorded {
            println!("  not recorded: {}", printable(f));
        }
    }

    Ok(())
}

/// A single asset difference between two revisions' asset lists (§23.4).
#[derive(Debug, PartialEq)]
enum AssetChange {
    Added {
        path: String,
        size: u64,
    },
    Removed {
        path: String,
    },
    Modified {
        path: String,
        old_size: u64,
        new_size: u64,
    },
}

/// Diff two asset lists keyed on path, then hash for paths present in both,
/// per §23.4: `+` added, `-` removed, `~` modified (same path, different hash).
/// Returned sorted by path.
fn diff_asset_lists(old: &[objects::AssetEntry], new: &[objects::AssetEntry]) -> Vec<AssetChange> {
    let (old, new) = (without_dot_segments(old), without_dot_segments(new));
    let old_by_path: std::collections::HashMap<&str, &objects::AssetEntry> =
        old.iter().map(|a| (a.path.as_str(), a)).collect();
    let new_by_path: std::collections::HashMap<&str, &objects::AssetEntry> =
        new.iter().map(|a| (a.path.as_str(), a)).collect();

    let all_paths: std::collections::BTreeSet<&str> = old_by_path
        .keys()
        .chain(new_by_path.keys())
        .copied()
        .collect();

    let mut changes = Vec::new();
    for path in all_paths {
        match (old_by_path.get(path), new_by_path.get(path)) {
            (None, Some(n)) => changes.push(AssetChange::Added {
                path: path.to_string(),
                size: n.size,
            }),
            (Some(_), None) => changes.push(AssetChange::Removed {
                path: path.to_string(),
            }),
            (Some(o), Some(n)) => {
                if o.hash != n.hash {
                    changes.push(AssetChange::Modified {
                        path: path.to_string(),
                        old_size: o.size,
                        new_size: n.size,
                    });
                }
            }
            (None, None) => unreachable!(),
        }
    }
    changes
}

/// Format a byte count as kilobytes with one decimal place, e.g. `25.1 KB`.
fn format_kb(bytes: u64) -> String {
    format!("{:.1} KB", bytes as f64 / 1024.0)
}

/// Render asset changes for `verso log`'s single-line summary, e.g.
/// `+assets/a.png (25.1 KB), -assets/b.png, ~assets/c.jpg (102.4 KB)`.
fn format_asset_changes_log(changes: &[AssetChange]) -> String {
    changes
        .iter()
        .map(|c| match c {
            AssetChange::Added { path, size } => {
                format!("+{} ({})", printable(path), format_kb(*size))
            }
            AssetChange::Removed { path } => format!("-{}", printable(path)),
            AssetChange::Modified { path, new_size, .. } => {
                format!("~{} ({})", printable(path), format_kb(*new_size))
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Compute `verso log`'s per-revision asset summary line, diffing against the
/// revision's first parent after §4.1.1's lexicographic sort (deterministic
/// regardless of traversal order). Returns `None` when nothing changed, which
/// is the common case and must not add noise.
/// Whether an error from `Store::read_revision` traces back to a missing
/// object file, as opposed to a corrupt or unparsable one.
fn is_not_found(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_err| io_err.kind() == std::io::ErrorKind::NotFound)
    })
}

fn asset_log_line(store: &Store, rev: &Revision) -> Option<String> {
    let first_parent = rev.parents.first();
    let parent_assets = match first_parent {
        Some(parent_id) => match store.read_revision(parent_id) {
            Ok(parent_rev) => parent_rev.assets,
            // A parent may be legitimately absent locally under partial sync
            // (§23.5's `recent:<N>`); `verso log` already tolerates this for
            // the parent's own history via `LogEntry::Unreadable`, so this
            // line degrades the same way instead of aborting the whole log.
            // A NotFound is exactly that expected case; any other error
            // (corruption, a parse failure) is a real diagnostic, so its
            // text is included rather than folded into the same message.
            Err(e) if is_not_found(&e) => {
                return Some(format!(
                    "Assets: (unable to diff — parent {} not available locally)",
                    abbreviate(parent_id)
                ));
            }
            Err(e) => {
                return Some(format!(
                    "Assets: (unable to diff — parent {} unreadable: {:#})",
                    abbreviate(parent_id),
                    e
                ));
            }
        },
        None => Vec::new(),
    };
    let changes = diff_asset_lists(&parent_assets, &rev.assets);
    if changes.is_empty() {
        return None;
    }
    let body = format_asset_changes_log(&changes);
    if rev.parents.len() > 1 {
        Some(format!(
            "Assets (vs parent {}): {}",
            abbreviate(first_parent.unwrap()),
            body
        ))
    } else {
        Some(format!("Assets: {}", body))
    }
}

/// Render `verso diff`'s `Assets:` block, or an empty string if the two
/// lists are identical (path and hash both match, no additions or removals).
fn format_asset_diff_block(changes: &[AssetChange]) -> String {
    if changes.is_empty() {
        return String::new();
    }
    let mut out = String::from("Assets:\n");
    for c in changes {
        if let AssetChange::Added { path, size } = c {
            out += &format!("  added:    {} ({})\n", printable(path), format_kb(*size));
        }
    }
    for c in changes {
        if let AssetChange::Removed { path } = c {
            out += &format!("  removed:  {}\n", printable(path));
        }
    }
    for c in changes {
        if let AssetChange::Modified {
            path,
            old_size,
            new_size,
        } = c
        {
            out += &format!(
                "  modified: {} ({} → {})\n",
                printable(path),
                format_kb(*old_size),
                format_kb(*new_size)
            );
        }
    }
    out += "\n";
    out
}

fn cmd_log(file: PathBuf, limit: Option<usize>, oneline: bool) -> Result<()> {
    let store = open_document(&file)?;
    for entry in finish(ops::log(&store, limit), false)?.entries {
        match entry {
            LogEntry::Readable {
                revision: rev,
                author,
            } => {
                if oneline {
                    // §23.4's asset indicators are intentionally left out of
                    // `--oneline`: that mode is a single terse line per
                    // revision by design, matching how it already omits
                    // Parents/Contributor/Date rather than compressing them.
                    match &rev.message {
                        Some(msg) => println!("{} {}", abbreviate(&rev.rev_id), msg),
                        None => println!("{}", abbreviate(&rev.rev_id)),
                    }
                } else {
                    println!("revision {}", rev.rev_id);
                    if rev.parents.is_empty() {
                        println!("Parents: (none)");
                    } else {
                        println!("Parents: {}", rev.parents.join(" "));
                    }
                    println!("Contributor: {}", author);
                    println!("Date:    {}", rev.created_at);
                    if let Some(line) = asset_log_line(&store, &rev) {
                        println!("{}", line);
                    }
                    println!();
                    println!("    {}", rev.message.as_deref().unwrap_or("(no message)"));
                    println!();
                }
            }
            LogEntry::Unreadable { rev_id, error } => {
                if oneline {
                    println!("{} [unreadable]", abbreviate(&rev_id));
                } else {
                    println!("revision {}", rev_id);
                    println!("[unreadable: {}]", error);
                    println!();
                }
            }
        }
    }
    Ok(())
}

fn cmd_diff(file: PathBuf, rev_a: Option<String>, rev_b: Option<String>) -> Result<()> {
    let store = Store::open_for_file(&file)?;
    let _guard = store.read_lock()?;
    let head = store.read_head()?.context("no HEAD revision")?;

    let (left_content, left_label, left_rev_time, left_assets) = match rev_a {
        Some(ref id) => {
            let r = resolve_rev_id(&store, id)?;
            let rev = store.read_revision(&r)?;
            let c = String::from_utf8(store.read_object(&rev.content_hash)?)?;
            let t = rev.created_at.clone();
            (c, format!("revision/{}", abbreviate(&r)), t, rev.assets)
        }
        None => {
            let rev = store.read_revision(&head)?;
            let c = String::from_utf8(store.read_object(&rev.content_hash)?)?;
            let t = rev.created_at.clone();
            (c, format!("revision/{}", abbreviate(&head)), t, rev.assets)
        }
    };

    let (right_content, right_label, right_rev_time, right_assets) = match rev_b {
        Some(ref id) => {
            let r = resolve_rev_id(&store, id)?;
            let rev = store.read_revision(&r)?;
            let c = String::from_utf8(store.read_object(&rev.content_hash)?)?;
            let t = rev.created_at.clone();
            (
                c,
                format!("revision/{}", abbreviate(&r)),
                t,
                Some(rev.assets),
            )
        }
        None => {
            let c = canon::canonicalize(&store.read_working_copy()?);
            // Use a far-future sentinel so all current comments/suggestions qualify
            (
                c,
                "working-copy".to_string(),
                "9999-12-31T23:59:59Z".to_string(),
                // The working copy has no committed asset list (that's what
                // `verso status` reports), so there's nothing to diff against.
                None,
            )
        }
    };

    if let Some(right_assets) = right_assets {
        let changes = diff_asset_lists(&left_assets, &right_assets);
        print!("{}", format_asset_diff_block(&changes));
    }

    if left_content != right_content {
        print!(
            "{}",
            ops::unified_diff(&left_content, &right_content, &left_label, &right_label)
        );
    }

    // Show comment and suggestion changes between the two revisions.
    let all_objs = store.read_comments()?;
    diff_comments_and_suggestions(&store, &all_objs, &left_rev_time, &right_rev_time);

    Ok(())
}

/// Normalize an ISO 8601 timestamp to always include milliseconds for consistent
/// lexicographic comparison. Converts "2024-01-01T00:00:00Z" to "2024-01-01T00:00:00.000Z".
fn normalize_timestamp(ts: &str) -> String {
    if let Some(rest) = ts.strip_suffix('Z') {
        if rest.contains('.') {
            ts.to_string()
        } else {
            format!("{}.000Z", rest)
        }
    } else {
        ts.to_string()
    }
}

/// Normalize a timestamp for use as an upper bound. Second-precision timestamps
/// become `.999Z` so that the entire second is included in range comparisons.
fn normalize_timestamp_upper(ts: &str) -> String {
    if let Some(rest) = ts.strip_suffix('Z') {
        if rest.contains('.') {
            ts.to_string()
        } else {
            format!("{}.999Z", rest)
        }
    } else {
        ts.to_string()
    }
}

/// Classified annotation changes between two revision timestamps.
#[derive(Debug, Default, PartialEq)]
struct AnnotationDiff {
    new_comments: Vec<usize>,
    resolved_comments: Vec<usize>,
    new_suggestions: Vec<usize>,
    applied_suggestions: Vec<usize>,
    rejected_suggestions: Vec<usize>,
}

impl AnnotationDiff {
    fn is_empty(&self) -> bool {
        self.new_comments.is_empty()
            && self.resolved_comments.is_empty()
            && self.new_suggestions.is_empty()
            && self.applied_suggestions.is_empty()
            && self.rejected_suggestions.is_empty()
    }
}

/// Classify annotation changes between two revision timestamps.
/// Returns indices into `all_objs` for each category.
/// The left bound is exclusive (items at exactly left_time are excluded)
/// and the right bound is inclusive.
fn classify_annotations(
    all_objs: &[serde_json::Value],
    left_time: &str,
    right_time: &str,
) -> AnnotationDiff {
    let left_time = normalize_timestamp_upper(left_time);
    let right_time = normalize_timestamp_upper(right_time);
    let mut result = AnnotationDiff::default();

    for (i, obj) in all_objs.iter().enumerate() {
        let obj_type = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");

        match obj_type {
            "comment" => {
                let created = normalize_timestamp(
                    obj.get("created_at").and_then(|v| v.as_str()).unwrap_or(""),
                );
                let status = obj.get("status").and_then(|v| v.as_str()).unwrap_or("");
                let in_window = created > left_time && created <= right_time;

                // Resolved in this window takes priority over "new"
                if status == "resolved" {
                    if let Some(resolved_at) = obj.get("resolved_at").and_then(|v| v.as_str()) {
                        let resolved_at = normalize_timestamp(resolved_at);
                        if resolved_at > left_time && resolved_at <= right_time {
                            result.resolved_comments.push(i);
                            continue;
                        }
                    }
                }

                // Only show as "new" if still active (avoids double-counting)
                if in_window && status == "active" {
                    result.new_comments.push(i);
                }
            }
            "suggestion" => {
                let created = normalize_timestamp(
                    obj.get("created_at").and_then(|v| v.as_str()).unwrap_or(""),
                );
                let status = obj.get("status").and_then(|v| v.as_str()).unwrap_or("");
                let in_window = created > left_time && created <= right_time;

                // Applied/rejected in this window takes priority over "new"
                if status == "accepted" {
                    if let Some(applied_at) = obj.get("applied_at").and_then(|v| v.as_str()) {
                        let applied_at = normalize_timestamp(applied_at);
                        if applied_at > left_time && applied_at <= right_time {
                            result.applied_suggestions.push(i);
                            continue;
                        }
                    }
                }

                if status == "rejected" {
                    if let Some(modified) = obj.get("last_modified").and_then(|v| v.as_str()) {
                        let modified = normalize_timestamp(modified);
                        if modified > left_time && modified <= right_time {
                            result.rejected_suggestions.push(i);
                            continue;
                        }
                    }
                }

                // Only show as "new" if still pending
                if in_window && status == "pending" {
                    result.new_suggestions.push(i);
                }
            }
            _ => {}
        }
    }

    result
}

/// Display comment and suggestion changes that occurred between two revision timestamps.
fn diff_comments_and_suggestions(
    store: &Store,
    all_objs: &[serde_json::Value],
    left_time: &str,
    right_time: &str,
) {
    let diff = classify_annotations(all_objs, left_time, right_time);
    if diff.is_empty() {
        return;
    }

    let contributors = store.read_contributors().unwrap_or_default();
    // Agents are shown with the person they act for, people by ID.
    let who = |obj: &serde_json::Value, field: &str| {
        let id = obj.get(field).and_then(|v| v.as_str()).unwrap_or("?");
        let agent = contributors
            .iter()
            .find(|c| c.id == id && c.agent.is_some());
        agent
            .and_then(format_contributor_record)
            .unwrap_or_else(|| id.to_string())
    };

    println!();
    println!("--- Comments & Suggestions ---");

    for &i in &diff.new_comments {
        let c = &all_objs[i];
        let id = c.get("id").and_then(|v| v.as_str()).unwrap_or("?");
        let contributor = who(c, "contributor");
        let body = c.get("body").and_then(|v| v.as_str()).unwrap_or("");
        let location = format_comment_location(c);
        println!("+ comment {}  {}{}", id, contributor, location);
        println!("    {}", body);
    }

    for &i in &diff.resolved_comments {
        let c = &all_objs[i];
        let id = c.get("id").and_then(|v| v.as_str()).unwrap_or("?");
        let contributor = who(c, "contributor");
        let resolved_by = who(c, "resolved_by");
        let location = format_comment_location(c);
        println!(
            "~ comment {}  {} [resolved by {}]{}",
            id, contributor, resolved_by, location
        );
    }

    for &i in &diff.new_suggestions {
        let s = &all_objs[i];
        let id = s.get("id").and_then(|v| v.as_str()).unwrap_or("?");
        let contributor = who(s, "contributor");
        let exact = s
            .get("anchor")
            .and_then(|a| a.get("exact"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let replacement = s.get("replacement").and_then(|v| v.as_str()).unwrap_or("");
        println!("+ suggestion {}  {}", id, contributor);
        println!("    \"{}\" -> \"{}\"", exact, replacement);
    }

    for &i in &diff.applied_suggestions {
        let s = &all_objs[i];
        let id = s.get("id").and_then(|v| v.as_str()).unwrap_or("?");
        let exact = s
            .get("anchor")
            .and_then(|a| a.get("exact"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let replacement = s.get("replacement").and_then(|v| v.as_str()).unwrap_or("");
        println!("~ suggestion {} [accepted]", id);
        println!("    \"{}\" -> \"{}\"", exact, replacement);
    }

    for &i in &diff.rejected_suggestions {
        let s = &all_objs[i];
        let id = s.get("id").and_then(|v| v.as_str()).unwrap_or("?");
        let exact = s
            .get("anchor")
            .and_then(|a| a.get("exact"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let replacement = s.get("replacement").and_then(|v| v.as_str()).unwrap_or("");
        println!("~ suggestion {} [rejected]", id);
        println!("    \"{}\" -> \"{}\"", exact, replacement);
    }
}

/// Format the location portion of a comment display string.
fn format_comment_location(c: &serde_json::Value) -> String {
    format_location(
        c.get("anchor").filter(|a| !a.is_null()),
        c.get("parent_comment_id").and_then(|v| v.as_str()),
    )
}

fn format_location(anchor: Option<&serde_json::Value>, parent_id: Option<&str>) -> String {
    if let Some(anchor) = anchor {
        return match anchor.get("exact").and_then(|v| v.as_str()) {
            Some(exact) => {
                let preview: String = exact.chars().take(40).collect();
                format!(" | \"{}\"", preview)
            }
            None => String::new(),
        };
    }
    match parent_id.filter(|s| !s.is_empty()) {
        Some(parent_id) => {
            let short: String = parent_id.chars().take(8).collect();
            format!(" | (reply to {})", short)
        }
        None => " | (document-level)".to_string(),
    }
}

fn cmd_read(
    file: PathBuf,
    options: &ops::ReadOptions,
    anchors: bool,
    json: bool,
    quiet: bool,
) -> Result<()> {
    let store = open_document(&file)?;
    let document = finish(ops::read(&store, options), quiet)?;
    let ops::ReadOptions {
        grep,
        offset,
        limit,
        max_block_chars,
    } = options;
    let filtered = grep.is_some() || *offset > 0 || limit.is_some() || max_block_chars.is_some();
    let output = if json {
        serde_json::to_string_pretty(&document)? + "\n"
    } else if anchors || filtered {
        document.to_markdown(anchors)
    } else {
        document.working_copy
    };
    write_stdout(&output)
}

pub(crate) fn write_stdout(output: &str) -> Result<()> {
    use std::io::Write as _;
    let mut stdout = std::io::stdout().lock();
    match stdout
        .write_all(output.as_bytes())
        .and_then(|()| stdout.flush())
    {
        // The reader has seen enough, as with `| head`.
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        result => result.context("failed to write to stdout"),
    }
}

fn cmd_show(file: PathBuf, rev_id: String) -> Result<()> {
    let store = Store::open_for_file(&file)?;
    let resolved = resolve_rev_id(&store, &rev_id)?;
    let rev = store.read_revision(&resolved)?;
    let content = String::from_utf8(store.read_object(&rev.content_hash)?)?;

    println!("revision {}", rev.rev_id);
    println!(
        "Parents:  {}",
        if rev.parents.is_empty() {
            "(none)".to_string()
        } else {
            rev.parents.join(" ")
        }
    );
    println!(
        "Contributor: {}",
        format_contributor_display(&store, &rev.contributor)
    );
    println!("Date:     {}", rev.created_at);
    println!(
        "Message:  {}",
        rev.message.as_deref().unwrap_or("(no message)")
    );
    println!();
    print!("{}", content);
    Ok(())
}

/// Extract a revision's recorded assets from the blob cache into `out` (a
/// fresh temporary directory if not given), reconstructing each entry's
/// recorded path relative to that directory, without `.` segments (§23.3). The
/// recorded path is authoritative per §23.1 — it is used as-is, not remapped through the
/// currently configured `assets_dirs` — but it is untrusted input (a bundle
/// from another party can carry an arbitrary asset list), so each path is
/// validated and then resolved with a containment check against `out`
/// before any write, refusing to escape the target directory.
fn cmd_show_assets(file: PathBuf, rev_id: String, out: Option<PathBuf>) -> Result<()> {
    let store = Store::open_for_file(&file)?;
    let resolved = resolve_rev_id(&store, &rev_id)?;
    let rev = store.read_revision(&resolved)?;

    if rev.assets.is_empty() {
        return Ok(());
    }

    let (out_dir, keep_alive) = match out {
        Some(dir) => {
            fs::create_dir_all(&dir)
                .with_context(|| format!("failed to create directory: {}", dir.display()))?;
            (dir, None)
        }
        None => {
            let tmp = tempfile::Builder::new()
                .prefix("verso-show-assets-")
                .tempdir()
                .context("failed to create temporary directory")?;
            (tmp.path().to_path_buf(), Some(tmp))
        }
    };
    let canonical_out = out_dir
        .canonicalize()
        .with_context(|| format!("failed to resolve output directory: {}", out_dir.display()))?;

    let mut extracted = Vec::new();
    let mut missing = Vec::new();
    let mut invalid = Vec::new();
    let mut not_written = Vec::new();

    for asset in &without_dot_segments(&rev.assets) {
        if objects::validate_asset_path(&asset.path).is_err() {
            invalid.push(asset.path.clone());
            continue;
        }
        if let Some(why) = ops::why_not_written(&canonical_out, &asset.path) {
            not_written.push((why, asset.path.clone()));
            continue;
        }
        if canonical_out.join(&asset.path).is_symlink() {
            not_written.push(("there is a symbolic link in its place", asset.path.clone()));
            continue;
        }
        let dest = match safe_join(&canonical_out, &asset.path) {
            Some(dest) => dest,
            None => {
                invalid.push(asset.path.clone());
                continue;
            }
        };
        if !store.asset_blob_exists(&asset.hash) {
            missing.push(asset.path.clone());
            continue;
        }
        let data = store
            .read_asset_blob(&asset.hash)
            .with_context(|| format!("failed to read asset blob for {}", printable(&asset.path)))?;
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create directory: {}", printable_path(parent))
            })?;
            // `safe_join` only checked containment lexically, since `dest`
            // didn't exist yet. A user-supplied `--out` can already contain
            // a symlink (e.g. `assets/` pointing outside it); re-check
            // containment now that `parent` is guaranteed to exist and can
            // be canonicalized, closing that gap before the write below.
            let canonical_parent = parent.canonicalize().with_context(|| {
                format!("failed to resolve directory: {}", printable_path(parent))
            })?;
            if !canonical_parent.starts_with(&canonical_out) {
                invalid.push(asset.path.clone());
                continue;
            }
        }
        fs::write(&dest, &data)
            .with_context(|| format!("failed to write asset: {}", printable_path(&dest)))?;
        extracted.push(asset.path.clone());
    }

    // Persist the temp dir past this function's scope only once we know at
    // least one asset was written into it — an all-missing revision should
    // not leave an empty directory behind.
    if !extracted.is_empty() {
        if let Some(tmp) = keep_alive {
            let _ = tmp.keep();
        }
    }

    if extracted.is_empty() {
        println!("Extracted 0 asset(s)");
    } else {
        println!(
            "Extracted {} asset(s) to {}",
            extracted.len(),
            out_dir.display()
        );
    }
    for (why, path) in &not_written {
        eprintln!(
            "warning: asset file not extracted, because {why}: {}",
            printable(path)
        );
    }
    for path in &invalid {
        eprintln!(
            "warning: skipping unsafe asset path recorded in revision {}: {}",
            abbreviate(&resolved),
            printable(path)
        );
    }
    if !missing.is_empty() {
        eprintln!(
            "warning: {} asset(s) from revision {} are unavailable (blob pruned by `verso gc`?):",
            missing.len(),
            abbreviate(&resolved)
        );
        for path in &missing {
            eprintln!("  {}", printable(path));
        }
    }

    Ok(())
}

/// Resolve `path` (an untrusted recorded asset path) under `base`, refusing
/// to write outside it. Rejects any path whose lexical join escapes `base`
/// before touching the filesystem, since the destination doesn't exist yet
/// for `canonicalize` to resolve. The caller also runs `validate_asset_path`
/// first, which already rejects `..`/absolute paths — the checks here
/// duplicate that intentionally as a second, independent line of defense,
/// since the two functions have no dependency on each other.
fn safe_join(base: &Path, path: &str) -> Option<PathBuf> {
    let joined = base.join(path);
    let mut normalized = PathBuf::new();
    for component in joined.strip_prefix(base).ok()?.components() {
        match component {
            std::path::Component::Normal(part) => normalized.push(part),
            std::path::Component::ParentDir | std::path::Component::RootDir => return None,
            std::path::Component::CurDir | std::path::Component::Prefix(_) => {}
        }
    }
    Some(base.join(normalized))
}

/// [`ops::reanchor`], showing any warnings unless `quiet`.
pub(crate) fn reanchor_comments(
    store: &Store,
    old_head: Option<&str>,
    head: (&str, &str),
    quiet: bool,
) -> Result<()> {
    let mut notices = Vec::new();
    let result = ops::reanchor(store, old_head, head, &mut notices).map(|changes| {
        notices.extend(ops::anchor_notices(&changes, ops::ChangeTime::Now));
    });
    show_notices(&notices, quiet);
    result
}

fn cmd_comment_add(
    file: PathBuf,
    body: &str,
    target: Option<AnchorTarget>,
    author: Option<String>,
    timestamp: Option<String>,
    reply_to: Option<String>,
    quiet: bool,
) -> Result<()> {
    let store = open_document(&file)?;
    let new = ops::NewComment {
        body,
        target,
        reply_to: reply_to.as_deref(),
        author: author.as_deref(),
        timestamp: timestamp.as_deref(),
    };
    let comment = finish(ops::add_comment(&store, new, current_agent()), quiet)?;
    if !quiet {
        println!("Comment added: {}", comment.id);
    }
    Ok(())
}

fn cmd_comment_list(file: PathBuf, show_all: bool) -> Result<()> {
    let store = open_document(&file)?;
    let comments = finish(ops::list_comments(&store, show_all), false)?;

    for c in &comments {
        // Show line info if anchor exists; for replies, show thread parent
        let location = format_location(c.anchor.as_ref(), c.parent_comment_id.as_deref());

        let anchor_state_tag = match c.stored_anchor_state {
            AnchorState::Stale => " [STALE]",
            AnchorState::Orphaned => " [ORPHANED]",
            AnchorState::Attached => "",
        };

        let status_tag = if c.status == "resolved" {
            " [resolved]"
        } else {
            ""
        };
        println!(
            "{}  {}{}{}{}",
            c.id, c.author, location, anchor_state_tag, status_tag
        );
        println!("  {}", c.body);
        println!();
    }

    if comments.is_empty() {
        if show_all {
            println!("No comments.");
        } else {
            println!("No active comments.");
        }
    }
    Ok(())
}

fn cmd_comment_resolve(file: PathBuf, comment_id: &str, quiet: bool) -> Result<()> {
    let store = open_document(&file)?;
    let resolved = ops::resolve_comment(&store, comment_id, current_agent());
    let comment = finish(resolved, quiet)?;
    if !quiet {
        println!("Resolved comment: {}", comment.id);
    }
    Ok(())
}

fn cmd_suggest(file: PathBuf, action: SuggestAction, quiet: bool) -> Result<()> {
    match action {
        SuggestAction::Create {
            line,
            anchor,
            quote,
            occurrence,
            replacement,
            delete,
        } => {
            let target = anchor_target(line, anchor, quote, occurrence)
                // unreachable: clap requires one of them
                .context("provide --line, --anchor or --quote")?;
            let replacement_str = match (replacement, delete) {
                (Some(r), false) => r,
                (None, true) => String::new(),
                // unreachable: clap enforces required_unless_present = "delete"
                (None, false) => bail!("provide replacement text or use --delete"),
                // unreachable: clap enforces conflicts_with = "replacement"
                (Some(_), true) => bail!("--delete and replacement text are mutually exclusive"),
            };
            cmd_suggest_create(file, &target, &replacement_str, quiet)
        }
        SuggestAction::List { all } => cmd_suggest_list(file, all),
        SuggestAction::Apply {
            suggestion_id,
            commit,
        } => cmd_suggest_apply(file, &suggestion_id, commit, quiet),
        SuggestAction::Reject {
            suggestion_id,
            reason,
        } => cmd_suggest_reject(file, &suggestion_id, reason.as_deref(), quiet),
    }
}

fn cmd_suggest_create(
    file: PathBuf,
    target: &AnchorTarget,
    replacement: &str,
    quiet: bool,
) -> Result<()> {
    let store = open_document(&file)?;
    let created = ops::create_suggestion(&store, target, replacement, None, current_agent());
    let suggestion = finish(created, quiet)?;
    if !quiet {
        println!("Created suggestion {}", suggestion.id);
        match target {
            AnchorTarget::Line(line) => println!("  Line {line}: \"{}\"", suggestion.original()),
            _ => println!("  Original: \"{}\"", suggestion.original()),
        }
        print_replacement(&suggestion);
    }
    Ok(())
}

fn print_replacement(suggestion: &ops::SuggestionInfo) {
    if suggestion.replacement.is_empty() {
        println!("  Delete this text");
    } else {
        println!("  Replacement: \"{}\"", suggestion.replacement);
    }
}

fn cmd_suggest_list(file: PathBuf, show_all: bool) -> Result<()> {
    let store = open_document(&file)?;
    let suggestions = finish(ops::list_suggestions(&store, show_all), false)?;

    for s in &suggestions {
        println!("{} [{}]", s.id, s.status);
        println!("  Author: {}", s.author);
        println!("  Original: \"{}\"", s.original());
        print_replacement(s);
        println!();
    }

    if suggestions.is_empty() {
        if show_all {
            println!("No suggestions.");
        } else {
            println!("No pending suggestions.");
        }
    }
    Ok(())
}

fn cmd_suggest_apply(
    file: PathBuf,
    suggestion_id: &str,
    auto_commit: bool,
    quiet: bool,
) -> Result<()> {
    if auto_commit {
        // A malformed agent name is reported before anything about the file.
        current_agent().name()?;
    }
    let store = open_document(&file)?;
    let applied = ops::apply_suggestion(&store, suggestion_id, auto_commit, current_agent());
    let applied = finish(applied, quiet)?;
    if !quiet {
        if let Some(commit) = &applied.commit {
            print_commit(&file, commit);
        }
        println!("Applied suggestion {}", applied.suggestion.id);
    }
    Ok(())
}

fn cmd_suggest_reject(
    file: PathBuf,
    suggestion_id: &str,
    reason: Option<&str>,
    quiet: bool,
) -> Result<()> {
    let store = open_document(&file)?;
    let rejected = ops::reject_suggestion(&store, suggestion_id, reason, current_agent());
    let suggestion = finish(rejected, quiet)?;
    if !quiet {
        println!("Rejected suggestion {}", suggestion.id);
    }
    Ok(())
}

/// Flags of `verso merge`.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct MergeOptions {
    /// Use last-writer-wins instead of the configured auto-resolution.
    pub no_auto_resolve: bool,
    /// Merge histories that share no common ancestor (spec §9.3).
    pub allow_unrelated: bool,
}

/// Opt-in hint for the CLI commands that take `--allow-unrelated`.
pub(crate) const ALLOW_UNRELATED_HINT: &str = "pass --allow-unrelated to merge anyway";

/// The merge base of `a` and `b` (spec §9), refusing unrelated histories
/// (spec §9.3.1). With no common ancestor the merge base would be the empty
/// document, so every line of both sides conflicts and the result
/// interleaves the two documents or drops one of them.
///
/// Returns `Ok(None)` only when the histories are unrelated and
/// `allow_unrelated` is set; the caller then uses the empty
/// document as the base without materializing a revision for it. Otherwise an
/// unrelated pair is an error that ends with `hint`, which tells the user
/// how to opt in. `parents` looks up a revision's parents; see
/// [`verso_core::graph::merge_base_with`].
pub(crate) fn checked_merge_base<F>(
    a: &str,
    b: &str,
    parents: F,
    allow_unrelated: bool,
    hint: &str,
) -> Result<Option<String>>
where
    F: FnMut(&str) -> Result<Vec<String>>,
{
    let base = verso_core::graph::merge_base_with(a, b, parents)?;
    if base.is_none() && !allow_unrelated {
        return Err(unrelated_histories_error(a, b, hint));
    }
    Ok(base)
}

/// Content and assets of the merge base `base` (from [`checked_merge_base`]).
/// `None` is an opted-in unrelated merge: the empty document with no assets
/// (spec §9.3), which is not materialized as a revision.
fn load_merge_base(
    store: &Store,
    base: Option<String>,
) -> Result<(String, Vec<objects::AssetEntry>)> {
    match base {
        Some(id) => {
            let rev = store.read_revision(&id)?;
            let content = String::from_utf8(store.read_object(&rev.content_hash)?)?;
            Ok((content, rev.assets))
        }
        None => Ok((String::new(), Vec::new())),
    }
}

/// The refusal for merging `a` and `b`, which share no common ancestor.
/// `hint` tells the user how to opt in.
pub(crate) fn unrelated_histories_error(a: &str, b: &str, hint: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "refusing to merge unrelated histories: {} and {} share no common ancestor\n  \
         (merging them would interleave or drop text; {})",
        abbreviate(a),
        abbreviate(b),
        hint
    )
}

/// Parent lookup over two stores: `primary` first, then `fallback` for
/// revisions `primary` lacks. Lets a merge check history against another
/// store before copying its objects in. A revision present in `primary` but
/// unreadable is an error, not a reason to consult `fallback` (spec §9.2).
///
/// `fallback` is another copy of the document or an unpacked bundle, so its
/// objects get the same filter `Store::copy_objects_from` applies: only a regular file with
/// a valid object name is read. A FIFO there would otherwise block forever.
fn two_store_parents<'a>(
    primary: &'a Store,
    fallback: &'a Store,
) -> impl FnMut(&str) -> Result<Vec<String>> + 'a {
    move |id| {
        // The other copy may name anything as a parent, such as a path.
        if !verso_core::store::is_valid_object_name(id) {
            bail!("invalid revision ID {id:?} while walking history");
        }
        let store = if primary.object_exists(id) {
            primary
        } else {
            let is_regular =
                std::fs::symlink_metadata(fallback.verso_dir().join("objects").join(id))
                    .is_ok_and(|m| m.file_type().is_file());
            if !is_regular {
                bail!(
                    "failed to read revision {} while walking history: not a regular object file in {}",
                    id,
                    fallback.verso_dir().display()
                );
            }
            fallback
        };
        store
            .read_revision(id)
            .map(|rev| rev.parents)
            .with_context(|| format!("failed to read revision {} while walking history", id))
    }
}

/// Another copy of a document, opened to merge from.
struct OtherCopy {
    store: Store,
    /// Holds the store if it came out of a bundle. Deleted on drop.
    _unpacked: Option<tempfile::TempDir>,
}

/// Open the copy of `local` that `from` names: a `.verso` bundle, or a
/// directory that holds the copy.
fn open_other_copy(from: &Path, local: &Store) -> Result<OtherCopy> {
    if !from.exists() {
        bail!("no bundle or directory at {}", from.display());
    }
    if !from.is_dir() {
        // Reading a FIFO would block.
        if !from.is_file() {
            bail!("not a bundle or a directory: {}", from.display());
        }
        // A bundle can have any name, so only its content tells.
        let unpacked = unpack_to_temp(from).with_context(|| {
            let hint = if is_md_path(from) {
                "\n  hint: for a Markdown file, give the directory that holds the copy"
            } else {
                ""
            };
            format!("failed to read bundle {}{hint}", from.display())
        })?;
        let store = Store::open_for_file(&unpacked.path().join("document.md"))
            .context("bundle does not contain a valid verso document")?;
        return Ok(OtherCopy {
            store,
            _unpacked: Some(unpacked),
        });
    }

    let stem = find_copy_in_dir(from, &local.stem)?;
    let store = Store::open_for_file(&from.join(format!("{stem}.md")))
        .with_context(|| format!("failed to open the verso document at {}", from.display()))?;
    if store.verso_dir().canonicalize()? == local.verso_dir().canonicalize()? {
        bail!("cannot merge a document with itself");
    }
    // No symlinks: one could bring another document's private data in, and
    // opening a dangling `lock` would create its target. Nor a FIFO, which
    // would block.
    let dir = store.verso_dir();
    let file_type = |path: &Path| path.symlink_metadata().ok().map(|m| m.file_type());
    for path in [dir.clone(), dir.join("objects"), dir.join("asset-blobs")] {
        if file_type(&path).is_some_and(|t| !t.is_dir()) {
            bail!("not a regular directory: {}", path.display());
        }
    }
    for name in ["lock", "HEAD", "contributors.jsonl", "comments.jsonl"] {
        let path = dir.join(name);
        if file_type(&path).is_some_and(|t| !t.is_file()) {
            bail!("not a regular file: {}", path.display());
        }
    }
    Ok(OtherCopy {
        store,
        _unpacked: None,
    })
}

/// Extract `bundle` into a new temporary directory, as the store of a
/// `document.md` (which isn't written).
fn unpack_to_temp(bundle: &Path) -> Result<tempfile::TempDir> {
    let tmp_dir = tempfile::tempdir().context("failed to create temporary directory")?;
    let verso_dir = tmp_dir.path().join(".verso.document");
    fs::create_dir_all(&verso_dir)?;
    read_bundle(bundle, |path, content| {
        if path == "manifest.json" || is_store_file(path, "lock") {
            return Ok(());
        }
        let dest = verso_dir.join(path);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::File::create(&dest)
            .and_then(|mut file| std::io::copy(content, &mut file))
            .with_context(|| format!("failed to extract {path:?}"))?;
        Ok(())
    })?;
    Ok(tmp_dir)
}

/// The stem of the document in `dir` that is a copy of `local_stem`: the only
/// document there, or else the one with the same name.
fn find_copy_in_dir(dir: &Path, local_stem: &str) -> Result<String> {
    let entries = fs::read_dir(dir)
        .with_context(|| format!("failed to read directory: {}", dir.display()))?;
    let mut stems: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| {
            let name = entry.file_name();
            let stem = name.to_str()?.strip_prefix(".verso.")?;
            (!stem.is_empty()).then(|| stem.to_string())
        })
        .collect();
    stems.sort();
    if let Some(i) = stems.iter().position(|stem| stem == local_stem) {
        return Ok(stems.swap_remove(i));
    }
    match stems.len() {
        1 => Ok(stems.remove(0)),
        0 if dir.join(".verso").is_dir() => bail!(
            "found legacy .verso/ store in {} — run `verso migrate` on that document first",
            dir.display()
        ),
        0 => bail!("not a verso document: {}", dir.display()),
        _ => bail!(
            "{} holds several documents, none of them named {local_stem}: {}\n  \
             (pack the one to merge with `verso pack`, then merge the bundle)",
            dir.display(),
            stems.join(", ")
        ),
    }
}

/// Check what [`import_copy`] would bring in, so that a damaged or crafted copy
/// is refused before the store changes.
fn check_copy(store: &Store, other: &Store) -> Result<()> {
    verify_object_hashes(other, Some(store))?;
    verify_asset_blob_hashes(other)?;
    other.read_contributors()?;
    // Lines that don't parse are skipped on import.
    match fs::read_to_string(other.verso_dir().join("comments.jsonl")) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).context("failed to read comments.jsonl")
        }
        _ => Ok(()),
    }
}

/// Bring everything `other` has into `store`, without moving HEAD: revisions,
/// asset blobs, contributors, comments and suggestions. The caller re-anchors
/// the comments and suggestions.
fn import_copy(store: &Store, other: &Store) -> Result<()> {
    store.copy_objects_from(other)?;
    // Whichever blobs the other copy has: it may have pruned some.
    for hash in other.list_asset_blob_hashes()? {
        if !store.asset_blob_exists(&hash) {
            store.store_asset_blob(&hash, &other.read_asset_blob(&hash)?)?;
        }
    }
    merge_contributors(store, other)?;
    merge_annotations(store, other)
}

/// Combine `source` into HEAD: nothing if HEAD already has it, a fast-forward
/// if HEAD is behind it, and otherwise a merge revision. Unrelated
/// histories, uncommitted edits and a damaged other copy are refused before the
/// store changes.
pub(crate) fn cmd_merge(
    file: PathBuf,
    source: MergeSource,
    opts: MergeOptions,
    quiet: bool,
) -> Result<()> {
    let store = Store::open_for_file(&file)?;
    let copy = match &source {
        MergeSource::Copy(from) => Some(open_other_copy(from, &store)?),
        MergeSource::Revision(_) => None,
    };
    let other_store = copy.as_ref().map(|copy| &copy.store);

    let _guards = match other_store {
        Some(other) => verso_core::store::lock_write_and_read(&store, other)?,
        None => (store.lock()?, None),
    };

    let head = store
        .read_head()?
        .context("no HEAD revision (run `verso new` first)")?;
    let other = match (&source, other_store) {
        (MergeSource::Revision(rev_id), _) => resolve_rev_id(&store, rev_id)?,
        (MergeSource::Copy(_), other) => other
            .and_then(|o| o.read_head().transpose())
            .context("the other document has no HEAD revision")??,
    };

    let base = match other_store {
        Some(o) => checked_merge_base(
            &head,
            &other,
            two_store_parents(&store, o),
            opts.allow_unrelated,
            ALLOW_UNRELATED_HINT,
        )?,
        None => checked_merge_base(
            &head,
            &other,
            verso_core::graph::store_parents(&store),
            opts.allow_unrelated,
            ALLOW_UNRELATED_HINT,
        )?,
    };
    // A revision that is an ancestor of the other one is their merge base.
    let already_merged = base.as_ref() == Some(&other);
    let fast_forward = !already_merged && base.as_ref() == Some(&head);

    // Uncommitted edits are only in the way if the text is about to change.
    let seen = if already_merged {
        None
    } else {
        read_clean_working_copy(
            &store,
            &head,
            "merging",
            "working copy has uncommitted changes\n  (commit or discard changes before merging)",
        )?
    };
    if let Some(o) = other_store {
        check_copy(&store, o).context(match &source {
            MergeSource::Copy(from) if from.is_dir() => {
                "the other copy is damaged or incomplete\n  hint: if `verso pack` still works \
                 there, merge the bundle it writes, which has only HEAD's history"
            }
            _ => "the other copy is damaged or incomplete",
        })?;
        import_copy(&store, o)?;
    }

    if already_merged {
        // Imported records may be anchored to an older revision, and `suggest
        // apply` requires `anchor.rev == HEAD`.
        let content = read_revision_text(&store, &store.read_revision(&head)?)?;
        reanchor_comments(&store, Some(&head), (&head, &content), quiet)?;
        if !quiet {
            println!("No revision changes (comments may still have been updated).");
        }
        return Ok(());
    }

    let other_rev = store.read_revision(&other)?;
    let right_content = read_revision_text(&store, &other_rev)?;

    if fast_forward {
        move_head(
            &store,
            seen.as_deref(),
            (&head, &other),
            &right_content,
            quiet,
        )?;
        if !quiet {
            println!(
                "Fast-forward: {} -> {}",
                abbreviate(&head),
                abbreviate(&other)
            );
        }
        return Ok(());
    }

    let (base_content, base_assets) = load_merge_base(&store, base)?;
    let head_rev = store.read_revision(&head)?;
    let left_content = read_revision_text(&store, &head_rev)?;

    // --no-auto-resolve flag overrides the config default.
    let auto_resolve = if opts.no_auto_resolve {
        false
    } else {
        store.read_config()?.merge.auto_resolve
    };

    let (merged, auto_stats) = merge::three_way_merge_with_auto_resolve(
        &base_content,
        &left_content,
        &right_content,
        &head,
        &other,
        &head_rev.created_at,
        &other_rev.created_at,
        auto_resolve,
    );

    let canonical = canon::canonicalize(&merged);
    let content_hash = canon::content_hash(&canonical);
    store.store_object(&content_hash, canonical.as_bytes())?;

    let mut parents = vec![head.clone(), other.clone()];
    parents.sort();

    let (assets, asset_stats) = merge::merge_revision_assets(
        &canonical,
        &base_assets,
        &head_rev.assets,
        &other_rev.assets,
        &head,
        &other,
        &head_rev.created_at,
        &other_rev.created_at,
    );

    // Per spec Section 12.1: message MUST be "auto-merge" for determinism.
    let id = Revision::compute_id(
        &parents,
        "verso-merge",
        Some("auto-merge"),
        &content_hash,
        &assets,
    );
    let created_at = crate::time::merge_timestamp(&[
        head_rev.created_at.as_str(),
        other_rev.created_at.as_str(),
    ]);
    let rev = Revision {
        rev_id: id.clone(),
        parents,
        contributor: "verso-merge".to_string(),
        message: Some("auto-merge".to_string()),
        content_hash,
        assets,
        created_at,
        session: None,
    };
    store.store_revision(&rev)?;
    move_head(&store, seen.as_deref(), (&head, &id), &canonical, quiet)?;

    if !quiet {
        print!("{}", text_merge_report(&auto_stats, &file));
        if asset_stats.conflicts > 0 {
            println!(
                "{} asset conflict(s) resolved (last-writer-wins)",
                asset_stats.conflicts
            );
        }
        println!("Merged {} into {}", abbreviate(&other), abbreviate(&head));
        println!("New revision: {}", abbreviate(&id));
    }
    Ok(())
}

/// The text that `rev` records.
fn read_revision_text(store: &Store, rev: &Revision) -> Result<String> {
    revision_text(rev, store.read_object(&rev.content_hash)?)
}

/// `content`, the bytes of `rev`'s content blob, as text.
fn revision_text(rev: &Revision, content: Vec<u8>) -> Result<String> {
    String::from_utf8(content)
        .with_context(|| format!("the text of revision {} is not valid UTF-8", rev.rev_id))
}

/// Move HEAD from `old` to `new`, whose text is `content`, and bring the
/// working copy, the asset files, and the comments and suggestions along.
/// `seen` is the working copy as it was checked; if it has changed since, this
/// fails and HEAD stays put.
fn move_head(
    store: &Store,
    seen: Option<&str>,
    (old, new): (&str, &str),
    content: &str,
    quiet: bool,
) -> Result<()> {
    replace_working_copy(store, seen, content)?;
    store.write_head(new)?;
    // Asset files too, or the next commit would record the old bytes over
    // the new ones. A file with uncommitted changes is kept.
    if let Err(e) = restore_fast_forward_assets(store, Some(old), new) {
        warn_once(format!("failed to restore asset files: {e:#}"));
    }
    reanchor_comments(store, Some(old), (new, content), quiet)
}

/// How a merge over the edit distance cap is reported. Spec Section 8.2.1
/// counts it as one resolution, but "1 overlapping edit" would hide that every
/// edit on the losing side was dropped. The cap is on each side's distance
/// from the base, so the two sides may still be nearly the same.
pub(crate) const WHOLE_DOCUMENT_KEPT: &str =
    "1 last-writer-wins resolution replaced the whole document: too many lines changed to combine \
     the two sides, so none of the losing side's edits were kept";

/// What `verso merge` prints about how a merge settled the text of `file`.
/// Empty if both sides' edits simply combined.
fn text_merge_report(stats: &merge::AutoResolveStats, file: &Path) -> String {
    let lww = stats.lww;
    let mut out = match (stats.total() - lww, lww) {
        (0, 0) => return String::new(),
        _ if stats.whole_document => format!("{WHOLE_DOCUMENT_KEPT}\n"),
        (0, lww) => format!("{lww} overlapping edit(s) resolved (last-writer-wins)\n"),
        (other, 0) => format!("Merged cleanly ({other} conflicts auto-resolved)\n"),
        (other, lww) => format!(
            "Merged cleanly ({other} conflicts auto-resolved, {lww} overlapping edit(s) resolved last-writer-wins)\n"
        ),
    };
    if let Some(loser) = &stats.lww_loser {
        out += &recovery_line(loser, file);
        out += &format!("  {}\n", crate::guide::hint("merge"));
    }
    out
}

/// The line that names `loser`, the revision whose text last-writer-wins
/// discarded, and the exact command that shows it. Per spec Section 8.3.5
/// point 5 the text stays recoverable, but a bare count gives the user no way
/// to find it. The file argument is spelled out rather than relying on `verso
/// show`'s single-document inference, which does not hold in a directory with
/// several docs.
pub(crate) fn recovery_line(loser: &str, file: &Path) -> String {
    let loser = abbreviate(loser);
    let file = file.display().to_string();
    format!(
        "  discarded text from {loser}, recover with: {}\n",
        verso_command(&["show"], &[&file, loser], cfg!(windows))
    )
}

/// Prune asset blobs not reachable from the retained revision set.
///
/// "De-referenced" (no longer linked from the working copy, per `verso
/// status`) and "collectible" (not reachable from any retained revision) are
/// different sets: a blob is retained here as long as *any* revision being
/// kept still lists it, even if the working copy has moved on. This is
/// therefore a deliberate, destructive narrowing of history, not a cleanup
/// of waste (Section 23.8).
fn cmd_gc(file: PathBuf, assets: bool, keep_recent: Option<usize>, yes: bool) -> Result<()> {
    if !assets {
        bail!("`verso gc` requires --assets (the only supported target)");
    }
    if keep_recent == Some(0) {
        bail!("--keep-recent must be at least 1 (0 would also prune HEAD's own assets)");
    }

    let store = Store::open_for_file(&file)?;

    // Helper to compute the prune plan (blobs + sizes) under an active lock.
    let compute_prune_plan = |store: &Store| -> Result<(Vec<String>, Vec<u64>, u64)> {
        let head = store
            .read_head()?
            .context("no HEAD revision (run `verso new` first)")?;

        let retained_revs = match keep_recent {
            Some(n) => graph::select_recent(store, &head, n)?,
            None => vec![head.clone()],
        };

        let mut keep_hashes = std::collections::HashSet::new();
        for rev_id in &retained_revs {
            let rev = store.read_revision(rev_id)?;
            for asset in &rev.assets {
                keep_hashes.insert(asset.hash.clone());
            }
        }

        let mut to_delete: Vec<String> = store
            .list_asset_blob_hashes()?
            .into_iter()
            .filter(|hash| !keep_hashes.contains(hash))
            .collect();
        to_delete.sort();

        let mut sizes: Vec<u64> = Vec::with_capacity(to_delete.len());
        let mut total_bytes: u64 = 0;
        for hash in &to_delete {
            let size = store.asset_blob_size(hash)?;
            sizes.push(size);
            total_bytes += size;
        }
        Ok((to_delete, sizes, total_bytes))
    };

    let scope = match keep_recent {
        Some(n) => format!("the {} revision(s) nearest HEAD", n),
        None => "HEAD".to_string(),
    };

    let (_guard, to_delete, sizes) = if yes {
        let guard = store.lock()?;
        let (to_delete, sizes, total_bytes) = compute_prune_plan(&store)?;
        if to_delete.is_empty() {
            println!("No asset blobs to prune.");
            return Ok(());
        }
        println!(
            "This will permanently delete {} asset blob(s) ({} bytes) not referenced by {}.",
            to_delete.len(),
            total_bytes,
            scope
        );
        println!(
            "Older revisions that reference these blobs will no longer be able to display their assets — this cannot be undone."
        );
        (guard, to_delete, sizes)
    } else {
        let (preview_delete, _, total_bytes) = {
            let _read_guard = store.read_lock()?;
            compute_prune_plan(&store)?
        };
        if preview_delete.is_empty() {
            println!("No asset blobs to prune.");
            return Ok(());
        }
        println!(
            "This will permanently delete {} asset blob(s) ({} bytes) not referenced by {}.",
            preview_delete.len(),
            total_bytes,
            scope
        );
        println!(
            "Older revisions that reference these blobs will no longer be able to display their assets — this cannot be undone."
        );

        // Prompt outside the store lock so leaving the prompt open cannot block
        // concurrent CLI or server operations on this store.
        print!("Proceed? [y/N] ");
        std::io::Write::flush(&mut std::io::stdout()).ok();
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        if !matches!(input.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            println!("Aborted.");
            return Ok(());
        }

        // Recompute under the exclusive lock and intersect with the approved
        // preview so we neither delete newly live blobs nor exceed what was confirmed.
        let guard = store.lock()?;
        let approved: std::collections::HashSet<String> = preview_delete.into_iter().collect();
        let (fresh_delete, fresh_sizes, _) = compute_prune_plan(&store)?;
        let (to_delete, sizes): (Vec<String>, Vec<u64>) = fresh_delete
            .into_iter()
            .zip(fresh_sizes)
            .filter(|(h, _)| approved.contains(h))
            .unzip();
        if to_delete.is_empty() {
            println!("No asset blobs to prune.");
            return Ok(());
        }
        (guard, to_delete, sizes)
    };

    let mut reclaimed: u64 = 0;
    let mut deleted = 0usize;
    for (hash, size) in to_delete.iter().zip(sizes.iter()) {
        match store.remove_asset_blob(hash) {
            Ok(()) => {
                reclaimed += size;
                deleted += 1;
            }
            Err(e) => {
                eprintln!(
                    "warning: deleted {} of {} blob(s) ({} bytes reclaimed) before this error: {}",
                    deleted,
                    to_delete.len(),
                    reclaimed,
                    e
                );
                return Err(e);
            }
        }
    }

    println!("Reclaimed {} bytes across {} blob(s)", reclaimed, deleted);
    Ok(())
}

/// Asset transfer scope shared by `pack` and (future) sync/gc commands (§23.5, §23.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AssetsMode {
    All,
    Recent(u64),
    Head,
}

impl AssetsMode {
    /// The `assetsScope` wire value (protocol §3.2).
    fn to_wire(&self) -> String {
        match self {
            AssetsMode::All => "all".to_string(),
            AssetsMode::Head => "head".to_string(),
            AssetsMode::Recent(n) => format!("recent:{n}"),
        }
    }
}

/// Print `msg` to stderr once per process: `verso serve --sync` pulls every
/// 30s and would otherwise repeat the same server-side warning forever. The
/// dedupe is keyed on the full message and never reset, so a long-running
/// `serve` stays quiet if the same warning recurs after its cause was fixed;
/// one-shot commands are unaffected.
pub(crate) fn warn_once(msg: String) {
    static SEEN: std::sync::Mutex<Option<std::collections::HashSet<String>>> =
        std::sync::Mutex::new(None);
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if seen
        .get_or_insert_with(Default::default)
        .insert(msg.clone())
    {
        eprintln!("warning: {}", msg);
    }
}

fn parse_assets_mode(s: &str) -> Result<AssetsMode, String> {
    if s == "all" {
        Ok(AssetsMode::All)
    } else if s == "head" {
        Ok(AssetsMode::Head)
    } else if let Some(n) = s.strip_prefix("recent:") {
        let n: u64 = n
            .parse()
            .map_err(|_| format!("invalid --assets recent:<N> value: {:?}", n))?;
        if n == 0 {
            // recent:0 would select zero revisions, dropping even HEAD's own
            // required asset blobs and producing a lossy bundle that only
            // fails later, on unpack.
            return Err(
                "invalid --assets recent:<N> value: 0 (must be at least 1, to include HEAD)"
                    .to_string(),
            );
        }
        Ok(AssetsMode::Recent(n))
    } else {
        Err(format!(
            "invalid --assets mode: {:?} (expected all, head, or recent:<N>)",
            s
        ))
    }
}

fn cmd_pack(
    file: PathBuf,
    output: Option<PathBuf>,
    force: bool,
    assets: AssetsMode,
    quiet: bool,
) -> Result<()> {
    let store = Store::open_for_file(&file)?;
    let output_path = output.unwrap_or_else(|| store.root.join(format!("{}.verso", store.stem)));
    let is_document = match (
        output_path.canonicalize(),
        store.working_copy_path().canonicalize(),
    ) {
        (Ok(output), Ok(document)) => output == document,
        _ => false,
    };
    if is_document {
        bail!(
            "--output {} is the document itself; choose another path for the bundle",
            output_path.display()
        );
    }
    let is_in_store = match (
        bundle_parent_dir(&output_path).canonicalize(),
        store.verso_dir().canonicalize(),
    ) {
        (Ok(dir), Ok(store_dir)) => dir.starts_with(store_dir),
        _ => false,
    };
    if is_in_store {
        bail!(
            "--output {} is inside the document's store; choose another path for the bundle",
            output_path.display()
        );
    }
    let _guard = store.read_lock()?;

    let head = store
        .read_head()?
        .context("no HEAD revision (run `verso new` first)")?;

    // Check for uncommitted changes
    let wc_content = store.read_working_copy()?;
    let canonical = canon::canonicalize(&wc_content);
    let content_hash = canon::content_hash(&canonical);
    let head_rev = store.read_revision(&head)?;
    if head_rev.content_hash != content_hash && !force {
        bail!("working copy has uncommitted changes — commit first, or use --force to pack anyway");
    }

    // Collect all revisions via BFS from HEAD, tracking each revision's BFS
    // distance so `recent:<N>` can break ties by lexicographically smaller
    // rev_id among revisions at the cutoff distance, per §23.5.
    let mut queue = std::collections::VecDeque::new();
    let mut visited = std::collections::HashSet::new();
    let mut rev_data_cache: std::collections::HashMap<String, (Vec<u8>, String)> =
        std::collections::HashMap::new(); // rev_id -> (raw_bytes, content_hash)
    let mut rev_assets: std::collections::HashMap<String, Vec<objects::AssetEntry>> =
        std::collections::HashMap::new();
    let mut rev_distance: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    let mut revision_count: u64 = 0;

    queue.push_back((head.clone(), 0u32));
    while let Some((rev_id, distance)) = queue.pop_front() {
        if !visited.insert(rev_id.clone()) {
            continue;
        }
        let rev = store.read_revision(&rev_id)?;
        rev.validate_parents()
            .with_context(|| {
                format!("cannot bundle revision {}: the revision's parent list is malformed (legacy data), so it cannot be shared until that history is rewritten", rev_id)
            })?;
        let raw = store.read_object(&rev_id)?;
        rev_data_cache.insert(rev_id.clone(), (raw, rev.content_hash.clone()));
        rev_distance.insert(rev_id.clone(), distance);
        rev_assets.insert(rev_id.clone(), rev.assets.clone());
        revision_count += 1;
        for parent in &rev.parents {
            if !visited.contains(parent) {
                queue.push_back((parent.clone(), distance + 1));
            }
        }
    }

    // Determine the asset transfer scope (§22.5 step 1, §23.6) and the set of
    // blob hashes that MUST be present in asset-blobs/ under that scope.
    let required_asset_hashes: std::collections::HashSet<String> = match &assets {
        AssetsMode::Head => head_rev.assets.iter().map(|a| a.hash.clone()).collect(),
        AssetsMode::Recent(n) => {
            let mut ids: Vec<&String> = visited.iter().collect();
            ids.sort_by(|a, b| {
                rev_distance[*a]
                    .cmp(&rev_distance[*b])
                    .then_with(|| a.cmp(b))
            });
            ids.into_iter()
                .take(*n as usize)
                .flat_map(|id| rev_assets[id].iter().map(|a| a.hash.clone()))
                .collect()
        }
        AssetsMode::All => rev_assets
            .values()
            .flat_map(|entries| entries.iter().map(|a| a.hash.clone()))
            .collect(),
    };

    for hash in &required_asset_hashes {
        if !store.asset_blob_exists(hash) {
            bail!(
                "asset blob {} is required by the selected scope but missing from asset-blobs/ — cannot pack",
                hash
            );
        }
    }

    // Blobs actually written to the archive: `all` includes the full local
    // cache (a cache thinned by a prior `--assets head` pack or by gc would
    // otherwise silently produce a lossy bundle); `recent`/`head` include
    // exactly the required set.
    let mut asset_blob_ids: std::collections::HashSet<String> = match &assets {
        AssetsMode::All => store.list_asset_blob_hashes()?.into_iter().collect(),
        _ => std::collections::HashSet::new(),
    };
    asset_blob_ids.extend(required_asset_hashes.iter().cloned());
    let mut asset_blob_ids: Vec<String> = asset_blob_ids.into_iter().collect();
    asset_blob_ids.sort();

    if matches!(assets, AssetsMode::Head) && !quiet {
        println!(
            "note: --assets head includes only the head revision's asset blobs; \
             earlier revisions' assets will not be viewable from this bundle"
        );
    }

    let mut tmp_bundle = tempfile::Builder::new();
    tmp_bundle.prefix(".verso-pack-").suffix(".tmp");
    // Like any new file, not private to the user as temporary files are.
    #[cfg(unix)]
    tmp_bundle.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o666));
    // A new file under a name nobody can have prepared. Deleted on any error.
    let output_dir = bundle_parent_dir(&output_path);
    let tmp_file = tmp_bundle
        .tempfile_in(output_dir)
        .with_context(|| format!("failed to create a temp bundle in {}", output_dir.display()))?;

    // Write to temp file first, then rename atomically.
    // Clean up the temp file on any error so it does not accumulate.
    // Archive uses flat layout (spec §22.2): manifest.json at root, then
    // HEAD, config.toml, comments.jsonl, contributors.jsonl, objects/<hash>.
    let pack_result = (|| -> Result<()> {
        let encoder = zstd::Encoder::new(tmp_file.as_file(), 3)
            .context("failed to create zstd encoder")?
            .auto_finish();
        let mut builder = tar::Builder::new(encoder);

        // Write manifest.json first
        let manifest = serde_json::json!({
            "format": "verso-bundle",
            "format_version": "1.1",
            "created_at": now_iso8601(),
            "head": head,
            "root": null,
            "revision_count": revision_count,
            "partial": false,
        });
        let manifest_bytes = serde_json::to_string_pretty(&manifest)?.into_bytes();
        let mut header = tar::Header::new_gnu();
        header.set_size(manifest_bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, "manifest.json", manifest_bytes.as_slice())?;

        // Write HEAD (flat, at archive root)
        let head_bytes = format!("{}\n", head).into_bytes();
        let mut header = tar::Header::new_gnu();
        header.set_size(head_bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, "HEAD", head_bytes.as_slice())?;

        // Write config.toml, without who the sender is (spec §22.5): the
        // recipient's revisions would be recorded as theirs.
        let config = std::fs::read_to_string(store.verso_dir().join("config.toml"))
            .context("failed to read config.toml")?;
        let config = edited_config(&config, ConfigEdit::remove_author)?.unwrap_or(config);
        let config_bytes = config.into_bytes();
        let mut header = tar::Header::new_gnu();
        header.set_size(config_bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, "config.toml", config_bytes.as_slice())?;

        // Write comments.jsonl
        let comments_bytes = match std::fs::read(store.verso_dir().join("comments.jsonl")) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(anyhow::Error::new(e).context("failed to read comments.jsonl")),
        };
        let mut header = tar::Header::new_gnu();
        header.set_size(comments_bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, "comments.jsonl", comments_bytes.as_slice())?;

        // Write contributors.jsonl
        let contributors_bytes = match std::fs::read(store.verso_dir().join("contributors.jsonl")) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => {
                return Err(anyhow::Error::new(e).context("failed to read contributors.jsonl"))
            }
        };
        let mut header = tar::Header::new_gnu();
        header.set_size(contributors_bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(
            &mut header,
            "contributors.jsonl",
            contributors_bytes.as_slice(),
        )?;

        // Collect all object IDs (revisions + content blobs), sort for determinism
        let mut blob_ids = std::collections::HashSet::new();
        for (_, content_hash) in rev_data_cache.values() {
            blob_ids.insert(content_hash.clone());
        }
        let mut all_object_ids: Vec<String> = visited.union(&blob_ids).cloned().collect();
        all_object_ids.sort();

        for object_id in &all_object_ids {
            let obj_bytes = if let Some((raw, _)) = rev_data_cache.get(object_id) {
                raw.clone()
            } else {
                store.read_object(object_id)?
            };
            let mut header = tar::Header::new_gnu();
            header.set_size(obj_bytes.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(
                &mut header,
                format!("objects/{}", object_id),
                obj_bytes.as_slice(),
            )?;
        }

        // Write asset-blobs/<hash> entries (sorted above for determinism).
        for blob_hash in &asset_blob_ids {
            let blob_bytes = store.read_asset_blob(blob_hash)?;
            let mut header = tar::Header::new_gnu();
            header.set_size(blob_bytes.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(
                &mut header,
                format!("asset-blobs/{}", blob_hash),
                blob_bytes.as_slice(),
            )?;
        }

        builder.finish()?;
        Ok(())
    })();

    pack_result?;
    tmp_file
        .into_temp_path()
        .persist(&output_path)
        .with_context(|| format!("failed to finalize bundle: {}", output_path.display()))?;

    if !quiet {
        println!(
            "Packed {} revisions into {}",
            revision_count,
            output_path.display()
        );
    }
    Ok(())
}

/// Directory containing `bundle`. A bare file name has parent `Some("")`, which
/// resolves like `.` but prints as an empty string, so normalize it to `.`.
fn bundle_parent_dir(bundle: &Path) -> &Path {
    bundle
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// A store that `unpack --force` is replacing. Dropping this puts it back,
/// instead of the new one if that is in place. A store that another command
/// created there is left alone, and the old one then stays where it is.
struct ReplacedStore {
    /// Where the new store is, once there is one.
    path: PathBuf,
    /// Where it is meanwhile.
    old: PathBuf,
    /// Whether the store at `path` is the new one.
    is_new_in_place: bool,
    is_deleted: bool,
}

impl ReplacedStore {
    /// Moved in one step rather than deleted: a daemon reading the store at
    /// this moment would put its `lock` file back, and deleting the directory
    /// would fail.
    fn move_away(path: &Path) -> Result<Self> {
        let old = Self::unused_path_beside(path);
        // Not in the middle of a sync. Windows can't move a directory with an
        // open file in it.
        #[cfg(not(windows))]
        let _guard = verso_core::store::lock_file(&path.join("lock"))?;
        fs::rename(path, &old)
            .with_context(|| format!("failed to remove existing store: {}", path.display()))?;
        Ok(ReplacedStore {
            path: path.to_path_buf(),
            old,
            is_new_in_place: false,
            is_deleted: false,
        })
    }

    /// A name nothing has. An interrupted `unpack` can leave a store behind,
    /// maybe the only copy, and process IDs are used again.
    fn unused_path_beside(path: &Path) -> PathBuf {
        let name = format!(".verso-tmp-unpack-{}", std::process::id());
        let mut unused = path.with_file_name(&name);
        let mut n = 1;
        // Also not a broken symlink, which `exists` doesn't see.
        while fs::symlink_metadata(&unused).is_ok() {
            unused = path.with_file_name(format!("{name}-{n}"));
            n += 1;
        }
        unused
    }

    /// Delete it, now that the new store is complete.
    fn delete(mut self) {
        self.is_deleted = true;
        if let Err(e) = fs::remove_dir_all(&self.old) {
            eprintln!(
                "warning: could not delete the old store, now at {}: {e}",
                self.old.display()
            );
        }
    }
}

impl Drop for ReplacedStore {
    fn drop(&mut self) {
        if self.is_deleted {
            return;
        }
        if self.is_new_in_place {
            // The new one is moved first, for the same reason, and because a
            // command could still write to it once its `lock` is deleted.
            let new = Self::unused_path_beside(&self.path);
            let is_moved = fs::rename(&self.path, &new).is_ok();
            // If it can't be moved, it still must not be in the way. Windows can't
            // while a command waits for its lock, but can most likely delete it.
            let _ = fs::remove_dir_all(if is_moved { &new } else { &self.path });
        }
        if let Err(e) = fs::rename(&self.old, &self.path) {
            eprintln!(
                "warning: could not put the old store back, it is now at {}: {e}",
                self.old.display()
            );
        }
    }
}

/// Read a `.verso` bundle and return its manifest, checked to be of a supported
/// format (spec §22.6 step 1). Calls `on_entry` with the path and content of
/// each file as it is read, `manifest.json` included, so before that check.
/// The paths are relative and have no `..`.
fn read_bundle(
    bundle: &Path,
    mut on_entry: impl FnMut(&str, &mut dyn std::io::Read) -> Result<()>,
) -> Result<serde_json::Value> {
    // Sniff magic bytes before attempting decompression to give a useful error
    // for legacy 1.0 ZIP bundles (magic: PK\x03\x04) that slip past the
    // manifest-level format_version check (which runs after zstd decode).
    {
        let mut magic = [0u8; 4];
        let mut f = std::fs::File::open(bundle)
            .with_context(|| format!("failed to open bundle: {}", bundle.display()))?;
        if std::io::Read::read(&mut f, &mut magic).unwrap_or(0) >= 4
            && magic == [0x50, 0x4B, 0x03, 0x04]
        {
            bail!(
                "bundle format 1.0 (zip) is not supported — re-create the bundle with `verso pack`"
            );
        }
    }

    let file = std::fs::File::open(bundle)
        .with_context(|| format!("failed to open bundle: {}", bundle.display()))?;

    let decoder = zstd::Decoder::new(file).with_context(|| {
        format!(
            "failed to decompress bundle (not a valid zstd archive): {}",
            bundle.display()
        )
    })?;
    let mut archive = tar::Archive::new(decoder);

    let mut manifest_bytes: Option<Vec<u8>> = None;

    for entry in archive
        .entries()
        .context("failed to read archive entries")?
    {
        let mut entry = entry.context("failed to read archive entry")?;
        let path = entry
            .path()
            .context("invalid path in archive")?
            .to_string_lossy()
            .to_string();
        // Sanitize path to prevent path traversal
        let normalized = std::path::Path::new(&path);
        for component in normalized.components() {
            match component {
                std::path::Component::ParentDir => {
                    bail!("archive contains unsafe path: {}", path);
                }
                std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                    bail!("archive contains absolute path: {}", path);
                }
                _ => {}
            }
        }
        if path == "manifest.json" {
            let mut data = Vec::new();
            std::io::Read::read_to_end(&mut entry, &mut data)
                .context("failed to read archive entry data")?;
            on_entry(&path, &mut data.as_slice())?;
            manifest_bytes = Some(data);
        } else {
            on_entry(&path, &mut entry)?;
        }
    }

    let manifest_bytes = manifest_bytes.context("bundle missing manifest.json")?;
    let manifest: serde_json::Value =
        serde_json::from_slice(&manifest_bytes).context("invalid manifest.json")?;

    let format = manifest
        .get("format")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if format != "verso-bundle" {
        bail!(
            "unknown bundle format: {:?} (expected \"verso-bundle\")",
            format
        );
    }

    let format_version = manifest
        .get("format_version")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let mut parts = format_version.split('.');
    let major_str = parts.next().unwrap_or("");
    let minor_str = parts.next().unwrap_or("");

    if major_str.is_empty() || minor_str.is_empty() || parts.next().is_some() {
        bail!(
            "invalid bundle format_version: {:?} (expected something like \"1.1\")",
            format_version
        );
    }
    let major = major_str.parse::<u64>();
    let minor = minor_str.parse::<u64>();
    if major.is_err() || minor.is_err() {
        bail!(
            "invalid bundle format_version: {:?} (expected something like \"1.1\")",
            format_version
        );
    }
    let major = major.unwrap();
    let minor = minor.unwrap();
    if major == 1 && minor == 0 {
        bail!("bundle format 1.0 (zip) is not supported — re-create the bundle with `verso pack`");
    }
    if major != 1 {
        bail!(
            "unsupported bundle format major version: {:?} (expected \"1.x\")",
            format_version
        );
    }

    Ok(manifest)
}

fn cmd_unpack(bundle: PathBuf, force: bool, quiet: bool) -> Result<()> {
    if !bundle.exists() {
        bail!("bundle not found: {}", bundle.display());
    }

    // Derive stem from bundle filename (strip .verso extension)
    let bundle_stem = bundle
        .file_stem()
        .ok_or_else(|| anyhow::anyhow!("bundle has no filename: {}", bundle.display()))?
        .to_string_lossy()
        .to_string();

    let bundle_dir = bundle_parent_dir(&bundle);

    let verso_dir_name = format!(".verso.{}", bundle_stem);
    let verso_dir_path = bundle_dir.join(&verso_dir_name);
    verso_core::store::refuse_store_links(&verso_dir_path)?;

    // If .verso.<stem>/ already exists, bail unless --force.
    if verso_dir_path.exists() && !force {
        bail!(
            "{} already exists — use --force to overwrite",
            verso_dir_path.display()
        );
    }

    // A bundle can have any name, so it could be where the text goes.
    let name = format!("{bundle_stem}.md");
    let dest = bundle_dir.join(&name);
    if dest.exists() && dest.canonicalize()? == bundle.canonicalize()? {
        bail!(
            "unpacking {} would write {name} over the bundle itself\n  \
             hint: rename the bundle to end in .verso, then unpack it",
            bundle.display()
        );
    }
    verso_core::store::check_working_copy_link(&dest)?;

    let mut entries_data: Vec<(String, Vec<u8>)> = Vec::new();
    let manifest = read_bundle(&bundle, |path, content| {
        let mut data = Vec::new();
        content
            .read_to_end(&mut data)
            .context("failed to read archive entry data")?;
        entries_data.push((path.to_string(), data));
        Ok(())
    })?;

    // Check what can be checked in memory before removing an existing store.
    for (path, data) in &entries_data {
        if is_store_file(path, "comments.jsonl") {
            check_comment_keys(data)?;
        }
    }

    let mut paths = entries_data.iter().map(|(path, _)| path);
    // In lowercase: a file system that tells `CONFIG.TOML` apart would be left
    // without a config.
    if !paths.any(|path| store_path(path) == Path::new("config.toml")) {
        bail!("invalid bundle: it has no config.toml");
    }

    // The user's own `auto_push = false`, `assets_dirs` and `[author]`, and whether they
    // excluded the document from background sync, outlive the store they were set in.
    let old_store = Store::open_for_file(&bundle_dir.join(format!("{bundle_stem}.md"))).ok();
    // Locked until it is moved away, so that nothing changes this meanwhile.
    let old_lock = match old_store.as_ref().map(Store::lock) {
        Some(Err(e)) if crate::catalog::is_held(&e) => return Err(e),
        lock => lock.and_then(Result::ok),
    };
    let old_text = old_store
        .as_ref()
        .and_then(|s| fs::read_to_string(s.verso_dir().join("config.toml")).ok());
    let old_config = old_text
        .as_ref()
        .and_then(|text| toml::from_str::<verso_core::store::Config>(text).ok());
    // If the config can't be read, there is no author to keep.
    let own = old_text.as_deref().filter(|_| old_config.is_some());
    let own = ConfigEdit::parse(own.unwrap_or(""))?;
    // One that is there, or could be, in a config that can't be read.
    let is_author_lost = old_store.is_some()
        && old_config.is_none()
        && old_text
            .as_ref()
            .and_then(|text| toml::from_str::<toml::Table>(text).ok())
            .is_none_or(|config| config.contains_key("author"));
    let was_excluded = match (&old_store, &old_config) {
        (None, _) => Some(None),
        (Some(_), None) => None,
        (Some(store), Some(config)) => match config.sync.excluded {
            None => (index::is_excluded(store, Some(config)).ok()).map(|x| x.then_some(true)),
            excluded => Some(excluded),
        },
    };
    let was_excluded = was_excluded.unwrap_or_else(|| {
        if !quiet {
            eprintln!(
                "note: can't tell whether the old document was excluded from background sync, \
                 so the new one is"
            );
        }
        Some(true)
    });
    for (path, data) in &mut entries_data {
        if is_store_file(path, "config.toml") {
            let ignored = ignored_assets_dirs(data, old_text.as_deref());
            if let Some(ignored) = ignored.filter(|_| !quiet) {
                eprintln!(
                    "note: the bundle's assets_dirs isn't used, because it says which of your files \
                     a commit may record\n  to record new or changed files from {ignored}, \
                     add it to [document] assets_dirs"
                );
            }
            if let Some(changed) = own_settings(data, &own, was_excluded)? {
                *data = changed;
            }
        }
    }
    if let Some(old) = old_config {
        for (path, data) in &mut entries_data {
            if is_store_file(path, "config.toml") {
                if let Some(kept) = keep_auto_push_off(&old, data) {
                    *data = kept;
                    if !quiet {
                        eprintln!("note: kept auto_push = false, which the bundle doesn't have");
                    }
                }
            }
        }
    }

    // The new store is put together in a directory of its own, and moved into
    // place with all its files. A command that finds it there never sees it
    // incomplete, and can't write what the extraction would then overwrite.
    let staging = tempfile::Builder::new()
        .prefix(".verso-tmp-unpack-")
        .tempdir_in(bundle_dir)
        .with_context(|| format!("failed to create a directory in {}", bundle_dir.display()))?;
    let staged_path = staging.path().join(&verso_dir_name);
    fs::create_dir(&staged_path)
        .with_context(|| format!("failed to create {}", staged_path.display()))?;
    // Locked before anyone can find it. Windows can't move a directory with an
    // open file in it, so there it is locked once it is in place.
    #[cfg(not(windows))]
    let staged_lock = verso_core::store::lock_file(&staged_path.join("lock"))?;
    // A bundle's own `lock` is of no use.
    entries_data.retain(|(path, _)| {
        let path = store_path(path);
        let first = path.components().next();
        !first.is_some_and(|dir| dir.as_os_str().eq_ignore_ascii_case("lock"))
    });
    // The config goes last. A file system can take other names for the same, such
    // as one with a ligature, and the sender's settings would replace these.
    let is_config = |path: &str| store_path(path) == Path::new("config.toml");
    let (configs, others): (Vec<_>, Vec<_>) = entries_data
        .iter()
        .filter(|(path, _)| path != "manifest.json")
        .partition(|(path, _)| is_config(path));
    for (path, data) in others.into_iter().chain(configs) {
        let dest = staged_path.join(path);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&dest, data).with_context(|| format!("failed to write {}", dest.display()))?;
    }
    // A bundle with no tracked assets carries no asset-blobs/ entry (Section
    // 23.6). Create it anyway so an unpacked store has the same shape as one
    // from `Store::init` (`Store::store_asset_blob` also creates it lazily).
    fs::create_dir_all(staged_path.join("asset-blobs")).context("failed to create asset-blobs/")?;

    #[cfg(test)]
    tests::at_unpack_step(tests::UnpackStep::Staged);
    // Another command may have created one since this was first checked. With
    // --force too, as its settings weren't carried over. If one appears after
    // this, the move into place fails: it isn't empty, not even at first.
    if verso_dir_path.exists() && (!force || old_store.is_none()) {
        bail!(
            "{} was just created by another command — run this again with --force to overwrite it",
            verso_dir_path.display()
        );
    }

    #[cfg(test)]
    tests::at_unpack_step(tests::UnpackStep::Checked);
    // With --force, move the existing store away, so that no stale files remain
    // from it. It is put back if anything below fails.
    // Windows can't move a directory with an open file in it.
    let old_lock = old_lock.filter(|_| !cfg!(windows));
    // The new store's lock. Declared before `replaced`, so that it is released
    // after the old store was put back: whoever waits for it would otherwise
    // write to the new store just before that is deleted.
    #[cfg(not(windows))]
    let _lock_until_restored;
    // Only if its settings were read above: any other was just created.
    let mut replaced = if force && old_store.is_some() && verso_dir_path.exists() {
        Some(ReplacedStore::move_away(&verso_dir_path)?)
    } else {
        None
    };
    // Before the old store's lock is released, so that whoever waits for that
    // finds a store here.
    #[cfg(test)]
    tests::at_unpack_step(tests::UnpackStep::Moving);
    fs::rename(&staged_path, &verso_dir_path)
        .with_context(|| format!("failed to create {}", verso_dir_path.display()))?;
    if let Some(replaced) = &mut replaced {
        replaced.is_new_in_place = true;
    }
    // Its key is the path, which is now the new store's.
    drop(old_lock);
    #[cfg(not(windows))]
    {
        _lock_until_restored = staged_lock
            .moved_to(&verso_dir_path.join("lock"))
            .inspect_err(|_| {
                // Otherwise `replaced` does it. It is still the one just moved
                // there: other commands wait for its lock before replacing it.
                if replaced.is_none() {
                    let _ = fs::remove_dir_all(&verso_dir_path);
                }
            })?;
    }
    // On Windows, it wasn't locked just before the move.
    if let Some(replaced) = replaced.as_ref().filter(|_| cfg!(windows)) {
        let config = fs::read_to_string(replaced.old.join("config.toml")).ok();
        if config != old_text {
            bail!("the document's settings were just changed; try again");
        }
    }
    // Held until the store is checked: the daemon may already be waiting to
    // sync with it.
    let lock = verso_core::store::lock_file(&verso_dir_path.join("lock"))?;

    // Open the store and verify integrity *before* touching the working
    // copy or restoring any asset (§22.6 step 5 precedes steps 6-7): a
    // corrupt object or asset blob must be caught before this unpack writes
    // anything outside `.verso.<stem>/`, so there is nothing beyond the
    // store directory itself to roll back on failure from this point.
    //
    // The one exception is what follows verification: the working-copy checkout
    // and asset restoration write outside `.verso.<stem>/`, so what they created is
    // removed on error too.
    let md_path = bundle_dir.join(format!("{}.md", bundle_stem));
    let mut written_paths: Vec<PathBuf> = Vec::new();
    let mut created_dirs: Vec<PathBuf> = Vec::new();
    let unpack_result: Result<()> = (|| {
        let store = Store::open_for_file(&md_path)
            .context("unpacked bundle does not contain a valid verso document")?;

        let head = store
            .read_head()?
            .context("unpacked bundle has no HEAD revision")?;
        // It could be a path, such as one to a FIFO, which would block.
        if !verso_core::store::is_valid_object_name(&head) {
            bail!("invalid HEAD in bundle: {head:?}");
        }
        let head_rev = store
            .read_revision(&head)
            .context("unpacked bundle HEAD revision is corrupt or missing")?;

        // Verify all object hashes
        verify_object_hashes(&store, None)?;
        // Verify all asset blob hashes — applies to every blob in asset-blobs/,
        // not only ones referenced by HEAD (§22.6 step 5, §23.6).
        verify_asset_blob_hashes(&store)?;

        // Check out HEAD blob to <stem>.md if working copy doesn't exist or we're forcing
        let head_content = String::from_utf8(store.read_object(&head_rev.content_hash)?)
            .context("HEAD content blob is not valid UTF-8")?;
        let wc_path = store.working_copy_path();
        if !wc_path.exists() {
            replace_working_copy(&store, None, &head_content)?;
            written_paths.push(wc_path);
        } else {
            // Warn whenever the existing working copy differs from HEAD,
            // regardless of --force (which only applies to the store, not the WC).
            let existing = std::fs::read_to_string(&wc_path).unwrap_or_default();
            if existing != head_content && !quiet {
                eprintln!(
                    "warning: {} already exists and differs from HEAD; not overwriting",
                    wc_path.display()
                );
            }
        }

        // Restore asset working copies from HEAD's asset list (§22.6 step 7).
        for entry in &without_dot_segments(&head_rev.assets) {
            if !is_restorable(&store, entry, quiet) {
                continue;
            }
            match restore_asset_working_copy(&store, entry, quiet, &mut created_dirs) {
                Ok(true) => written_paths.push(store.root.join(&entry.path)),
                Ok(false) => {}
                // The file can't be written. Anything else is wrong with the bundle.
                Err(e) if io_error(&e).is_some() => {
                    let path = printable(&entry.path);
                    warn_once(format!("asset file not restored: {path}: {e:#}"));
                }
                Err(e) => return Err(e),
            }
        }

        Ok(())
    })();

    // Windows doesn't delete a file that is open.
    drop(lock);
    if let Err(e) = unpack_result {
        // Otherwise `replaced` does it.
        if replaced.is_none() {
            let _ = fs::remove_dir_all(&verso_dir_path);
        }
        for path in &written_paths {
            let _ = fs::remove_file(path);
        }
        // Remove directories created for restored assets, deepest first
        // (more path components sorts first) — a directory that turns out
        // to still hold something else (e.g. shared by an asset that
        // restored successfully) is left alone, since `remove_dir` only
        // removes empty directories.
        created_dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
        for dir in &created_dirs {
            let _ = fs::remove_dir(dir);
        }
        return Err(e);
    }
    if let Some(replaced) = replaced {
        replaced.delete();
    }
    // Even with --quiet: the user's next commit can be by someone else.
    if is_author_lost {
        eprintln!(
            "note: the old config.toml can't be read, so its [author], if it had one, wasn't kept"
        );
    }

    if !quiet {
        let revision_count = manifest
            .get("revision_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        println!(
            "Unpacked {} revisions into {}",
            revision_count,
            bundle_dir.display()
        );
    }
    Ok(())
}

/// Whether `path`, of an entry in a bundle, is the file `name` of the store.
/// Compared as a path, so that "./comments.jsonl" counts too, and without
/// case, as some file systems do.
fn is_store_file(path: &str, name: &str) -> bool {
    store_path(path).as_os_str().eq_ignore_ascii_case(name)
}

/// `path`, of an entry in a bundle, without any `.` in it.
fn store_path(path: &str) -> PathBuf {
    Path::new(path)
        .components()
        .filter(|c| *c != std::path::Component::CurDir)
        .collect()
}

/// `new`, a config that replaces `old`, with `auto_push = false` for the remote
/// it syncs with, if `old` had that and `new` doesn't. `None` if it can stay as
/// it is.
fn keep_auto_push_off(old: &verso_core::store::Config, new: &[u8]) -> Option<Vec<u8>> {
    let new = std::str::from_utf8(new).ok()?;
    let mut config: verso_core::store::Config = toml::from_str(new).ok()?;
    let target = SyncTarget::of(&config)?;
    let was_off =
        !old.auto_push(&target.name) || SyncTarget::of(old).is_some_and(|target| !target.auto_push);
    if !was_off || !target.auto_push {
        return None;
    }
    let mut remote = config.remotes.remove(&target.name)?;
    remote.auto_push = Some(false);
    let mut config = ConfigEdit::parse(new).ok()?;
    config.set_remote(&target.name, &remote).ok()?;
    Some(config.to_string().into_bytes())
}

/// `text`, that of a config, changed by `edit`. `None` if that changes nothing.
fn edited_config(
    text: &str,
    edit: impl FnOnce(&mut ConfigEdit) -> Result<()>,
) -> Result<Option<String>> {
    let mut config = ConfigEdit::parse(text)?;
    let old = config.to_string();
    edit(&mut config)?;
    let new = config.to_string();
    Ok((new != old).then_some(new))
}

/// The assets directories in the text of a config, or the default ones. `None` if
/// it can't be read.
fn assets_dirs_in(config: &str) -> Option<Vec<String>> {
    let config: verso_core::store::Config = toml::from_str(config).ok()?;
    config.document.resolve_assets_dirs().ok()
}

/// The assets directories in a bundle's `config`, for people to read, that the user
/// doesn't have in `own`, the text of the config of the store that is replaced.
fn ignored_assets_dirs(config: &[u8], own: Option<&str>) -> Option<String> {
    let own = own.and_then(assets_dirs_in);
    let own = own.unwrap_or_else(|| vec!["assets".to_string()]);
    let bundled = assets_dirs_in(std::str::from_utf8(config).ok()?)?;
    let ignored = bundled.iter().filter(|dir| !own.contains(dir));
    let ignored: Vec<_> = ignored
        .map(|dir| format!("\"{}\"", printable(dir)))
        .collect();
    (!ignored.is_empty()).then(|| ignored.join(", "))
}

/// `config`, the text of a bundle's config, with the `[author]` and `assets_dirs` in
/// `own` and `[sync] excluded` as the user had them. The sender's `assets_dirs` would
/// decide which files of the user a commit reads, and it could be any. Bundles from
/// older versions have the sender's `[author]`, which is never used. So a config
/// that isn't TOML is an error: it would be the sender's once someone repairs it.
/// If the user had no `excluded`, a bundle may exclude the document, but its
/// `false` is left out: it would override an exclusion in the index. `None` if it
/// can stay as it is.
fn own_settings(
    config: &[u8],
    own: &ConfigEdit,
    was_excluded: Option<bool>,
) -> Result<Option<Vec<u8>>> {
    let text = std::str::from_utf8(config).context("the bundle's config.toml can't be used")?;
    let changed = edited_config(text, |config| {
        config.copy_author(own)?;
        config.copy_assets_dirs(own)?;
        let bundled = config.excluded()?;
        let wanted = was_excluded.or(bundled.filter(|excluded| *excluded));
        if wanted != bundled {
            config.set_excluded(wanted)?;
        }
        Ok(())
    })
    .context("the bundle's config.toml can't be used")?;
    Ok(changed.map(String::into_bytes))
}

/// Check that no record in a bundle's `comments.jsonl` has a key that could make
/// the file unreadable (see [`verso_core::record_json`]).
///
/// Deep nesting and malformed lines are let through on purpose: refusing them
/// would keep the document's revisions from being restored. `verso validate`
/// reports lines that don't parse.
fn check_comment_keys(content: &[u8]) -> Result<()> {
    for (i, line) in String::from_utf8_lossy(content).lines().enumerate() {
        if json_has_reserved_key(line.trim()) {
            bail!(
                "comments.jsonl line {} contains the reserved JSON key {:?}",
                i + 1,
                RESERVED_KEY
            );
        }
    }
    Ok(())
}

/// Check every object in `store`: its content matches its name, and the content
/// and parents of each revision are there. With `local`, the store that these
/// objects are about to be copied into, what `local` has counts as there, and
/// isn't checked again, and the content of each revision must be UTF-8.
///
/// A revision's `content-hash` can be any text, and reading an object joins its
/// name to a path, so without this a crafted revision could name any file on
/// this machine as its content.
fn verify_object_hashes(store: &Store, local: Option<&Store>) -> Result<()> {
    use sha2::{Digest, Sha256};

    let has_locally = |name: &str| local.is_some_and(|l| l.object_exists(name));
    let is_present = |name: &str| {
        verso_core::store::is_valid_object_name(name)
            && (has_locally(name)
                || fs::symlink_metadata(store.verso_dir().join("objects").join(name))
                    .is_ok_and(|m| m.is_file()))
    };

    let objects_dir = store.verso_dir().join("objects");
    let entries = std::fs::read_dir(&objects_dir)
        .with_context(|| format!("failed to read objects: {}", objects_dir.display()))?;

    for entry in entries {
        let entry = entry?;
        let name = match entry.file_name().to_str() {
            Some(s) => s.to_string(),
            None => continue,
        };
        // Only check files that look like content-addressed objects (64-char hex)
        if !verso_core::store::is_valid_object_name(&name) || has_locally(&name) {
            continue;
        }
        // Reading a FIFO would block.
        if !entry.file_type()?.is_file() {
            continue;
        }
        let data = std::fs::read(entry.path())
            .with_context(|| format!("failed to read object {}", name))?;
        let actual_hash = hex::encode(Sha256::digest(&data));

        // Detect revisions by their header, regardless of whether hash matches filename
        // Mirror `Store::store_object`: header-prefixed data that does not parse as
        // a revision at all is a content blob (validated by SHA-256), not a corrupt
        // revision. Data that parses as a revision must satisfy the parent rules.
        let parses_as_revision = data.starts_with(b"verso-rev-v1\n")
            && std::str::from_utf8(&data)
                .map(|t| Revision::from_storage_format(t).is_ok())
                .unwrap_or(false);
        if parses_as_revision {
            // Verify revision: parse and check computed rev_id matches filename
            let text = String::from_utf8(data)
                .with_context(|| format!("revision {} is not valid UTF-8", name))?;
            let rev = Revision::from_storage_format_strict(&text)
                .with_context(|| format!("corrupt revision object: {}", name))?;
            if rev.rev_id != name {
                bail!(
                    "corrupt revision: {} (computed rev_id {})",
                    name,
                    rev.rev_id
                );
            }
            let holder = |name: &str| match local {
                Some(local) if has_locally(name) => local,
                _ => store,
            };
            // Verify the referenced content blob exists, and is one: another
            // revision's ID also names an object
            if !is_present(&rev.content_hash) {
                bail!(
                    "revision {} references missing content blob {:?}",
                    name,
                    rev.content_hash
                );
            }
            let content = holder(&rev.content_hash).read_object(&rev.content_hash)?;
            if hex::encode(Sha256::digest(&content)) != rev.content_hash {
                bail!(
                    "revision {} has content {} that is not a content blob, or is corrupt",
                    name,
                    rev.content_hash
                );
            }
            // A merge may need the text of any revision it brings in.
            if local.is_some() {
                revision_text(&rev, content)?;
            }
            // Verify all parent revisions exist, and are revisions
            for parent_id in &rev.parents {
                if !is_present(parent_id) {
                    bail!(
                        "revision {} references missing parent revision {:?}",
                        name,
                        parent_id
                    );
                }
                holder(parent_id)
                    .read_revision(parent_id)
                    .with_context(|| format!("revision {name} has a parent that is no revision"))?;
            }
        } else if actual_hash != name {
            // Content blob: hash must match filename
            bail!(
                "corrupt object: {} (expected hash {}, got {})",
                name,
                name,
                actual_hash
            );
        }
    }
    Ok(())
}

/// Whether a directory entry name in `asset-blobs/` looks like a
/// content-addressed blob (64-char lowercase hex SHA256), as opposed to a
/// stray file that doesn't belong there. Used by `verify_asset_blob_hashes`
/// on unpack; pack's `--assets all` scan applies the equivalent filter via
/// `Store::list_asset_blob_hashes`, so the two still treat the directory
/// identically — a name this rejects is neither packed nor restored.
fn is_asset_blob_name(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Verify every blob under `asset-blobs/` hashes to its own filename,
/// regardless of whether it is referenced by the restored HEAD revision
/// (§22.6 step 5, §23.6) — an unreferenced or historical blob that fails
/// verification would otherwise poison the content-addressed cache under a
/// hash a later checkout would trust without re-checking.
fn verify_asset_blob_hashes(store: &Store) -> Result<()> {
    use sha2::{Digest, Sha256};

    let dir = store.asset_blobs_dir();
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(anyhow::Error::new(e)
                .context(format!("failed to read asset-blobs: {}", dir.display())))
        }
    };

    for entry in entries {
        let entry = entry?;
        let name = match entry.file_name().to_str() {
            Some(s) => s.to_string(),
            None => continue,
        };
        if !is_asset_blob_name(&name) {
            continue;
        }
        if !entry.file_type()?.is_file() {
            continue;
        }
        let data = std::fs::read(entry.path())
            .with_context(|| format!("failed to read asset blob {}", name))?;
        let actual_hash = hex::encode(Sha256::digest(&data));
        if actual_hash != name {
            bail!(
                "corrupt asset blob: {} (expected hash {}, got {})",
                name,
                name,
                actual_hash
            );
        }
    }
    Ok(())
}

/// Create every missing ancestor directory of `root.join(relative)`,
/// refusing to descend through an existing symlink at any level. A plain
/// `create_dir_all` would happily walk through an attacker-planted symlink
/// (e.g. `assets -> /somewhere/else`) and create directories outside the
/// document root *before* any containment check on the final path runs;
/// checking `symlink_metadata` component-by-component as we descend means
/// we hit and reject the symlink itself, before ever creating anything past
/// it. Returns every directory this call created, in creation order
/// (outermost first).
fn create_asset_dirs_no_symlink(root: &Path, relative: &Path) -> Result<Vec<PathBuf>> {
    let mut current = root.to_path_buf();
    let mut created = Vec::new();
    for component in relative.components() {
        let name = match component {
            std::path::Component::Normal(n) => n,
            // `relative` comes from an already-validated asset path (no
            // `..`, no root/prefix), so this is unreachable in practice.
            _ => continue,
        };
        current.push(name);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) => {
                if !meta.is_dir() {
                    let message = format!(
                        "asset path component is not a plain directory (possibly a symlink): {}",
                        printable_path(&current)
                    );
                    let kind = if meta.is_symlink() {
                        std::io::ErrorKind::Other
                    } else {
                        std::io::ErrorKind::NotADirectory
                    };
                    return Err(std::io::Error::new(kind, message).into());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&current).with_context(|| {
                    format!("failed to create directory: {}", printable_path(&current))
                })?;
                created.push(current.clone());
            }
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("failed to stat {}", printable_path(&current)))
            }
        }
    }
    Ok(created)
}

/// Whether `entry`'s file may be on disk (spec §23.9), with a warning if not. The
/// revision is valid all the same, and its blob is kept. There is no warning if
/// the file is there already with these contents.
fn is_restorable(store: &Store, entry: &objects::AssetEntry, quiet: bool) -> bool {
    let Some(why) = ops::why_not_written(&store.root, &entry.path) else {
        return true;
    };
    let is_there = || {
        let data = fs::read(resolve_asset_file(store, &entry.path)?).ok()?;
        Some(objects::compute_asset_hash(&data).0 == entry.hash)
    };
    if !quiet && is_there() != Some(true) {
        warn_once(format!(
            "asset file not restored, because {why}: {}",
            printable(&entry.path)
        ));
    }
    false
}

/// The error of the file system behind `e`, if that is what it is.
fn io_error(e: &anyhow::Error) -> Option<&std::io::Error> {
    e.chain().find_map(|e| e.downcast_ref())
}

/// Whether the path of a file is why it couldn't be written, so that trying again
/// doesn't help.
fn is_impossible_path(e: &anyhow::Error) -> bool {
    use std::io::ErrorKind::{InvalidFilename, InvalidInput, NotADirectory};
    io_error(e).is_some_and(|e| {
        matches!(e.kind(), InvalidFilename | InvalidInput | NotADirectory)
            // A name that isn't valid Unicode to the file system (`EILSEQ`).
            || e.raw_os_error() == Some(if cfg!(target_os = "linux") { 84 } else { 92 })
    })
}

/// Validate `entry.path`, create its parent directories without following
/// symlinks, confirm the resolved parent stays inside the document root, and
/// return the destination path. Nothing at the destination is read, removed
/// or written here, so it must run before anything touches it.
fn prepare_asset_destination(
    store: &Store,
    entry: &objects::AssetEntry,
    created_dirs: &mut Vec<PathBuf>,
) -> Result<PathBuf> {
    objects::validate_asset_path(&entry.path).context("asset list contains an unsafe path")?;
    if let Some(why) = ops::why_not_written(&store.root, &entry.path) {
        bail!(
            "no file may be written for an asset, because {why}: {}",
            printable(&entry.path)
        );
    }
    let dest = store.root.join(&entry.path);
    if let Some(parent_relative) = Path::new(&entry.path).parent() {
        if !parent_relative.as_os_str().is_empty() {
            let dirs = create_asset_dirs_no_symlink(&store.root, parent_relative)?;
            created_dirs.extend(dirs);
        }
        // Defensive double-check on top of create_asset_dirs_no_symlink's
        // per-component symlink refusal.
        let parent = dest.parent().expect("dest was joined from store.root");
        let canonical_root = store.root.canonicalize().with_context(|| {
            format!("failed to resolve document root: {}", store.root.display())
        })?;
        let canonical_parent = parent.canonicalize().with_context(|| {
            format!(
                "failed to resolve asset directory: {}",
                printable_path(parent)
            )
        })?;
        if !canonical_parent.starts_with(&canonical_root) {
            bail!(
                "asset path escapes the document root: {}",
                printable(&entry.path)
            );
        }
    }
    Ok(dest)
}

/// Restore one asset working copy from `asset-blobs/` per HEAD's asset list
/// (§22.6 step 7). Leaves an existing, differing file alone (same
/// warn-but-don't-overwrite rule as the `<stem>.md` working copy), and
/// re-verifies the blob's hash against the list entry before writing,
/// aborting on mismatch. Returns whether a new file was written.
///
/// Any ancestor directory created to hold the destination is pushed onto
/// `created_dirs` immediately, before anything fallible runs — not folded
/// into the `Ok` return value — so a caller still learns about (and can
/// remove) a directory this call created even if this same call goes on to
/// fail (e.g. the blob it needed turns out to be missing).
fn restore_asset_working_copy(
    store: &Store,
    entry: &objects::AssetEntry,
    quiet: bool,
    created_dirs: &mut Vec<PathBuf>,
) -> Result<bool> {
    let dest = prepare_asset_destination(store, entry, created_dirs)?;

    // `symlink_metadata` (unlike `exists`/`metadata`) does not follow a
    // final-component symlink, so a dangling symlink planted at `dest` is
    // treated the same as an existing file — warned about, never written
    // through — rather than silently missed by an `exists()` check (which
    // reports `false` for a dangling symlink) and then followed by a write.
    if dest.symlink_metadata().is_ok() {
        let existing_matches = std::fs::read(&dest)
            .ok()
            .map(|data| objects::compute_asset_hash(&data).0 == entry.hash)
            .unwrap_or(false);
        if !existing_matches && !quiet {
            warn_once(format!(
                "{} already exists and differs from the bundle's asset; not overwriting",
                printable_path(&dest)
            ));
        }
        return Ok(false);
    }

    if !store.asset_blob_exists(&entry.hash) {
        bail!(
            "bundle's asset list references blob {} for {} but it is missing from asset-blobs/",
            entry.hash,
            printable(&entry.path)
        );
    }
    let data = store.read_asset_blob(&entry.hash)?;
    let (actual_hash, _) = objects::compute_asset_hash(&data);
    if actual_hash != entry.hash {
        bail!(
            "asset blob for {} does not match its recorded hash (expected {}, got {})",
            printable(&entry.path),
            entry.hash,
            actual_hash
        );
    }

    // `create_new` fails (AlreadyExists) rather than following a symlink,
    // closing the TOCTOU window between the `symlink_metadata` check above
    // and this write.
    use std::io::Write;
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&dest)
    {
        Ok(mut f) => {
            if let Err(e) = f.write_all(&data) {
                // Part of a file would pass for a change of the user's.
                drop(f);
                let _ = fs::remove_file(&dest);
                return Err(e)
                    .with_context(|| format!("failed to write asset: {}", printable_path(&dest)));
            }
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            if !quiet {
                warn_once(format!(
                    "{} already exists and differs from the bundle's asset; not overwriting",
                    printable_path(&dest)
                ));
            }
            Ok(false)
        }
        Err(e) => {
            Err(e).with_context(|| format!("failed to write asset: {}", printable_path(&dest)))
        }
    }
}

/// Merge contributors from a remote store into the local store (union by ID).
/// Builds a merged map (remote overwrites local for same ID, except that
/// an `agent` only the local copy has is kept, spec §5.1.4), sorts by ID,
/// and writes a canonical contributors.jsonl.
fn merge_contributors(local: &Store, remote: &Store) -> Result<()> {
    let remote_contributors = remote.read_contributors()?;
    if remote_contributors.is_empty() {
        return Ok(());
    }

    let local_contributors = local.read_contributors()?;

    // Build merged map: local first, then remote overwrites
    let mut by_id: std::collections::BTreeMap<String, Contributor> =
        std::collections::BTreeMap::new();
    for c in local_contributors {
        by_id.insert(c.id.clone(), c);
    }
    for c in remote_contributors {
        let c = match by_id.get(&c.id) {
            Some(local) => c.merged_with(local),
            None => c,
        };
        by_id.insert(c.id.clone(), c);
    }

    // Write sorted, deduplicated contributors
    let merged: Vec<Contributor> = by_id.into_values().collect();
    local.write_contributors(&merged)?;
    Ok(())
}

/// Merge comments and suggestions from a remote store into the local store
/// (both live in comments.jsonl, differentiated by the "type" field).
fn merge_annotations(local: &Store, remote: &Store) -> Result<()> {
    let remote_path = remote.verso_dir().join("comments.jsonl");
    let remote_content = match std::fs::read_to_string(&remote_path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(anyhow::Error::new(e).context("failed to read remote comments.jsonl")),
    };

    // Not `remote.read_comments()`, which fails on a malformed line: here one
    // is skipped silently, since a warning would ignore the CLI's quiet flag.
    // So is one that `check_record_json` refuses, or whose reserved key it can't
    // see: that could make the local file unreadable, or later pushes fail.
    let mut remote_records: Vec<serde_json::Value> = Vec::new();
    let mut index_by_id: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for line in remote_content.lines() {
        if json_has_reserved_key(line) {
            continue;
        }
        let Ok(record) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if check_record_json("comment", &record).is_err() {
            continue;
        }
        // The last line for an ID is the remote's current record.
        if let Some(id) = record.get("id").and_then(|v| v.as_str()) {
            if let Some(&i) = index_by_id.get(id) {
                remote_records[i] = record;
                continue;
            }
            index_by_id.insert(id.to_string(), remote_records.len());
        }
        remote_records.push(record);
    }

    append_merged_annotations(local, &remote_records)
}

/// Merge pulled comments and suggestions into the store with the shared sync
/// rule, appending one line per record that was added or changed. The caller
/// re-anchors the records to local HEAD where the protocol requires it. Until then, the
/// new ones keep the state they came with, and are in [`Store::read_unfollowed`].
pub(crate) fn append_merged_annotations(
    store: &Store,
    incoming: &[serde_json::Value],
) -> Result<()> {
    let _guard = store.lock()?;
    let mut records = store.read_comments()?;
    let known = records.len();
    let changed = verso_core::annotations::merge_annotations(&mut records, incoming);
    let new = changed.iter().filter(|i| **i >= known);
    store.add_unfollowed(new.filter_map(|i| records[*i]["id"].as_str()))?;
    for i in changed {
        store.append_comment(&to_storage_json(&records[i]))?;
    }
    Ok(())
}

/// Read the working copy (`None` if there is no file) before a pull replaces
/// it with the new HEAD's content, refusing while it holds edits HEAD doesn't
/// have. The pulled revisions and comments are already stored; HEAD stays put,
/// and pulling again after a commit merges instead of fast-forwarding.
fn read_clean_for_pull(store: &Store, head: &str) -> Result<Option<String>> {
    read_clean_working_copy(
        store,
        head,
        "pulling",
        "working copy has uncommitted changes that pulling would overwrite\n  \
         (commit them, then pull again; the pulled revisions are already stored)",
    )
}

/// Read the working copy, `None` if there is no file, or fail with `refusal`
/// if it holds edits that `head` doesn't have. `doing` is what the caller is
/// about to do, for the error if the file can't be read.
fn read_clean_working_copy(
    store: &Store,
    head: &str,
    doing: &str,
    refusal: &str,
) -> Result<Option<String>> {
    store.check_working_copy_link()?;
    let Some(wc) = store
        .read_working_copy_if_exists()
        .with_context(|| format!("cannot check the working copy before {doing}"))?
    else {
        return Ok(None);
    };
    let head_rev = store.read_revision(head)?;
    if canon::content_hash(&canon::canonicalize(&wc)) != head_rev.content_hash {
        bail!("{refusal}\n{}", crate::guide::hint("merge"));
    }
    Ok(Some(wc))
}

/// Check if `ancestor` is an ancestor of `descendant` in the revision DAG.
pub(crate) fn is_ancestor(store: &Store, ancestor: &str, descendant: &str) -> Result<bool> {
    use std::collections::VecDeque;

    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    queue.push_back(descendant.to_string());

    while let Some(id) = queue.pop_front() {
        if id == ancestor {
            return Ok(true);
        }
        if !visited.insert(id.clone()) {
            continue;
        }
        let rev = store.read_revision(&id).with_context(|| {
            format!(
                "failed to read revision '{}' while checking if '{}' is an ancestor of '{}'",
                id, ancestor, descendant
            )
        })?;
        for p in &rev.parents {
            queue.push_back(p.clone());
        }
    }
    Ok(false)
}

pub(crate) fn resolve_rev_id(store: &Store, prefix: &str) -> Result<String> {
    if prefix.len() < 8 {
        bail!("revision prefix too short (minimum 8 characters)");
    }

    if prefix.len() == 64 && store.object_exists(prefix) {
        return Ok(prefix.to_string());
    }

    let objects_dir = store.verso_dir().join("objects");
    let mut matches = Vec::new();

    if let Ok(entries) = std::fs::read_dir(&objects_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with(prefix) {
                matches.push(name);
            }
        }
    }

    match matches.len() {
        0 => bail!("unknown revision: {}", prefix),
        1 => Ok(matches.into_iter().next().unwrap()),
        _ => bail!(
            "ambiguous revision prefix: {} (matches: {})",
            prefix,
            matches.join(", ")
        ),
    }
}

// ---------------------------------------------------------------------------
// Remote config (now stored in config.toml [remotes] section)
// ---------------------------------------------------------------------------

pub(crate) fn read_remote(store: &Store, name: &str) -> Result<verso_core::store::RemoteConfig> {
    let config = store.read_config()?;
    config
        .remotes
        .get(name)
        .cloned()
        .with_context(|| format!("remote '{}' not found — run `verso share` to register this document with a server, or `verso remote add` to configure a remote explicitly\n{}", name, crate::guide::hint("remotes")))
}

/// Save `remote` as `name`. If there already is one, its other settings are kept,
/// also `auto_push` unless `remote` has its own, so sharing doesn't undo it.
fn write_remote(store: &Store, name: &str, remote: &verso_core::store::RemoteConfig) -> Result<()> {
    store.set_remote(name, remote)
}

fn remove_remote(store: &Store, name: &str) -> Result<()> {
    let _guard = store.lock()?;
    let config = store.read_config()?;
    if !config.remotes.contains_key(name) {
        // Most often a mistyped name, so name the remotes that do exist.
        let mut names: Vec<&str> = config.remotes.keys().map(String::as_str).collect();
        names.sort_unstable();
        if names.is_empty() {
            bail!("remote '{}' not found (this document has no remotes)", name);
        }
        bail!(
            "remote '{}' not found (configured: {})",
            name,
            names.join(", ")
        );
    }
    store.remove_remote(name)
}

fn list_remotes(store: &Store) -> Result<Vec<(String, verso_core::store::RemoteConfig)>> {
    let config = store.read_config()?;
    let mut remotes: Vec<(String, verso_core::store::RemoteConfig)> =
        config.remotes.into_iter().collect();
    remotes.sort_by_key(|(name, _)| name.clone());
    Ok(remotes)
}

// ---------------------------------------------------------------------------
// GraphQL helpers
// ---------------------------------------------------------------------------

/// The server refused a pull because its asset blobs exceed the per-request
/// cap (`PULL_TOO_LARGE`, protocol §5.2).
#[derive(Debug)]
struct PullTooLarge {
    message: String,
    /// Most base64-encoded asset bytes the server sends per request.
    limit: Option<u64>,
}

impl std::fmt::Display for PullTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PullTooLarge {}

/// The server refused a push because it has revisions this one lacks
/// (`CONFLICT`, protocol §3.2). Displays like any other server error.
#[derive(Debug)]
pub(crate) struct NotFastForward {
    message: String,
}

impl NotFastForward {
    /// Whether one entry of a response's `errors` is this rejection. The text
    /// is only for servers from before the code: an error with another code
    /// may quote it.
    fn matches(error: &serde_json::Value) -> bool {
        if ErrorCode::is_present(error) {
            return ErrorCode::of(error) == Some(ErrorCode::Conflict);
        }
        error["message"]
            .as_str()
            .is_some_and(|m| m.starts_with("not a fast-forward"))
    }
}

impl std::fmt::Display for NotFastForward {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for NotFastForward {}

/// The document was deleted from the server (`DOCUMENT_DELETED`, protocol §3.6).
#[derive(Debug)]
pub(crate) struct DocumentDeleted;

impl std::fmt::Display for DocumentDeleted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "the document was deleted from its server, so it doesn't sync any more. \
             Copies on this machine and their history are kept",
        )
    }
}

impl std::error::Error for DocumentDeleted {}

/// The server refused an owner key (protocol §3.2).
#[derive(Debug)]
pub(crate) struct OwnerKeyRefused {
    /// `OwnerKeyRejected` or `OwnerKeyInUse`.
    pub(crate) code: ErrorCode,
    message: String,
}

impl std::fmt::Display for OwnerKeyRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for OwnerKeyRefused {}

/// The server is full, the document is, or there were too many requests. Nothing
/// was done (protocol §3.4). Has the server's message.
#[derive(Debug)]
pub(crate) struct LimitReached(String);

impl std::fmt::Display for LimitReached {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LimitReached {}

/// The server redirected a request that isn't sent anywhere else, as it has an
/// owner key or decides whether to send one.
#[derive(Debug)]
pub(crate) struct Redirected(reqwest::StatusCode);

impl std::fmt::Display for Redirected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let status = self.0;
        write!(
            f,
            "the server redirects to another address ({status}), but an owner key is only sent \
             to the address it was made for"
        )
    }
}

impl std::error::Error for Redirected {}

/// Say how to share after [`Redirected`]. Other errors stay as they are.
fn redirected_share_hint(e: anyhow::Error) -> anyhow::Error {
    if !e.is::<Redirected>() {
        return e;
    }
    anyhow::anyhow!("{e:#}. Share the document on the address it redirects to")
}

/// Any other error in a server's answer.
#[derive(Debug)]
pub(crate) struct ServerError {
    text: String,
    /// The messages of the GraphQL errors, except those with a code of ours. Only
    /// from an answer with status 200 or 400, as anything can write the others.
    pub(crate) messages: Vec<String>,
    /// Whether an error names a place in the answer, so that the server had
    /// accepted the request and began to run it.
    pub(crate) is_at_a_path: bool,
}

impl ServerError {
    fn new(text: String, errors: &[serde_json::Value]) -> Self {
        let uncoded = errors.iter().filter(|e| ErrorCode::of(e).is_none());
        let messages = uncoded.filter_map(|e| Some(e.get("message")?.as_str()?.to_string()));
        ServerError {
            text,
            messages: messages.collect(),
            is_at_a_path: errors
                .iter()
                .any(|e| e.get("path").is_some_and(|p| !p.is_null())),
        }
    }
}

impl std::fmt::Display for ServerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for ServerError {}

/// How to go on with the document at `file` after [`DocumentDeleted`]. Other
/// errors stay as they are.
fn deleted_hint(e: anyhow::Error, file: &Path, remote: &str) -> anyhow::Error {
    if !e.is::<DocumentDeleted>() {
        return e;
    }
    let file = printable(&file.to_string_lossy());
    let remove = verso_command(&["remote"], &[&file, "remove", remote], cfg!(windows));
    anyhow::anyhow!(
        "{DocumentDeleted}\n  hint: to share it again as a new document, run `{remove}`, then `{}`",
        share_remote_hint(&file, remote, cfg!(windows))
    )
}

/// [`graphql_post`] for the document `doc_id` on the server `url`. If the server
/// says that it was deleted, that is recorded, so the daemon leaves it alone.
async fn document_post(
    url: &str,
    doc_id: &str,
    operation: Operation,
    variables: serde_json::Value,
) -> Result<serde_json::Value> {
    let result = graphql_post(&graphql_url(url), operation, variables).await;
    if result.as_ref().is_err_and(|e| e.is::<DocumentDeleted>()) {
        note_deleted(url, doc_id);
    }
    result
}

/// Record that the document `doc_id` was deleted from the server `url`.
pub(crate) fn note_deleted(url: &str, doc_id: &str) {
    if let Err(e) = run_blocking_sync(|| consent::note_deleted(url, doc_id)) {
        warn_once(format!(
            "could not record that the document was deleted from its server: {e:#}"
        ));
    }
}

/// The GraphQL endpoint of the server `url`.
pub(crate) fn graphql_url(url: &str) -> String {
    format!("{}/graphql", url.trim_end_matches('/'))
}

/// Send `operation` to the sync server whose GraphQL endpoint is `url`, and
/// return the response's `data`.
pub(crate) async fn graphql_post(
    url: &str,
    operation: Operation,
    variables: serde_json::Value,
) -> Result<serde_json::Value> {
    #[cfg(test)]
    if let Err(e) = crate::remote_api::check::request(operation.text(), &variables) {
        panic!("request doesn't match spec/sync.graphql: {e}\n{operation:?}\n{variables}");
    }
    // Only the server that the user chose may get a secret, so no redirects, and
    // it must not come back in an error message, which can end up in a log. Nor
    // may another server say whether that one has owner keys.
    let secret = owner_keys::in_variables(&variables);
    let is_for_keys = secret.is_some() || operation == remote_api::GET_FEATURES;
    if is_for_keys && is_exposed(url) {
        warn_once(format!(
            "the connection to {} isn't encrypted. Anyone on the way there can read the \
             document's owner key and delete the document with it, or have it shared without a \
             key; use https if the server has it",
            url_without_userinfo(url).unwrap_or_default()
        ));
    }
    let client = http_client(!is_for_keys)?;
    let body = serde_json::json!({
        "query": operation.text(),
        "variables": variables,
    });
    let resp = client
        .post(url)
        .json(&body)
        .send()
        .await
        .context("failed to reach server")?;

    let status = resp.status();
    let text = resp.text().await.context("failed to read response")?;
    if is_for_keys && status.is_redirection() {
        return Err(Redirected(status).into());
    }
    let mut json = serde_json::from_str::<serde_json::Value>(&text);
    if let Some(key) = secret {
        if let Ok(json) = &mut json {
            owner_keys::redact_answer(json, key);
        }
    }

    if !status.is_success() {
        let errors = json.ok().filter(|_| status.as_u16() == 400);
        let errors = errors.as_ref().and_then(|j| j["errors"].as_array());
        if let Some(e) = errors.and_then(|errors| owner_key_error(errors)) {
            return Err(e);
        }
        // The text could have the key in some other encoding.
        let text = match secret {
            Some(_) => format!(
                "server returned {status} (its answer isn't shown, as it can repeat the \
                 document's owner key)"
            ),
            None => format!("server returned {status}: {text}"),
        };
        return Err(ServerError::new(text, errors.map_or(&[], Vec::as_slice)).into());
    }

    let json = json.context("invalid JSON response")?;

    if let Some(errors) = json.get("errors") {
        if let Some(arr) = errors.as_array() {
            if !arr.is_empty() {
                // A full document, a full server or a rate limit gets the
                // server's message as-is: it already says what happened and
                // what to do next (run `verso pack`, or when to try again).
                if let Some(full) = arr.iter().find(|e| {
                    matches!(
                        ErrorCode::of(e),
                        Some(
                            ErrorCode::DocumentFull
                                | ErrorCode::StorageFull
                                | ErrorCode::RateLimited
                                | ErrorCode::PushTooLarge
                        )
                    )
                }) {
                    let msg = full.get("message").and_then(|m| m.as_str()).unwrap_or("");
                    return Err(LimitReached(msg.to_string()).into());
                }
                if let Some(e) = arr
                    .iter()
                    .find(|e| ErrorCode::of(e) == Some(ErrorCode::PullTooLarge))
                {
                    return Err(PullTooLarge {
                        message: e["message"].as_str().unwrap_or_default().to_string(),
                        limit: e.pointer("/extensions/limit").and_then(|l| l.as_u64()),
                    }
                    .into());
                }
                if let Some(e) = owner_key_error(arr) {
                    return Err(e);
                }
                let message = server_error_text(arr);
                if arr.iter().any(NotFastForward::matches) {
                    return Err(NotFastForward { message }.into());
                }
                return Err(ServerError::new(message, arr).into());
            }
        }
    }

    json.get("data").cloned().context("no 'data' in response")
}

fn server_error_text(errors: &[serde_json::Value]) -> String {
    let messages = errors.iter().filter_map(|e| e.get("message")?.as_str());
    format!("server error: {}", messages.collect::<Vec<_>>().join("; "))
}

/// The error for a code of protocol §3.6, if one of `errors` has one. A server
/// can send these with HTTP status 200 or 400.
fn owner_key_error(errors: &[serde_json::Value]) -> Option<anyhow::Error> {
    let has_code = |code| errors.iter().any(|e| ErrorCode::of(e) == Some(code));
    if has_code(ErrorCode::DocumentDeleted) {
        return Some(DocumentDeleted.into());
    }
    let codes = [ErrorCode::OwnerKeyRejected, ErrorCode::OwnerKeyInUse];
    let code = codes.into_iter().find(|code| has_code(*code))?;
    let message = server_error_text(errors);
    Some(OwnerKeyRefused { code, message }.into())
}

/// Build the HTTP client for talking to a verso server.
///
/// reqwest is compiled with `rustls-no-provider` (see verso-cli/Cargo.toml),
/// so a rustls crypto provider must be installed before the first client is
/// built. `install_default` fails harmlessly if one is already installed.
fn http_client(follow_redirects: bool) -> Result<reqwest::Client> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let redirects = match follow_redirects {
        true => reqwest::redirect::Policy::default(),
        false => reqwest::redirect::Policy::none(),
    };
    reqwest::Client::builder()
        .redirect(redirects)
        // A server that stops answering fails the request instead of
        // holding it (and, in the daemon, the document's sync) forever.
        // Inactivity, not total time, so large transfers still finish.
        .connect_timeout(std::time::Duration::from_secs(15))
        .read_timeout(std::time::Duration::from_secs(120))
        .build()
        .context("failed to initialize HTTP client")
}

/// A client for WebSocket handshakes, which are HTTP/1.1 only. The timeouts
/// are the caller's: a socket can be silent for long.
pub(crate) fn socket_client() -> Result<reqwest::Client> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    reqwest::Client::builder()
        .http1_only()
        .build()
        .context("failed to initialize HTTP client")
}

/// Which rule picked the server `verso share` publishes to.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ServerSource {
    /// `--server <url>`
    Flag,
    /// Positional URL argument
    Positional,
    /// URL stored in the named remote's config
    Remote(String),
    /// `VERSO_SERVER` environment variable
    Env,
    /// `default_server` in the user config
    UserDefault,
    /// Built-in `DEFAULT_SERVER_URL`; nothing explicit was given
    Default,
}

impl ServerSource {
    /// A fallback the user didn't pick for this command; `verso share`
    /// confirms before publishing to it.
    fn is_default(&self) -> bool {
        matches!(self, ServerSource::UserDefault | ServerSource::Default)
    }
}

/// The server `verso share` resolved to.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedServer {
    url: String,
    source: ServerSource,
    /// The `[servers]` name the URL came from, if the value was a name.
    name: Option<String>,
}

impl ResolvedServer {
    /// Resolve `value` (a URL or a `[servers]` name) from `source`. The user
    /// config is loaded only for a name.
    fn from_value(value: &str, source: ServerSource, load: UserConfigLoader) -> Result<Self> {
        if value.contains("://") {
            return Self::from_value_in(value, source, &UserConfig::default());
        }
        Self::from_value_in(value, source, &load()?)
    }

    fn from_value_in(value: &str, source: ServerSource, user: &UserConfig) -> Result<Self> {
        // Name where the value came from in the error itself: main prints
        // only the top-level message prominently.
        let label = match &source {
            ServerSource::Flag => "--server".to_string(),
            ServerSource::Positional => "server argument".to_string(),
            ServerSource::Env => "VERSO_SERVER".to_string(),
            ServerSource::UserDefault => format!("default_server in {}", USER_CONFIG_DISPLAY),
            other => other.to_string(),
        };
        let (url, name) = user
            .resolve_server(value)
            .map_err(|e| anyhow::anyhow!("{}: {}", label, e))?;
        // A `[servers]` entry or VERSO_SERVER may also carry a query/fragment.
        let label = match &name {
            Some(n) => format!("server '{}' in {}", n, USER_CONFIG_DISPLAY),
            None => label,
        };
        validate_server_url(&url, &label)?;
        Ok(ResolvedServer { url, source, name })
    }
}

impl std::fmt::Display for ResolvedServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.name {
            Some(name) => write!(f, "{} ({}, server '{}')", self.url, self.source, name),
            None => write!(f, "{} ({})", self.url, self.source),
        }
    }
}

impl std::fmt::Display for ServerSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ServerSource::Flag => write!(f, "from --server"),
            ServerSource::Positional => write!(f, "from the URL argument"),
            ServerSource::Remote(name) => write!(f, "from remote '{}'", name),
            ServerSource::Env => write!(f, "from VERSO_SERVER"),
            ServerSource::UserDefault => write!(f, "default_server in {}", USER_CONFIG_DISPLAY),
            ServerSource::Default => write!(f, "built-in default"),
        }
    }
}

/// Reject a remote name that is really a URL (e.g. `--remote http://host`).
/// Without this, the URL is treated as an unknown remote name and server
/// resolution silently falls through to the public default.
fn validate_remote_name(name: &str, label: &str, url_hint: &str) -> Result<()> {
    // Spec §remotes: names MUST match `[a-zA-Z0-9_-]+`. Anything else (`:`,
    // `/`, `.`, spaces, empty) is rejected; URL-looking values get a hint,
    // since they're most likely a server typed in the wrong place.
    let valid = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
    if valid {
        return Ok(());
    }
    let mut msg = format!(
        "invalid remote name '{}' for {}: names may only contain letters, digits, `_` and `-` (e.g. `origin`)",
        name, label
    );
    if name.contains(':') || name.contains('/') || name.contains('.') {
        msg.push_str(&format!("; this looks like a URL, {}", url_hint));
    }
    bail!(msg)
}

/// Whether two server base URLs name the same endpoint. Compares scheme,
/// host (case-insensitive), port (default ports filled in) and path (ignoring
/// a trailing `/`). Falls back to a trailing-slash-insensitive string compare
/// when either value doesn't parse.
pub(crate) fn same_server_url(a: &str, b: &str) -> bool {
    fn key(u: &str) -> Option<(String, String, u16, String)> {
        let url = reqwest::Url::parse(u.trim()).ok()?;
        Some((
            url.scheme().to_string(),
            url.host_str()?.to_ascii_lowercase(),
            url.port_or_known_default()?,
            url.path().trim_end_matches('/').to_string(),
        ))
    }
    match (key(a), key(b)) {
        (Some(ka), Some(kb)) => ka == kb,
        _ => a.trim().trim_end_matches('/') == b.trim().trim_end_matches('/'),
    }
}

/// The server base URL `url` as requests to it are sent, but without a user name
/// and password, and without a `/` at the end. `None` if it can't be parsed.
///
/// Parsed, not cut out of the text, for showing or saving which server gets a
/// secret: that has to be the one that is contacted.
pub(crate) fn url_without_userinfo(url: &str) -> Option<String> {
    let mut url = reqwest::Url::parse(url.trim()).ok()?;
    url.host_str()?;
    url.set_username("").ok()?;
    url.set_password(None).ok()?;
    Some(url.as_str().trim_end_matches('/').to_string())
}

/// Whether others on the network can read what is sent to `url`: it isn't https,
/// and not on this machine.
fn is_exposed(url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(url.trim()) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default();
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let is_local = host == "localhost"
        || host.ends_with(".localhost")
        || (host.parse::<std::net::IpAddr>()).is_ok_and(|ip| ip.to_canonical().is_loopback());
    url.scheme() == "http" && !is_local
}

/// Reject a URL whose server isn't the one it seems to be. For URL parsers, `\`
/// ends the host as `/` does, so `https://a\@b` is on `a`, and they leave out
/// line breaks and tabs. `label` names where the URL came from.
fn reject_misleading_url(url: &str, label: &str) -> Result<()> {
    let what = match (url.contains('\\'), url.contains(char::is_control)) {
        (true, _) => "a backslash",
        (_, true) => "a control character",
        _ => return Ok(()),
    };
    bail!(
        "invalid server URL '{}' for {label}: it contains {what}",
        crate::serve::redact_url_userinfo(url).escape_debug()
    )
}

/// Reject a server URL that is misleading, or has a query string or fragment. The GraphQL
/// endpoint is built as `<server>/graphql`, so `https://host?x=1` would
/// become `https://host?x=1/graphql`. `label` names where the URL came from.
pub(crate) fn validate_server_url(url: &str, label: &str) -> Result<()> {
    reject_misleading_url(url, label)?;
    let what = match (url.contains('?'), url.contains('#')) {
        (true, true) => "a query string and a fragment",
        (true, false) => "a query string",
        (false, true) => "a fragment",
        (false, false) => return Ok(()),
    };
    bail!(
        "invalid server URL '{}' for {}: it contains {}; use a plain base URL such as `https://vso.pub` or `https://host/base`",
        url,
        label,
        what
    )
}

/// Turn `verso share`'s positional URL / `--server` into the explicit server
/// override, validating whichever was given. The positional URL is reduced to
/// a server base URL (any `/d/...` path is stripped).
fn share_server_override(
    url: Option<String>,
    server: Option<String>,
) -> Result<Option<(String, ServerSource)>> {
    match (url, server) {
        (Some(_), Some(_)) => {
            bail!("cannot specify both a positional URL and --server; use one or the other")
        }
        (Some(u), None) => {
            // Users often paste this form from a browser, so say how to fix it.
            validate_server_url(&u, "the URL argument").map_err(|e| {
                if !u.contains(['?', '#']) {
                    return e;
                }
                anyhow::anyhow!(
                    "{}; if you pasted a share link, drop the `?` or `#` and everything after it",
                    e
                )
            })?;
            // A URL is reduced to its server base; anything else is a
            // `[servers]` name, resolved later.
            let v = if u.contains("://") {
                server_url_from_arg(&u)?
            } else {
                u
            };
            Ok(Some((v, ServerSource::Positional)))
        }
        (None, Some(s)) => {
            validate_server_url(&s, "--server")?;
            Ok(Some((s, ServerSource::Flag)))
        }
        (None, None) => Ok(None),
    }
}

/// Hint for `--remote <url>`.
const REMOTE_FLAG_URL_HINT: &str = "to publish to a server URL use `--server <url>`";

/// Resolve the server for `verso share` and report which rule picked it.
/// Order (CLI reference §10): explicit override (`--server` / positional, already
/// resolved) > remote config > `VERSO_SERVER` (`env_server`) > user config
/// `default_server` > built-in default. Empty values are ignored. Values other
/// than the remote's URL may be `[servers]` names; an unknown name is an error.
fn resolve_server_url(
    store: &Store,
    remote_name: &str,
    server_override: Option<ResolvedServer>,
    env_server: Option<&str>,
    load_user: UserConfigLoader,
) -> Result<ResolvedServer> {
    if let Some(s) = server_override {
        return Ok(s);
    }
    // Remote config takes precedence over VERSO_SERVER because the stored doc_id
    // is coupled to the server URL — overriding just the URL would produce a
    // mismatched (URL, doc_id) pair and break push/pull.
    // Read config directly so IO/parse errors surface; only fall through when
    // the remote key is simply absent (i.e. not yet configured).
    let config = store.read_config()?;
    if let Some(remote) = config.remotes.get(remote_name) {
        validate_server_url(&remote.url, &format!("remote '{}'", remote_name))?;
        return Ok(ResolvedServer {
            url: remote.url.clone(),
            source: ServerSource::Remote(remote_name.to_string()),
            name: None,
        });
    }
    if let Some(v) = env_server.map(str::trim).filter(|v| !v.is_empty()) {
        return ResolvedServer::from_value(v, ServerSource::Env, load_user);
    }
    // Reaching the user default is the one path that always reads the file.
    let user = load_user()?;
    if let Some(v) = user
        .default_server
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        return ResolvedServer::from_value_in(v, ServerSource::UserDefault, &user);
    }
    Ok(ResolvedServer {
        url: DEFAULT_SERVER_URL.to_string(),
        source: ServerSource::Default,
        name: None,
    })
}

/// Gate publishing to a default server (the user config's `default_server` or
/// the built-in one). Explicit sources pass through. For a default: `--yes`
/// passes; on a terminal the user is asked (`input` supplies the answer);
/// otherwise it fails so scripts never publish by accident.
fn confirm_default_publish(
    server: &ResolvedServer,
    file_name: &str,
    yes: bool,
    is_tty: bool,
    input: &mut dyn std::io::BufRead,
) -> Result<()> {
    if !server.source.is_default() || yes {
        return Ok(());
    }
    if !is_tty {
        bail!(
            "no server given; refusing to publish {} to the default server {} without confirmation. \
             Pass --yes to publish there, or choose a server with --server <url|name>",
            file_name,
            server
        );
    }
    if server.source == ServerSource::Default {
        eprint!("Publish {} publicly to {}? [y/N] ", file_name, server.url);
    } else {
        eprint!("Publish {} to {}? [y/N] ", file_name, server);
    }
    std::io::Write::flush(&mut std::io::stderr()).ok();
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        bail!("share cancelled; nothing was uploaded");
    }
    Ok(())
}

/// Collect revisions reachable from `head`, stopping at `stop_at` (revisions the
/// remote already has). If `stop_at` is None, collects the entire DAG.
fn collect_revision_objects(
    store: &Store,
    head: &str,
    stop_at: Option<&str>,
) -> Result<Vec<serde_json::Value>> {
    use std::collections::VecDeque;

    // If there's a known remote head, collect its ancestor set so we can skip them.
    let skip: HashSet<String> = if let Some(remote_head) = stop_at {
        collect_revision_ids(store, remote_head)
            .unwrap_or_default()
            .into_iter()
            .collect()
    } else {
        HashSet::new()
    };

    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    let mut objects = Vec::new();

    queue.push_back(head.to_string());
    while let Some(rev_id) = queue.pop_front() {
        if !visited.insert(rev_id.clone()) {
            continue;
        }
        if skip.contains(&rev_id) {
            continue;
        }
        let rev = store.read_revision(&rev_id)?;
        rev.validate_parents()
            .with_context(|| {
                format!("cannot push revision {}: the revision's parent list is malformed (legacy data), so it cannot be shared until that history is rewritten", rev_id)
            })?;
        let content = store.read_object(&rev.content_hash)?;
        let content_b64 =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &content);

        objects.push(serde_json::json!({
            "revisionData": rev.to_storage_format(),
            "contentBlob": content_b64,
        }));

        for parent in &rev.parents {
            queue.push_back(parent.clone());
        }
    }

    Ok(objects)
}

/// Collect revision IDs reachable from head.
fn collect_revision_ids(store: &Store, head: &str) -> Result<Vec<String>> {
    use std::collections::VecDeque;

    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    let mut ids = Vec::new();

    queue.push_back(head.to_string());
    while let Some(rev_id) = queue.pop_front() {
        if !visited.insert(rev_id.clone()) {
            continue;
        }
        if let Ok(rev) = store.read_revision(&rev_id) {
            ids.push(rev_id);
            for parent in &rev.parents {
                queue.push_back(parent.clone());
            }
        }
    }
    Ok(ids)
}

use base64::Engine as _;

/// Whether `agent` may be in a contributor record. One that may not counts as
/// absent (protocol §4.5).
pub(crate) fn is_valid_agent(agent: &str) -> bool {
    objects::validate_agent_name(agent).is_ok()
}

/// The contributor records to send to a server: all but those for reserved
/// identities (spec §5.5), and without any malformed `agent` (spec §5.1.2).
/// Neither should be in the store, but a merged copy or a lenient server can
/// bring one, and a server may reject the whole request for it (protocol §4.5).
pub(crate) fn contributors_to_send(store: &Store) -> Result<Vec<Contributor>> {
    let mut contributors = store.read_contributors()?;
    contributors.retain(|c| !is_reserved_contributor(&c.id));
    for c in &mut contributors {
        c.agent = c.agent.take().filter(|a| is_valid_agent(a));
    }
    Ok(contributors)
}

/// Collect the asset blobs the server needs for `objects` (revision objects
/// as built by `collect_revision_objects`): one `AssetBlobInput` payload
/// (`hash`, `size`, base64 `content`) per distinct hash their asset lists
/// reference, read from `asset-blobs/<hash>`. The server deduplicates by hash
/// and rejects a revision whose blob it neither receives nor already holds
/// (protocol §5.5). With `require_local` (a new share, where the server holds
/// nothing) a blob missing locally is an error. Without it (a push) the blob
/// is skipped. `exclude` holds hashes the remote already has (referenced by
/// the ancestry of its head), which are not re-sent. The server names any hash it
/// truly lacks.
fn collect_asset_blobs(
    store: &Store,
    objects: &[serde_json::Value],
    require_local: bool,
    exclude: &std::collections::HashSet<String>,
) -> Result<Vec<serde_json::Value>> {
    let mut seen = std::collections::BTreeSet::new();
    let mut blobs = Vec::new();
    for obj in objects {
        let data = obj
            .get("revisionData")
            .and_then(|v| v.as_str())
            .context("revision object missing 'revisionData'")?;
        let rev = verso_core::objects::Revision::from_storage_format(data)
            .context("invalid revision object")?;
        for entry in &rev.assets {
            if exclude.contains(&entry.hash) || !seen.insert(entry.hash.clone()) {
                continue;
            }
            if !store.asset_blob_exists(&entry.hash) {
                if !require_local {
                    continue;
                }
                bail!(
                    "asset blob not found for '{}' (hash: {}); restore it before pushing",
                    printable(&entry.path),
                    entry.hash
                );
            }
            let blob = store
                .read_asset_blob(&entry.hash)
                .with_context(|| format!("failed to read asset blob {}", entry.hash))?;
            // A damaged blob would be stored on the server under a hash it
            // doesn't have. The server checks too; this names the file.
            if objects::compute_asset_hash(&blob).0 != entry.hash {
                bail!(
                    "asset blob for '{}' does not match its hash {}; restore it before pushing",
                    printable(&entry.path),
                    entry.hash
                );
            }
            blobs.push(serde_json::json!({
                "hash": entry.hash,
                "size": blob.len() as i64,
                "content": base64::engine::general_purpose::STANDARD.encode(&blob),
            }));
        }
    }
    Ok(blobs)
}

// ---------------------------------------------------------------------------
// verso share
// ---------------------------------------------------------------------------

async fn cmd_share(
    file: PathBuf,
    server: Option<(String, ServerSource)>,
    remote_name: &str,
    yes: bool,
    owner_key: bool,
    quiet: bool,
) -> Result<()> {
    use std::io::IsTerminal;
    let env_server = std::env::var("VERSO_SERVER").ok();
    let stdin = std::io::stdin();
    // The prompt goes to stderr, so both must be a terminal for the user to
    // see it and answer.
    let is_tty = stdin.is_terminal() && std::io::stderr().is_terminal();
    let opts = ShareOpts {
        server,
        user_config: &load_user_config,
        remote_name,
        yes,
        owner_key,
        env_server: env_server.as_deref(),
        is_tty,
        quiet,
    };
    cmd_share_inner(file.clone(), opts, &mut stdin.lock()).await?;
    if !quiet && index::is_path_excluded(&file).unwrap_or(false) {
        eprintln!(
            "note: this document is excluded from background sync, so later commits aren't pushed \
             by themselves\n  hint: to allow it, run `{}`",
            verso_command(
                &["daemon", "include"],
                &[&file.to_string_lossy()],
                cfg!(windows)
            )
        );
    }
    if !quiet {
        crate::daemon::note_if_archived(&file);
    }
    Ok(())
}

/// Inputs to `cmd_share_inner`. Environment and terminal state are passed in
/// so tests don't depend on (or race over) process-wide state.
struct ShareOpts<'a> {
    /// `--server` or positional value (URL or `[servers]` name) and its source.
    server: Option<(String, ServerSource)>,
    user_config: UserConfigLoader<'a>,
    remote_name: &'a str,
    yes: bool,
    /// Whether to share with an owner key, if the server has them.
    owner_key: bool,
    env_server: Option<&'a str>,
    is_tty: bool,
    quiet: bool,
}

/// Core share logic. Environment and terminal state come in through `opts`
/// so tests can drive it without mutating process-wide state.
async fn cmd_share_inner(
    file: PathBuf,
    opts: ShareOpts<'_>,
    input: &mut dyn std::io::BufRead,
) -> Result<()> {
    let ShareOpts {
        server,
        user_config,
        remote_name,
        yes,
        owner_key,
        env_server,
        is_tty,
        quiet,
    } = opts;
    let store = Store::open_for_file(&file)?;

    let head = store
        .read_head()?
        .context("no HEAD revision (run `verso new` first)")?;

    // Resolve a `[servers]` name up front so an unknown name fails before
    // anything else, and the shared-remote check compares URLs.
    let server = server
        .map(|(v, source)| ResolvedServer::from_value(&v, source, user_config))
        .transpose()?;

    // If a remote with a doc_id already exists, push to it instead.
    if let Ok(remote) = read_remote(&store, remote_name) {
        if !remote.doc_id.is_empty() {
            if let Some(explicit) = &server {
                if !same_server_url(&explicit.url, &remote.url) {
                    bail!(
                        "remote '{}' is already shared on {}; refusing to ignore the requested server {}. \
                         Use `verso push` to update it, or `--remote <new-name>` to share to another server",
                        remote_name,
                        remote.url,
                        explicit.url
                    );
                }
            }
            if !quiet {
                eprintln!(
                    "Server: {} ({})",
                    remote.url,
                    ServerSource::Remote(remote_name.to_string())
                );
            }
            cmd_server_push(file, Some(remote_name.to_string()), quiet).await?;
            note_shared(&remote.url, &remote.doc_id);
            return Ok(());
        }
    }

    let resolved = resolve_server_url(&store, remote_name, server, env_server, user_config)?;
    let file_name = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| format!("{}.md", store.stem));
    if !quiet {
        show_author_before_share(&store, &file);
    }
    confirm_default_publish(&resolved, &file_name, yes, is_tty, input)?;
    if !quiet {
        eprintln!("Server: {}", resolved);
    }
    let server_url = resolved.url;
    let graphql_url = graphql_url(&server_url);

    let name = file.file_name().unwrap_or_default().to_string_lossy();
    let key = prepare_owner_key(&store, &server_url, &head, &name, owner_key).await?;
    if let ShareKey::Used(key, doc_id) = key {
        if !quiet {
            eprintln!(
                "note: an earlier `verso share` had created the document, but the server's \
                 answer never arrived. Using that document"
            );
        }
        save_shared(&store, remote_name, &server_url, &doc_id, Some(&key))?;
        return cmd_server_push(file, Some(remote_name.to_string()), quiet).await;
    }
    let key = match key {
        ShareKey::New(key) => Some(key),
        _ => None,
    };

    // Collect all revisions (new doc, so no stop_at)
    let objects = collect_revision_objects(&store, &head, None)?;

    // Collect comments and suggestions separately
    let all_objects = store.read_comments()?;
    let (suggestions, comments): (Vec<_>, Vec<_>) = all_objects
        .into_iter()
        .partition(|v| v.get("type").and_then(|t| t.as_str()) == Some("suggestion"));

    let assets = collect_asset_blobs(&store, &objects, true, &Default::default())?;
    let contributors = contributors_to_send(&store)?;

    let mut input = serde_json::json!({
        "initialHead": head,
        "objects": objects,
        "comments": comments,
        "suggestions": suggestions,
        "assetBlobs": assets,
        "contributors": contributors,
    });
    if let Some(key) = &key {
        input["ownerKey"] = key.expose().into();
    }
    let variables = serde_json::json!({ "input": input });

    let answer = graphql_post(&graphql_url, remote_api::CREATE_DOCUMENT, variables).await;
    let created = answer.and_then(|data| {
        let result = data
            .get("createDocument")
            .context("missing createDocument in response")?;
        let id = result.get("id").and_then(|v| v.as_str());
        let id = id.context("missing id in response")?.to_string();
        Ok((result.clone(), id))
    });
    let (result, doc_id) = created
        .map_err(|e| match is_surely_not_created(&e) {
            true => e,
            false => maybe_created_hint(e, &file, remote_name, key.is_some()),
        })
        .map_err(|e| match e.downcast_ref::<OwnerKeyRefused>() {
            Some(refused) if refused.code == ErrorCode::OwnerKeyInUse => anyhow::anyhow!(
                "an earlier `verso share` of this document has just arrived at the server; \
                 run it again to use that document"
            ),
            _ => redirected_share_hint(e),
        })?;
    let (result, doc_id) = (&result, doc_id.as_str());
    validate_doc_id(doc_id).with_context(|| {
        format!(
            "{server_url} created the document, but with an ID that can't be used; {}",
            match key {
                Some(_) =>
                    "`verso share` would only find it again, except with --no-owner-key, \
                            which creates another copy there",
                None => "running `verso share` again would create another copy there",
            }
        )
    })?;

    save_shared(&store, remote_name, &server_url, doc_id, key.as_ref())?;

    let stem = file.file_stem().and_then(|s| s.to_str());
    let url = share_url(&server_url, doc_id, stem);
    // Only now: the document exists, and without the remote, sharing again
    // would create another.
    check_returned_head(result, &head, &file, remote_name).with_context(|| {
        format!(
            "{} was created and saved as remote '{remote_name}', but may be incomplete",
            printable(&url)
        )
    })?;

    if key.is_none() && owner_key {
        // Also with `--quiet`: what the user would expect isn't so.
        eprintln!(
            "warning: this server doesn't have owner keys, so `verso unshare` can't delete the \
             document from it"
        );
    }
    if !quiet {
        print!("{}", format_first_share_result(&url, &file, remote_name));
        if key.is_some() {
            let unshare = unshare_command(&file, remote_name);
            let unshare = unshare.unwrap_or_else(|| "verso unshare".to_string());
            eprintln!(
                "note: you can delete it from the server with `{unshare}`. The key for that is in \
                 {}; nobody can recover it if you lose it",
                owner_keys::display_path()
            );
        }
    }
    Ok(())
}

/// Whether `createDocument` failed with `e` before the server can have stored
/// the document: it couldn't be reached, or clearly refused the request.
fn is_surely_not_created(e: &anyhow::Error) -> bool {
    let is_refused = |e: &ServerError| !e.messages.is_empty() && !e.is_at_a_path;
    e.is::<OwnerKeyRefused>()
        || e.is::<LimitReached>()
        || e.is::<Redirected>()
        || e.downcast_ref().is_some_and(is_refused)
        || (e.downcast_ref::<reqwest::Error>()).is_some_and(|e| e.is_connect() || e.is_builder())
}

/// Say that `file` may have been shared although the reply was lost. The user
/// doesn't know its link, but the owner key finds it. Without one, nothing does.
fn maybe_created_hint(
    e: anyhow::Error,
    file: &Path,
    remote_name: &str,
    has_key: bool,
) -> anyhow::Error {
    let what = "the document may be on the server all the same, where whoever has its link can \
                read it";
    if !has_key {
        return anyhow::anyhow!(
            "{e:#}\n  hint: {what}. It has no owner key, so verso can neither find its link nor \
             delete it, and sharing again makes another document"
        );
    }
    // The remote has no document, so this only shows the link.
    let unshare = unshare_command(file, remote_name);
    let unshare = unshare.map(|command| format!(", or `{command}` to see how to delete it"));
    let unshare = unshare.unwrap_or_default();
    anyhow::anyhow!(
        "{e:#}\n  hint: {what}. Run the same `verso share` again to find it and get its \
         link{unshare}. Do that before you move the file"
    )
}

/// The command that deletes what `file` is shared as with the remote `remote_name`.
/// `None` if they have characters that a terminal acts on: these can neither be
/// shown as they are, nor changed.
fn unshare_command(file: &Path, remote_name: &str) -> Option<String> {
    let file = file.to_string_lossy();
    if [&file, remote_name]
        .iter()
        .any(|text| text.contains(crate::terminal::is_control))
    {
        return None;
    }
    let remote = format!("--remote={}", quote_for_shell(remote_name, cfg!(windows)));
    let words = ["unshare", &remote];
    let count = if remote_name == "origin" { 1 } else { 2 };
    Some(verso_command(&words[..count], &[&file], cfg!(windows)))
}

/// The owner key for a document that is about to be created on a server.
enum ShareKey {
    /// The server doesn't have owner keys, or the user doesn't want one.
    None,
    /// Saved already.
    New(OwnerKey),
    /// The document exists: its ID is all that was missing.
    Used(OwnerKey, String),
}

/// Find or make the owner key to share the file `name`, whose HEAD is `head`, on
/// the server `url` with, and save it. Without `is_wanted`, only looks whether an
/// earlier `verso share` had arrived.
async fn prepare_owner_key(
    store: &Store,
    url: &str,
    head: &str,
    name: &str,
    is_wanted: bool,
) -> Result<ShareKey> {
    // Also adds a document that isn't in the index yet.
    let copy = index::register(&[(store.working_copy_path(), store.stem.clone())]);
    let local_id = copy.ok().and_then(|mut e| e.pop()).map(|e| e.local_id);
    let copy = owner_keys::Copy {
        store,
        name,
        local_id: local_id.as_deref(),
    };
    let earlier = find_earlier_share(&copy, url, head, is_wanted).await;
    if !is_wanted {
        return Ok(match earlier {
            Ok(Some(ShareKey::Used(key, doc_id))) => ShareKey::Used(key, doc_id),
            Ok(_) => ShareKey::None,
            Err(e) => {
                eprintln!(
                    "warning: could not find out whether an earlier `verso share` had created the \
                     document: {e:#}\n  If it had, this makes another copy on the server"
                );
                ShareKey::None
            }
        });
    }
    let hint = "nothing was shared\n  hint: to share all the same, with no way to delete the \
                document from the server later, pass --no-owner-key";
    let earlier = earlier.map_err(redirected_share_hint);
    match earlier.map_err(|e| anyhow::anyhow!("{e:#}; {hint}"))? {
        None => Ok(ShareKey::None),
        Some(ShareKey::None) => {
            let key = owner_keys::create(url, head, &copy).map_err(|e| {
                anyhow::anyhow!("could not save the document's owner key: {e:#}; {hint}")
            })?;
            Ok(ShareKey::New(key))
        }
        Some(found) => Ok(found),
    }
}

/// Look for a key that was sent before without an answer, so that the document
/// isn't created twice (protocol §3.6). Only one for this very `copy`: another
/// with the same history must not be linked to its document, and pushed there.
/// `ShareKey::New` is one that no document has. `None` if the server doesn't have
/// owner keys, which it is asked if there is a key to send, or if `is_wanted` says
/// that there will be.
async fn find_earlier_share(
    copy: &owner_keys::Copy<'_>,
    url: &str,
    head: &str,
    is_wanted: bool,
) -> Result<Option<ShareKey>> {
    let (mut earlier, mut of_others) = (Vec::new(), Vec::new());
    for sent in owner_keys::unmatched(url)? {
        if has_shared_revision(copy.store, &sent, head)? {
            match copy.is_of(&sent) {
                true => earlier.push(sent.key),
                false => of_others.push(sent.key),
            }
        }
    }
    if earlier.is_empty() && of_others.is_empty() && !is_wanted {
        return Ok(Some(ShareKey::None));
    }
    let graphql_url = graphql_url(url);
    if !owner_keys::is_supported(&graphql_url).await? {
        return Ok(None);
    }
    let mut found = ShareKey::None;
    for key in earlier {
        match owner_keys::document_of(&graphql_url, &key).await {
            Ok(Some(doc_id)) => return Ok(Some(ShareKey::Used(key, doc_id))),
            Ok(None) => found = ShareKey::New(key),
            Err(e) if e.is::<DocumentDeleted>() => {
                eprintln!(
                    "note: an earlier `verso share` had created the document, but it was deleted \
                     from the server since. This shares it as a new document"
                );
                owner_keys::note_deleted(&key)?;
            }
            Err(e) => return Err(e.context("could not ask the server about an earlier share")),
        }
    }
    for key in of_others {
        if let Some(note) = share_of_another_copy(url, &key).await {
            eprintln!("note: {note}\n  This makes a new document there");
        }
    }
    Ok(Some(found))
}

/// Whether the history of `head` has the revision that was shared with `sent`.
pub(crate) fn has_shared_revision(store: &Store, sent: &Saved, head: &str) -> Result<bool> {
    let initial_head = sent.initial_head.as_deref();
    initial_head.map_or(Ok(false), |initial| is_ancestor(store, initial, head))
}

/// Where the document is that another copy was shared as with `key`, whose reply
/// was lost, and how to delete it: only the key can still tell. `None` if there is
/// none. The key's entry stays without the ID, or that copy, if it still exists,
/// wouldn't find its document. Only for a server with owner keys.
pub(crate) async fn share_of_another_copy(url: &str, key: &OwnerKey) -> Option<String> {
    let what = "another copy of this document, or this one before it was moved or restored, was \
                shared without an answer from the server";
    match owner_keys::document_of(&graphql_url(url), key).await {
        Ok(Some(doc_id)) => {
            let link = share_url(
                &url_without_userinfo(url).unwrap_or_default(),
                &doc_id,
                None,
            );
            let unshare = verso_command(&["unshare"], &[&link], cfg!(windows));
            let text = format!("{what}. It is at {link}\n  To delete that one, run `{unshare}`");
            Some(text)
        }
        Ok(None) => None,
        Err(e) if e.is::<DocumentDeleted>() => None,
        Err(e) => Some(format!("{what}. Could not find out where it is: {e:#}")),
    }
}

/// Record that `store` is now shared as the document `doc_id` on the server
/// `url`, and that `key` is the document's.
fn save_shared(
    store: &Store,
    remote_name: &str,
    url: &str,
    doc_id: &str,
    key: Option<&OwnerKey>,
) -> Result<()> {
    // First: until the key has the document's ID, sharing again finds the
    // document by the key.
    write_remote(
        store,
        remote_name,
        &verso_core::store::RemoteConfig {
            url: url.to_string(),
            doc_id: doc_id.to_string(),
            ..Default::default()
        },
    )?;
    if let Some(Err(e)) = key.map(|key| owner_keys::set_document(key, doc_id)) {
        eprintln!(
            "warning: could not save which document the owner key is for: {e:#}\n  The key itself \
             is saved, and `verso unshare` will ask the server for the document"
        );
    }
    index::upsert(
        &store.working_copy_path(),
        &store.stem,
        Some(doc_id),
        Some(url),
    );
    note_shared(url, doc_id);
    Ok(())
}

/// Check the `head` in `result`, the server's answer to a `push` or
/// `createDocument` that sent `sent` as the head. If it is another one or
/// missing, the server may not have stored what it was sent (protocol §3.2).
fn check_returned_head(
    result: &serde_json::Value,
    sent: &str,
    file: &Path,
    remote_name: &str,
) -> Result<()> {
    let head = result.get("head").and_then(|v| v.as_str()).unwrap_or("");
    if head == sent {
        return Ok(());
    }
    let returned = if head.is_empty() {
        "no head".to_string()
    } else {
        format!("head {}", printable(head))
    };
    let push = verso_command(
        &["push"],
        &file_and_remote(&file.display().to_string(), remote_name),
        cfg!(windows),
    );
    bail!(
        "the server returned {returned} instead of {sent}, the revision sent, so it may not have \
         stored the changes\n  hint: to see what the server has, run `{}`; if it lacks your revision, \
         run `{push}`",
        pull_hint(file, remote_name, cfg!(windows))
    )
}

/// Say who the user is in this document, before it is first uploaded.
fn show_author_before_share(store: &Store, file: &Path) {
    // Without an author, sharing works all the same.
    if let Ok(next) = ops::next_author(store, current_agent()) {
        show_notices(next.warning.as_slice(), false);
        eprintln!(
            "Next commit as: {} (from {})",
            printable(&next.display),
            author_source(file, &next.source)
        );
    }
    eprintln!(
        "note: anyone with the link can see the names and emails of the document's contributors"
    );
}

/// Whoever shares a document wants it kept up to date there.
fn note_shared(url: &str, doc_id: &str) {
    if let Err(e) = consent::note_shared(url, doc_id) {
        eprintln!("warning: the daemon may not upload this document's changes by itself: {e:#}");
    }
}

fn format_first_share_result(url: &str, file: &Path, remote: &str) -> String {
    format!(
        "{}\nPull comments back with: {}\n",
        url,
        pull_hint(file, remote, cfg!(windows))
    )
}

/// The `verso pull` command that fetches from `remote` into `file`, quoted so
/// it pastes into the user's shell: POSIX `sh` quoting on Unix, PowerShell
/// (the default Windows shell) quoting on Windows. The remote is omitted when
/// it is `origin`, `pull`'s default.
fn pull_hint(file: &Path, remote: &str, windows: bool) -> String {
    let file = file.display().to_string();
    verso_command(&["pull"], &file_and_remote(&file, remote), windows)
}

/// A `verso <subcommand> <args>` line to print for the user to run. Each
/// argument is quoted for the platform's shell (`quote_for_shell`), and `--`
/// goes before the arguments when any starts with `-`, which clap would
/// otherwise read as an option.
pub(crate) fn verso_command(subcommand: &[&str], args: &[&str], windows: bool) -> String {
    let mut cmd = String::from("verso");
    for word in subcommand {
        cmd.push(' ');
        cmd.push_str(word);
    }
    if args.iter().any(|a| a.starts_with('-')) {
        cmd.push_str(" --");
    }
    for arg in args {
        cmd.push(' ');
        cmd.push_str(&quote_for_shell(arg, windows));
    }
    cmd
}

/// The `<file> [<remote>]` arguments of a printed `pull`/`push`; the remote
/// is left out when it is the default `origin`.
pub(crate) fn file_and_remote<'a>(file: &'a str, remote: &'a str) -> Vec<&'a str> {
    if remote == "origin" {
        vec![file]
    } else {
        vec![file, remote]
    }
}

/// Quote `arg` as one word for POSIX `sh` (via `shell_quote`) or, with
/// `windows`, PowerShell. PowerShell also takes a single-quoted string
/// literally, but writes an embedded `'` as `''`, where curly single quotes count
/// as `'` too. It reads a bare leading `@` as splatting, so those arguments are
/// quoted too.
pub(crate) fn quote_for_shell(arg: &str, windows: bool) -> String {
    let quoted = shell_quote(arg);
    if windows && (quoted.starts_with('\'') || arg.starts_with('@')) {
        let mut text = String::new();
        for c in arg.chars() {
            text.push(c);
            if matches!(c, '\'' | '\u{2018}'..='\u{201b}') {
                text.push(c);
            }
        }
        format!("'{text}'")
    } else {
        quoted
    }
}

// ---------------------------------------------------------------------------
// verso push (server)
// ---------------------------------------------------------------------------

/// Result of pushing a document to a remote server.
#[derive(Debug)]
pub(crate) struct PushToRemoteResult {
    /// The share URL for the document on the remote server.
    pub url: String,
    /// Whether revisions were actually sent (false = already up to date).
    pub already_up_to_date: bool,
    /// The server's head revision ID after the operation.
    pub server_head: String,
}

/// Push the document to the named remote and return the share URL.
/// Returns successfully even when already up to date.
/// Run synchronous lock-taking store work without stalling a multi-thread
/// Tokio worker.
pub(crate) fn run_blocking_sync<F, R>(f: F) -> R
where
    F: FnOnce() -> R,
{
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

pub(crate) async fn push_to_remote(store: &Store, remote_name: &str) -> Result<PushToRemoteResult> {
    let remote = run_blocking_sync(|| read_remote(store, remote_name))?;
    validate_server_url(&remote.url, &format!("remote '{}'", remote_name))?;
    let doc_id = &remote.doc_id;
    if doc_id.is_empty() {
        return Err(push_missing_doc_id_error(store, remote_name, &remote.url).into());
    }

    let server_head = query_server_head(&remote.url, doc_id).await?;
    push_from_server_head(store, remote_name, &remote, server_head, false, || Ok(())).await
}

/// [`push_to_remote`], given the remote named `remote_name` and the server's
/// HEAD as last seen. Sends every committed revision the server's history
/// lacks, the asset blobs they need, all contributors, comments and
/// suggestions. Never reads the working copy.
/// Without `always`, skips sending when there are no revisions, blobs,
/// comments or suggestions to send ([`push_is_up_to_date`], which doesn't
/// look at contributors); a caller that has compared the remote's records
/// passes `always`. Sends nothing if `may_push` fails, which is called under
/// the store's lock, just before reading what to send.
///
/// Fails if the server doesn't return the HEAD it was sent.
///
/// If this fails, the server may still have stored the whole push, as when
/// only the answer was lost (protocol §3.2). Ask for its HEAD again before
/// another push.
pub(crate) async fn push_from_server_head(
    store: &Store,
    remote_name: &str,
    remote: &verso_core::store::RemoteConfig,
    server_head: Option<String>,
    always: bool,
    may_push: impl FnOnce() -> Result<()>,
) -> Result<PushToRemoteResult> {
    let doc_id = &remote.doc_id;

    // Collect the push snapshot under a single store lock, then release it
    // before performing the push HTTP request.
    let (head, objects, comments, suggestions, assets, contributors) =
        run_blocking_sync(|| -> Result<_> {
            let _guard = store.read_lock()?;
            may_push()?;
            let head = store.read_head()?.context("no HEAD revision")?;
            let objects = collect_revision_objects(store, &head, server_head.as_deref())?;

            let all_objects = store.read_comments()?;
            let (suggestions, comments): (Vec<_>, Vec<_>) = all_objects
                .into_iter()
                .partition(|v| v.get("type").and_then(|t| t.as_str()) == Some("suggestion"));
            // Blobs the remote already holds (referenced by its head's ancestry that
            // we have locally) aren't re-sent: every revision carries its full asset
            // list, so without this each push would re-upload unchanged images.
            let mut remote_known = std::collections::HashSet::new();
            if let Some(sh) = server_head.as_deref() {
                for id in collect_revision_ids(store, sh)? {
                    if let Ok(rev) = store.read_revision(&id) {
                        remote_known.extend(rev.assets.into_iter().map(|a| a.hash));
                    }
                }
            }
            let assets = collect_asset_blobs(store, &objects, false, &remote_known)?;
            let contributors = contributors_to_send(store)?;
            Ok((head, objects, comments, suggestions, assets, contributors))
        })?;

    if !always
        && push_is_up_to_date(
            &objects,
            server_head.as_deref(),
            &head,
            &comments,
            &suggestions,
            &assets,
        )
    {
        return Ok(PushToRemoteResult {
            url: share_url(&remote.url, doc_id, Some(store.stem.as_str())),
            already_up_to_date: true,
            server_head: server_head.unwrap_or_default(),
        });
    }

    let filename = format!("{}.md", store.stem);
    let variables = serde_json::json!({
        "id": doc_id,
        "input": {
            "newHead": head,
            "objects": objects,
            "comments": comments,
            "suggestions": suggestions,
            "assetBlobs": assets,
            "filename": filename,
            "contributors": contributors,
        }
    });

    let data = document_post(&remote.url, doc_id, remote_api::PUSH, variables).await?;
    let result = data.get("push").context("missing push in response")?;
    check_returned_head(
        result,
        &head,
        Path::new(&display_doc_path(store)),
        remote_name,
    )?;

    Ok(PushToRemoteResult {
        url: share_url(&remote.url, doc_id, Some(store.stem.as_str())),
        already_up_to_date: false,
        server_head: head,
    })
}

/// A push the server rejected as not a fast-forward means someone else pushed
/// first. Replace the bare server message with the recovery steps, ending with
/// the guide pointer.
///
/// Applied in `cmd_server_push` rather than `push_to_remote`, which
/// `verso serve` also calls: its Share button reports errors to
/// the browser, where CLI recovery steps don't fit. The one-line
/// `see: verso guide remotes` on the missing-remote and missing-doc_id errors
/// (`read_remote`, `push_to_remote`, `pull_from_remote_inner`) is the
/// exception: it can reach the UI, but only for a misconfigured remote, and
/// the line is harmless there. So are the commands in the error for a faulty
/// server (`check_returned_head`), which background sync logs too.
fn push_rejection_hint(
    e: anyhow::Error,
    file: &Path,
    remote: &str,
    windows: bool,
) -> anyhow::Error {
    if !e.is::<NotFastForward>() {
        return deleted_hint(e, file, remote);
    }
    let msg = format!("{e:#}");
    let file = file.display().to_string();
    let pull = verso_command(&["pull"], &file_and_remote(&file, remote), windows);
    // `<remote-rev>` is a placeholder for the user to fill in, so it stays
    // unquoted after the (quoted) file.
    let merge = format!(
        "{} <remote-rev>",
        verso_command(&["merge"], &[&file], windows)
    );
    let push = verso_command(&["push"], &file_and_remote(&file, remote), windows);
    // The local document may only be behind (e.g. a comment pushed from a
    // stale copy), in which case pull fast-forwards and no merge is needed.
    anyhow::anyhow!(
        "push rejected: {msg}\n  \
         the server has revisions you don't; commit any edits, then recover with:\n    \
         {pull}\n  \
         if pull reports Diverged, merge the remote revision it names:\n    \
         {merge}\n  \
         then push again:\n    \
         {push}\n{}",
        crate::guide::hint("merge")
    )
}

pub(crate) async fn query_server_head(url: &str, doc_id: &str) -> Result<Option<String>> {
    let variables = serde_json::json!({ "id": doc_id });
    let data = document_post(url, doc_id, remote_api::GET_DOCUMENT, variables).await?;
    Ok(data
        .get("document")
        .and_then(|d| d.get("head"))
        .and_then(|h| h.as_str())
        .map(|s| s.to_string()))
}

/// Returns true when there is nothing new to push: no revision objects, the
/// server already has the local head, and there are no local comments,
/// suggestions, or assets. Extracted for unit testing of the early-return condition.
fn push_is_up_to_date(
    objects: &[serde_json::Value],
    server_head: Option<&str>,
    local_head: &str,
    comments: &[serde_json::Value],
    suggestions: &[serde_json::Value],
    assets: &[serde_json::Value],
) -> bool {
    objects.is_empty()
        && server_head == Some(local_head)
        && comments.is_empty()
        && suggestions.is_empty()
        && assets.is_empty()
}

async fn cmd_server_push(file: PathBuf, remote_or_url: Option<String>, quiet: bool) -> Result<()> {
    let store = Store::open_for_file(&file)?;

    let remote_name = if let Some(ref r) = remote_or_url {
        if is_verso_url(r) {
            // URL mode: parse server + doc_id and configure the local remote.
            let (server_url, doc_id, _slug) = parse_verso_url(r)?;
            let name = ensure_remote_for_doc(&store, &server_url, &doc_id)?;
            let result = push_to_remote(&store, &name)
                .await
                .map_err(|e| push_rejection_hint(e, &file, &name, cfg!(windows)))?;
            index::upsert(
                &store.root.join(format!("{}.md", store.stem)),
                &store.stem,
                Some(&doc_id),
                Some(&server_url),
            );
            if !quiet {
                if result.already_up_to_date {
                    println!("Already up to date.");
                } else {
                    println!(
                        "Pushed to {} (head: {})",
                        name,
                        abbreviate(&result.server_head)
                    );
                    println!("URL: {}", result.url);
                }
            }
            return Ok(());
        }
        r.as_str()
    } else {
        "origin"
    };

    let result = push_to_remote(&store, remote_name)
        .await
        .map_err(|e| push_rejection_hint(e, &file, remote_name, cfg!(windows)))?;
    if let Ok(remote) = read_remote(&store, remote_name) {
        index::upsert(
            &store.root.join(format!("{}.md", store.stem)),
            &store.stem,
            Some(&remote.doc_id),
            Some(&remote.url),
        );
    }
    if !quiet {
        print!("{}", format_push_result(&result));
    }
    Ok(())
}

fn format_push_result(result: &PushToRemoteResult) -> String {
    format!("{}\n", result.url)
}

// ---------------------------------------------------------------------------
// verso pull (server)
// ---------------------------------------------------------------------------

/// Outcome of a pull_from_remote call.
#[derive(Debug, Clone)]
pub(crate) enum PullOutcome {
    UpToDate { head: String },
    FastForwarded { from: String, to: String },
    LocalAhead,
    Diverged { local: String, remote: String },
}

/// Pull revisions, comments, and suggestions from a remote server and update
/// the local store. Performs fast-forward if possible; otherwise reports
/// divergence without modifying the working copy or HEAD.
///
/// Also downloads every asset blob the server holds into `asset-blobs/`.
#[cfg(test)]
pub(crate) async fn pull_from_remote(store: &Store, remote_name: &str) -> Result<PullOutcome> {
    pull_from_remote_scoped(store, remote_name, &AssetsMode::All).await
}

/// `pull_from_remote` downloading only the asset blobs `scope` selects
/// (sent as `assetsScope`, §23.5). Blobs already cached are not re-sent.
pub(crate) async fn pull_from_remote_scoped(
    store: &Store,
    remote_name: &str,
    scope: &AssetsMode,
) -> Result<PullOutcome> {
    pull_from_remote_inner(store, remote_name, scope).await
}

/// Most blobs asked for in one batch of a pull (about 70 KB of hashes).
const MAX_BATCH_HASHES: usize = 1000;

/// Split `assets` (hash -> size) into groups whose base64-encoded sizes add up
/// to at most `limit`, largest blobs first. A blob over the limit on its own
/// gets its own group, ahead of the ones that fit, so a pull that can't
/// succeed fails before downloading anything. Groups are also capped at
/// `MAX_BATCH_HASHES`, which bounds the size of the request that names them.
fn batch_assets(
    assets: &std::collections::BTreeMap<String, u64>,
    limit: u64,
) -> std::collections::VecDeque<Vec<String>> {
    let mut by_size: Vec<(&String, u64)> = assets.iter().map(|(h, n)| (h, *n)).collect();
    by_size.sort_by_key(|(_, size)| std::cmp::Reverse(*size));
    let mut batches: std::collections::VecDeque<Vec<String>> = Default::default();
    let mut used = 0u64;
    for (hash, size) in by_size {
        let encoded = size.div_ceil(3).saturating_mul(4);
        match batches.back_mut() {
            Some(batch)
                if batch.len() < MAX_BATCH_HASHES && used.saturating_add(encoded) <= limit =>
            {
                batch.push(hash.clone());
                used = used.saturating_add(encoded);
            }
            _ => {
                batches.push_back(vec![hash.clone()]);
                used = encoded;
            }
        }
    }
    batches
}

/// Redo a pull the server refused as too large: fetch everything but the
/// blobs, then name the blobs `scope` selects in batches of at most `limit`
/// encoded bytes (`wantAssetHashes`, protocol §5.2). Returns the pull result
/// without `assetBlobs`: revisions and blobs are saved to `store` as they
/// arrive, so an interrupted pull resumes where it stopped and only one batch
/// is held in memory. They are content-addressed and nothing points at them
/// until the caller moves HEAD. (That also means a `verso gc --assets` run
/// during the pull can prune blobs already saved; the next pull gets them.)
///
/// Batches ask for exact hashes from the server's whole history, so a push
/// landing partway doesn't change what they return.
async fn pull_in_batches(
    store: &Store,
    remote: &verso_core::store::RemoteConfig,
    variables: serde_json::Value,
    scope: &AssetsMode,
    limit: u64,
) -> Result<serde_json::Value> {
    let post =
        |operation, variables| document_post(&remote.url, &remote.doc_id, operation, variables);
    let data = post(remote_api::PULL_WITHOUT_BLOBS, variables.clone()).await?;
    let head = data["pull"]["head"].as_str().context("missing head")?;

    // Save the revisions, then list the blobs `scope` selects from them.
    let missing = run_blocking_sync(|| -> Result<_> {
        let _guard = store.lock()?;
        store_pulled_revisions(store, &data["pull"])?;
        let in_scope = match scope {
            AssetsMode::All => collect_revision_ids(store, head)?,
            AssetsMode::Recent(n) => {
                graph::select_recent(store, head, usize::try_from(*n).unwrap_or(usize::MAX))?
            }
            AssetsMode::Head => vec![head.to_string()],
        };
        let mut missing: std::collections::BTreeMap<String, u64> = Default::default();
        for id in &in_scope {
            for a in store.read_revision(id)?.assets {
                if !store.asset_blob_exists(&a.hash) {
                    missing.insert(a.hash, a.size);
                }
            }
        }
        Ok(missing)
    })?;

    let mut batches = batch_assets(&missing, limit);
    while let Some(mut batch) = batches.pop_front() {
        let vars = serde_json::json!({
            "id": variables["id"],
            "input": {
                "clientHead": variables["input"]["clientHead"],
                "wantAssetHashes": batch,
                "assetsScope": "all",
            }
        });
        let part = match post(remote_api::PULL_BLOBS, vars).await {
            Ok(part) => part,
            // The recorded sizes were too small.
            Err(e) if e.is::<PullTooLarge>() && batch.len() > 1 => {
                let rest = batch.split_off(batch.len() / 2);
                batches.push_front(rest);
                batches.push_front(batch);
                continue;
            }
            Err(e) if e.is::<PullTooLarge>() => {
                return Err(e.context(format!(
                    "asset {} is larger than the server sends in one request",
                    batch[0]
                )));
            }
            Err(e) => return Err(e),
        };
        let blobs = part["pull"]["assetBlobs"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let warnings = run_blocking_sync(|| -> Result<_> {
            let _guard = store.lock()?;
            store_pulled_assets(store, blobs)
        })?;
        for warning in warnings {
            warn_once(warning);
        }
        for hash in &batch {
            if !blobs.iter().any(|b| b["hash"] == hash.as_str()) {
                warn_once(format!("the server did not send asset {}", hash));
            }
        }
    }
    Ok(data)
}

/// Save the revisions in a `pull` result, with their content blobs.
pub(crate) fn store_pulled_revisions(store: &Store, pull: &serde_json::Value) -> Result<()> {
    let objects = pull
        .get("objects")
        .and_then(|v| v.as_array())
        .context("missing objects")?;
    for obj in objects {
        let rev_data = obj
            .get("revisionData")
            .and_then(|v| v.as_str())
            .context("missing revisionData")?;
        let content_b64 = obj
            .get("contentBlob")
            .and_then(|v| v.as_str())
            .context("missing contentBlob")?;

        let rev = Revision::from_storage_format_strict(rev_data)?;
        let content = base64::engine::general_purpose::STANDARD
            .decode(content_b64)
            .context("invalid base64")?;

        store.store_object(&rev.content_hash, &content)?;
        store.store_revision(&rev)?;
    }
    Ok(())
}

/// Fetch everything the remote has that `store` lacks: its `pull` result.
/// Takes the store's lock only briefly, to list what is already here (and to
/// save revisions and blobs as they arrive, for a pull fetched in batches), so
/// the network I/O runs without it. The caller saves the rest with the lock
/// held, after reading HEAD again.
///
/// `pinned`, if given, is the remote's config to use instead of reading
/// `remote_name`'s again, so a caller that pushes afterwards talks to the
/// same server and document both ways.
pub(crate) async fn fetch_pull(
    store: &Store,
    remote_name: &str,
    pinned: Option<&verso_core::store::RemoteConfig>,
    scope: &AssetsMode,
) -> Result<serde_json::Value> {
    let (remote, head_opt, have, have_asset_hashes) = run_blocking_sync(|| -> Result<_> {
        let _guard = store.read_lock()?;
        let remote = match pinned {
            Some(remote) => remote.clone(),
            None => read_remote(store, remote_name)?,
        };
        validate_server_url(&remote.url, &format!("remote '{}'", remote_name))?;
        if remote.doc_id.is_empty() {
            return Err(MissingDocIdError(pull_missing_doc_id_message(
                &display_doc_path(store),
                remote_name,
                remote.url.trim_end_matches('/'),
                cfg!(windows),
            ))
            .into());
        }
        // For a new (empty) store read_head() returns None; send empty `have` in that case.
        let head_opt = store.read_head()?;
        // Tell the server what we have
        let have = if let Some(ref h) = head_opt {
            collect_revision_ids(store, h)?
        } else {
            vec![]
        };
        // Blobs already cached locally need not be sent again (protocol §3.2).
        let have_asset_hashes = store.list_asset_blob_hashes()?;
        Ok((remote, head_opt, have, have_asset_hashes))
    })?;
    let doc_id = &remote.doc_id;
    let variables = serde_json::json!({
        "id": doc_id,
        "input": {
            // The server only uses `have`; clientHead is required by the type
            // but currently ignored by the server. Send empty string for new
            // stores.
            // TODO: if the server schema is tightened to validate clientHead,
            // make PullInput.client_head Option<String> and skip the field for
            // new stores rather than sending an empty string.
            "clientHead": head_opt.as_deref().unwrap_or(""),
            "have": have,
            "haveAssetHashes": have_asset_hashes,
            "assetsScope": scope.to_wire(),
        }
    });

    let answer = document_post(&remote.url, doc_id, remote_api::PULL, variables.clone());
    let mut data = match answer.await {
        Err(e) => match e.downcast_ref::<PullTooLarge>().and_then(|t| t.limit) {
            Some(limit) => pull_in_batches(store, &remote, variables, scope, limit).await?,
            None => return Err(e),
        },
        Ok(data) => data,
    };
    match data.get_mut("pull") {
        Some(pull) if pull.is_object() => Ok(pull.take()),
        _ => bail!("missing pull in response"),
    }
}

/// Check the comments and suggestions in a `pull` result against the known
/// contributors, then save its contributors. A contributor already here
/// whose ID is `keep_local` keeps its local name and email. An `agent`
/// only one copy has is kept (spec §5.1.4); if both have one, the remote's
/// is. Returns the
/// comments and suggestions, for the caller to merge when the protocol
/// allows. Writes nothing if a check fails. Call with the store locked.
pub(crate) fn accept_pulled_records(
    store: &Store,
    result: &serde_json::Value,
    keep_local: Option<&str>,
) -> Result<Vec<serde_json::Value>> {
    // Sync contributors from server and build a known-ID set for validation.
    // The server already validated contributor IDs on push, so this is a
    // defence-in-depth check on the client side.
    //
    // Parse all remote contributor records upfront so that:
    // (a) any malformed record causes an early failure rather than a silent skip,
    // (b) the known-ID set is built only from records that can actually be
    //     written to disk (no phantom IDs that pass validation but aren't stored).
    let remote_contributor_raw = result
        .get("contributors")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let parsed_remote_contributors: Vec<Contributor> = remote_contributor_raw
        .iter()
        .cloned()
        .map(|rc| {
            serde_json::from_value::<Contributor>(rc)
                .context("invalid contributor record from server")
        })
        .collect::<Result<_>>()?;

    let local_contributors = store.read_contributors()?;
    // When the server returns no contributors the document likely predates
    // contributor tracking.  Skip client-side validation in that case to avoid
    // breaking pulls of existing documents.
    let skip_contributor_validation =
        parsed_remote_contributors.is_empty() && local_contributors.is_empty();

    let known_contributor_ids: std::collections::HashSet<String> = {
        let mut ids: std::collections::HashSet<String> =
            local_contributors.iter().map(|c| c.id.clone()).collect();
        ids.extend(parsed_remote_contributors.iter().map(|c| c.id.clone()));
        ids
    };

    // Validate comments and suggestions BEFORE writing any local state.
    // This ensures a failed validation leaves no partial on-disk changes.
    let remote_comments_arr = result
        .get("comments")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let remote_suggestions_arr = result
        .get("suggestions")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    for (kind, records) in [
        ("comment", &remote_comments_arr),
        ("suggestion", &remote_suggestions_arr),
    ] {
        for record in records {
            check_record_json(kind, record).context("pull rejected")?;
        }
    }
    if !skip_contributor_validation {
        validate_pulled_contributor_ids(&remote_comments_arr, &known_contributor_ids, "comment")?;
        validate_pulled_contributor_ids(
            &remote_suggestions_arr,
            &known_contributor_ids,
            "suggestion",
        )?;
    }

    // All validation passed — now persist.
    //
    // Merge remote contributors into local contributors.jsonl. Append only
    // when the contributor is new or its record has changed, to avoid
    // growing the file unnecessarily on repeated pulls of unchanged records.
    let local_by_contributor_id: std::collections::HashMap<&str, &Contributor> = local_contributors
        .iter()
        .map(|c| (c.id.as_str(), c))
        .collect();
    for c in parsed_remote_contributors {
        let local = local_by_contributor_id.get(c.id.as_str()).copied();
        let merged = match local {
            // Only name and email are the replica's own. If it also kept its
            // spelling of `agent`, two replicas of one author that spell it
            // differently would push over each other on every sync.
            Some(local) if keep_local == Some(c.id.as_str()) => Contributor {
                name: local.name.clone(),
                email: local.email.clone(),
                ..c.merged_with(local)
            },
            Some(local) => c.merged_with(local),
            None => c,
        };
        if local != Some(&merged) {
            store.append_contributor(&merged)?;
        }
    }
    Ok([remote_comments_arr, remote_suggestions_arr].concat())
}

async fn pull_from_remote_inner(
    store: &Store,
    remote_name: &str,
    scope: &AssetsMode,
) -> Result<PullOutcome> {
    run_blocking_sync(|| store.check_working_copy_link())?;
    let result = fetch_pull(store, remote_name, None, scope).await?;

    // Acquire the store lock only after network I/O finishes, then re-read
    // HEAD inside the lock so any concurrent local commit is observed.
    run_blocking_sync(|| -> Result<PullOutcome> {
        let _guard = store.lock()?;
        let head_opt = store.read_head()?;
        let old_head = head_opt.clone();

        let server_head = result
            .get("head")
            .and_then(|v| v.as_str())
            .context("missing head")?;

        store_pulled_revisions(store, &result)?;
        let annotations = accept_pulled_records(store, &result, None)?;

        // Sync comments and suggestions from server
        append_merged_annotations(store, &annotations)?;

        // Store asset blobs so that `verso pack` / `verso show --assets` can find
        // the images pulled revisions reference. Blobs are content-addressed and
        // immutable, so an entry the server got wrong is skipped with a warning
        // rather than failing a pull whose revisions and comments are already
        // persisted.
        let remote_assets = result
            .get("assetBlobs")
            .and_then(|v| v.as_array())
            .map(Vec::as_slice)
            .unwrap_or_default();
        for warning in store_pulled_assets(store, remote_assets)? {
            warn_once(warning);
        }

        // Check relationship between local head and server head
        let outcome = match head_opt {
            None => {
                // New (empty) store: unconditionally fast-forward to server HEAD.
                let rev = store.read_revision(server_head)?;
                let content = String::from_utf8(store.read_object(&rev.content_hash)?)?;
                let seen = store.read_working_copy_if_exists()?;
                replace_working_copy(store, seen.as_deref(), &content)?;
                store.write_head(server_head)?;
                PullOutcome::FastForwarded {
                    from: "null".to_string(),
                    to: server_head.to_string(),
                }
            }
            Some(head) if head == server_head => PullOutcome::UpToDate {
                head: server_head.to_string(),
            },
            Some(head) if is_ancestor(store, &head, server_head)? => {
                // Fast-forward
                let seen = read_clean_for_pull(store, &head)?;
                let rev = store.read_revision(server_head)?;
                let content = String::from_utf8(store.read_object(&rev.content_hash)?)?;
                replace_working_copy(store, seen.as_deref(), &content)?;
                store.write_head(server_head)?;
                PullOutcome::FastForwarded {
                    from: head,
                    to: server_head.to_string(),
                }
            }
            Some(head) if is_ancestor(store, server_head, &head)? => PullOutcome::LocalAhead,
            Some(head) => PullOutcome::Diverged {
                local: head,
                remote: server_head.to_string(),
            },
        };

        // A fast-forward moved HEAD: bring its asset files into the working
        // copy, as the `<stem>.md` working copy was updated above.
        if let PullOutcome::FastForwarded { from, to } = &outcome {
            let old = (from != "null").then_some(from.as_str());
            if let Err(e) = restore_fast_forward_assets(store, old, to) {
                warn_once(format!("failed to restore asset files: {:#}", e));
            }
        }

        // Pulled comments and suggestions carry the server's anchors, which may
        // point at an older revision than local HEAD (e.g. a suggestion made in
        // the web UI before a local commit was pushed). Re-anchor them against
        // the canonical content of local HEAD so `suggest apply` accepts them.
        //
        // Diverged pulls are skipped: remote anchors refer to the remote branch,
        // and re-anchoring them against the local branch could attach them to an
        // unrelated occurrence before the merge. The merge re-anchors them against
        // the merged content instead.
        //
        // HEAD and the pulled records are already persisted at this point, so a
        // failure here is reported as a warning rather than failing the pull.
        let reanchored = (|| -> Result<()> {
            let local_head = match &outcome {
                PullOutcome::UpToDate { head } => head.clone(),
                PullOutcome::FastForwarded { to, .. } => to.clone(),
                PullOutcome::LocalAhead => store.read_head()?.context("no HEAD revision")?,
                PullOutcome::Diverged { .. } => return Ok(()),
            };
            let head_rev = store.read_revision(&local_head)?;
            let head_content = String::from_utf8(store.read_object(&head_rev.content_hash)?)
                .context("HEAD content is not valid UTF-8")?;
            let new_head = (local_head.as_str(), head_content.as_str());
            reanchor_comments(store, old_head.as_deref(), new_head, true)
                .with_context(|| format!("re-anchoring to {}", local_head))
        })();
        if let Err(e) = reanchored {
            eprintln!("warning: failed to re-anchor comments: {:#}", e);
        }

        Ok(outcome)
    })
}

/// After a fast-forward from `old_head` (None for a new store) to `new_head`,
/// write `new_head`'s asset files into the working copy. A file that exists
/// is overwritten only when it still holds the bytes `old_head` recorded for
/// that path (not locally modified); any other differing file is kept, with
/// a warning. A blob that wasn't pulled is reported and skipped.
///
/// One file that can't be written doesn't keep the others from it. This only fails,
/// after all of them, for those that another try could write. The others get a
/// warning.
pub(crate) fn restore_fast_forward_assets(
    store: &Store,
    old_head: Option<&str>,
    new_head: &str,
) -> Result<()> {
    let new_assets = without_dot_segments(&store.read_revision(new_head)?.assets);
    let old_assets: HashMap<String, String> = match old_head {
        Some(h) => without_dot_segments(&store.read_revision(h)?.assets)
            .into_iter()
            .map(|a| (a.path, a.hash))
            .collect(),
        None => Default::default(),
    };
    let mut failed = Vec::new();
    for entry in &new_assets {
        match restore_fast_forward_asset(store, old_assets.get(&entry.path), entry) {
            Ok(()) => {}
            Err(e) if is_impossible_path(&e) => {
                let path = printable(&entry.path);
                warn_once(format!("asset file not restored: {path}: {e:#}"));
            }
            Err(e) => failed.push(format!("{e:#}")),
        }
    }
    if !failed.is_empty() {
        bail!("{}", failed.join("; "));
    }
    Ok(())
}

/// Write the file of `entry`, if it is missing or has the contents `old_hash`.
fn restore_fast_forward_asset(
    store: &Store,
    old_hash: Option<&String>,
    entry: &objects::AssetEntry,
) -> Result<()> {
    if !is_restorable(store, entry, false) {
        return Ok(());
    }
    if !store.asset_blob_exists(&entry.hash) {
        warn_once(format!(
            "asset blob for {} ({}) was not pulled; file not restored",
            printable(&entry.path),
            entry.hash
        ));
        return Ok(());
    }
    // Ancestor and metadata checks come before anything touches the
    // destination.
    let mut created_dirs = Vec::new();
    let dest = prepare_asset_destination(store, entry, &mut created_dirs)?;
    if let Ok(meta) = dest.symlink_metadata() {
        let is_unmodified = |old_hash: &String| {
            meta.is_file()
                && fs::read(&dest)
                    .is_ok_and(|data| objects::compute_asset_hash(&data).0 == *old_hash)
        };
        if let Some(old_hash) = old_hash.filter(|h| **h != entry.hash && is_unmodified(h)) {
            if !replace_asset_file(store, entry, &dest, old_hash)? {
                warn_once(format!(
                    "{} changed while being updated; keeping the new bytes",
                    printable(&entry.path)
                ));
            }
            return Ok(());
        }
    }
    restore_asset_working_copy(store, entry, false, &mut created_dirs)?;
    Ok(())
}

/// Replace `dest` with `entry`'s blob atomically: verify the blob, write it
/// to a temporary file beside `dest`, then rename over it. The existing file
/// is untouched unless every earlier step succeeded.
///
/// `expected` is the hash `dest` was found to hold. It is checked again just
/// before the rename: if another program saved the file meanwhile, the save
/// is kept, the temporary file removed, and this returns `Ok(false)`.
fn replace_asset_file(
    store: &Store,
    entry: &objects::AssetEntry,
    dest: &Path,
    expected: &str,
) -> Result<bool> {
    use std::io::Write;
    let data = store.read_asset_blob(&entry.hash).with_context(|| {
        format!(
            "asset blob {} for {} is unreadable",
            entry.hash,
            printable(&entry.path)
        )
    })?;
    if objects::compute_asset_hash(&data).0 != entry.hash {
        bail!(
            "asset blob for {} does not match its recorded hash {}",
            printable(&entry.path),
            entry.hash
        );
    }
    let tmp = dest.with_file_name(format!(".verso-restore-{}.tmp", std::process::id()));
    let result = (|| -> Result<bool> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .with_context(|| format!("failed to create {}", tmp.display()))?;
        f.write_all(&data)?;
        f.sync_all()?;
        #[cfg(test)]
        ops::outside_edit::run(store);
        let now = fs::read(dest)
            .ok()
            .map(|d| objects::compute_asset_hash(&d).0);
        if now.as_deref() != Some(expected) {
            return Ok(false);
        }
        fs::rename(&tmp, dest)
            .with_context(|| format!("failed to replace {}", printable_path(dest)))?;
        Ok(true)
    })();
    if !matches!(result, Ok(true)) {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Write each pulled asset's content into `asset-blobs/<hash>`. Returns one
/// warning per entry the server sent that can't be stored: missing fields,
/// invalid base64, or a hash that isn't the lowercase-hex SHA256 of the
/// content (the server doesn't check this, and legacy path-keyed entries may
/// fail it). Blobs already on disk are left as is. Local write failures are
/// returned as errors.
pub(crate) fn store_pulled_assets(
    store: &Store,
    assets: &[serde_json::Value],
) -> Result<Vec<String>> {
    use sha2::Digest;
    let mut warnings = Vec::new();
    for asset in assets {
        let path = asset.get("hash").and_then(|v| v.as_str()).unwrap_or("?");
        let mut skip = |reason: &str| {
            warnings.push(format!(
                "skipping pulled asset {:?}: {}; `verso pack` will fail if a revision references it",
                path, reason
            ))
        };
        let (Some(hash), Some(content_b64)) = (
            asset.get("hash").and_then(|v| v.as_str()),
            asset.get("content").and_then(|v| v.as_str()),
        ) else {
            skip("missing hash or content");
            continue;
        };
        if store.asset_blob_exists(hash) {
            continue;
        }
        let Ok(content) = base64::engine::general_purpose::STANDARD.decode(content_b64) else {
            skip("invalid base64 content");
            continue;
        };
        if hex::encode(sha2::Sha256::digest(&content)) != hash {
            skip(&format!("hash {:?} does not match its content", hash));
            continue;
        }
        if asset.get("size").and_then(|v| v.as_u64()) != Some(content.len() as u64) {
            skip("declared size is missing or does not match its content");
            continue;
        }
        store
            .store_asset_blob(hash, &content)
            .with_context(|| format!("failed to store pulled asset {:?}", path))?;
    }
    Ok(warnings)
}

async fn cmd_server_pull(
    file: PathBuf,
    remote_name: &str,
    scope: &AssetsMode,
    quiet: bool,
) -> Result<()> {
    let store = Store::open_for_file(&file)?;
    let outcome = pull_from_remote_scoped(&store, remote_name, scope)
        .await
        .map_err(|e| deleted_hint(e, &file, remote_name))?;
    if let Ok(remote) = read_remote(&store, remote_name) {
        index::upsert(
            &store.root.join(format!("{}.md", store.stem)),
            &store.stem,
            Some(&remote.doc_id),
            Some(&remote.url),
        );
    }
    if !quiet {
        print_pull_outcome(&store, &outcome, &file, remote_name);
    }
    Ok(())
}

/// Pull from a verso share URL.
/// If the doc_id is found in the index and the local file exists, pull into
/// that existing document. Otherwise download the document into verso home.
async fn cmd_pull_from_url(url: &str, scope: &AssetsMode, quiet: bool) -> Result<()> {
    let (server_url, doc_id, url_slug) = parse_verso_url(url)?;

    // Check index for an existing local copy of this document.
    let found = crate::state::print_warnings(|warnings| {
        index::find_local_copy(&server_url, &doc_id, warnings)
    });
    let known = found.unwrap_or_else(|e| {
        eprintln!("warning: could not read the document index: {e:#}");
        None
    });
    if let Some(entry) = known {
        let local_path = PathBuf::from(&entry.path);
        if local_path.exists() {
            let store = Store::open_for_file(&local_path)?;
            let remote_name = ensure_remote_for_doc(&store, &server_url, &doc_id)?;
            let outcome = pull_from_remote_scoped(&store, &remote_name, scope)
                .await
                .map_err(|e| deleted_hint(e, &local_path, &remote_name))?;
            index::upsert(&local_path, &store.stem, Some(&doc_id), Some(&server_url));
            if !quiet {
                print_pull_outcome(&store, &outcome, &local_path, &remote_name);
            }
            return Ok(());
        }
    }

    // First-time download: create a new store in verso home.
    let home = verso_home()?;
    std::fs::create_dir_all(&home)
        .with_context(|| format!("failed to create verso home directory: {}", home.display()))?;

    // Derive a safe local filename stem from the URL slug or a short doc ID prefix.
    let slug_stem = if let Some(raw) = url_slug.as_deref() {
        let decoded = percent_decode_str(raw).decode_utf8_lossy().into_owned();
        match sanitize_slug(&decoded) {
            Ok(s) => s,
            // Unsafe slug from server — fall back to the short doc ID.
            Err(_) => doc_id[..8.min(doc_id.len())].to_string(),
        }
    } else {
        doc_id[..8.min(doc_id.len())].to_string()
    };

    let target_file = choose_local_path_in_home(&home, &slug_stem, &doc_id);
    let target_dir = target_file
        .parent()
        .ok_or_else(|| anyhow::anyhow!("cannot determine parent directory"))?
        .to_path_buf();
    let stem = target_file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(&slug_stem)
        .to_string();

    std::fs::create_dir_all(&target_dir)
        .with_context(|| format!("failed to create directory: {}", target_dir.display()))?;

    let store = Store::init(&target_dir, &stem)?;
    write_remote(
        &store,
        "origin",
        &verso_core::store::RemoteConfig {
            url: server_url.clone(),
            doc_id: doc_id.clone(),
            ..Default::default()
        },
    )?;

    let outcome = pull_from_remote_scoped(&store, "origin", scope).await?;
    index::upsert(&target_file, &stem, Some(&doc_id), Some(&server_url));

    if !quiet {
        println!("Downloaded to {}", target_file.display());
        print_pull_outcome(&store, &outcome, &target_file, "origin");
    }
    Ok(())
}

/// `file` is the document's path as the user should type it (the path they
/// passed, or where a URL pull put the document), spelled out in the merge
/// and push commands because file inference needs a single-document cwd.
fn print_pull_outcome(store: &Store, outcome: &PullOutcome, file: &Path, remote_name: &str) {
    match outcome {
        PullOutcome::UpToDate { .. } => println!("Already up to date."),
        PullOutcome::FastForwarded { from, to } => {
            println!("Fast-forward: {} -> {}", abbreviate(from), abbreviate(to));
        }
        PullOutcome::LocalAhead => println!("Already up to date (local is ahead)."),
        PullOutcome::Diverged { local, remote } => {
            eprint!(
                "{}",
                format_divergence(
                    file,
                    remote_name,
                    local,
                    remote,
                    history_relation(store, local, remote),
                    cfg!(windows)
                )
            );
        }
    }
}

/// Whether two revisions share an ancestor, for choosing the merge hint.
enum HistoryRelation {
    Related,
    Unrelated,
    /// The history walk failed; the hint shouldn't claim either way.
    Unknown(String),
}

fn history_relation(store: &Store, local: &str, remote: &str) -> HistoryRelation {
    match verso_core::graph::merge_base_with(local, remote, verso_core::graph::store_parents(store))
    {
        Ok(Some(_)) => HistoryRelation::Related,
        Ok(None) => HistoryRelation::Unrelated,
        Err(e) => HistoryRelation::Unknown(format!("{:#}", e)),
    }
}

fn format_divergence(
    file: &Path,
    remote_name: &str,
    local: &str,
    remote: &str,
    relation: HistoryRelation,
    windows: bool,
) -> String {
    let file = file.display().to_string();
    let merge = verso_command(&["merge"], &[&file, abbreviate(remote)], windows);
    let push = verso_command(&["push"], &file_and_remote(&file, remote_name), windows);
    let advice = match relation {
        HistoryRelation::Related => format!("Run `{merge}` to reconcile, then `{push}`."),
        HistoryRelation::Unrelated => {
            let merge = verso_command(
                &["merge", "--allow-unrelated"],
                &[&file, abbreviate(remote)],
                windows,
            );
            format!(
                "The two histories share no common ancestor. If they really are the same document, run `{merge}`, then `{push}`."
            )
        }
        // Don't claim either way; `verso merge` will report the read error.
        HistoryRelation::Unknown(e) => format!(
            "Run `{merge}` to reconcile, then `{push}`. (Could not check whether the histories are related: {e})"
        ),
    };
    format!(
        "Diverged: local {} and remote {}\n{advice}\n{}\n",
        abbreviate(local),
        abbreviate(remote),
        crate::guide::hint("merge")
    )
}

// ---------------------------------------------------------------------------
// verso remote
// ---------------------------------------------------------------------------

fn cmd_remote_add(
    file: PathBuf,
    name: &str,
    url: &str,
    doc_id: Option<&str>,
    quiet: bool,
) -> Result<()> {
    validate_server_url(url, "`remote add`").map_err(|e| {
        if url.contains("/d/") && url.contains(['?', '#']) {
            // A pasted document link: say how to fix it rather than only
            // steering toward a base URL.
            anyhow::anyhow!(
                "{}; if you pasted a document link, drop the `?` or `#` and everything after it",
                e
            )
        } else {
            e
        }
    })?;
    let (url, doc_id) = split_remote_url(url, doc_id)?;
    let store = Store::open_for_file(&file)?;
    let guard = store.lock()?;

    // Check if remote already exists
    let config = store.read_config()?;
    if config.remotes.contains_key(name) {
        bail!("remote '{}' already exists", name);
    }

    write_remote(
        &store,
        name,
        &verso_core::store::RemoteConfig {
            url: url.clone(),
            doc_id: doc_id.clone(),
            ..Default::default()
        },
    )?;

    // The index comes before the store in the order of locks.
    drop(guard);

    if !quiet {
        if doc_id.is_empty() {
            println!("Added remote '{}' -> {}", name, url);
        } else {
            println!("Added remote '{}' -> {} (doc: {})", name, url, doc_id);
        }
    }
    if !doc_id.is_empty() {
        if let Err(e) = consent::set_up(&url, &doc_id) {
            eprintln!("warning: could not update the document index: {e:#}");
        }
        // Notes the remote the document syncs with.
        index::upsert(&store.working_copy_path(), &store.stem, None, None);
    }
    Ok(())
}

/// Split the URL given to `remote add` into the remote's `(url, doc_id)`.
/// A document URL (`…/d/<id>` or `…/d/<id>/<slug>`) yields the server base
/// URL and `<id>`; any other URL is kept whole with `doc_id` from `--doc-id`
/// (empty when absent). Fails when `--doc-id` names a different document
/// than the URL does, or when the ID is not a valid one.
fn split_remote_url(url: &str, doc_id: Option<&str>) -> Result<(String, String)> {
    match split_verso_url(url) {
        Ok((base, url_doc_id, _slug)) => {
            validate_doc_id(&url_doc_id)?;
            if let Some(flag) = doc_id {
                if flag != url_doc_id {
                    bail!(
                        "--doc-id {} does not match the document in the URL ({}); pass one or the other",
                        flag,
                        url_doc_id
                    );
                }
            }
            Ok((base, url_doc_id))
        }
        // A link ending in an empty doc_id (`https://host/d/`, `/d//x`) is a
        // broken document URL, not a server base: storing it would leave the
        // remote with no doc_id. Other URLs that merely contain `/d/`
        // (`https://host/apps/d/team/api`) are kept as server bases.
        Err(e) if url.ends_with("/d/") || url.contains("/d//") => Err(e),
        Err(_) => {
            if let Some(id) = doc_id {
                validate_doc_id(id)?;
            }
            Ok((url.to_string(), doc_id.unwrap_or_default().to_string()))
        }
    }
}

/// Error for a remote with no `doc_id`. A distinct type so `verso serve`
/// can answer with a 4xx instead of a 500.
#[derive(Debug)]
pub(crate) struct MissingDocIdError(pub String);

impl std::fmt::Display for MissingDocIdError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MissingDocIdError {}

/// The document's path as the user would type it: relative to the current
/// directory when the document lives under it, absolute otherwise. A
/// relative path starting with `-` gets a `./` prefix so it can't be read as
/// an option.
pub(crate) fn display_doc_path(store: &Store) -> String {
    // Canonicalize both sides so symlinked prefixes (e.g. macOS /tmp ->
    // /private/tmp) still yield a relative path. Only the directory is
    // canonicalized: the file name picks the store (`.verso.<stem>/`), so a
    // symlinked `demo.md -> source.md` must stay `demo.md`.
    let path = store.working_copy_path();
    let path = match (path.parent(), path.file_name()) {
        (Some(dir), Some(name)) => dir
            .canonicalize()
            .map(|d| d.join(name))
            .unwrap_or_else(|_| path.clone()),
        _ => path.clone(),
    };
    let shown = std::env::current_dir()
        .and_then(|cwd| cwd.canonicalize())
        .ok()
        .and_then(|cwd| path.strip_prefix(&cwd).ok().map(Path::to_path_buf))
        .unwrap_or(path)
        .display()
        .to_string();
    if shown.starts_with('-') {
        format!("./{}", shown)
    } else {
        shown
    }
}

/// `verso share` for `remote` (the default `origin` is left implicit),
/// quoted for the user's shell.
fn share_remote_hint(file: &str, remote: &str, windows: bool) -> String {
    let mut cmd = format!("verso share {}", quote_for_shell(file, windows));
    if remote != "origin" {
        // `--remote=` keeps a name like `-r` from being read as a flag.
        cmd.push_str(&format!(" --remote={}", quote_for_shell(remote, windows)));
    }
    cmd
}

/// The error for pushing `store` to `remote_name` (at `url`) while that
/// remote has no `doc_id`.
pub(crate) fn push_missing_doc_id_error(
    store: &Store,
    remote_name: &str,
    url: &str,
) -> MissingDocIdError {
    MissingDocIdError(push_missing_doc_id_message(
        &display_doc_path(store),
        remote_name,
        url.trim_end_matches('/'),
        cfg!(windows),
    ))
}

/// Error message for pushing to `remote` while it has no `doc_id`.
/// Credentials in `url` are redacted: `verso serve` returns this message
/// from its HTTP API.
fn push_missing_doc_id_message(file: &str, remote: &str, url: &str, windows: bool) -> String {
    let url = crate::serve::redact_url_userinfo(url);
    format!(
        "remote '{}' has no doc_id; run `{}` to create the document on {}",
        remote,
        share_remote_hint(file, remote, windows),
        url
    )
}

/// Error message for pulling from `remote` while it has no `doc_id`. Pulling
/// usually means the document already exists on the server, so this leads
/// with attaching to it; `share` would create a second copy. Credentials in
/// `url` are redacted.
fn pull_missing_doc_id_message(file: &str, remote: &str, url: &str, windows: bool) -> String {
    let url = crate::serve::redact_url_userinfo(url);
    let q_file = quote_for_shell(file, windows);
    let q_remote = quote_for_shell(remote, windows);
    // `--` keeps a name like `-r` from being read as a flag.
    let sep = if remote.starts_with('-') { "-- " } else { "" };
    format!(
        "remote '{remote}' has no doc_id; if the document is already on the server, run \
         `verso remote {q_file} remove {sep}{q_remote}` and then \
         `verso remote {q_file} add {sep}{q_remote} <document-url>` with its link \
         ({url}/d/<id>), or re-add it with `--doc-id <id>`. \
         If it isn't on the server yet, run `{share}` to create it",
        share = share_remote_hint(file, remote, windows),
    )
}

fn cmd_remote_list(file: PathBuf) -> Result<()> {
    let store = Store::open_for_file(&file)?;

    let remotes = list_remotes(&store)?;
    for (name, remote) in remotes {
        let doc_info = if !remote.doc_id.is_empty() {
            format!(" (doc: {})", &remote.doc_id[..8.min(remote.doc_id.len())])
        } else {
            String::new()
        };
        println!("{}\t{}{}", name, remote.url, doc_info);
    }
    Ok(())
}

fn cmd_remote_remove(file: PathBuf, name: &str, quiet: bool) -> Result<()> {
    let store = Store::open_for_file(&file)?;
    remove_remote(&store, name)?;
    if !quiet {
        println!("Removed remote '{}'", name);
    }
    Ok(())
}

// Encode everything except RFC 3986 unreserved characters for a single path segment.
const PATH_SLUG: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

fn share_url(server_url: &str, doc_id: &str, stem: Option<&str>) -> String {
    let base = format!("{}/d/{}", server_url.trim_end_matches('/'), doc_id);
    match stem {
        Some(s) if !s.is_empty() => {
            let encoded = utf8_percent_encode(s, PATH_SLUG).to_string();
            format!("{}/{}", base, encoded)
        }
        _ => base,
    }
}

// ---------------------------------------------------------------------------
// verso migrate
// ---------------------------------------------------------------------------

/// Rewrite the deprecated singular `document.assets_dir` key to `assets_dirs`
/// in the config of the store directory `verso_dir`, bailing if both keys are
/// already present (`verso migrate` refuses to guess which one wins). No-op (and
/// returns `Ok(false)`) if there is no config or it already uses
/// `assets_dirs` — idempotent, so re-running migrate is always safe.
/// Returns `Ok(true)` if the file was rewritten.
fn rewrite_assets_dir_alias(verso_dir: &Path) -> Result<bool> {
    let path = verso_dir.join("config.toml");
    if !path.exists() {
        return Ok(false);
    }
    // Without the lock first, as an up-to-date store may be read-only.
    let content = std::fs::read_to_string(path).context("failed to read config.toml")?;
    let mut config = ConfigEdit::parse(&content)?;
    let old = config.to_string();
    config.rename_assets_dir()?;
    if config.to_string() == old {
        return Ok(false);
    }
    verso_core::store::edit_config_in(verso_dir, ConfigEdit::rename_assets_dir)
}

fn cmd_migrate(file: PathBuf, quiet: bool) -> Result<()> {
    let file = if file.is_absolute() {
        file
    } else {
        std::env::current_dir()
            .context("failed to get current directory")?
            .join(&file)
    };

    let dir = file
        .parent()
        .ok_or_else(|| anyhow::anyhow!("file has no parent directory: {}", file.display()))?;

    // Determine stem from filename or legacy config
    let stem = if let Some(stem_os) = file.file_stem() {
        if let Some(s) = stem_os.to_str() {
            s.to_string()
        } else {
            bail!("filename is not valid UTF-8: {}", file.display());
        }
    } else {
        bail!("file has no stem: {}", file.display());
    };

    let legacy_dir = dir.join(".verso");
    let new_dir = dir.join(format!(".verso.{}", stem));
    verso_core::store::refuse_store_links(&legacy_dir)?;
    verso_core::store::refuse_store_links(&new_dir)?;
    let has_legacy = legacy_dir.is_dir();
    let has_current = new_dir.is_dir();

    if !has_legacy && !has_current {
        bail!(
            "no verso store found for {} in {}",
            file.display(),
            dir.display()
        );
    }
    if has_legacy && has_current {
        bail!(
            ".verso.{}/ already exists — migration may have already been done",
            stem
        );
    }

    if !has_legacy {
        // Already a per-file store (.verso.<stem>/): nothing to rename, but
        // the deprecated assets_dir alias may still need rewriting, and
        // re-running migrate on an up-to-date store must be a no-op, not an
        // error.
        let changed = rewrite_assets_dir_alias(&new_dir)?;
        if !quiet {
            if changed {
                println!("Migrated config.toml in .verso.{}/", stem);
            } else {
                println!(".verso.{}/ is already up to date", stem);
            }
        }
        return Ok(());
    }

    // Update config.toml: remove document.filename, ensure assets_dirs is
    // set, and migrate any legacy remotes/<name>.toml files into [remotes].
    // Before the rename, so that if it fails, such as because both assets_dir and
    // assets_dirs are set, a re-run still finds the legacy store.
    if legacy_dir.join("config.toml").exists() {
        let mut remotes = Vec::new();
        for entry in std::fs::read_dir(legacy_dir.join("remotes"))
            .into_iter()
            .flatten()
            .flatten()
        {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("toml") || path.is_symlink() {
                continue;
            }
            let name = path.file_stem().and_then(|s| s.to_str());
            if let (Some(name), Ok(text)) = (name, std::fs::read_to_string(&path)) {
                remotes.push((name.to_string(), text));
            }
        }
        remotes.sort();
        verso_core::store::edit_config_in(&legacy_dir, |config| {
            config.rename_assets_dir()?;
            config.migrate_legacy(&remotes)
        })
        .context("failed to migrate the settings, so .verso/ was left as it is")?;
    }

    // Rename .verso/ -> .verso.<stem>/
    std::fs::rename(&legacy_dir, &new_dir).with_context(|| {
        format!(
            "failed to rename {} to {}",
            legacy_dir.display(),
            new_dir.display()
        )
    })?;

    if !quiet {
        println!("Migrated .verso/ -> .verso.{}/", stem);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// verso validate
// ---------------------------------------------------------------------------

/// Returns the number of warnings emitted (useful for testing).
fn cmd_validate(file: PathBuf, strict: bool, json: bool) -> Result<usize> {
    use sha2::{Digest, Sha256};

    let store = Store::open_for_file(&file)?;
    let verso_dir = store.verso_dir();

    let mut warnings: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    // Rule-tagged findings (content checks and info notes); store-integrity
    // errors and warnings stay in `errors`/`warnings` as plain strings.
    let mut findings: Vec<ValidateFinding> = Vec::new();

    // Per-check progress lines; suppressed under --json so stdout is only JSON.
    macro_rules! say {
        ($($arg:tt)*) => {
            if !json {
                println!($($arg)*);
            }
        };
    }

    // --- Store structure ---
    // Dirs and core files that must be present; JSONL sidecar files are optional
    // (Store::read_comments/read_contributors tolerate missing files).
    // `asset-blobs/` is optional too (spec Section 22.2): git does not track
    // empty directories, so a freshly cloned store may lack it. It is checked
    // under "Assets" below and treated as empty when absent.
    let required_dirs = ["objects"];
    let required_files = ["HEAD", "config.toml"];
    let optional_files = ["comments.jsonl", "contributors.jsonl"];
    let mut structure_ok = true;

    for d in &required_dirs {
        if !verso_dir.join(d).is_dir() {
            errors.push(format!("missing directory: {}/", d));
            structure_ok = false;
        }
    }
    for f in &required_files {
        if !verso_dir.join(f).exists() {
            errors.push(format!("missing file: {}", f));
            structure_ok = false;
        }
    }
    for f in &optional_files {
        if !verso_dir.join(f).exists() {
            warnings.push(format!(
                "optional file missing: {} (will be treated as empty)",
                f
            ));
        }
    }

    if structure_ok {
        say!("✓ store structure");
    } else {
        for e in &errors {
            say!("✗ store structure: {}", e);
        }
        return report_validate(&errors, &warnings, &findings, strict, json);
    }

    // --- Config ---
    let config = match store.read_config() {
        Ok(c) => {
            let mut config_ok = true;

            if c.spec_version.is_empty() {
                errors.push("config: spec_version is missing or empty".to_string());
                config_ok = false;
            }

            match c.document.resolve_assets_dirs() {
                Err(e) => {
                    errors.push(format!("config: {}", e));
                    config_ok = false;
                }
                Ok(dirs) => {
                    for dir in &dirs {
                        if dir.is_empty() {
                            warnings.push(
                                "assets_dirs contains an empty string — should be \"assets\" or omitted (defaults to [\"assets\"])"
                                    .to_string(),
                            );
                            continue;
                        }
                        // Lexical check first: reject absolute paths and parent-dir components,
                        // which would escape the document root regardless of filesystem state.
                        let assets_dir_path = Path::new(dir);
                        let escapes_lexically = assets_dir_path.is_absolute()
                            || assets_dir_path.components().any(|c| {
                                matches!(
                                    c,
                                    std::path::Component::ParentDir
                                        | std::path::Component::RootDir
                                        | std::path::Component::Prefix(_)
                                )
                            });

                        if escapes_lexically {
                            errors.push(format!(
                                "config: assets_dirs entry {:?} must be a relative path inside the document root",
                                dir
                            ));
                            config_ok = false;
                        } else {
                            // Secondary check via filesystem canonicalization (handles symlinks)
                            let assets_path = store.root.join(dir);
                            match assets_path.canonicalize() {
                                Ok(canonical) => match store.root.canonicalize() {
                                    Ok(root_canonical) => {
                                        if !canonical.starts_with(&root_canonical) {
                                            errors.push(format!(
                                                "config: assets_dirs entry {:?} escapes the document root",
                                                dir
                                            ));
                                            config_ok = false;
                                        }
                                    }
                                    Err(e) => {
                                        warnings.push(format!(
                                            "config: could not canonicalize document root: {}",
                                            e
                                        ));
                                    }
                                },
                                // Path doesn't exist yet — lexical check already passed, so it's safe
                                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                                Err(e) => {
                                    warnings.push(format!(
                                        "config: could not canonicalize assets_dirs entry {:?}: {}",
                                        dir, e
                                    ));
                                }
                            }
                        }
                    }
                }
            }

            if config_ok {
                say!("✓ config");
            } else {
                for e in errors.iter().filter(|e| e.starts_with("config:")) {
                    say!("✗ {}", e);
                }
            }

            Some(c)
        }
        Err(e) => {
            errors.push(format!("config: {}", e));
            say!("✗ config: {}", e);
            None
        }
    };

    // --- Objects ---
    let objects_dir = verso_dir.join("objects");
    let mut revision_count = 0usize;
    let mut blob_count = 0usize;
    let mut objects_ok = true;

    let entries = fs::read_dir(&objects_dir).context("failed to read objects/")?;
    let mut object_files: Vec<String> = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = match entry.file_name().into_string() {
            Ok(n) => n,
            Err(_) => continue,
        };
        if name.len() == 64 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            object_files.push(name);
        }
    }

    for name in &object_files {
        let data = match store.read_object(name) {
            Ok(d) => d,
            Err(e) => {
                errors.push(format!("object {}: failed to read: {}", &name[..12], e));
                objects_ok = false;
                continue;
            }
        };

        let actual_hash = hex::encode(Sha256::digest(&data));
        // A revision object starts with the verso-rev-v1 prefix AND its SHA256 hash
        // won't match its filename (since its filename is the deterministic rev_id, not
        // a content hash). Full ID integrity validation is delegated to read_revision below.
        let is_revision = data.starts_with(b"verso-rev-v1\n") && actual_hash != *name;

        if is_revision {
            // read_revision already validates that the computed rev_id matches the filename;
            // an Err result means the object is corrupt or unparseable.
            match store.read_revision(name) {
                Ok(rev) => {
                    revision_count += 1;

                    // Check content blob exists
                    if !store.object_exists(&rev.content_hash) {
                        errors.push(format!(
                            "object {}: content blob {} is missing",
                            &name[..12],
                            &rev.content_hash[..12]
                        ));
                        objects_ok = false;
                    }

                    // Check parents exist in the object store
                    for parent in &rev.parents {
                        if !store.object_exists(parent) {
                            errors.push(format!(
                                "object {}: parent {} is missing",
                                &name[..12],
                                &parent[..12]
                            ));
                            objects_ok = false;
                        }
                    }
                }
                Err(e) => {
                    errors.push(format!("object {}: parse error: {}", &name[..12], e));
                    objects_ok = false;
                }
            }
        } else {
            // Content blob: filename must equal SHA256(content)
            if actual_hash != *name {
                errors.push(format!(
                    "object {}: hash mismatch (computed {})",
                    &name[..12],
                    &actual_hash[..12]
                ));
                objects_ok = false;
            } else {
                blob_count += 1;
            }
        }
    }

    if objects_ok {
        say!(
            "✓ {} objects ({} revision{}, {} blob{})",
            revision_count + blob_count,
            revision_count,
            if revision_count == 1 { "" } else { "s" },
            blob_count,
            if blob_count == 1 { "" } else { "s" }
        );
    } else {
        say!(
            "✗ objects ({} revision{}, {} blob{})",
            revision_count,
            if revision_count == 1 { "" } else { "s" },
            blob_count,
            if blob_count == 1 { "" } else { "s" }
        );
        for e in errors.iter().filter(|e| e.starts_with("object ")) {
            say!("  {}", e);
        }
    }

    // --- HEAD ---
    // HEAD's asset list for the checks below: empty before the first commit,
    // `None` when HEAD can't be read (an error in its own right).
    let mut head_assets: Option<Vec<objects::AssetEntry>> = None;
    match store.read_head() {
        Ok(Some(head_id)) => {
            let short = abbreviate(&head_id);
            if store.object_exists(&head_id) {
                match store.read_revision(&head_id) {
                    Ok(rev) => {
                        head_assets = Some(rev.assets);
                        say!("✓ HEAD: {}", short);
                    }
                    Err(e) => {
                        errors.push(format!("HEAD {} is not a readable revision: {}", short, e));
                        say!("✗ HEAD: {} (not a readable revision)", short);
                    }
                }
            } else {
                errors.push(format!("HEAD {} does not exist in object store", short));
                say!("✗ HEAD: {} (missing)", short);
            }
        }
        Ok(None) => {
            head_assets = Some(Vec::new());
            say!("✓ HEAD: (empty — no commits yet)");
        }
        Err(e) => {
            errors.push(format!("HEAD: {}", e));
            say!("✗ HEAD: {}", e);
        }
    }

    // --- Assets ---
    // Always check the asset-blobs directory (a missing one is an empty cache),
    // then that it holds every blob HEAD lists. Older revisions may lack blobs
    // legitimately, after `verso gc --assets` or a narrower `--assets` pull.
    let asset_blobs_dir = verso_dir.join("asset-blobs");
    let mut asset_blob_count = 0usize;
    let mut assets_ok = true;
    match fs::read_dir(&asset_blobs_dir) {
        Ok(entries) => {
            for entry in entries {
                match entry {
                    Ok(_) => asset_blob_count += 1,
                    Err(e) => {
                        errors.push(format!(
                            "asset-blobs: failed to read directory entry: {}",
                            e
                        ));
                        assets_ok = false;
                    }
                }
            }
        }
        // Absent means an empty cache, but a dangling symlink also reports
        // NotFound and is a broken store, not an empty one.
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                && fs::symlink_metadata(&asset_blobs_dir).is_err() => {}
        Err(e) => {
            errors.push(format!("asset-blobs: failed to read directory: {}", e));
            assets_ok = false;
        }
    }
    // An unreadable directory is already an error; don't also call every blob
    // in it missing.
    if assets_ok {
        let missing = missing_head_blobs(&store, head_assets.as_deref().unwrap_or_default());
        assets_ok = missing.is_empty();
        errors.extend(missing);
    }
    if assets_ok {
        say!(
            "✓ assets ({} blob{})",
            asset_blob_count,
            if asset_blob_count == 1 { "" } else { "s" }
        );
    } else {
        say!("✗ assets");
        for e in errors.iter().filter(|e| e.starts_with("asset-blobs:")) {
            say!("  {}", e);
        }
    }

    if let Some(ref cfg) = config {
        if let Ok(dirs) = cfg.document.resolve_assets_dirs() {
            for dir in &dirs {
                if dir.is_empty() {
                    continue;
                }
                let assets_path = store.root.join(dir);
                if !assets_path.exists() {
                    // Informational: every new document starts this way, so
                    // it must not fail `--strict`.
                    findings.push(ValidateFinding {
                        rule: Rule::Store,
                        severity: Severity::Info,
                        line: None,
                        message: format!(
                            "assets_dirs entry {:?} does not exist (ok if no assets have been added)",
                            dir
                        ),
                        suggestion: None,
                    });
                }
            }
        }
    }

    // --- Comments ---
    let comments_path = verso_dir.join("comments.jsonl");
    if comments_path.exists() {
        let content =
            fs::read_to_string(&comments_path).context("failed to read comments.jsonl")?;
        let mut comment_count = 0usize;
        let mut comments_ok = true;

        for (line_num, line) in content.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            match serde_json::from_str::<serde_json::Value>(line) {
                Ok(val) => {
                    comment_count += 1;
                    // Check anchored revision IDs exist
                    if let Some(anchor) = val.get("anchor") {
                        if let Some(rev) = anchor.get("rev").and_then(|r| r.as_str()) {
                            if !rev.is_empty() && !store.object_exists(rev) {
                                errors.push(format!(
                                    "comments.jsonl line {}: anchor rev {} not in object store",
                                    line_num + 1,
                                    &rev[..12.min(rev.len())]
                                ));
                                comments_ok = false;
                            }
                        }
                    }
                }
                Err(e) => {
                    errors.push(format!(
                        "comments.jsonl line {}: invalid JSON: {}",
                        line_num + 1,
                        e
                    ));
                    comments_ok = false;
                }
            }
        }

        if comments_ok {
            say!(
                "✓ comments ({} record{})",
                comment_count,
                if comment_count == 1 { "" } else { "s" }
            );
        } else {
            say!("✗ comments");
            for e in errors.iter().filter(|e| e.starts_with("comments.jsonl")) {
                say!("  {}", e);
            }
        }
    }

    // --- Content (working copy) ---
    let text = store.check_working_copy_link();
    match text.and_then(|()| Ok(fs::read_to_string(store.working_copy_path())?)) {
        Ok(markdown) => {
            let report = heading_links::check(&markdown);
            if report.dead.is_empty() {
                say!("✓ heading links ({} checked)", report.checked);
            } else {
                say!(
                    "⚠ heading links ({} checked, {} dead)",
                    report.checked,
                    report.dead.len()
                );
            }
            findings.extend(report.dead.into_iter().map(|d| ValidateFinding {
                rule: Rule::V02,
                severity: Severity::Warning,
                line: Some(d.line),
                message: format!("link #{} matches no heading", d.fragment),
                suggestion: d.suggestion.map(|id| format!("#{}", id)),
            }));

            // Without HEAD's asset list a lost asset can't be told from a
            // recoverable one, and HEAD being unreadable is already an error.
            if let Some(head_assets) = &head_assets {
                match check_asset_references(&store, &markdown, head_assets) {
                    Ok(report) => {
                        if report.absent == 0 {
                            say!("✓ asset references ({} checked)", report.checked);
                        } else {
                            say!(
                                "⚠ asset references ({} checked, {} missing from disk)",
                                report.checked,
                                report.absent
                            );
                        }
                        findings.extend(report.findings);
                    }
                    // Only a bad assets_dirs config fails here, which the
                    // config check above reports as an error.
                    Err(_) => say!("✗ asset references (not checked: see config errors)"),
                }
            }
        }
        Err(e) => findings.push(ValidateFinding {
            rule: Rule::Content,
            severity: Severity::Warning,
            line: None,
            message: format!(
                "could not read working copy {}: {} — content checks skipped",
                store.working_copy_path().display(),
                e
            ),
            suggestion: None,
        }),
    }

    report_validate(&errors, &warnings, &findings, strict, json)
}

/// One error message per asset HEAD lists whose blob isn't in the store. When
/// the file on disk still has the recorded content, the message says how to
/// put the blob back: a commit won't, since it sees nothing to change.
fn missing_head_blobs(store: &Store, head_assets: &[objects::AssetEntry]) -> Vec<String> {
    head_assets
        .iter()
        .filter(|asset| !store.asset_blob_exists(&asset.hash))
        .map(|asset| {
            let mut message = format!(
                "asset-blobs: blob {} for {} (listed by HEAD) is missing",
                asset.hash,
                printable(&asset.path)
            );
            let blob_path = store.asset_blob_path(&asset.hash);
            // Such as a directory, which a copy would land inside.
            if fs::symlink_metadata(&blob_path).is_ok() {
                message.push_str(&format!(
                    "; what is at {} is not a file and must be removed",
                    blob_path.display()
                ));
            }
            let intact = resolve_asset_file(store, &asset.path)
                .and_then(|file| fs::read(file).ok())
                .is_some_and(|data| objects::compute_asset_hash(&data).0 == asset.hash);
            if intact {
                message.push_str(&format!(
                    "; to restore it, copy {} to {}",
                    printable_path(&store.root.join(&asset.path)),
                    blob_path.display()
                ));
            }
            message
        })
        .collect()
}

/// Result of [`check_asset_references`].
struct AssetReferenceReport {
    /// Number of distinct referenced paths checked.
    checked: usize,
    /// How many of those aren't on disk, including any that get no finding.
    absent: usize,
    /// V-01 and V-03 findings, in document order.
    findings: Vec<ValidateFinding>,
}

/// V-01 and V-03: assets the working copy references that aren't on disk.
/// References are found the way a commit finds them, and only those paths are
/// looked at: `assets_dirs` may be shared with other documents, and
/// `asset-blobs/` keeps superseded blobs, so neither is ever listed.
///
/// An asset HEAD lists whose blob is also gone gets no finding here, because
/// the store check already reports it as an error, but it counts as absent.
fn check_asset_references(
    store: &Store,
    markdown: &str,
    head_assets: &[objects::AssetEntry],
) -> Result<AssetReferenceReport> {
    let head_assets = &without_dot_segments(head_assets);
    let scope = asset_scope(store, head_assets)?;
    let text = canon::canonicalize(markdown);
    let lines = original_lines(markdown, &text);

    let mut checked = 0;
    let mut absent = 0;
    let mut findings = Vec::new();
    let recorded: HashMap<&str, &objects::AssetEntry> =
        head_assets.iter().map(|a| (a.path.as_str(), a)).collect();
    let refs = references(&text);
    let mut assets: Vec<_> = refs.within(&scope).collect();
    assets.sort_by_key(|(_, reference)| reference.offset);
    let (mut line, mut counted) = (1, 0);
    for (path, reference) in assets {
        // Nothing is ever restored there.
        if ops::is_verso_file(&store.root, &store.root.join(path)) {
            continue;
        }
        line += text[counted..reference.offset].matches('\n').count();
        counted = reference.offset;
        checked += 1;
        if resolve_asset_file(store, path).is_some() {
            continue;
        }
        absent += 1;
        let name = printable(path);
        let (rule, message) = match recorded.get(path) {
            None => (
                Rule::V01,
                format!("asset {name} is not on disk and not in the head revision"),
            ),
            Some(entry) if store.asset_blob_exists(&entry.hash) => (
                Rule::V03,
                match ops::why_not_written(&store.root, path) {
                    // Someone else may have made it up.
                    Some(why) => {
                        format!("asset {name} is not on disk, and isn't restored, because {why}")
                    }
                    None => format!(
                        "asset {name} is not on disk; to restore it, copy it from {}",
                        store.asset_blob_path(&entry.hash).display()
                    ),
                },
            ),
            Some(_) => continue,
        };
        findings.push(ValidateFinding {
            rule,
            severity: Severity::Warning,
            line: lines.get(&line).copied(),
            message,
            suggestion: None,
        });
    }
    Ok(AssetReferenceReport {
        checked,
        absent,
        findings,
    })
}

/// The number of the line of `markdown` that each line with text of `canonical`,
/// its canonical form, comes from. They differ because canonicalizing drops
/// blank lines, but it keeps the others and their order.
fn original_lines(markdown: &str, canonical: &str) -> HashMap<usize, usize> {
    let numbers = |text: &str| -> Vec<usize> {
        // Two spaces at the end of a line stay, also if there is nothing else.
        let is_kept = |line: &str| line.ends_with("  ") || !line.trim_end().is_empty();
        let lines = (1..).zip(text.split('\n'));
        lines
            .filter_map(|(number, line)| is_kept(line).then_some(number))
            .collect()
    };
    let original = markdown.trim_start_matches('\u{feff}');
    let original = original.replace("\r\n", "\n").replace('\r', "\n");
    let numbers = numbers(canonical).into_iter().zip(numbers(&original));
    numbers.collect()
}

/// One `verso validate` finding, as printed by `--json`. `severity` is
/// `error`, `warning`, or `info`; only the first two count toward the exit
/// status.
#[derive(serde::Serialize)]
struct ValidateFinding {
    rule: Rule,
    severity: Severity,
    line: Option<usize>,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    suggestion: Option<String>,
}

#[derive(serde::Serialize, Clone, Copy, PartialEq, Eq)]
enum Rule {
    /// Store integrity (structure, config, objects, HEAD, assets, comments).
    #[serde(rename = "store")]
    Store,
    /// The working copy couldn't be read for the content checks.
    #[serde(rename = "content")]
    Content,
    /// A referenced asset that is neither on disk nor listed by HEAD.
    #[serde(rename = "V-01")]
    V01,
    /// A `#fragment` link that matches no heading.
    #[serde(rename = "V-02")]
    V02,
    /// A referenced asset missing from disk whose blob is in the store.
    #[serde(rename = "V-03")]
    V03,
}

#[derive(serde::Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Severity {
    Error,
    Warning,
    Info,
}

/// The `--json` output: store errors, then store warnings, then the
/// rule-tagged findings, as one array.
fn validate_json(
    errors: &[String],
    warnings: &[String],
    findings: &[ValidateFinding],
) -> serde_json::Value {
    let store_finding = |severity: Severity, message: &String| ValidateFinding {
        rule: Rule::Store,
        severity,
        line: None,
        message: message.clone(),
        suggestion: None,
    };
    let store_findings: Vec<ValidateFinding> = errors
        .iter()
        .map(|m| store_finding(Severity::Error, m))
        .chain(warnings.iter().map(|m| store_finding(Severity::Warning, m)))
        .collect();
    let all: Vec<&ValidateFinding> = store_findings.iter().chain(findings).collect();
    serde_json::to_value(all).expect("findings serialize")
}

/// Print `verso validate`'s warnings and summary (or the `--json` findings)
/// and turn them into the exit status: errors always fail, warnings fail only
/// under `--strict`. Returns the warning count.
fn report_validate(
    errors: &[String],
    warnings: &[String],
    findings: &[ValidateFinding],
    strict: bool,
    json: bool,
) -> Result<usize> {
    let error_count = errors.len()
        + findings
            .iter()
            .filter(|f| f.severity == Severity::Error)
            .count();
    let warning_count = warnings.len()
        + findings
            .iter()
            .filter(|f| f.severity == Severity::Warning)
            .count();

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&validate_json(errors, warnings, findings))?
        );
    } else {
        for w in warnings {
            println!("⚠ {}", w);
        }
        for f in findings {
            let mark = match f.severity {
                Severity::Error => "✗",
                Severity::Warning => "⚠",
                Severity::Info => "ℹ",
            };
            let at = f.line.map(|l| format!("line {}: ", l)).unwrap_or_default();
            match &f.suggestion {
                Some(s) => println!("{} {}{} (did you mean {}?)", mark, at, f.message, s),
                None => println!("{} {}{}", mark, at, f.message),
            }
        }
        if error_count > 0 || warning_count > 0 {
            println!();
            let w_label = if warning_count == 1 {
                "warning"
            } else {
                "warnings"
            };
            if error_count > 0 {
                let e_label = if error_count == 1 { "error" } else { "errors" };
                println!("{} {}, {} {}", error_count, e_label, warning_count, w_label);
            } else {
                println!("{} {}", warning_count, w_label);
            }
        }
    }

    if error_count > 0 {
        bail!("document has integrity errors");
    }
    if strict && warning_count > 0 {
        bail!(
            "{} warning{} (failing because of --strict)",
            warning_count,
            if warning_count == 1 { "" } else { "s" }
        );
    }
    Ok(warning_count)
}

fn cmd_recent() -> Result<()> {
    // Most recently seen first.
    let entries = index::read_index()?;

    let mut printed = 0;
    let mut seen = std::collections::HashSet::new();
    for entry in &entries {
        // Skip stale entries whose path no longer exists on disk.
        if !std::path::Path::new(&entry.path).exists() {
            continue;
        }
        // A path recorded before a directory in it became a symlink can lead to
        // the same document as another; list each once, at its latest entry.
        if !seen.insert(index::canonical_entry_path(&entry.path)) {
            continue;
        }
        println!(
            "{}\t{}\t{}",
            entry.slug,
            entry.path,
            entry.doc_id.as_deref().unwrap_or("")
        );
        printed += 1;
    }

    if printed == 0 {
        eprintln!("No recently accessed verso documents.");
    }

    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::ops::{
        asset_status, canonicalize_quote, comment_anchor, fence_delimiter_lines,
        format_contributor_display_with_fallback, is_working_copy_changed, outside_edit,
        resolve_suggestion_id,
    };
    use verso_core::objects::{compute_contributor_id, compute_suggestion_id, Anchor, Suggestion};
    use verso_core::reanchor;

    #[test]
    fn verify_object_hashes_treats_unparseable_header_prefixed_data_as_blob() {
        // Starts with the revision header but is not a revision; it is a valid
        // content blob (hash matches), as `Store::store_object` would classify it.
        let dir = tempfile::tempdir().unwrap();
        let store = Store::init(dir.path(), "document").unwrap();
        let data = b"verso-rev-v1\nthis is just document text\n";
        let hash = {
            use sha2::Digest;
            hex::encode(sha2::Sha256::digest(data))
        };
        store.store_object(&hash, data).unwrap();
        verify_object_hashes(&store, None).unwrap();
        // The same bytes under the wrong name are still corrupt.
        let wrong = "0".repeat(64);
        std::fs::write(store.verso_dir().join("objects").join(&wrong), data).unwrap();
        assert!(verify_object_hashes(&store, None).is_err());
    }
    use std::fs;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn test_http_client_builds_with_ring_provider() {
        // reqwest builds its rustls config in `build()`, and panics if no
        // crypto provider is installed on the rustls it links. This fails if
        // verso-cli's direct `rustls` dependency drifts to a different major
        // than reqwest's, where `install_default` would hit the wrong crate.
        http_client(true).unwrap();
    }

    #[test]
    fn test_shell_quote_leaves_ordinary_paths_alone() {
        // The common case must stay readable, since this appears in CLI output.
        assert_eq!(shell_quote("doc.md"), "doc.md");
        assert_eq!(shell_quote("notes/my-doc_v2.md"), "notes/my-doc_v2.md");
    }

    #[test]
    fn test_shell_quote_handles_spaces_and_metacharacters() {
        // Unquoted, these would parse as multiple arguments or trigger shell
        // expansion when copied out of the recovery hint.
        assert_eq!(shell_quote("my doc.md"), "'my doc.md'");
        assert_eq!(shell_quote("a&b.md"), "'a&b.md'");
        assert_eq!(shell_quote("$(rm -rf /).md"), "'$(rm -rf /).md'");
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn test_curly_quotes_cannot_end_a_powershell_string() {
        for quote in ['\'', '\u{2018}', '\u{2019}', '\u{201a}', '\u{201b}'] {
            let quoted = quote_for_shell(&format!("a{quote}; b.md"), true);
            assert_eq!(quoted, format!("'a{quote}{quote}; b.md'"));
        }
        assert_eq!(quote_for_shell("a\u{2019}b", false), "'a\u{2019}b'");
        assert_eq!(quote_for_shell("a\u{201d}b", true), "'a\u{201d}b'");
    }

    #[test]
    fn test_no_command_is_shown_for_a_path_with_control_characters() {
        for path in ["a\x1b[2J/doc.md", "a\nb/doc.md", "a\u{202e}/doc.md"] {
            assert_eq!(unshare_command(Path::new(path), "origin"), None);
        }
        let shown = |remote| unshare_command(Path::new("doc.md"), remote);
        assert_eq!(shown("origin").as_deref(), Some("verso unshare doc.md"));
        assert_eq!(
            shown("work").as_deref(),
            Some("verso unshare --remote=work doc.md")
        );
    }

    #[test]
    fn test_shell_quote_escapes_embedded_single_quote() {
        // Single-quoting cannot express a single quote directly; the standard
        // form closes the quote, emits an escaped one, and reopens.
        assert_eq!(shell_quote("it's.md"), r"'it'\''s.md'");
    }

    #[test]
    fn test_default_documents_dir_is_temporary_in_unit_tests() {
        let dir = verso_home().unwrap();
        assert!(dir.starts_with(std::env::temp_dir()), "{}", dir.display());
        assert!(dir.ends_with("verso"), "{}", dir.display());
    }

    #[test]
    fn test_parse_duration_seconds() {
        assert_eq!(
            parse_duration("30s").unwrap(),
            std::time::Duration::from_secs(30)
        );
        assert_eq!(
            parse_duration("30").unwrap(),
            std::time::Duration::from_secs(30)
        );
    }

    #[test]
    fn test_parse_duration_units() {
        assert_eq!(
            parse_duration("5m").unwrap(),
            std::time::Duration::from_secs(300)
        );
        assert_eq!(
            parse_duration("2h").unwrap(),
            std::time::Duration::from_secs(7200)
        );
        assert_eq!(
            parse_duration("500ms").unwrap(),
            std::time::Duration::from_millis(500)
        );
    }

    #[test]
    fn test_parse_duration_rejects_bad_input() {
        assert!(parse_duration("").is_err());
        assert!(parse_duration("abc").is_err());
        assert!(parse_duration("10x").is_err());
        assert!(parse_duration("0s").is_err());
    }

    #[test]
    fn test_parse_duration_rejects_overflow() {
        // u64::MAX hours would overflow when multiplied by 3600.
        let huge = format!("{}h", u64::MAX);
        let err = parse_duration(&huge).unwrap_err();
        assert!(
            format!("{}", err).contains("overflow"),
            "expected overflow error, got: {}",
            err
        );
    }

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn tmp_dir() -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("verso-cli-test-{}-{}", std::process::id(), n));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Initialize a document in a directory with stem "document".
    fn init_in_dir(dir: &Path) {
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        cmd_new(&dir.join("document.md"), true).unwrap();
    }

    /// Copy objects and HEAD from src to dst to create a fork.
    fn fork_repo(src: &Path, dst: &Path) {
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        // Init dst
        init_in_dir(dst);
        let dst_store = Store::open_for_file(&dst.join("document.md")).unwrap();
        let src_store = Store::open_for_file(&src.join("document.md")).unwrap();
        // Copy all objects from src
        dst_store.copy_objects_from(&src_store).unwrap();
        // Point HEAD to same revision
        let head = src_store.read_head().unwrap().unwrap();
        dst_store.write_head(&head).unwrap();
        let rev = src_store.read_revision(&head).unwrap();
        let content = String::from_utf8(src_store.read_object(&rev.content_hash).unwrap()).unwrap();
        dst_store.overwrite_working_copy(&content).unwrap();
    }

    #[test]
    fn test_new_creates_store() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        cmd_new(&dir.join("document.md"), true).unwrap();
        assert!(dir.join(".verso.document").exists());
        assert!(dir.join("document.md").exists());
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        assert!(store.read_head().unwrap().is_some());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_new_with_custom_stem() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        cmd_new(&dir.join("notes.md"), true).unwrap();
        assert!(dir.join(".verso.notes").exists());
        assert!(dir.join("notes.md").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_new_bare_stem_accepted() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        // `verso new notes` (no extension) must be accepted and create notes.md
        cmd_new(&dir.join("notes"), true).unwrap();
        assert!(dir.join(".verso.notes").exists());
        assert!(dir.join("notes.md").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_merge_path_clean() {
        let base_dir = tmp_dir();
        let c_dir = tmp_dir();
        let d_dir = tmp_dir();

        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");

        // Create a base document with shared ancestor
        init_in_dir(&base_dir);
        let base_store = Store::open_for_file(&base_dir.join("document.md")).unwrap();
        base_store
            .overwrite_working_copy("The quick Brown fox jumped over the lazy dog\n")
            .unwrap();
        cmd_commit(base_dir.join("document.md"), Some("base content"), true).unwrap();

        // Fork into c and d
        fork_repo(&base_dir, &c_dir);
        fork_repo(&base_dir, &d_dir);

        // Diverge c: fox -> cat
        let c_store = Store::open_for_file(&c_dir.join("document.md")).unwrap();
        c_store
            .overwrite_working_copy("The quick Brown cat jumped over the lazy dog\n")
            .unwrap();
        cmd_commit(c_dir.join("document.md"), Some("fox to cat"), true).unwrap();

        // Diverge d: dog -> hog
        let d_store = Store::open_for_file(&d_dir.join("document.md")).unwrap();
        d_store
            .overwrite_working_copy("The quick Brown fox jumped over the lazy hog\n")
            .unwrap();
        cmd_commit(d_dir.join("document.md"), Some("dog to hog"), true).unwrap();

        // Merge d into c by path
        cmd_merge(
            c_dir.join("document.md"),
            MergeSource::Copy(d_dir.clone()),
            MergeOptions::default(),
            true,
        )
        .unwrap();

        let merged = c_store.read_working_copy().unwrap();
        assert_eq!(merged, "The quick Brown cat jumped over the lazy hog\n");

        fs::remove_dir_all(&base_dir).unwrap();
        fs::remove_dir_all(&c_dir).unwrap();
        fs::remove_dir_all(&d_dir).unwrap();
    }

    #[test]
    fn test_merge_independent_new_docs_keeps_both_issue_475() {
        // Two people run `verso new doc` separately. Their roots are identical
        // (canonical content "\n"), so the merge base is a blank line, which
        // §8.3.1 treats as an insertion point: both sides survive.
        let alice = tmp_dir();
        let bob = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");

        cmd_new(&alice.join("doc"), true).unwrap();
        fs::write(alice.join("doc.md"), "Alpha line\n").unwrap();
        cmd_commit(alice.join("doc.md"), Some("alpha"), true).unwrap();

        cmd_new(&bob.join("doc"), true).unwrap();
        fs::write(bob.join("doc.md"), "Bravo line\n").unwrap();
        cmd_commit(bob.join("doc.md"), Some("bravo"), true).unwrap();

        let alice_head = Store::open_for_file(&alice.join("doc.md"))
            .unwrap()
            .read_head()
            .unwrap()
            .unwrap();
        let bob_head = Store::open_for_file(&bob.join("doc.md"))
            .unwrap()
            .read_head()
            .unwrap()
            .unwrap();

        cmd_merge(
            alice.join("doc.md"),
            MergeSource::Copy(bob.clone()),
            MergeOptions::default(),
            true,
        )
        .unwrap();

        // The lex-smaller revision's text comes first.
        let expected = if alice_head < bob_head {
            "Alpha line\nBravo line\n"
        } else {
            "Bravo line\nAlpha line\n"
        };
        let merged = fs::read_to_string(alice.join("doc.md")).unwrap();
        assert_eq!(merged, expected);

        fs::remove_dir_all(&alice).unwrap();
        fs::remove_dir_all(&bob).unwrap();
    }

    /// Two stores with no shared history: A's root is "# Alpha", B's
    /// root is "# Beta" and B's next revision is by a different contributor.
    fn unrelated_pair() -> (PathBuf, PathBuf) {
        let dir_a = tmp_dir();
        let dir_b = tmp_dir();
        fs::write(dir_a.join("document.md"), "# Alpha\n\nLine from A.\n").unwrap();
        init_in_dir(&dir_a);
        fs::write(dir_b.join("document.md"), "# Beta\n").unwrap();
        init_in_dir(&dir_b);

        let store_b = Store::open_for_file(&dir_b.join("document.md")).unwrap();
        let mut config = store_b.read_config().unwrap();
        config.author = Some(verso_core::store::AuthorConfig {
            name: "Bob".to_string(),
            email: "bob@example.com".to_string(),
        });
        store_b.write_config(&config).unwrap();
        store_b
            .overwrite_working_copy("# Beta\n\nLine from B.\n")
            .unwrap();
        cmd_commit(dir_b.join("document.md"), Some("from B"), true).unwrap();
        (dir_a, dir_b)
    }

    /// Every file under `dir` with its bytes, for "nothing changed" checks.
    fn snapshot_dir(dir: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
        let mut out = std::collections::BTreeMap::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for entry in fs::read_dir(&d).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    out.insert(path.clone(), fs::read(&path).unwrap());
                }
            }
        }
        out
    }

    fn assert_unrelated_refusal(err: anyhow::Error) {
        let msg = format!("{:#}", err);
        assert!(msg.contains("unrelated histories"), "{msg}");
        assert!(msg.contains("--allow-unrelated"), "{msg}");
    }

    #[test]
    fn test_merge_unrelated_histories_refused_issue_780() {
        let (dir_a, dir_b) = unrelated_pair();
        let before = snapshot_dir(&dir_a);

        for no_auto_resolve in [false, true] {
            let err = cmd_merge(
                dir_a.join("document.md"),
                MergeSource::Copy(dir_b.clone()),
                MergeOptions {
                    no_auto_resolve,
                    allow_unrelated: false,
                },
                true,
            )
            .unwrap_err();
            assert_unrelated_refusal(err);
            // HEAD, working copy, and store (no copied objects, no empty-base
            // revision) are untouched.
            assert_eq!(snapshot_dir(&dir_a), before);
        }

        fs::remove_dir_all(&dir_a).unwrap();
        fs::remove_dir_all(&dir_b).unwrap();
    }

    #[test]
    fn test_merge_unrelated_rev_id_refused_issue_780() {
        // The other history is already in the local store (e.g. after
        // `verso pull` reported Diverged); merging it by rev ID is refused too.
        let (dir_a, dir_b) = unrelated_pair();
        let store_a = Store::open_for_file(&dir_a.join("document.md")).unwrap();
        let store_b = Store::open_for_file(&dir_b.join("document.md")).unwrap();
        store_a.copy_objects_from(&store_b).unwrap();
        let head_b = store_b.read_head().unwrap().unwrap();
        let before = snapshot_dir(&dir_a);

        let err = cmd_merge(
            dir_a.join("document.md"),
            MergeSource::Revision(head_b),
            MergeOptions::default(),
            true,
        )
        .unwrap_err();
        assert_unrelated_refusal(err);
        assert_eq!(snapshot_dir(&dir_a), before);

        fs::remove_dir_all(&dir_a).unwrap();
        fs::remove_dir_all(&dir_b).unwrap();
    }

    #[test]
    fn test_two_store_parents_lookup_issue_780() {
        let (dir_a, dir_b) = unrelated_pair();
        let store_a = Store::open_for_file(&dir_a.join("document.md")).unwrap();
        let store_b = Store::open_for_file(&dir_b.join("document.md")).unwrap();
        let head_a = store_a.read_head().unwrap().unwrap();
        let head_b = store_b.read_head().unwrap().unwrap();
        let mut parents = two_store_parents(&store_a, &store_b);

        // Primary-only and fallback-only revisions both resolve.
        assert_eq!(
            parents(&head_a).unwrap(),
            store_a.read_revision(&head_a).unwrap().parents
        );
        assert_eq!(
            parents(&head_b).unwrap(),
            store_b.read_revision(&head_b).unwrap().parents
        );
        // A revision in neither store is an error, never "no parents".
        let missing = "0".repeat(64);
        let err = parents(&missing).unwrap_err();
        assert!(
            format!("{err:#}").contains("while walking history"),
            "{err:#}"
        );
        // A corrupt copy in the primary is an error too, not a fallback.
        let path = store_a.verso_dir().join("objects").join(&head_b);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "garbage").unwrap();
        assert!(parents(&head_b).is_err());

        fs::remove_dir_all(&dir_a).unwrap();
        fs::remove_dir_all(&dir_b).unwrap();
    }

    /// A FIFO in the other copy's objects must fail the merge, not block it.
    #[cfg(unix)]
    #[test]
    fn test_merge_fifo_object_in_other_copy_fails_issue_780() {
        let (dir_a, dir_b) = unrelated_pair();
        let store_b = Store::open_for_file(&dir_b.join("document.md")).unwrap();
        let head_b = store_b.read_head().unwrap().unwrap();
        let obj = store_b.verso_dir().join("objects").join(&head_b);
        fs::remove_file(&obj).unwrap();
        let status = std::process::Command::new("mkfifo")
            .arg(&obj)
            .status()
            .unwrap();
        assert!(status.success());
        let before = snapshot_dir(&dir_a);

        let err = cmd_merge(
            dir_a.join("document.md"),
            MergeSource::Copy(dir_b.clone()),
            MergeOptions::default(),
            true,
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("not a regular object file"),
            "{err:#}"
        );
        assert_eq!(snapshot_dir(&dir_a), before);

        fs::remove_dir_all(&dir_a).unwrap();
        fs::remove_dir_all(&dir_b).unwrap();
    }

    #[test]
    fn test_merge_missing_parent_is_error_not_unrelated_issue_780() {
        // The other copy's history is truncated: its HEAD's parent is gone.
        // The merge must fail on the missing revision, not report unrelated
        // histories (spec §9.2).
        let (dir_a, dir_b) = unrelated_pair();
        let store_b = Store::open_for_file(&dir_b.join("document.md")).unwrap();
        let head_b = store_b.read_head().unwrap().unwrap();
        let parent = store_b.read_revision(&head_b).unwrap().parents[0].clone();
        fs::remove_file(store_b.verso_dir().join("objects").join(&parent)).unwrap();
        let before = snapshot_dir(&dir_a);

        let err = cmd_merge(
            dir_a.join("document.md"),
            MergeSource::Copy(dir_b.clone()),
            MergeOptions::default(),
            true,
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains(&parent), "{msg}");
        assert!(!msg.contains("unrelated histories"), "{msg}");
        assert_eq!(snapshot_dir(&dir_a), before);

        fs::remove_dir_all(&dir_a).unwrap();
        fs::remove_dir_all(&dir_b).unwrap();
    }

    #[test]
    fn test_diverged_merge_hint_reports_unreadable_history_issue_780() {
        let (dir_a, dir_b) = unrelated_pair();
        let store_a = Store::open_for_file(&dir_a.join("document.md")).unwrap();
        let head_a = store_a.read_head().unwrap().unwrap();
        let missing = "0".repeat(64);

        let hint = format_divergence(
            &store_a.working_copy_path(),
            "origin",
            &head_a,
            &missing,
            history_relation(&store_a, &head_a, &missing),
            false,
        );
        assert!(
            hint.contains("Could not check whether the histories are related"),
            "{hint}"
        );
        assert!(!hint.contains("--allow-unrelated"), "{hint}");

        fs::remove_dir_all(&dir_a).unwrap();
        fs::remove_dir_all(&dir_b).unwrap();
    }

    #[test]
    fn test_diverged_merge_hint_names_document_issue_780() {
        let (dir_a, dir_b) = unrelated_pair();
        let store_a = Store::open_for_file(&dir_a.join("document.md")).unwrap();
        let store_b = Store::open_for_file(&dir_b.join("document.md")).unwrap();
        store_a.copy_objects_from(&store_b).unwrap();
        let head_a = store_a.read_head().unwrap().unwrap();
        let head_b = store_b.read_head().unwrap().unwrap();
        let file = shell_quote(&store_a.working_copy_path().to_string_lossy());

        let path = store_a.working_copy_path();
        let hint_for = |local: &str, remote: &str| {
            format_divergence(
                &path,
                "origin",
                local,
                remote,
                history_relation(&store_a, local, remote),
                false,
            )
        };
        let hint = hint_for(&head_a, &head_b);
        assert!(
            hint.contains(&format!(
                "verso merge --allow-unrelated {} {}",
                file,
                abbreviate(&head_b)
            )),
            "{hint}"
        );

        // Related histories get the plain merge command, also with the file.
        store_b
            .overwrite_working_copy("# Beta\n\nLine from B.\nMore.\n")
            .unwrap();
        cmd_commit(dir_b.join("document.md"), Some("more"), true).unwrap();
        store_a.copy_objects_from(&store_b).unwrap();
        let next_b = store_b.read_head().unwrap().unwrap();
        let hint = hint_for(&head_b, &next_b);
        assert!(
            hint.contains(&format!(
                "Run `verso merge {} {}`",
                file,
                abbreviate(&next_b)
            )),
            "{hint}"
        );

        fs::remove_dir_all(&dir_a).unwrap();
        fs::remove_dir_all(&dir_b).unwrap();
    }

    #[test]
    fn test_merge_unrelated_histories_allowed_issue_780() {
        let (dir_a, dir_b) = unrelated_pair();
        let store_a = Store::open_for_file(&dir_a.join("document.md")).unwrap();
        let head_a = store_a.read_head().unwrap().unwrap();
        let head_b = Store::open_for_file(&dir_b.join("document.md"))
            .unwrap()
            .read_head()
            .unwrap()
            .unwrap();

        cmd_merge(
            dir_a.join("document.md"),
            MergeSource::Copy(dir_b.clone()),
            MergeOptions {
                no_auto_resolve: false,
                allow_unrelated: true,
            },
            true,
        )
        .unwrap();

        let head = store_a.read_head().unwrap().unwrap();
        let mut expected_parents = vec![head_a, head_b];
        expected_parents.sort();
        assert_eq!(
            store_a.read_revision(&head).unwrap().parents,
            expected_parents
        );
        let merged = store_a.read_working_copy().unwrap();
        assert!(
            merged.contains("Line from A.") && merged.contains("Line from B."),
            "{merged}"
        );
        // Pinned: with a zero-line base both documents are pure additions.
        assert_eq!(merged, "# Beta\n\nLine from B.\n# Alpha\n\nLine from A.\n");
        // The empty base is not materialized as a revision.
        let empty_hash = canon::content_hash(&canon::canonicalize(""));
        let old_id =
            objects::Revision::compute_id(&[], "verso-merge", Some("empty-base"), &empty_hash, &[]);
        assert!(store_a.read_revision(&old_id).is_err());

        fs::remove_dir_all(&dir_a).unwrap();
        fs::remove_dir_all(&dir_b).unwrap();
    }

    #[test]
    fn test_text_merge_report() {
        let file = Path::new("doc.md");
        let report = |stats: merge::AutoResolveStats| text_merge_report(&stats, file);
        let lost = || merge::AutoResolveStats {
            lww: 1,
            lww_loser: Some("0123456789abcdef".to_string()),
            ..Default::default()
        };
        let recover =
            "  discarded text from 0123456789ab, recover with: verso show doc.md 0123456789ab\n";

        assert_eq!(report(Default::default()), "");
        assert_eq!(
            report(merge::AutoResolveStats {
                superset: 2,
                ..Default::default()
            }),
            "Merged cleanly (2 conflicts auto-resolved)\n"
        );
        let text = report(lost());
        let expected = "1 overlapping edit(s) resolved (last-writer-wins)\n";
        assert!(text.starts_with(&format!("{expected}{recover}")), "{text}");
        let text = report(merge::AutoResolveStats {
            keep_both: 2,
            ..lost()
        });
        let expected = "Merged cleanly (2 conflicts auto-resolved, 1 overlapping edit(s) resolved last-writer-wins)\n";
        assert!(text.starts_with(&format!("{expected}{recover}")), "{text}");
        // Over the edit distance cap (spec §8.2.1).
        let text = report(merge::AutoResolveStats {
            whole_document: true,
            ..lost()
        });
        assert!(text.contains("replaced the whole document"), "{text}");
        assert!(!text.contains("overlapping"), "{text}");
        assert!(text.contains(recover), "{text}");
    }

    #[test]
    fn test_merge_bundle_unrelated_histories_issue_780() {
        let (dir_a, dir_b) = unrelated_pair();
        let doc_a = dir_a.join("document.md");
        // A comment in the bundle must not be imported by a refused pull.
        cmd_comment_add(
            dir_b.join("document.md"),
            "on B",
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap();
        let bundle = tmp_dir().join("b.verso");
        cmd_pack(
            dir_b.join("document.md"),
            Some(bundle.clone()),
            false,
            AssetsMode::All,
            true,
        )
        .unwrap();
        let before = snapshot_dir(&dir_a);

        let err = cmd_merge(
            doc_a.clone(),
            MergeSource::Copy(bundle.clone()),
            MergeOptions::default(),
            true,
        )
        .unwrap_err();
        assert_unrelated_refusal(err);
        assert_eq!(snapshot_dir(&dir_a), before);

        cmd_merge(
            doc_a.clone(),
            MergeSource::Copy(bundle.clone()),
            MergeOptions {
                no_auto_resolve: false,
                allow_unrelated: true,
            },
            true,
        )
        .unwrap();
        let store_a = Store::open_for_file(&doc_a).unwrap();
        let head = store_a.read_head().unwrap().unwrap();
        assert_eq!(store_a.read_revision(&head).unwrap().parents.len(), 2);
        let merged = store_a.read_working_copy().unwrap();
        assert!(
            merged.contains("Line from A.") && merged.contains("Line from B."),
            "{merged}"
        );

        fs::remove_dir_all(&dir_a).unwrap();
        fs::remove_dir_all(&dir_b).unwrap();
        fs::remove_dir_all(bundle.parent().unwrap()).unwrap();
    }

    #[test]
    fn test_merge_from_dir_without_document() {
        let dir = tmp_dir();
        let not_verso = tmp_dir();

        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);

        // not_verso is just a directory, no .verso.<stem>/ inside
        let result = cmd_merge(
            dir.join("document.md"),
            MergeSource::Copy(not_verso.clone()),
            MergeOptions::default(),
            true,
        );
        // Should fail with a clear "not a verso document" error
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("not a verso document"),
            "expected 'not a verso document' error, got: {}",
            err
        );

        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&not_verso).unwrap();
    }

    #[test]
    fn test_merge_dirty_working_copy() {
        let base_dir = tmp_dir();
        let c_dir = tmp_dir();
        let d_dir = tmp_dir();

        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");

        // Create a base document with shared ancestor
        init_in_dir(&base_dir);
        let base_store = Store::open_for_file(&base_dir.join("document.md")).unwrap();
        base_store
            .overwrite_working_copy("The quick Brown fox jumped over the lazy dog\n")
            .unwrap();
        cmd_commit(base_dir.join("document.md"), Some("base content"), true).unwrap();

        // Fork into c and d
        fork_repo(&base_dir, &c_dir);
        fork_repo(&base_dir, &d_dir);

        // Diverge d: dog -> hog
        let d_store = Store::open_for_file(&d_dir.join("document.md")).unwrap();
        d_store
            .overwrite_working_copy("The quick Brown fox jumped over the lazy hog\n")
            .unwrap();
        cmd_commit(d_dir.join("document.md"), Some("dog to hog"), true).unwrap();

        // Dirty c's working copy without committing
        let c_store = Store::open_for_file(&c_dir.join("document.md")).unwrap();
        c_store
            .overwrite_working_copy("Uncommitted local edit\n")
            .unwrap();

        // Merge should fail because c has uncommitted changes
        let result = cmd_merge(
            c_dir.join("document.md"),
            MergeSource::Copy(d_dir.clone()),
            MergeOptions::default(),
            true,
        );
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("uncommitted changes"),
            "expected 'uncommitted changes' error, got: {}",
            err
        );

        // Working copy should be untouched
        let wc = c_store.read_working_copy().unwrap();
        assert_eq!(wc, "Uncommitted local edit\n");

        fs::remove_dir_all(&base_dir).unwrap();
        fs::remove_dir_all(&c_dir).unwrap();
        fs::remove_dir_all(&d_dir).unwrap();
    }

    #[test]
    fn test_merge_of_asset_free_revisions_keeps_id_unchanged() {
        // Guards against the merge asset-list plumbing changing the ID an
        // asset-free merge produces, since `Revision::compute_id` folds an
        // empty asset list into a byte-identical preimage to the pre-assets
        // format (spec Appendix F).
        let base_dir = tmp_dir();
        let c_dir = tmp_dir();
        let d_dir = tmp_dir();

        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");

        init_in_dir(&base_dir);
        let base_store = Store::open_for_file(&base_dir.join("document.md")).unwrap();
        base_store.overwrite_working_copy("shared\n").unwrap();
        cmd_commit(base_dir.join("document.md"), Some("base"), true).unwrap();

        fork_repo(&base_dir, &c_dir);
        fork_repo(&base_dir, &d_dir);

        let c_store = Store::open_for_file(&c_dir.join("document.md")).unwrap();
        c_store
            .overwrite_working_copy("shared\n\nfrom c\n")
            .unwrap();
        cmd_commit(c_dir.join("document.md"), Some("c edit"), true).unwrap();

        let d_store = Store::open_for_file(&d_dir.join("document.md")).unwrap();
        d_store
            .overwrite_working_copy("shared\n\nfrom d\n")
            .unwrap();
        cmd_commit(d_dir.join("document.md"), Some("d edit"), true).unwrap();

        cmd_merge(
            c_dir.join("document.md"),
            MergeSource::Copy(d_dir.clone()),
            MergeOptions::default(),
            true,
        )
        .unwrap();

        let merged_head = c_store.read_head().unwrap().unwrap();
        let merged_rev = c_store.read_revision(&merged_head).unwrap();
        assert!(merged_rev.assets.is_empty());

        let mut parents = merged_rev.parents.clone();
        parents.sort();
        let expected_id = Revision::compute_id(
            &parents,
            "verso-merge",
            Some("auto-merge"),
            &merged_rev.content_hash,
            &[],
        );
        assert_eq!(
            merged_head, expected_id,
            "asset-free merge revision ID must match today's (pre-assets) preimage"
        );

        fs::remove_dir_all(&base_dir).unwrap();
        fs::remove_dir_all(&c_dir).unwrap();
        fs::remove_dir_all(&d_dir).unwrap();
    }

    #[test]
    fn test_merge_combines_distinct_assets_added_on_both_sides() {
        let base_dir = tmp_dir();
        let c_dir = tmp_dir();
        let d_dir = tmp_dir();

        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");

        init_in_dir(&base_dir);
        let base_store = Store::open_for_file(&base_dir.join("document.md")).unwrap();
        base_store
            .overwrite_working_copy("# Doc\n\nshared\n")
            .unwrap();
        cmd_commit(base_dir.join("document.md"), Some("base"), true).unwrap();

        fork_repo(&base_dir, &c_dir);
        fork_repo(&base_dir, &d_dir);

        // c adds an asset the base never referenced.
        fs::create_dir_all(c_dir.join("assets")).unwrap();
        fs::write(c_dir.join("assets/a.png"), b"AAA").unwrap();
        let c_store = Store::open_for_file(&c_dir.join("document.md")).unwrap();
        c_store
            .overwrite_working_copy("# Doc\n\nshared\n\n![a](assets/a.png)\n")
            .unwrap();
        cmd_commit(c_dir.join("document.md"), Some("add a"), true).unwrap();

        // d adds a different asset.
        fs::create_dir_all(d_dir.join("assets")).unwrap();
        fs::write(d_dir.join("assets/b.png"), b"BBB").unwrap();
        let d_store = Store::open_for_file(&d_dir.join("document.md")).unwrap();
        d_store
            .overwrite_working_copy("# Doc\n\nshared\n\n![b](assets/b.png)\n")
            .unwrap();
        cmd_commit(d_dir.join("document.md"), Some("add b"), true).unwrap();

        cmd_merge(
            c_dir.join("document.md"),
            MergeSource::Copy(d_dir.clone()),
            MergeOptions::default(),
            true,
        )
        .unwrap();

        let merged_head = c_store.read_head().unwrap().unwrap();
        let merged_rev = c_store.read_revision(&merged_head).unwrap();
        let mut paths: Vec<&str> = merged_rev.assets.iter().map(|a| a.path.as_str()).collect();
        paths.sort();
        assert_eq!(
            paths,
            vec!["assets/a.png", "assets/b.png"],
            "merge revision should list assets added on both sides"
        );

        fs::remove_dir_all(&base_dir).unwrap();
        fs::remove_dir_all(&c_dir).unwrap();
        fs::remove_dir_all(&d_dir).unwrap();
    }

    #[test]
    fn test_merge_asset_list_matches_merged_text_not_union_of_parents() {
        // One side drops the document's only reference to an asset; the
        // other side leaves the text (and the asset list) untouched. The
        // merged text has no reference left, so the merge revision's asset
        // list must be empty, not the union of the two parents' lists.
        let base_dir = tmp_dir();
        let c_dir = tmp_dir();
        let d_dir = tmp_dir();

        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");

        init_in_dir(&base_dir);
        fs::create_dir_all(base_dir.join("assets")).unwrap();
        fs::write(base_dir.join("assets/a.png"), b"AAA").unwrap();
        let base_store = Store::open_for_file(&base_dir.join("document.md")).unwrap();
        base_store
            .overwrite_working_copy("# Doc\n\n![a](assets/a.png)\n\nshared tail\n")
            .unwrap();
        cmd_commit(base_dir.join("document.md"), Some("add a"), true).unwrap();

        fork_repo(&base_dir, &c_dir);
        fork_repo(&base_dir, &d_dir);

        // c removes the only reference to the asset.
        let c_store = Store::open_for_file(&c_dir.join("document.md")).unwrap();
        c_store
            .overwrite_working_copy("# Doc\n\nshared tail\n")
            .unwrap();
        cmd_commit(c_dir.join("document.md"), Some("drop reference"), true).unwrap();

        // d makes an unrelated edit elsewhere, leaving the reference intact.
        let d_store = Store::open_for_file(&d_dir.join("document.md")).unwrap();
        d_store
            .overwrite_working_copy("# Doc\n\n![a](assets/a.png)\n\nshared tail, extended\n")
            .unwrap();
        cmd_commit(d_dir.join("document.md"), Some("unrelated edit"), true).unwrap();

        cmd_merge(
            c_dir.join("document.md"),
            MergeSource::Copy(d_dir.clone()),
            MergeOptions::default(),
            true,
        )
        .unwrap();

        let merged_head = c_store.read_head().unwrap().unwrap();
        let merged_rev = c_store.read_revision(&merged_head).unwrap();
        let merged_text = c_store.read_working_copy().unwrap();
        assert!(
            !merged_text.contains("assets/a.png"),
            "merged text should no longer reference the removed asset: {}",
            merged_text
        );
        assert!(
            merged_rev.assets.is_empty(),
            "asset list must match merged text, not the union of the parents' lists: {:?}",
            merged_rev.assets
        );

        fs::remove_dir_all(&base_dir).unwrap();
        fs::remove_dir_all(&c_dir).unwrap();
        fs::remove_dir_all(&d_dir).unwrap();
    }

    #[test]
    fn test_commit_without_message() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        store.overwrite_working_copy("# Updated\n").unwrap();
        cmd_commit(dir.join("document.md"), None, true).unwrap();
        let head = store.read_head().unwrap().unwrap();
        let rev = store.read_revision(&head).unwrap();
        assert_eq!(rev.message, None);
        // Verify round-trip through storage format
        let stored = rev.to_storage_format();
        assert!(!stored.contains("message:"));
        let parsed = Revision::from_storage_format(&stored).unwrap();
        assert_eq!(parsed.message, None);
        assert_eq!(parsed.rev_id, rev.rev_id);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_commit_tracks_referenced_asset() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        fs::create_dir_all(dir.join("assets")).unwrap();
        fs::write(dir.join("assets/pic.png"), b"\x89PNG\r\n\x1a\nFAKE").unwrap();
        store
            .overwrite_working_copy("# Probe\n\n![a picture](assets/pic.png)\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("add asset"), true).unwrap();

        let head = store.read_head().unwrap().unwrap();
        let rev = store.read_revision(&head).unwrap();
        assert_eq!(rev.assets.len(), 1);
        assert_eq!(rev.assets[0].path, "assets/pic.png");

        let blob_path = store
            .verso_dir()
            .join("asset-blobs")
            .join(&rev.assets[0].hash);
        assert!(blob_path.is_file(), "expected blob at {:?}", blob_path);
        let blob = fs::read(&blob_path).unwrap();
        let (hash, size) = objects::compute_asset_hash(&blob);
        assert_eq!(hash, rev.assets[0].hash);
        assert_eq!(size, rev.assets[0].size);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_commit_warns_and_still_commits_on_missing_asset() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        store
            .overwrite_working_copy("# Probe\n\n![missing](assets/missing.png)\n")
            .unwrap();

        // collect_commit_assets returns warnings as data (rather than only
        // printing them) precisely so this can be asserted directly instead
        // of relying on `quiet` being false and capturing process stderr.
        let canonical = canon::canonicalize(&store.read_working_copy().unwrap());
        let head = store.read_head().unwrap().unwrap();
        let head_rev = store.read_revision(&head).unwrap();
        let (_, warnings) = collect_commit_assets(&store, &canonical, &head_rev.assets).unwrap();
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("assets/missing.png") && w.contains("not found on disk")),
            "expected a warning about the missing asset, got: {:?}",
            warnings
        );

        cmd_commit(dir.join("document.md"), Some("broken ref"), true).unwrap();

        let head = store.read_head().unwrap().unwrap();
        let rev = store.read_revision(&head).unwrap();
        assert!(rev.assets.is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_commit_warns_on_image_outside_assets_dirs() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        fs::create_dir_all(dir.join("images")).unwrap();
        fs::write(dir.join("images/screenshot.png"), b"fake png").unwrap();
        store
            .overwrite_working_copy("# Probe\n\n![shot](images/screenshot.png)\n")
            .unwrap();

        cmd_commit(dir.join("document.md"), Some("add screenshot"), true).unwrap();

        let head = store.read_head().unwrap().unwrap();
        let rev = store.read_revision(&head).unwrap();
        assert!(
            rev.assets.is_empty(),
            "image outside assets_dirs should not be tracked"
        );

        let canonical = canon::canonicalize(&store.read_working_copy().unwrap());
        let (_, warnings) = collect_commit_assets(&store, &canonical, &rev.assets).unwrap();
        assert!(
            warnings.iter().any(|w| {
                w.contains("images/screenshot.png")
                    && w.contains("not in a tracked assets directory")
                    && w.contains("\"images\"")
            }),
            "expected an untracked-image warning, got: {:?}",
            warnings
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_commit_no_warning_once_dir_added_to_assets_dirs() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        let mut config = store.read_config().unwrap();
        config.document.assets_dirs = Some(vec!["images".to_string()]);
        store.write_config(&config).unwrap();

        fs::create_dir_all(dir.join("images")).unwrap();
        fs::write(dir.join("images/screenshot.png"), b"fake png").unwrap();
        store
            .overwrite_working_copy("# Probe\n\n![shot](images/screenshot.png)\n")
            .unwrap();

        let canonical = canon::canonicalize(&store.read_working_copy().unwrap());
        let (_, warnings) = collect_commit_assets(&store, &canonical, &[]).unwrap();
        assert!(
            warnings.is_empty(),
            "expected no warnings once dir is tracked, got: {:?}",
            warnings
        );

        cmd_commit(dir.join("document.md"), Some("add screenshot"), true).unwrap();
        let head = store.read_head().unwrap().unwrap();
        let rev = store.read_revision(&head).unwrap();
        assert_eq!(rev.assets.len(), 1);
        assert_eq!(rev.assets[0].path, "images/screenshot.png");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_commit_no_untracked_warning_for_absolute_url_data_uri_or_link() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        store
            .overwrite_working_copy(
                "# Probe\n\n![ext](https://example.com/x.png)\n\n\
                 ![data](data:image/png;base64,AAAA)\n\n\
                 See [also](notes.md).\n",
            )
            .unwrap();

        let canonical = canon::canonicalize(&store.read_working_copy().unwrap());
        let (_, warnings) = collect_commit_assets(&store, &canonical, &[]).unwrap();
        assert!(
            warnings.is_empty(),
            "expected no warnings for excluded reference forms, got: {:?}",
            warnings
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_commit_missing_and_untracked_warnings_are_mutually_exclusive() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        // Nonexistent file, outside any tracked directory: should produce
        // neither warning (§430 V-01 is the wrong complaint here, and
        // "not in a tracked directory" is misleading for a file that
        // doesn't exist anywhere).
        store
            .overwrite_working_copy("# Probe\n\n![gone](images/does-not-exist.png)\n")
            .unwrap();

        let canonical = canon::canonicalize(&store.read_working_copy().unwrap());
        let (_, warnings) = collect_commit_assets(&store, &canonical, &[]).unwrap();
        assert!(
            warnings.is_empty(),
            "expected no warning for a nonexistent, untracked-dir reference, got: {:?}",
            warnings
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_commit_no_untracked_warning_for_root_level_image() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        fs::write(dir.join("screenshot.png"), b"fake png").unwrap();
        store
            .overwrite_working_copy("# Probe\n\n![shot](screenshot.png)\n")
            .unwrap();

        let canonical = canon::canonicalize(&store.read_working_copy().unwrap());
        let (_, warnings) = collect_commit_assets(&store, &canonical, &[]).unwrap();
        assert!(
            warnings.is_empty(),
            "a root-level image has no directory to suggest, so it should not warn: {:?}",
            warnings
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_asset_only_change_creates_new_revision() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        fs::create_dir_all(dir.join("assets")).unwrap();
        fs::write(dir.join("assets/pic.png"), b"v1").unwrap();
        store
            .overwrite_working_copy("# Probe\n\n![a picture](assets/pic.png)\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("add asset"), true).unwrap();
        let first_head = store.read_head().unwrap().unwrap();

        // Markdown is unchanged; only the referenced asset's bytes changed.
        fs::write(dir.join("assets/pic.png"), b"v2").unwrap();
        cmd_commit(dir.join("document.md"), Some("update asset"), true).unwrap();
        let second_head = store.read_head().unwrap().unwrap();

        assert_ne!(first_head, second_head);
        let rev = store.read_revision(&second_head).unwrap();
        assert_eq!(rev.assets.len(), 1);
        let (hash, _) = objects::compute_asset_hash(b"v2");
        assert_eq!(rev.assets[0].hash, hash);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_narrowing_assets_dirs_does_not_drop_still_referenced_head_asset() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        fs::create_dir_all(dir.join("assets")).unwrap();
        fs::create_dir_all(dir.join("media")).unwrap();
        fs::write(dir.join("assets/a.png"), b"a").unwrap();
        fs::write(dir.join("media/m.png"), b"m").unwrap();

        let mut config = store.read_config().unwrap();
        config.document.assets_dirs = Some(vec!["assets".to_string(), "media".to_string()]);
        store.write_config(&config).unwrap();

        store
            .overwrite_working_copy("# Doc\n\n![a](assets/a.png)\n![m](media/m.png)\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("track both"), true).unwrap();
        let head1 = store.read_head().unwrap().unwrap();
        assert_eq!(store.read_revision(&head1).unwrap().assets.len(), 2);

        // Narrow assets_dirs to drop "media" — the Markdown reference to
        // media/m.png is untouched.
        let mut config = store.read_config().unwrap();
        config.document.assets_dirs = Some(vec!["assets".to_string()]);
        store.write_config(&config).unwrap();

        // A commit with no Markdown or asset changes must be a true no-op,
        // not one that silently drops media/m.png from the asset list.
        cmd_commit(dir.join("document.md"), Some("narrowed only"), true).unwrap();
        let head2 = store.read_head().unwrap().unwrap();
        assert_eq!(
            head1, head2,
            "narrowing assets_dirs alone must not create a revision"
        );
        assert_eq!(store.read_revision(&head2).unwrap().assets.len(), 2);

        // status must not report the still-referenced path as de-referenced.
        let head_rev = store.read_revision(&head2).unwrap();
        let canonical = canon::canonicalize(&store.read_working_copy().unwrap());
        let status = asset_status(&store, &canonical, &head_rev.assets).unwrap();
        assert!(status.dereferenced.is_empty());

        // Genuinely removing the reference (not just narrowing config) must
        // still de-reference it correctly.
        store
            .overwrite_working_copy("# Doc\n\n![a](assets/a.png)\n")
            .unwrap();
        cmd_commit(
            dir.join("document.md"),
            Some("actually remove media ref"),
            true,
        )
        .unwrap();
        let head3 = store.read_head().unwrap().unwrap();
        let rev3 = store.read_revision(&head3).unwrap();
        assert_eq!(rev3.assets.len(), 1);
        assert_eq!(rev3.assets[0].path, "assets/a.png");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_narrowing_assets_dirs_still_blocks_new_untracked_file_in_dropped_dir() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        fs::create_dir_all(dir.join("assets")).unwrap();
        fs::create_dir_all(dir.join("media")).unwrap();
        fs::write(dir.join("assets/a.png"), b"a").unwrap();

        // assets_dirs never includes "media" at all in this test, so a
        // brand-new reference under media/ — never tracked in any HEAD
        // revision — must not be picked up by the union-of-directories fix,
        // which only reinstates directories that already contain a tracked
        // asset.
        store
            .overwrite_working_copy("# Doc\n\n![a](assets/a.png)\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("track a"), true).unwrap();

        fs::write(dir.join("media/new.png"), b"n").unwrap();
        store
            .overwrite_working_copy("# Doc\n\n![a](assets/a.png)\n![n](media/new.png)\n")
            .unwrap();
        cmd_commit(
            dir.join("document.md"),
            Some("new media ref, not configured"),
            true,
        )
        .unwrap();

        let head = store.read_head().unwrap().unwrap();
        let rev = store.read_revision(&head).unwrap();
        assert_eq!(
            rev.assets.len(),
            1,
            "a never-tracked file under an unconfigured directory must not be picked up: {:?}",
            rev.assets
        );
        assert_eq!(rev.assets[0].path, "assets/a.png");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_commit_rejects_path_traversal_asset_reference() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        store
            .overwrite_working_copy("# Probe\n\n![evil](assets/../../etc/passwd)\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("evil ref"), true).unwrap();

        let head = store.read_head().unwrap().unwrap();
        let rev = store.read_revision(&head).unwrap();
        assert!(
            rev.assets.is_empty(),
            "path traversal reference must not be tracked"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_status_reports_all_asset_categories() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        fs::create_dir_all(dir.join("assets")).unwrap();
        fs::write(dir.join("assets/keep.png"), b"keep").unwrap();
        fs::write(dir.join("assets/modme.png"), b"before").unwrap();
        fs::write(dir.join("assets/gone.png"), b"gone").unwrap();
        store
            .overwrite_working_copy(
                "# Doc\n\n![keep](assets/keep.png)\n![mod](assets/modme.png)\n![gone](assets/gone.png)\n",
            )
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("track three"), true).unwrap();

        // modify one asset, add a new one on disk, and reference one that no
        // longer exists on disk (while its reference stays in the Markdown).
        fs::write(dir.join("assets/modme.png"), b"after").unwrap();
        fs::write(dir.join("assets/new.png"), b"new").unwrap();
        fs::remove_file(dir.join("assets/gone.png")).unwrap();
        store
            .overwrite_working_copy(
                "# Doc\n\n![keep](assets/keep.png)\n![mod](assets/modme.png)\n![gone](assets/gone.png)\n![new](assets/new.png)\n![missing](assets/absent.png)\n",
            )
            .unwrap();

        let head = store.read_head().unwrap().unwrap();
        let head_rev = store.read_revision(&head).unwrap();
        let canonical = canon::canonicalize(&store.read_working_copy().unwrap());
        let status = asset_status(&store, &canonical, &head_rev.assets).unwrap();

        assert_eq!(status.new, vec!["assets/new.png".to_string()]);
        assert_eq!(status.modified, vec!["assets/modme.png".to_string()]);
        assert_eq!(status.dereferenced, Vec::<String>::new());
        let mut missing_sorted = status.missing.clone();
        missing_sorted.sort();
        assert_eq!(
            missing_sorted,
            vec![
                "assets/absent.png".to_string(),
                "assets/gone.png".to_string()
            ]
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_noop_commit_writes_no_asset_blob() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        // An unreferenced file sits under assets/, and the working copy is
        // untouched since `verso new` (still empty, matching HEAD) — so this
        // commit is a true no-op: no Markdown change, no asset reference.
        fs::create_dir_all(dir.join("assets")).unwrap();
        fs::write(dir.join("assets/unreferenced.png"), b"unreferenced").unwrap();

        let blobs_dir = store.verso_dir().join("asset-blobs");
        assert_eq!(fs::read_dir(&blobs_dir).unwrap().count(), 0);

        cmd_commit(dir.join("document.md"), Some("no-op"), true).unwrap();

        assert_eq!(
            fs::read_dir(&blobs_dir).unwrap().count(),
            0,
            "a no-op commit must not write any asset blob"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_commit_and_status_error_on_assets_dir_outside_root() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        let mut config = store.read_config().unwrap();
        config.document.assets_dirs = Some(vec!["/etc".to_string()]);
        store.write_config(&config).unwrap();

        store.overwrite_working_copy("# Doc\n\nchanged\n").unwrap();
        let commit_err = cmd_commit(dir.join("document.md"), Some("x"), true).unwrap_err();
        assert!(
            commit_err.to_string().contains("relative path"),
            "expected an error surfacing the misconfigured assets_dirs entry, got: {}",
            commit_err
        );

        let status_err = cmd_status(dir.join("document.md")).unwrap_err();
        assert!(
            status_err.to_string().contains("relative path"),
            "expected an error surfacing the misconfigured assets_dirs entry, got: {}",
            status_err
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_asset_leak_via_symlink_outside_its_own_directory_is_rejected() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        // `assets/leak` is a symlink that resolves to a file the current
        // config's assets_dirs would otherwise not scope this reference
        // into — regardless, it must not be tracked as an asset just
        // because the reference text ("assets/leak") looks legitimate.
        fs::create_dir_all(dir.join("assets")).unwrap();
        std::os::unix::fs::symlink(
            store.verso_dir().join("config.toml"),
            dir.join("assets/leak"),
        )
        .unwrap();
        store
            .overwrite_working_copy("# Doc\n\n![x](assets/leak)\n")
            .unwrap();

        cmd_commit(dir.join("document.md"), Some("leaky ref"), true).unwrap();

        let head = store.read_head().unwrap().unwrap();
        let rev = store.read_revision(&head).unwrap();
        assert!(
            rev.assets.is_empty(),
            "a reference resolving outside its own directory via a symlink must not be tracked"
        );
        let blobs: Vec<_> = fs::read_dir(store.verso_dir().join("asset-blobs"))
            .unwrap()
            .collect();
        assert!(
            blobs.is_empty(),
            "config.toml must not have been copied into asset-blobs/"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_status_does_not_misreport_dereferenced_after_assets_dirs_changes() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        fs::create_dir_all(dir.join("assets")).unwrap();
        fs::write(dir.join("assets/pic.png"), b"v1").unwrap();
        store
            .overwrite_working_copy("# Doc\n\n![x](assets/pic.png)\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("track"), true).unwrap();

        // Reconfigure assets_dirs away from "assets" without touching the
        // Markdown or the tracked file — the reference to assets/pic.png
        // is untouched and must not be reported de-referenced just because
        // config no longer scopes new scanning into that directory.
        let mut config = store.read_config().unwrap();
        config.document.assets_dirs = Some(vec!["media".to_string()]);
        store.write_config(&config).unwrap();

        let head = store.read_head().unwrap().unwrap();
        let head_rev = store.read_revision(&head).unwrap();
        let canonical = canon::canonicalize(&store.read_working_copy().unwrap());
        let status = asset_status(&store, &canonical, &head_rev.assets).unwrap();

        assert!(
            status.dereferenced.is_empty(),
            "a HEAD path must not be reported de-referenced solely because assets_dirs changed: {:?}",
            status.dereferenced
        );
        assert!(status.modified.is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_status_reports_both_modified_and_dereferenced_for_same_path() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        fs::create_dir_all(dir.join("assets")).unwrap();
        fs::write(dir.join("assets/pic.png"), b"v1").unwrap();
        store
            .overwrite_working_copy("# Doc\n\n![x](assets/pic.png)\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("track"), true).unwrap();

        // Remove the reference from the Markdown *and* change the file's
        // bytes on disk — per §23.7 these are independent categories, so
        // both must be reported for the same path.
        fs::write(dir.join("assets/pic.png"), b"v2").unwrap();
        store
            .overwrite_working_copy("# Doc\n\nno more picture\n")
            .unwrap();

        let head = store.read_head().unwrap().unwrap();
        let head_rev = store.read_revision(&head).unwrap();
        let canonical = canon::canonicalize(&store.read_working_copy().unwrap());
        let status = asset_status(&store, &canonical, &head_rev.assets).unwrap();

        assert_eq!(status.dereferenced, vec!["assets/pic.png".to_string()]);
        assert_eq!(status.modified, vec!["assets/pic.png".to_string()]);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_migrate_on_current_store_rewrites_assets_dir_alias_idempotently() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        // Simulate a store created before assets_dirs existed: only the
        // deprecated singular alias is set.
        let mut config = store.read_config().unwrap();
        config.document.assets_dir = Some("assets".to_string());
        config.document.assets_dirs = None;
        store.write_config(&config).unwrap();

        // No legacy .verso/ directory exists here — cmd_migrate must still
        // find and rewrite the current .verso.<stem>/config.toml.
        cmd_migrate(dir.join("document.md"), true).unwrap();

        let migrated = store.read_config().unwrap();
        assert_eq!(migrated.document.assets_dir, None);
        assert_eq!(
            migrated.document.assets_dirs,
            Some(vec!["assets".to_string()])
        );

        // Re-running migrate on an already-migrated store must be a no-op,
        // not an error.
        cmd_migrate(dir.join("document.md"), true).unwrap();
        let unchanged = store.read_config().unwrap();
        assert_eq!(
            unchanged.document.assets_dirs,
            Some(vec!["assets".to_string()])
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_migrate_on_current_store_rejects_both_keys() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        let mut config = store.read_config().unwrap();
        config.document.assets_dir = Some("assets".to_string());
        config.document.assets_dirs = Some(vec!["assets".to_string()]);
        store.write_config(&config).unwrap();

        let err = cmd_migrate(dir.join("document.md"), true).unwrap_err();
        assert!(
            err.to_string().contains("both assets_dir and assets_dirs"),
            "unexpected error: {}",
            err
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_commit_and_status_reject_config_with_both_assets_dir_keys() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let mut config = store.read_config().unwrap();
        config.document.assets_dir = Some("assets".to_string());
        config.document.assets_dirs = Some(vec!["assets".to_string()]);
        store.write_config(&config).unwrap();

        store.overwrite_working_copy("# Doc\n\nchanged\n").unwrap();
        let commit_err = cmd_commit(dir.join("document.md"), Some("x"), true).unwrap_err();
        assert!(
            commit_err
                .to_string()
                .contains("both assets_dir and assets_dirs"),
            "unexpected error: {}",
            commit_err
        );

        let status_err = cmd_status(dir.join("document.md")).unwrap_err();
        assert!(
            status_err
                .to_string()
                .contains("both assets_dir and assets_dirs"),
            "unexpected error: {}",
            status_err
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    /// An entry whose path is no longer allowed. A commit drops it, so `status`
    /// has to show a change, and none after the commit.
    #[test]
    fn test_status_and_commit_agree_on_invalid_head_path() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let canonical = "# Doc\n\n![x](assets/../escape.png)\n";
        let head_assets = vec![objects::AssetEntry {
            path: "assets/../escape.png".to_string(),
            hash: "0".repeat(64),
            size: 1,
        }];

        let status = asset_status(&store, canonical, &head_assets).unwrap();
        assert_eq!(status.dereferenced, ["assets/../escape.png"]);
        assert!(status.new.is_empty() && status.missing.is_empty());

        let (assets, warnings) = collect_commit_assets(&store, canonical, &head_assets).unwrap();
        assert!(assets.is_empty());
        assert_eq!(
            warnings,
            ["skipping invalid asset path: assets/../escape.png"]
        );
        let status = asset_status(&store, canonical, &[]).unwrap();
        assert_eq!(status, ops::AssetStatus::default());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_show_assets_reconstructs_old_revision_bytes() {
        let dir = tmp_dir();
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        fs::create_dir_all(dir.join("assets")).unwrap();
        fs::write(dir.join("assets/diagram.png"), b"old bytes").unwrap();
        store
            .overwrite_working_copy("# Doc\n\n![d](assets/diagram.png)\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("v1"), true).unwrap();
        let rev1 = store.read_head().unwrap().unwrap();

        // Replace the asset and commit again; the old blob must remain
        // retrievable via the v1 revision's own recorded hash.
        fs::write(dir.join("assets/diagram.png"), b"new bytes").unwrap();
        cmd_commit(dir.join("document.md"), Some("v2"), true).unwrap();

        let out_dir = tmp_dir();
        cmd_show_assets(dir.join("document.md"), rev1.clone(), Some(out_dir.clone())).unwrap();

        let extracted = fs::read(out_dir.join("assets/diagram.png")).unwrap();
        assert_eq!(extracted, b"old bytes");

        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&out_dir).unwrap();
    }

    #[test]
    fn test_show_assets_no_assets_produces_no_error() {
        let dir = tmp_dir();
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let rev = store.read_head().unwrap().unwrap();

        let out_dir = tmp_dir();
        cmd_show_assets(dir.join("document.md"), rev, Some(out_dir.clone())).unwrap();

        fs::remove_dir_all(&dir).unwrap();
        let _ = fs::remove_dir_all(&out_dir);
    }

    #[test]
    fn test_show_assets_defaults_to_a_fresh_temp_dir() {
        let dir = tmp_dir();
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        fs::create_dir_all(dir.join("assets")).unwrap();
        fs::write(dir.join("assets/diagram.png"), b"bytes").unwrap();
        store
            .overwrite_working_copy("# Doc\n\n![d](assets/diagram.png)\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("v1"), true).unwrap();
        let rev = store.read_head().unwrap().unwrap();

        // No --out: cmd_show_assets must create its own directory and leave
        // it behind (not delete it once the function returns) so the
        // extracted files are actually usable afterward.
        cmd_show_assets(dir.join("document.md"), rev, None).unwrap();

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_show_assets_reports_missing_blob_without_failing() {
        let dir = tmp_dir();
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        fs::create_dir_all(dir.join("assets")).unwrap();
        fs::write(dir.join("assets/diagram.png"), b"bytes").unwrap();
        store
            .overwrite_working_copy("# Doc\n\n![d](assets/diagram.png)\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("v1"), true).unwrap();
        let rev = store.read_head().unwrap().unwrap();

        // Simulate `verso gc --assets` having pruned the blob.
        let head_rev = store.read_revision(&rev).unwrap();
        let blob_path = store
            .verso_dir()
            .join("asset-blobs")
            .join(&head_rev.assets[0].hash);
        fs::remove_file(&blob_path).unwrap();

        let out_dir = tmp_dir();
        // Must report the missing asset rather than erroring out.
        cmd_show_assets(dir.join("document.md"), rev, Some(out_dir.clone())).unwrap();
        assert!(!out_dir.join("assets/diagram.png").exists());

        fs::remove_dir_all(&dir).unwrap();
        let _ = fs::remove_dir_all(&out_dir);
    }

    #[test]
    fn test_show_assets_extracts_present_assets_when_others_are_missing() {
        let dir = tmp_dir();
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        fs::create_dir_all(dir.join("assets")).unwrap();
        fs::write(dir.join("assets/keep.png"), b"keep bytes").unwrap();
        fs::write(dir.join("assets/pruned.png"), b"pruned bytes").unwrap();
        store
            .overwrite_working_copy("# Doc\n\n![k](assets/keep.png)\n![p](assets/pruned.png)\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("v1"), true).unwrap();
        let rev = store.read_head().unwrap().unwrap();

        // Prune just one of the two blobs.
        let head_rev = store.read_revision(&rev).unwrap();
        let pruned = head_rev
            .assets
            .iter()
            .find(|a| a.path == "assets/pruned.png")
            .unwrap();
        fs::remove_file(store.verso_dir().join("asset-blobs").join(&pruned.hash)).unwrap();

        let out_dir = tmp_dir();
        cmd_show_assets(dir.join("document.md"), rev, Some(out_dir.clone())).unwrap();

        assert_eq!(
            fs::read(out_dir.join("assets/keep.png")).unwrap(),
            b"keep bytes"
        );
        assert!(!out_dir.join("assets/pruned.png").exists());

        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&out_dir).unwrap();
    }

    #[test]
    fn test_show_assets_recreates_nested_directories() {
        let dir = tmp_dir();
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        fs::create_dir_all(dir.join("assets/diagrams/nested")).unwrap();
        fs::write(dir.join("assets/diagrams/nested/deep.png"), b"deep bytes").unwrap();
        store
            .overwrite_working_copy("# Doc\n\n![d](assets/diagrams/nested/deep.png)\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("v1"), true).unwrap();
        let rev = store.read_head().unwrap().unwrap();

        let out_dir = tmp_dir();
        cmd_show_assets(dir.join("document.md"), rev, Some(out_dir.clone())).unwrap();

        assert_eq!(
            fs::read(out_dir.join("assets/diagrams/nested/deep.png")).unwrap(),
            b"deep bytes"
        );

        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&out_dir).unwrap();
    }

    #[test]
    fn test_safe_join_rejects_path_escape() {
        let base = tmp_dir();
        assert!(safe_join(&base, "assets/pic.png").is_some());
        assert!(safe_join(&base, "../escape.png").is_none());
        assert!(safe_join(&base, "assets/../../escape.png").is_none());
        assert!(safe_join(&base, "/etc/passwd").is_none());
        // Degenerate inputs resolve to `base` itself rather than being
        // rejected here — `safe_join` alone doesn't treat writing to the
        // output directory's own root as unsafe. `cmd_show_assets` still
        // refuses to write over it in practice, but that's enforced by the
        // separate post-`create_dir_all` containment recheck on
        // `dest.parent()`, not by this function.
        assert_eq!(safe_join(&base, ".").unwrap(), base);
        assert_eq!(safe_join(&base, "").unwrap(), base);
        fs::remove_dir_all(&base).unwrap();
    }

    fn init_doc(dir: &Path) {
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        store.overwrite_working_copy("# Test Doc\n").unwrap();
        cmd_commit(dir.join("document.md"), Some("init content"), true).unwrap();
    }

    #[test]
    fn test_comment_add_document_level() {
        let dir = tmp_dir();
        init_doc(&dir);
        cmd_comment_add(
            dir.join("document.md"),
            "General feedback",
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let comments = store.read_comments().unwrap();
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0]["type"], "comment");
        assert_eq!(comments[0]["body"], "General feedback");
        assert_eq!(comments[0]["status"], "active");
        assert!(comments[0]["anchor"].is_null());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_add_with_line() {
        let dir = tmp_dir();
        init_doc(&dir);
        // Working copy is "# Test Doc\n" — line 1
        cmd_comment_add(
            dir.join("document.md"),
            "Needs work",
            Some(AnchorTarget::Line(1)),
            None,
            None,
            None,
            true,
        )
        .unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let comments = store.read_comments().unwrap();
        assert_eq!(comments.len(), 1);
        let anchor = &comments[0]["anchor"];
        assert!(!anchor.is_null());
        assert_eq!(anchor["exact"], "# Test Doc");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_add_line_out_of_range() {
        let dir = tmp_dir();
        init_doc(&dir);
        let result = cmd_comment_add(
            dir.join("document.md"),
            "Bad line",
            Some(AnchorTarget::Line(99)),
            None,
            None,
            None,
            true,
        );
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("out of range"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_add_with_author_override() {
        let dir = tmp_dir();
        init_doc(&dir);
        cmd_comment_add(
            dir.join("document.md"),
            "Imported comment",
            None,
            Some("Dana Reed <dana@example.com>".to_string()),
            None,
            None,
            true,
        )
        .unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let comments = store.read_comments().unwrap();
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0]["contributor_name"], "Dana Reed");
        assert_eq!(comments[0]["contributor_email"], "dana@example.com");
        // contributor ID should be derived from the overridden email
        let expected_cid = verso_core::objects::compute_contributor_id("dana@example.com");
        assert_eq!(comments[0]["contributor"], expected_cid.as_str());

        // Contributor should be registered
        let contributors = store.read_contributors().unwrap();
        assert!(contributors.iter().any(|c| c.email == "dana@example.com"));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_add_with_timestamp_override() {
        let dir = tmp_dir();
        init_doc(&dir);
        cmd_comment_add(
            dir.join("document.md"),
            "Timestamped comment",
            None,
            None,
            Some("2026-03-03T19:34:00Z".to_string()),
            None,
            true,
        )
        .unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let comments = store.read_comments().unwrap();
        assert_eq!(comments.len(), 1);
        // Timestamp is normalized to millisecond precision
        assert_eq!(comments[0]["created_at"], "2026-03-03T19:34:00.000Z");
        assert_eq!(comments[0]["last_modified"], "2026-03-03T19:34:00.000Z");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_add_with_author_and_timestamp() {
        let dir = tmp_dir();
        init_doc(&dir);
        cmd_comment_add(
            dir.join("document.md"),
            "Full import",
            None,
            Some("Jane Doe <jane@example.com>".to_string()),
            Some("2026-03-03T19:34:00Z".to_string()),
            None,
            true,
        )
        .unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let comments = store.read_comments().unwrap();
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0]["contributor_name"], "Jane Doe");
        assert_eq!(comments[0]["contributor_email"], "jane@example.com");
        assert_eq!(comments[0]["created_at"], "2026-03-03T19:34:00.000Z");
        assert_eq!(comments[0]["last_modified"], "2026-03-03T19:34:00.000Z");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_add_invalid_author_format() {
        let dir = tmp_dir();
        init_doc(&dir);
        let result = cmd_comment_add(
            dir.join("document.md"),
            "Bad author",
            None,
            Some("no-angle-brackets".to_string()),
            None,
            None,
            true,
        );
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("invalid author format"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_add_invalid_timestamp() {
        let dir = tmp_dir();
        init_doc(&dir);
        let result = cmd_comment_add(
            dir.join("document.md"),
            "Bad timestamp",
            None,
            None,
            Some("not-a-timestamp".to_string()),
            None,
            true,
        );
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("invalid ISO 8601"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_add_line_conflicts_with_reply_to() {
        // Replies MUST have a null anchor (spec §15.3); clap rejects the
        // combination up front rather than silently anchoring a reply.
        let result = Cli::try_parse_from([
            "verso",
            "comment",
            "doc.md",
            "add",
            "text",
            "--line",
            "3",
            "--reply-to",
            "abcd1234",
        ]);
        assert!(result.is_err());
    }

    #[test]
    fn test_comment_add_reply_to() {
        let dir = tmp_dir();
        init_doc(&dir);

        // Add a root comment
        cmd_comment_add(
            dir.join("document.md"),
            "Root comment",
            None,
            None,
            Some("2026-03-03T10:00:00Z".to_string()),
            None,
            true,
        )
        .unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let comments = store.read_comments().unwrap();
        let root_id = comments[0]["id"].as_str().unwrap().to_string();
        let root_thread_id = comments[0]["thread_id"].as_str().unwrap().to_string();
        // Root comment's thread_id should equal its own id
        assert_eq!(root_id, root_thread_id);

        // Reply to the root comment
        cmd_comment_add(
            dir.join("document.md"),
            "I agree!",
            None,
            None,
            Some("2026-03-03T10:01:00Z".to_string()),
            Some(root_id.clone()),
            true,
        )
        .unwrap();

        let comments = store.read_comments().unwrap();
        assert_eq!(comments.len(), 2);
        let reply = &comments[1];
        // Reply's thread_id should point to the root's thread_id
        assert_eq!(reply["thread_id"].as_str().unwrap(), root_id);
        // Reply's parent_comment_id should point to the root comment
        assert_eq!(reply["parent_comment_id"].as_str().unwrap(), root_id);
        // Reply should not be the same as the root
        assert_ne!(reply["id"].as_str().unwrap(), root_id);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_add_reply_to_nested() {
        let dir = tmp_dir();
        init_doc(&dir);

        // Root comment
        cmd_comment_add(
            dir.join("document.md"),
            "Thread starter",
            None,
            None,
            Some("2026-03-03T10:00:00Z".to_string()),
            None,
            true,
        )
        .unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let comments = store.read_comments().unwrap();
        let root_id = comments[0]["id"].as_str().unwrap().to_string();

        // First reply
        cmd_comment_add(
            dir.join("document.md"),
            "First reply",
            None,
            None,
            Some("2026-03-03T10:01:00Z".to_string()),
            Some(root_id.clone()),
            true,
        )
        .unwrap();

        let comments = store.read_comments().unwrap();
        let reply1_id = comments[1]["id"].as_str().unwrap().to_string();

        // Nested reply (reply to the first reply)
        cmd_comment_add(
            dir.join("document.md"),
            "Nested reply",
            None,
            None,
            Some("2026-03-03T10:02:00Z".to_string()),
            Some(reply1_id.clone()),
            true,
        )
        .unwrap();

        let comments = store.read_comments().unwrap();
        assert_eq!(comments.len(), 3);
        let nested = &comments[2];
        // Nested reply's thread_id should still point to the root
        assert_eq!(nested["thread_id"].as_str().unwrap(), root_id);
        // parent_comment_id should point to the first reply
        assert_eq!(nested["parent_comment_id"].as_str().unwrap(), reply1_id);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_add_reply_to_prefix_match() {
        let dir = tmp_dir();
        init_doc(&dir);

        cmd_comment_add(
            dir.join("document.md"),
            "Root",
            None,
            None,
            Some("2026-03-03T10:00:00Z".to_string()),
            None,
            true,
        )
        .unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let comments = store.read_comments().unwrap();
        let root_id = comments[0]["id"].as_str().unwrap().to_string();
        // Use first 8 chars as prefix
        let prefix = root_id[..8].to_string();

        cmd_comment_add(
            dir.join("document.md"),
            "Reply via prefix",
            None,
            None,
            Some("2026-03-03T10:01:00Z".to_string()),
            Some(prefix),
            true,
        )
        .unwrap();

        let comments = store.read_comments().unwrap();
        assert_eq!(comments.len(), 2);
        assert_eq!(comments[1]["thread_id"].as_str().unwrap(), root_id);
        assert_eq!(comments[1]["parent_comment_id"].as_str().unwrap(), root_id);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_add_reply_to_not_found() {
        let dir = tmp_dir();
        init_doc(&dir);

        let result = cmd_comment_add(
            dir.join("document.md"),
            "Orphan reply",
            None,
            None,
            None,
            Some("nonexistent1234".to_string()),
            true,
        );
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("no comment found"));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_list_filters_resolved() {
        let dir = tmp_dir();
        init_doc(&dir);
        cmd_comment_add(
            dir.join("document.md"),
            "Active one",
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap();
        cmd_comment_add(
            dir.join("document.md"),
            "Will resolve",
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap();

        // Resolve the second comment
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let comments = store.read_comments().unwrap();
        let second_id = comments[1]["id"].as_str().unwrap().to_string();
        cmd_comment_resolve(dir.join("document.md"), &second_id, true).unwrap();

        // List without --all should show 1
        let comments = store.read_comments().unwrap();
        let active: Vec<_> = comments
            .iter()
            .filter(|c| c["type"] == "comment" && c["status"] == "active")
            .collect();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0]["body"], "Active one");

        // With --all, both should be present
        assert_eq!(
            comments.iter().filter(|c| c["type"] == "comment").count(),
            2
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_resolve() {
        let dir = tmp_dir();
        init_doc(&dir);
        cmd_comment_add(
            dir.join("document.md"),
            "Fix this",
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let comments = store.read_comments().unwrap();
        let id = comments[0]["id"].as_str().unwrap().to_string();

        cmd_comment_resolve(dir.join("document.md"), &id, true).unwrap();

        let comments = store.read_comments().unwrap();
        assert_eq!(comments[0]["status"], "resolved");
        assert!(comments[0]["resolved_by"].as_str().is_some());
        assert!(comments[0]["resolved_at"].as_str().is_some());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_resolve_already_resolved() {
        let dir = tmp_dir();
        init_doc(&dir);
        cmd_comment_add(
            dir.join("document.md"),
            "Fix this",
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let id = store.read_comments().unwrap()[0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        cmd_comment_resolve(dir.join("document.md"), &id, true).unwrap();

        let result = cmd_comment_resolve(dir.join("document.md"), &id, true);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("already resolved"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_resolve_not_found() {
        let dir = tmp_dir();
        init_doc(&dir);
        let result = cmd_comment_resolve(dir.join("document.md"), "nonexistent12345", true);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("no comment found"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_add_line_rejects_uncommitted_changes() {
        let dir = tmp_dir();
        init_doc(&dir);
        // Dirty the working copy without committing
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        store
            .overwrite_working_copy("# Test Doc\n\nNew paragraph.\n")
            .unwrap();

        let result = cmd_comment_add(
            dir.join("document.md"),
            "Comment",
            Some(AnchorTarget::Line(1)),
            None,
            None,
            None,
            true,
        );
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("uncommitted changes"));
        fs::remove_dir_all(&dir).unwrap();
    }

    fn init_doc_with(dir: &Path, content: &str) -> Store {
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        store.overwrite_working_copy(content).unwrap();
        cmd_commit(dir.join("document.md"), Some("content"), true).unwrap();
        store
    }

    fn build_anchor(store: &Store, line: usize) -> Result<Anchor> {
        comment_anchor(store, &AnchorTarget::Line(line))
    }

    fn build_quote_anchor(store: &Store, quote: &str, n: Option<usize>) -> Result<Anchor> {
        let target = AnchorTarget::Quote {
            text: quote.to_string(),
            occurrence: n,
        };
        comment_anchor(store, &target)
    }

    fn suggest_line(file: PathBuf, line: usize, replacement: &str, quiet: bool) -> Result<()> {
        cmd_suggest_create(file, &AnchorTarget::Line(line), replacement, quiet)
    }

    fn add_quote_comment(dir: &Path, quote: &str) -> Result<()> {
        cmd_comment_add(
            dir.join("document.md"),
            "nit",
            Some(AnchorTarget::Quote {
                text: quote.to_string(),
                occurrence: None,
            }),
            None,
            None,
            None,
            true,
        )
    }

    #[test]
    fn test_comment_add_quote_span() {
        let dir = tmp_dir();
        let store = init_doc_with(&dir, "# Title\n\nThe quick brown fox.\n");
        add_quote_comment(&dir, "quick brown").unwrap();

        let comments = store.read_comments().unwrap();
        assert_eq!(comments.len(), 1);
        let anchor = &comments[0]["anchor"];
        assert_eq!(anchor["exact"], "quick brown");
        assert_eq!(anchor["prefix"], "The ");
        assert_eq!(anchor["suffix"], " fox.");
        assert_eq!(anchor["start"], 13);
        assert_eq!(anchor["end"], 24);
        assert_eq!(anchor["rev"], store.read_head().unwrap().unwrap().as_str());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_add_quote_full_line_matches_line_anchor() {
        let dir = tmp_dir();
        let store = init_doc_with(
            &dir,
            "# Title\n\nFirst line of the block.\nSecond line here.\nThird line.\n\nOther.\n",
        );
        let by_line = build_anchor(&store, 4).unwrap();
        let by_quote = build_quote_anchor(&store, "Second line here.", None).unwrap();
        assert_eq!(
            serde_json::to_value(&by_line).unwrap(),
            serde_json::to_value(&by_quote).unwrap()
        );
        assert_eq!(by_quote.prefix, "First line of the block.\n");
        assert_eq!(by_quote.suffix, "\nThird line.");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_add_quote_non_ascii_offsets() {
        let dir = tmp_dir();
        let store = init_doc_with(&dir, "Le café — 🎉 quick brown fox.\n");
        let anchor = build_quote_anchor(&store, "quick brown", None).unwrap();
        // "Le café — 🎉 " is 12 USVs (17 bytes, 13 UTF-16 code units)
        assert_eq!(anchor.start, 12);
        assert_eq!(anchor.end, 23);
        assert_eq!(anchor.prefix, "Le café — 🎉 ");
        assert_eq!(anchor.suffix, " fox.");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_add_quote_canonicalizes_quote() {
        let dir = tmp_dir();
        let store = init_doc_with(&dir, "Alpha beta\nGamma delta.\n");
        // CRLF and trailing whitespace before the line break, as copied from
        // a working copy that hasn't been canonicalized
        let anchor = build_quote_anchor(&store, "beta \t\r\nGamma", None).unwrap();
        assert_eq!(anchor.exact, "beta\nGamma");
        assert_eq!(anchor.start, 6);
        // Decomposed é (e + U+0301) matches the NFC content
        let store2_dir = tmp_dir();
        let store2 = init_doc_with(&store2_dir, "Un café noir.\n");
        let anchor = build_quote_anchor(&store2, "cafe\u{0301} noir", None).unwrap();
        assert_eq!(anchor.exact, "café noir");
        assert_eq!(anchor.start, 3);
        assert_eq!(anchor.end, 12);
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&store2_dir).unwrap();
    }

    #[test]
    fn test_comment_add_quote_keeps_trailing_space() {
        let dir = tmp_dir();
        let store = init_doc_with(&dir, "The quick brown fox.\n");
        let anchor = build_quote_anchor(&store, "quick ", None).unwrap();
        assert_eq!(anchor.exact, "quick ");
        assert_eq!(anchor.suffix, "brown fox.");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_add_quote_rejects_edge_line_breaks() {
        let dir = tmp_dir();
        init_doc_with(&dir, "Line one.\nLine two.\n");
        for quote in ["\nLine two", "Line one.\n", "Line two.\n"] {
            let err = add_quote_comment(&dir, quote).unwrap_err().to_string();
            assert!(err.contains("line break"), "{quote:?}: {err}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_add_quote_line_parity_at_document_edges() {
        let dir = tmp_dir();
        let store = init_doc_with(&dir, "Première ligne — été.\nSecond.\n\nLast line ñ.\n");
        for (line, quote) in [(1, "Première ligne — été."), (4, "Last line ñ.")] {
            let by_line = build_anchor(&store, line).unwrap();
            let by_quote = build_quote_anchor(&store, quote, None).unwrap();
            assert_eq!(
                serde_json::to_value(&by_line).unwrap(),
                serde_json::to_value(&by_quote).unwrap(),
                "line {line}"
            );
        }
        let first = build_quote_anchor(&store, "Première", None).unwrap();
        assert_eq!((first.start, first.prefix.as_str()), (0, ""));
        let last = build_quote_anchor(&store, "ñ.", None).unwrap();
        assert_eq!(last.suffix, "");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_add_quote_context_clamped_to_64_usvs() {
        let dir = tmp_dir();
        let before = "é".repeat(100);
        let after = "ü".repeat(100);
        let store = init_doc_with(&dir, &format!("Intro.\n\n{before} target {after}\n"));
        let anchor = build_quote_anchor(&store, "target", None).unwrap();
        assert_eq!(anchor.start, 8 + 101);
        assert_eq!(anchor.prefix, format!("{} ", "é".repeat(63)));
        assert_eq!(anchor.suffix, format!(" {}", "ü".repeat(63)));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_add_quote_counts_overlapping_multibyte_matches() {
        let dir = tmp_dir();
        init_doc_with(&dir, "ééé\n");
        let err = add_quote_comment(&dir, "éé").unwrap_err().to_string();
        assert!(err.contains("matches 2 places"), "{err}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_canonicalize_quote_strips_all_leading_boms() {
        // Must agree with `canon::canonicalize` (§3.1), or a quote copied
        // from `\u{FEFF}\u{FEFF}Hello` would not match the stored `Hello`.
        assert_eq!(canonicalize_quote("\u{FEFF}\u{FEFF}Hello"), "Hello");
        assert_eq!(canonicalize_quote("\u{FEFF}Hello"), "Hello");
        assert_eq!(canonicalize_quote("a\u{FEFF}b"), "a\u{FEFF}b");
    }

    #[test]
    fn test_comment_add_quote_interior_feff_is_exact() {
        let dir = tmp_dir();
        let store = init_doc_with(&dir, "Hello\nx\u{FEFF}\u{FEFF}Hello\n");
        // HEAD has the U+FEFFs as content: the quote matches exactly there,
        // not the unrelated earlier `Hello`.
        let a = build_quote_anchor(&store, "\u{FEFF}\u{FEFF}Hello", Some(1)).unwrap();
        assert_eq!((a.start, a.end), (7, 14));
        // A copied BOM that HEAD lacks is still stripped.
        let dir2 = tmp_dir();
        let store2 = init_doc_with(&dir2, "Hello\n");
        let b = build_quote_anchor(&store2, "\u{FEFF}\u{FEFF}Hello", None).unwrap();
        assert_eq!((b.start, b.end), (0, 5));
        // Edge checks apply to the effective quote, not the stripped one.
        let dir3 = tmp_dir();
        let store3 = init_doc_with(&dir3, "x\u{FEFF}\nHello\ny\u{FEFF}\n");
        let c = build_quote_anchor(&store3, "\u{FEFF}\nHello", None).unwrap();
        assert_eq!((c.start, c.end), (1, 8));
        let d = build_quote_anchor(&store3, "\u{FEFF}", Some(2)).unwrap();
        assert_eq!((d.start, d.end), (10, 11));
    }

    #[test]
    fn test_comment_add_quote_not_found() {
        let dir = tmp_dir();
        let store = init_doc_with(&dir, "The quick brown fox.\n");
        let err = add_quote_comment(&dir, "slow green").unwrap_err();
        assert_eq!(
            err.to_string(),
            "quoted text \"slow green\" not found in HEAD"
        );
        assert!(store.read_comments().unwrap().is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_add_quote_multiple_matches() {
        let dir = tmp_dir();
        let store = init_doc_with(&dir, "The fox saw a fox.\n\nAnother fox.\n");
        let err = add_quote_comment(&dir, "fox").unwrap_err().to_string();
        assert!(err.contains("matches 3 places"), "{err}");
        assert!(err.contains("longer quote"), "{err}");
        assert!(store.read_comments().unwrap().is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_add_quote_counts_overlapping_matches() {
        let dir = tmp_dir();
        init_doc_with(&dir, "aaa\n");
        let err = add_quote_comment(&dir, "aa").unwrap_err().to_string();
        assert!(err.contains("matches 2 places"), "{err}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_add_quote_empty() {
        let dir = tmp_dir();
        init_doc_with(&dir, "The quick brown fox.\n");
        for quote in ["", "   ", "\n"] {
            let err = add_quote_comment(&dir, quote).unwrap_err().to_string();
            assert!(err.contains("empty"), "{quote:?}: {err}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_add_quote_crosses_paragraph() {
        let dir = tmp_dir();
        let store = init_doc_with(
            &dir,
            "Intro. First paragraph.\n\nSecond paragraph. Outro.\n",
        );
        let anchor = build_quote_anchor(&store, "paragraph.\n\nSecond", None).unwrap();
        assert_eq!(anchor.exact, "paragraph.\n\nSecond");
        assert_eq!((anchor.start, anchor.end), (13, 31));
        // Prefix is clamped to the first block, suffix to the last
        assert_eq!(anchor.prefix, "Intro. First ");
        assert_eq!(anchor.suffix, " paragraph. Outro.");
        // 3+ blank lines in the quote collapse to 2 like the content does
        let dir2 = tmp_dir();
        let store2 = init_doc_with(&dir2, "Alpha end.\n\n\nBeta start.\n");
        let anchor = build_quote_anchor(&store2, "end.\n\n\n\n\nBeta", None).unwrap();
        assert_eq!(anchor.exact, "end.\n\n\nBeta");
        assert_eq!(anchor.prefix, "Alpha ");
        assert_eq!(anchor.suffix, " start.");
        fs::remove_dir_all(&dir2).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_add_quote_lists_candidates() {
        let dir = tmp_dir();
        init_doc_with(&dir, "The fox saw a fox.\n\nAnother fox.\n");
        let err = add_quote_comment(&dir, "fox").unwrap_err().to_string();
        assert!(err.contains("\"fox\" matches 3 places"), "{err}");
        assert!(err.contains("--occurrence N"), "{err}");
        assert!(err.contains("] line 1: The [fox] saw a fox."), "{err}");
        assert!(err.contains("] line 1: The fox saw a [fox]."), "{err}");
        let token = &verso_core::blocks::split("Another fox.\n")[0].token;
        let third = format!("  3. [{token}] line 3: Another [fox].");
        assert!(err.contains(&third), "{err}");
        // Long lines are shortened around the match
        let dir2 = tmp_dir();
        let long = format!("{} needle {}", "a".repeat(40), "b".repeat(40));
        init_doc_with(&dir2, &format!("{long}\n\n{long}\n"));
        let err = add_quote_comment(&dir2, "needle").unwrap_err().to_string();
        let expected = format!("line 3: …{} [needle] {}…", "a".repeat(23), "b".repeat(23));
        assert!(err.contains(&expected), "{err}");
        fs::remove_dir_all(&dir2).unwrap();
        // Many matches: the list is capped
        let dir3 = tmp_dir();
        init_doc_with(&dir3, &"x\n".repeat(25));
        let err = add_quote_comment(&dir3, "x").unwrap_err().to_string();
        assert!(err.contains("matches 25 places"), "{err}");
        assert!(
            err.contains("\n  20. [") && err.contains("] line 20: [x]"),
            "{err}"
        );
        assert!(!err.contains("  21."), "{err}");
        assert!(
            err.ends_with("  … and 5 more (use a longer quote to narrow it down)"),
            "{err}"
        );
        fs::remove_dir_all(&dir3).unwrap();
        // Tabs and line breaks are escaped the same way in the header and list
        let dir3 = tmp_dir();
        init_doc_with(&dir3, "a\tb\nc\n\na\tb\nc\n");
        let err = add_quote_comment(&dir3, "a\tb\nc").unwrap_err().to_string();
        assert!(err.contains("quoted text \"a\\tb\\nc\" matches 2"), "{err}");
        assert!(err.contains("] line 1: [a\\tb\\nc]"), "{err}");
        fs::remove_dir_all(&dir3).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_add_quote_occurrence() {
        let dir = tmp_dir();
        let store = init_doc_with(&dir, "Ça fox saw a fox.\n\nAnother fox.\n");
        let second = build_quote_anchor(&store, "fox", Some(2)).unwrap();
        assert_eq!((second.start, second.end), (13, 16));
        assert_eq!(second.prefix, "Ça fox saw a ");
        assert_eq!(second.suffix, ".");
        let third = build_quote_anchor(&store, "fox", Some(3)).unwrap();
        assert_eq!((third.start, third.end), (27, 30));
        assert_eq!(third.prefix, "Another ");
        // --occurrence 1 on a unique quote is fine
        assert_eq!(build_quote_anchor(&store, "saw", Some(1)).unwrap().start, 7);
        for (n, msg) in [
            (
                4,
                "--occurrence 4 is out of range: quoted text \"fox\" matches 3 places",
            ),
            (0, "1-based"),
        ] {
            let err = build_quote_anchor(&store, "fox", Some(n))
                .unwrap_err()
                .to_string();
            assert!(err.contains(msg), "{n}: {err}");
        }
        let err = build_quote_anchor(&store, "saw", Some(2))
            .unwrap_err()
            .to_string();
        assert!(err.contains("matches 1 place in HEAD"), "{err}");

        // End to end through cmd_comment_add
        cmd_comment_add(
            dir.join("document.md"),
            "nit",
            Some(AnchorTarget::Quote {
                text: "fox".to_string(),
                occurrence: Some(3),
            }),
            None,
            None,
            None,
            true,
        )
        .unwrap();
        let comments = store.read_comments().unwrap();
        assert_eq!(comments[0]["anchor"]["start"], 27);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_add_quote_occurrence_requires_quote() {
        let base = ["verso", "comment", "doc.md", "add", "text"];
        let parse = |extra: &[&str]| {
            let mut args = base.to_vec();
            args.extend_from_slice(extra);
            Cli::try_parse_from(args)
        };
        assert!(parse(&["--occurrence", "2"]).is_err());
        assert!(parse(&["--line", "1", "--occurrence", "2"]).is_err());
        assert!(parse(&["--quote", "x", "--occurrence", "2"]).is_ok());
    }

    #[test]
    fn test_comment_add_quote_survives_commit() {
        let dir = tmp_dir();
        let store = init_doc_with(&dir, "# Title\n\nThe quick brown fox.\n\nTail.\n");
        add_quote_comment(&dir, "fox.\n\nTail").unwrap();
        store
            .overwrite_working_copy(
                "# Title\n\nNew intro paragraph.\n\nThe quick brown fox.\n\nTail.\n",
            )
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("edit"), true).unwrap();

        let head = store.read_head().unwrap().unwrap();
        let comments = store.read_comments().unwrap();
        let latest = comments.last().unwrap();
        let anchor = &latest["anchor"];
        assert_eq!(anchor["rev"], head.as_str());
        assert_eq!(anchor["exact"], "fox.\n\nTail");
        let content = store.read_working_copy().unwrap();
        let start = anchor["start"].as_u64().unwrap() as usize;
        let end = anchor["end"].as_u64().unwrap() as usize;
        let span: String = content.chars().skip(start).take(end - start).collect();
        assert_eq!(span, "fox.\n\nTail");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_add_quote_within_multiline_block() {
        let dir = tmp_dir();
        let store = init_doc_with(&dir, "One two\nthree four\n\nNext.\n");
        let anchor = build_quote_anchor(&store, "two\nthree", None).unwrap();
        assert_eq!(anchor.start, 4);
        assert_eq!(anchor.end, 13);
        assert_eq!(anchor.prefix, "One ");
        assert_eq!(anchor.suffix, " four");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_add_quote_rejects_uncommitted_changes() {
        let dir = tmp_dir();
        let store = init_doc_with(&dir, "The quick brown fox.\n");
        store
            .overwrite_working_copy("The quick brown fox.\n\nMore.\n")
            .unwrap();
        let err = add_quote_comment(&dir, "quick").unwrap_err().to_string();
        assert!(err.contains("uncommitted changes"), "{err}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_add_quote_conflicts_with_line_and_reply_to() {
        let base = ["verso", "comment", "doc.md", "add", "text", "--quote", "x"];
        let with = |extra: &[&str]| {
            let mut args = base.to_vec();
            args.extend_from_slice(extra);
            Cli::try_parse_from(args)
        };
        assert!(with(&[]).is_ok());
        assert!(with(&["--line", "3"]).is_err());
        assert!(with(&["--reply-to", "abcd1234"]).is_err());
        // Short form
        assert!(Cli::try_parse_from(["verso", "comment", "doc.md", "add", "t", "-q", "x"]).is_ok());
        // Quotes copied from list items or dash-led text start with '-'
        for quote in ["- Buy milk", "-- note", "-x"] {
            let parsed =
                Cli::try_parse_from(["verso", "comment", "doc.md", "add", "t", "--quote", quote]);
            match parsed.map(|c| c.command) {
                Ok(Command::Comment {
                    action: CommentAction::Add { quote: q, .. },
                    ..
                }) => assert_eq!(q.as_deref(), Some(quote)),
                Ok(_) => panic!("unexpected command for {quote:?}"),
                Err(e) => panic!("{quote:?} rejected: {e}"),
            }
        }
    }

    #[test]
    fn test_comment_add_line_rejects_empty_line() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        // Create a doc with a blank line
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        store
            .overwrite_working_copy("# Title\n\nParagraph.\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("add content"), true).unwrap();

        // Line 2 is the blank line between heading and paragraph
        let result = cmd_comment_add(
            dir.join("document.md"),
            "Comment",
            Some(AnchorTarget::Line(2)),
            None,
            None,
            None,
            true,
        );
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("blank"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_resolve_rejects_non_active_status() {
        let dir = tmp_dir();
        init_doc(&dir);
        // Manually append a comment with status "deleted"
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        store.append_comment(
            r#"{"id":"deadbeef01234567","type":"comment","thread_id":"deadbeef01234567","parent_comment_id":null,"contributor":"c7a3f9b2e1d04f6a","body":"deleted one","created_at":"2026-01-01T00:00:00.000Z","last_modified":"2026-01-01T00:00:00.000Z","anchor":null,"status":"deleted","resolved_at":null,"resolved_by":null,"deleted_at":"2026-01-01T00:00:00.000Z"}"#
        ).unwrap();

        let result = cmd_comment_resolve(dir.join("document.md"), "deadbeef01234567", true);
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("cannot be resolved"),
            "expected 'cannot be resolved' error, got: {}",
            msg
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A legacy store may hold a revision with a malformed parent list (readable via
    /// the lenient parser). Creating a bundle or push payload from it must fail up front.
    #[test]
    fn test_bundle_and_push_reject_legacy_malformed_parents() {
        // (case label, builds the parent list from two real revision ids, expected error text)
        type Case = (&'static str, fn(&str, &str) -> Vec<String>, &'static str);
        let cases: [Case; 3] = [
            (
                "duplicate",
                |a, _| vec![a.to_string(), a.to_string()],
                "duplicate parent",
            ),
            (
                "unsorted",
                |a, b| {
                    let mut v = vec![a.to_string(), b.to_string()];
                    v.sort();
                    v.reverse();
                    v
                },
                "out of lexicographic order",
            ),
            (
                "malformed",
                |a, _| vec![a.to_string(), "XYZ".to_string()],
                "malformed parent id",
            ),
        ];
        for (label, make_parents, expected) in cases {
            let dir = tmp_dir();
            init_in_dir(&dir);
            let file = dir.join("document.md");
            let store = Store::open_for_file(&file).unwrap();
            let root = store.read_head().unwrap().unwrap();
            store.overwrite_working_copy("# Doc\n\nedit\n").unwrap();
            cmd_commit(file.clone(), Some("edit"), true).unwrap();
            let head = store.read_head().unwrap().unwrap();
            let head_rev = store.read_revision(&head).unwrap();

            let parents = make_parents(&root, &head);
            let rev_id = Revision::compute_id(
                &parents,
                &head_rev.contributor,
                None,
                &head_rev.content_hash,
                &[],
            );
            let bad = Revision {
                rev_id: rev_id.clone(),
                parents,
                message: None,
                assets: vec![],
                ..head_rev
            };
            // Bypass `store_object`'s validation to simulate pre-validation data.
            // Coupled to the on-disk layout (`objects/<id>`).
            // `to_storage_format` always emits sorted parents, so for the unsorted
            // case rewrite the parent lines in descending order by hand.
            let mut text = bad.to_storage_format();
            if label == "unsorted" {
                let mut parent_lines: Vec<&str> =
                    text.lines().filter(|l| l.starts_with("parent:")).collect();
                let sorted = parent_lines.clone();
                parent_lines.reverse();
                text = text.replace(
                    &format!("{}\n{}\n", sorted[0], sorted[1]),
                    &format!("{}\n{}\n", parent_lines[0], parent_lines[1]),
                );
            }
            fs::write(store.verso_dir().join("objects").join(&rev_id), text).unwrap();
            store.write_head(&rev_id).unwrap();
            assert!(store.read_revision(&rev_id).is_ok(), "{label}");

            let err = cmd_pack(file.clone(), None, true, AssetsMode::Head, true).expect_err(label);
            assert!(format!("{err:#}").contains(expected), "{label}: {err:#}");

            let err = cmd_pack(
                file.clone(),
                Some(dir.join("out.bundle")),
                false,
                AssetsMode::All,
                true,
            )
            .unwrap_err();
            assert!(format!("{err:#}").contains(expected), "{label}: {err:#}");

            let err = collect_revision_objects(&store, &rev_id, None).unwrap_err();
            assert!(format!("{err:#}").contains(expected), "{label}: {err:#}");
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn test_pack_unpack_round_trip() {
        let dir = tmp_dir();
        let dest_dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");

        // Create a doc with multiple revisions
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        store
            .overwrite_working_copy("# Test Doc\n\nFirst edit.\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("first edit"), true).unwrap();
        store
            .overwrite_working_copy("# Test Doc\n\nSecond edit.\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("second edit"), true).unwrap();

        let orig_head = store.read_head().unwrap().unwrap();
        let orig_content = store.read_working_copy().unwrap();

        // Pack
        cmd_pack(dir.join("document.md"), None, false, AssetsMode::All, true).unwrap();
        let bundle_path = dir.join("document.verso");
        assert!(bundle_path.exists());

        // Copy bundle to dest_dir so unpack extracts there
        let dest_bundle = dest_dir.join("document.verso");
        fs::copy(&bundle_path, &dest_bundle).unwrap();
        cmd_unpack(dest_bundle, false, true).unwrap();

        // Verify round-trip
        let unpacked_store = Store::open_for_file(&dest_dir.join("document.md")).unwrap();
        let unpacked_head = unpacked_store.read_head().unwrap().unwrap();
        let unpacked_content = unpacked_store.read_working_copy().unwrap();

        assert_eq!(orig_head, unpacked_head);
        assert_eq!(orig_content, unpacked_content);

        // Verify all revisions are present by walking the DAG
        let mut queue = std::collections::VecDeque::new();
        let mut count = 0u32;
        let mut visited = std::collections::HashSet::new();
        queue.push_back(unpacked_head);
        while let Some(rev_id) = queue.pop_front() {
            if !visited.insert(rev_id.clone()) {
                continue;
            }
            let rev = unpacked_store.read_revision(&rev_id).unwrap();
            count += 1;
            // Verify content blob exists
            unpacked_store.read_object(&rev.content_hash).unwrap();
            for parent in &rev.parents {
                queue.push_back(parent.clone());
            }
        }
        assert_eq!(count, 3); // initial + first edit + second edit

        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&dest_dir).unwrap();
    }

    fn alice(agent: Option<&str>) -> Contributor {
        Contributor {
            id: "fa72eac7a672613c".to_string(),
            name: "Alice".to_string(),
            email: "alice@example.com".to_string(),
            agent: agent.map(str::to_string),
        }
    }

    /// Write a bundle beside `store` that is extracted, with a file `is-new`,
    /// and only then found to have no HEAD revision.
    fn bundle_without_head(store: &Store) -> PathBuf {
        let mut tar = tar::Builder::new(Vec::new());
        let manifest = br#"{"format":"verso-bundle","format_version":"1.1"}"#;
        let config = fs::read(store.verso_dir().join("config.toml")).unwrap();
        for (path, data) in [
            ("manifest.json", &manifest[..]),
            ("config.toml", &config),
            ("HEAD", b"null\n"),
            ("is-new", b""),
            // Left out: it would be in the way of the new store's own.
            ("lock/ignored", b""),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            tar.append_data(&mut header, path, data).unwrap();
        }
        let packed = zstd::encode_all(&tar.into_inner().unwrap()[..], 0).unwrap();
        let bundle = store.root.join(format!("{}.verso", store.stem));
        fs::write(&bundle, packed).unwrap();
        bundle
    }

    /// Whatever `unpack` changes in the bundle's config, it keeps the rest.
    #[test]
    fn test_unpack_keeps_comments_and_unknown_settings() {
        let text = "# Ours\nspec_version = \"1.0\"\n\n[sync] # how\nx-every = 5\n\
                    excluded = false\n\n[remotes]\n# main\n\
                    origin = { url = \"https://a.example\", doc_id = \"abc\", x-region = \"eu\" } # a\n\n\
                    # Team\n[x-team]\nowner = \"docs\"\n";
        let auto_push = |text: &str| text.replace("\"eu\"", "\"eu\", auto_push = false");
        let excluded = |text: &str| text.replace("excluded = false", "excluded = true");
        for (is_excluded, is_auto_push_off, expected) in [
            // Without a store to replace, `excluded = false` is left out.
            (None, false, text.replace("excluded = false\n", "")),
            (Some(false), true, auto_push(text)),
            (Some(true), false, excluded(text)),
            (Some(true), true, auto_push(&excluded(text))),
        ] {
            let dir = tempfile::tempdir().unwrap();
            init_in_dir(dir.path());
            let file = dir.path().join("document.md");
            let store = Store::open_for_file(&file).unwrap();
            let path = store.verso_dir().join("config.toml");
            fs::write(&path, text).unwrap();
            cmd_pack(file, None, false, AssetsMode::All, true).unwrap();
            match is_excluded {
                None => fs::remove_dir_all(store.verso_dir()).unwrap(),
                Some(is_excluded) => {
                    let mut config = store.read_config().unwrap();
                    config.sync.excluded = Some(is_excluded);
                    config.sync.auto_push = is_auto_push_off.then_some(false);
                    store.write_config(&config).unwrap();
                }
            }
            cmd_unpack(dir.path().join("document.verso"), true, true).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        }
    }

    /// What an interrupted `unpack` with the same process ID left behind is
    /// neither in the way nor deleted.
    #[test]
    fn test_a_forced_unpack_works_around_leftovers_of_an_earlier_one() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::init(dir.path(), "doc").unwrap();
        store.set_excluded(true).unwrap();
        let bundle = bundle_without_head(&store);
        let name = format!(".verso-tmp-unpack-{}", std::process::id());
        let leftovers = ["", ".new", "-1"].map(|end| dir.path().join(format!("{name}{end}")));
        for leftover in &leftovers {
            fs::create_dir(leftover).unwrap();
            fs::write(leftover.join("HEAD"), "left over").unwrap();
        }
        let count = || fs::read_dir(dir.path()).unwrap().count();
        let before = count();

        let error = format!("{:#}", cmd_unpack(bundle, true, true).unwrap_err());
        assert!(error.contains("no HEAD revision"), "{error}");
        assert!(!store.verso_dir().join("is-new").exists());
        assert_eq!(store.read_config().unwrap().sync.excluded, Some(true));
        for leftover in &leftovers {
            let head = fs::read_to_string(leftover.join("HEAD")).unwrap();
            assert_eq!(head, "left over");
        }
        assert_eq!(count(), before, "nothing new is left behind");
    }

    fn ensure_contributor_in_config(store: &Store) -> Result<(String, String, String)> {
        ops::ensure_contributor(store, current_agent(), &mut Vec::new())
    }

    std::thread_local! {
        /// A bundle that is unpacked over the store a `new` on this thread has
        /// just created, before that is locked.
        static UNPACK_OVER_NEW: std::cell::RefCell<Option<PathBuf>> =
            const { std::cell::RefCell::new(None) };
    }

    std::thread_local! {
        /// Text that another program writes to the file at that moment.
        static WRITE_BEFORE_NEW_LOCKS: std::cell::RefCell<Option<&'static str>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(crate) fn write_before_new_locks(text: &'static str) {
        WRITE_BEFORE_NEW_LOCKS.set(Some(text));
    }

    pub(crate) fn before_new_locks(store: &Store) {
        if let Some(text) = WRITE_BEFORE_NEW_LOCKS.take() {
            fs::write(store.working_copy_path(), text).unwrap();
        }
        if let Some(bundle) = UNPACK_OVER_NEW.take() {
            assert_eq!(bundle.parent().unwrap(), store.root);
            cmd_unpack(bundle, true, true).unwrap();
        }
    }

    #[test]
    fn test_new_does_not_write_to_a_store_unpacked_over_its_own() {
        let dir = tempfile::tempdir().unwrap();
        init_in_dir(dir.path());
        let file = dir.path().join("document.md");
        let store = Store::open_for_file(&file).unwrap();
        store.overwrite_working_copy("# Unpacked\n").unwrap();
        cmd_commit(file.clone(), Some("edit"), true).unwrap();
        let head = store.read_head().unwrap();
        cmd_pack(file.clone(), None, false, AssetsMode::All, true).unwrap();
        fs::remove_dir_all(store.verso_dir()).unwrap();

        UNPACK_OVER_NEW.set(Some(dir.path().join("document.verso")));
        let error = cmd_new(&file, true).unwrap_err().to_string();
        assert!(error.contains("changed by another command"), "{error}");
        assert_eq!(store.read_head().unwrap(), head);
        assert!(file.exists());
    }

    #[derive(Clone, Copy, PartialEq)]
    pub(super) enum UnpackStep {
        /// The new store is complete, but not in place.
        Staged,
        /// There was no store in the way, or only the one to be replaced.
        Checked,
        /// It is about to be moved there, and the old one is gone.
        Moving,
    }

    type OnUnpackStep = Box<dyn Fn(UnpackStep)>;

    std::thread_local! {
        /// Called when an `unpack` on this thread gets to a step.
        static ON_UNPACK_STEP: std::cell::RefCell<Option<OnUnpackStep>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn at_unpack_step(step: UnpackStep) {
        ON_UNPACK_STEP.with_borrow(|on_step| {
            if let Some(on_step) = on_step {
                on_step(step);
            }
        });
    }

    /// Run `unpack` while another command creates an excluded store at `step`.
    fn unpack_while_a_store_appears(bundle: &Path, force: bool, step: UnpackStep) -> String {
        let dir = bundle.parent().unwrap().to_path_buf();
        ON_UNPACK_STEP.set(Some(Box::new(move |now| {
            if now == step {
                let store = Store::init(&dir, "document").unwrap();
                store.set_excluded(true).unwrap();
            }
        })));
        let error = cmd_unpack(bundle.to_path_buf(), force, true).unwrap_err();
        ON_UNPACK_STEP.set(None);
        format!("{error:#}")
    }

    /// `unpack` neither replaces nor deletes it, and doesn't lose its settings.
    #[test]
    fn test_an_unpack_leaves_a_store_created_meanwhile_alone() {
        for (force, step) in [
            (false, UnpackStep::Staged),
            (true, UnpackStep::Staged),
            (false, UnpackStep::Checked),
            (true, UnpackStep::Checked),
            (false, UnpackStep::Moving),
            (true, UnpackStep::Moving),
        ] {
            let dir = tempfile::tempdir().unwrap();
            init_in_dir(dir.path());
            let file = dir.path().join("document.md");
            let store = Store::open_for_file(&file).unwrap();
            let old_head = store.read_head().unwrap();
            cmd_pack(file, None, false, AssetsMode::All, true).unwrap();
            // Only then is there one to move away.
            let has_old = force && step == UnpackStep::Moving;
            if !has_old {
                fs::remove_dir_all(store.verso_dir()).unwrap();
            }

            let bundle = dir.path().join("document.verso");
            let error = unpack_while_a_store_appears(&bundle, force, step);
            let expected = match step {
                UnpackStep::Staged => "just created by another command",
                UnpackStep::Checked | UnpackStep::Moving => "failed to create",
            };
            assert!(error.contains(expected), "{error}");
            assert_eq!(store.read_head().unwrap(), None);
            assert_eq!(store.read_config().unwrap().sync.excluded, Some(true));

            // The one that was moved away is kept.
            let names = fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().path());
            let is_kept = |p: &PathBuf| p.to_string_lossy().contains(".verso-tmp-");
            let kept: Vec<_> = names.filter(is_kept).collect();
            assert_eq!(kept.len(), usize::from(has_old), "{kept:?}");
            if let Some(kept) = kept.first() {
                let head = fs::read_to_string(kept.join("HEAD")).unwrap();
                assert_eq!(Some(head.trim()), old_head.as_deref());
            }
        }
    }

    /// Whichever comes first, the other must fail and not take it away.
    #[test]
    fn test_new_and_unpack_do_not_disturb_each_other() {
        let source = tempfile::tempdir().unwrap();
        init_in_dir(source.path());
        let file = source.path().join("document.md");
        cmd_pack(file, None, false, AssetsMode::All, true).unwrap();
        for _ in 0..30 {
            let dir = tempfile::tempdir().unwrap();
            let bundle = dir.path().join("document.verso");
            fs::copy(source.path().join("document.verso"), &bundle).unwrap();
            let file = dir.path().join("document.md");
            let barrier = std::sync::Barrier::new(2);
            let (new, unpacked) = std::thread::scope(|s| {
                let new = s.spawn(|| {
                    barrier.wait();
                    cmd_new(&file, true).map(drop)
                });
                barrier.wait();
                let unpacked = cmd_unpack(bundle, false, true);
                (new.join().unwrap(), unpacked)
            });
            assert!(new.is_ok() != unpacked.is_ok(), "{new:?} {unpacked:?}");
            let store = Store::open_for_file(&file).unwrap();
            let head = store.read_head().unwrap().expect("a revision");
            store.read_revision(&head).unwrap();
        }
    }

    /// The bundle has a file where a directory has to go.
    #[test]
    fn test_an_unpack_that_fails_to_extract_changes_nothing() {
        for force in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::init(dir.path(), "doc").unwrap();
            let mut tar = tar::Builder::new(Vec::new());
            let manifest = br#"{"format":"verso-bundle","format_version":"1.1"}"#;
            let config = fs::read(store.verso_dir().join("config.toml")).unwrap();
            for (path, data) in [
                ("manifest.json", &manifest[..]),
                ("config.toml", &config),
                ("HEAD", b"null\n"),
                ("HEAD/file", b""),
            ] {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                tar.append_data(&mut header, path, data).unwrap();
            }
            let packed = zstd::encode_all(&tar.into_inner().unwrap()[..], 0).unwrap();
            let bundle = dir.path().join("doc.verso");
            fs::write(&bundle, packed).unwrap();
            if force {
                store.set_excluded(true).unwrap();
            } else {
                fs::remove_dir_all(store.verso_dir()).unwrap();
            }
            let count = || fs::read_dir(dir.path()).unwrap().count();
            let before = count();

            cmd_unpack(bundle, force, true).unwrap_err();
            assert_eq!(count(), before);
            assert_eq!(store.verso_dir().exists(), force);
            if force {
                assert_eq!(store.read_config().unwrap().sync.excluded, Some(true));
            }
        }
    }

    /// Whoever waits for the lock of a store that `unpack --force` is about to
    /// give up must not get it while that store is still there: what they write
    /// would be deleted with it.
    #[cfg(unix)]
    #[test]
    fn test_a_failed_forced_unpack_keeps_its_lock_until_the_old_store_is_back() {
        use std::os::unix::fs::MetadataExt;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let store = Store::init(dir.path(), "doc").unwrap();
        store.set_excluded(true).unwrap();
        let bundle = bundle_without_head(&store);

        let is_new = store.verso_dir().join("is-new");
        let (is_done, waits) = (AtomicBool::new(false), AtomicUsize::new(0));
        let errors = std::thread::scope(|s| {
            let waiting = s.spawn(|| {
                while !is_done.load(Ordering::Relaxed) {
                    // Once this is there, `unpack` holds the lock.
                    if !is_new.exists() {
                        std::thread::yield_now();
                        continue;
                    }
                    let Ok(lock) = fs::File::open(store.lock_path()) else {
                        continue;
                    };
                    // Returns as soon as it is released, unlike `Store::lock`.
                    lock.lock().unwrap();
                    waits.fetch_add(1, Ordering::Relaxed);
                    let inode = lock.metadata().unwrap().ino();
                    let now = fs::metadata(store.lock_path()).map(|m| m.ino());
                    let is_there = now.is_ok_and(|now| now == inode) && is_new.exists();
                    assert!(!is_there, "released before the old store was back");
                }
            });
            // Checked once the other thread has stopped, which a panic here
            // would keep it from.
            let mut errors = Vec::new();
            let started = std::time::Instant::now();
            while (errors.len() < 20 || waits.load(Ordering::Relaxed) == 0)
                && !waiting.is_finished()
                && started.elapsed() < std::time::Duration::from_secs(60)
            {
                errors.push(cmd_unpack(bundle.clone(), true, true).err());
            }
            is_done.store(true, Ordering::Relaxed);
            waiting.join().unwrap();
            errors
        });
        for error in errors {
            let error = format!("{:#}", error.unwrap());
            assert!(error.contains("no HEAD revision"), "{error}");
        }
        assert!(waits.load(Ordering::Relaxed) > 0);
        assert!(!is_new.exists());
        assert_eq!(store.read_config().unwrap().sync.excluded, Some(true));
    }

    /// Nor may they get the lock of the new store before that is complete: what
    /// they write would be overwritten.
    #[cfg(unix)]
    #[test]
    fn test_a_forced_unpack_never_leaves_an_incomplete_store_unlocked() {
        use std::os::unix::fs::MetadataExt;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        init_in_dir(dir.path());
        let file = dir.path().join("document.md");
        let store = Store::open_for_file(&file).unwrap();
        cmd_pack(file, None, false, AssetsMode::All, true).unwrap();
        let bundle = dir.path().join("document.verso");

        let (is_done, locked) = (AtomicBool::new(false), AtomicUsize::new(0));
        let errors = std::thread::scope(|s| {
            let command = s.spawn(|| {
                let mut last = 0;
                while !is_done.load(Ordering::Relaxed) {
                    // As `Store::lock` does, but without its pauses.
                    let mut options = fs::OpenOptions::new();
                    options.write(true).create(true).truncate(false);
                    let Ok(lock) = options.open(store.lock_path()) else {
                        continue;
                    };
                    let inode = lock.metadata().unwrap().ino();
                    // Once per store, so that `unpack` gets its turn.
                    if inode == last || lock.try_lock().is_err() {
                        std::thread::yield_now();
                        continue;
                    }
                    let now = fs::metadata(store.lock_path()).map(|m| m.ino());
                    if now.is_ok_and(|now| now == inode) {
                        last = inode;
                        locked.fetch_add(1, Ordering::Relaxed);
                        let has_head = store.verso_dir().join("HEAD").exists();
                        assert!(has_head, "an incomplete store was not locked");
                    }
                }
            });
            // Checked once the other thread has stopped, which a panic here
            // would keep it from.
            let mut errors = Vec::new();
            let started = std::time::Instant::now();
            while (errors.len() < 20 || locked.load(Ordering::Relaxed) < 2)
                && !command.is_finished()
                && started.elapsed() < std::time::Duration::from_secs(60)
            {
                errors.push(cmd_unpack(bundle.clone(), true, true).err());
            }
            is_done.store(true, Ordering::Relaxed);
            command.join().unwrap();
            errors
        });
        for error in errors {
            assert!(error.is_none(), "{error:?}");
        }
        assert!(locked.load(Ordering::Relaxed) >= 2);
        // The bundle, the document and its store.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    #[test]
    fn test_pack_unpack_keeps_agent() {
        let dir = tmp_dir();
        let dest_dir = tmp_dir();
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        store.append_contributor(&alice(Some("claude"))).unwrap();

        cmd_pack(dir.join("document.md"), None, false, AssetsMode::All, true).unwrap();
        let dest_bundle = dest_dir.join("document.verso");
        fs::copy(dir.join("document.verso"), &dest_bundle).unwrap();
        cmd_unpack(dest_bundle, false, true).unwrap();

        let unpacked = Store::open_for_file(&dest_dir.join("document.md")).unwrap();
        let contributors = unpacked.read_contributors().unwrap();
        assert!(contributors.contains(&alice(Some("claude"))));

        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&dest_dir).unwrap();
    }

    /// `verso merge --from <dir>` takes the other store's contributors too.
    #[test]
    fn test_merge_path_keeps_agent_in_either_order() {
        for (ours, theirs) in [(Some("claude"), None), (None, Some("claude"))] {
            let (dir, other_dir) = (tmp_dir(), tmp_dir());
            init_in_dir(&dir);
            fork_repo(&dir, &other_dir);
            for (d, agent, text) in [(&dir, ours, "ours"), (&other_dir, theirs, "theirs")] {
                let store = Store::open_for_file(&d.join("document.md")).unwrap();
                store.append_contributor(&alice(agent)).unwrap();
                store.overwrite_working_copy(text).unwrap();
                cmd_commit(d.join("document.md"), Some(text), true).unwrap();
            }
            let bob = Contributor {
                id: "5ff860bf1190596c".to_string(),
                name: "Bob".to_string(),
                email: "bob@example.com".to_string(),
                agent: None,
            };
            let other = Store::open_for_file(&other_dir.join("document.md")).unwrap();
            other.append_contributor(&bob).unwrap();

            cmd_merge(
                dir.join("document.md"),
                MergeSource::Copy(other_dir.clone()),
                MergeOptions::default(),
                true,
            )
            .unwrap();
            let store = Store::open_for_file(&dir.join("document.md")).unwrap();
            let merged = store.read_contributors().unwrap();
            assert!(merged.contains(&alice(Some("claude"))));
            assert!(merged.contains(&bob));

            fs::remove_dir_all(&dir).unwrap();
            fs::remove_dir_all(&other_dir).unwrap();
        }
    }

    #[test]
    fn test_merge_contributors_keeps_agent_in_either_order() {
        for (ours, theirs, expected) in [
            (Some("claude"), None, Some("claude")),
            (None, Some("claude"), Some("claude")),
            (None, None, None),
            // A malformed agent never replaces a good one, or spreads.
            (Some("claude"), Some(""), Some("claude")),
            (Some(""), Some("claude"), Some("claude")),
            (None, Some(""), None),
        ] {
            let (dir, other_dir) = (tmp_dir(), tmp_dir());
            let local = Store::init(&dir, "document").unwrap();
            let remote = Store::init(&other_dir, "document").unwrap();
            local.append_contributor(&alice(ours)).unwrap();
            remote.append_contributor(&alice(theirs)).unwrap();

            merge_contributors(&local, &remote).unwrap();
            assert_eq!(local.read_contributors().unwrap(), [alice(expected)]);

            fs::remove_dir_all(&dir).unwrap();
            fs::remove_dir_all(&other_dir).unwrap();
        }
    }

    #[test]
    fn test_pack_unpack_with_comments() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");

        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        store
            .append_comment(r#"{"id":"c1","type":"comment","status":"active","body":"Nice!"}"#)
            .unwrap();
        store
            .append_comment(
                r#"{"id":"s1","type":"suggestion","status":"pending","replacement":"better"}"#,
            )
            .unwrap();

        cmd_pack(dir.join("document.md"), None, false, AssetsMode::All, true).unwrap();
        let bundle_path = dir.join("document.verso");

        // Unpack into a new directory
        let dest_dir = tmp_dir();
        // copy bundle to dest_dir
        let dest_bundle = dest_dir.join("document.verso");
        fs::copy(&bundle_path, &dest_bundle).unwrap();
        cmd_unpack(dest_bundle, false, true).unwrap();

        let unpacked_store = Store::open_for_file(&dest_dir.join("document.md")).unwrap();
        let comments = unpacked_store.read_comments().unwrap();
        assert_eq!(comments.len(), 2);

        let c1 = comments.iter().find(|c| c["id"] == "c1").unwrap();
        assert_eq!(c1["body"], "Nice!");

        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&dest_dir).unwrap();
    }

    /// The key makes a line unreadable when it comes first, and could end up
    /// first when a line that has it elsewhere is rewritten.
    #[test]
    fn test_unpack_rejects_reserved_key() {
        for line in [
            format!(r#"{{"id":"c1","{RESERVED_KEY}":"nope"}}"#),
            format!(r#"{{"{RESERVED_KEY}":"nope","id":"c1"}}"#),
            // `read_comments` trims this space; JSON doesn't allow it.
            format!("\u{a0}{{\"id\":\"c1\",\"{RESERVED_KEY}\":\"nope\"}}"),
        ] {
            let dir = setup_doc("# Title\n");
            let store = Store::open_for_file(&dir.join("document.md")).unwrap();
            store.append_comment(r#"{"id":"c0"}"#).unwrap();
            store.append_comment(&line).unwrap();
            cmd_pack(dir.join("document.md"), None, false, AssetsMode::All, true).unwrap();

            let dest = tmp_dir();
            let bundle = dest.join("document.verso");
            fs::copy(dir.join("document.verso"), &bundle).unwrap();
            let err = cmd_unpack(bundle, false, true).unwrap_err().to_string();
            assert!(
                err.contains("line 2") && err.contains(RESERVED_KEY),
                "{err}"
            );
            assert!(!dest.join(".verso.document").exists());
            assert!(!dest.join("document.md").exists());

            // With --force, the store that was there is kept.
            let bundle = dir.join("document.verso");
            assert!(cmd_unpack(bundle, true, true).is_err());
            assert!(store.read_head().unwrap().is_some());
            let lines = fs::read_to_string(store.verso_dir().join("comments.jsonl")).unwrap();
            assert_eq!(lines.lines().count(), 2);

            fs::remove_dir_all(&dir).unwrap();
            fs::remove_dir_all(&dest).unwrap();
        }
    }

    /// Merging another copy skips its records that a pull would refuse.
    #[test]
    fn test_merge_annotations_skips_records_that_would_not_read_back() {
        let (dir_a, dir_b) = (setup_doc("# Title\n"), setup_doc("# Title\n"));
        let local = Store::open_for_file(&dir_a.join("document.md")).unwrap();
        let remote = Store::open_for_file(&dir_b.join("document.md")).unwrap();
        for line in [
            r#"{"id":"good"}"#.to_string(),
            format!(r#"{{"id":"bad","x":{{"y":1,"{RESERVED_KEY}":"nope"}}}}"#),
            format!(
                r#"{{"id":"deep","x":{}{}}}"#,
                "[".repeat(100),
                "]".repeat(100)
            ),
        ] {
            remote.append_comment(&line).unwrap();
        }
        merge_annotations(&local, &remote).unwrap();
        let comments = local.read_comments().unwrap();
        assert_eq!(comments, [serde_json::json!({"id": "good"})]);

        fs::remove_dir_all(&dir_a).unwrap();
        fs::remove_dir_all(&dir_b).unwrap();
    }

    #[test]
    fn test_pull_rejects_records_that_would_not_read_back() {
        let dir = setup_doc("# Title\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let contributors = store.read_contributors().unwrap();
        let deep = (0..verso_core::record_json::MAX_RECORD_DEPTH)
            .fold(serde_json::json!(1), |v, _| serde_json::json!([v]));
        for (list, x, problem) in [
            (
                "comments",
                serde_json::json!({RESERVED_KEY: "nope"}),
                RESERVED_KEY,
            ),
            (
                "suggestions",
                serde_json::json!({RESERVED_KEY: "nope"}),
                RESERVED_KEY,
            ),
            ("comments", deep.clone(), "levels deep"),
            ("suggestions", deep, "levels deep"),
        ] {
            let pulled = serde_json::json!({
                list: [{"id": "c1", "x": x}],
                "contributors": [
                    {"id": "abcd1234abcd1234", "name": "New", "email": "new@example.com"}
                ],
            });
            let err = accept_pulled_records(&store, &pulled, None).unwrap_err();
            assert!(format!("{err:#}").contains(problem), "{err:#}");
            assert_eq!(store.read_contributors().unwrap(), contributors);
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_pack_unpack_round_trip_with_asset() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        fs::create_dir_all(dir.join("assets")).unwrap();
        let asset_bytes = b"\x89PNG\r\n\x1a\nFAKE".to_vec();
        fs::write(dir.join("assets/pic.png"), &asset_bytes).unwrap();
        store
            .overwrite_working_copy("# Probe\n\n![a picture](assets/pic.png)\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("add asset"), true).unwrap();

        cmd_pack(dir.join("document.md"), None, false, AssetsMode::All, true).unwrap();
        let bundle_path = dir.join("document.verso");

        // Simulate "pack -> delete the directory -> unpack" by extracting
        // into a fresh destination directory.
        let dest_dir = tmp_dir();
        let dest_bundle = dest_dir.join("document.verso");
        fs::copy(&bundle_path, &dest_bundle).unwrap();
        cmd_unpack(dest_bundle, false, true).unwrap();

        let restored = fs::read(dest_dir.join("assets/pic.png")).unwrap();
        assert_eq!(restored, asset_bytes);

        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&dest_dir).unwrap();
    }

    #[test]
    fn test_pack_aborts_when_asset_blob_missing() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        fs::create_dir_all(dir.join("assets")).unwrap();
        fs::write(dir.join("assets/pic.png"), b"\x89PNG\r\n\x1a\nFAKE").unwrap();
        store
            .overwrite_working_copy("# Probe\n\n![a picture](assets/pic.png)\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("add asset"), true).unwrap();

        // Simulate a thinned local cache: remove the blob that HEAD requires.
        let head = store.read_head().unwrap().unwrap();
        let rev = store.read_revision(&head).unwrap();
        let blob_path = store.asset_blob_path(&rev.assets[0].hash);
        fs::remove_file(&blob_path).unwrap();

        let result = cmd_pack(dir.join("document.md"), None, false, AssetsMode::All, true);
        assert!(result.is_err());
        assert!(!dir.join("document.verso").exists());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_pack_all_excludes_stray_non_hash_named_file_in_asset_blobs_dir() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        fs::create_dir_all(dir.join("assets")).unwrap();
        fs::write(dir.join("assets/pic.png"), b"\x89PNG\r\n\x1a\nFAKE").unwrap();
        store
            .overwrite_working_copy("# Probe\n\n![a picture](assets/pic.png)\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("add asset"), true).unwrap();

        // A stray file that isn't a valid 64-char-hex blob name somehow
        // ended up in asset-blobs/ (e.g. left over from manual poking).
        // `--assets all` must not pack it: `verify_asset_blob_hashes` on
        // unpack explicitly skips non-hex-named entries, so packing it
        // would be silently inconsistent with how unpack treats the same
        // directory.
        fs::write(store.asset_blobs_dir().join("README.txt"), b"not a blob").unwrap();

        cmd_pack(dir.join("document.md"), None, false, AssetsMode::All, true).unwrap();

        let dest_dir = tmp_dir();
        let dest_bundle = dest_dir.join("document.verso");
        fs::copy(dir.join("document.verso"), &dest_bundle).unwrap();
        cmd_unpack(dest_bundle, false, true).unwrap();

        let unpacked_store = Store::open_for_file(&dest_dir.join("document.md")).unwrap();
        assert!(
            !unpacked_store.asset_blobs_dir().join("README.txt").exists(),
            "stray non-hash file must not have been carried into the bundle"
        );

        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&dest_dir).unwrap();
    }

    #[test]
    fn test_pack_all_excludes_directory_named_like_a_hash_in_asset_blobs_dir() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        fs::create_dir_all(dir.join("assets")).unwrap();
        fs::write(dir.join("assets/pic.png"), b"\x89PNG\r\n\x1a\nFAKE").unwrap();
        store
            .overwrite_working_copy("# Probe\n\n![a picture](assets/pic.png)\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("add asset"), true).unwrap();

        // A directory whose name happens to look like a 64-char hex blob
        // hash. A name check alone would accept it; pack (via
        // `Store::list_asset_blob_hashes`) must also check it's a regular
        // file before trying to read and tar it, rather than failing pack
        // unexpectedly (or emitting a bogus entry).
        fs::create_dir_all(store.asset_blobs_dir().join("d".repeat(64))).unwrap();

        cmd_pack(dir.join("document.md"), None, false, AssetsMode::All, true).unwrap();

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_parse_assets_mode_rejects_recent_zero() {
        assert!(parse_assets_mode("recent:0").is_err());
        assert!(matches!(
            parse_assets_mode("recent:1"),
            Ok(AssetsMode::Recent(1))
        ));
        assert!(matches!(parse_assets_mode("all"), Ok(AssetsMode::All)));
        assert!(matches!(parse_assets_mode("head"), Ok(AssetsMode::Head)));
    }

    #[test]
    fn test_pack_assets_head_excludes_older_revisions_blob() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        fs::create_dir_all(dir.join("assets")).unwrap();
        fs::write(dir.join("assets/one.png"), b"one").unwrap();
        fs::write(dir.join("assets/two.png"), b"two").unwrap();

        store
            .overwrite_working_copy("# Probe\n\n![one](assets/one.png)\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("add one"), true).unwrap();
        let rev1 = store
            .read_revision(&store.read_head().unwrap().unwrap())
            .unwrap();
        let hash_one = rev1.assets[0].hash.clone();

        // Replace the reference: HEAD's own asset list now only carries
        // "two.png", but "one.png"'s blob remains cached in asset-blobs/.
        store
            .overwrite_working_copy("# Probe\n\n![two](assets/two.png)\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("swap to two"), true).unwrap();
        let head = store.read_head().unwrap().unwrap();
        let rev2 = store.read_revision(&head).unwrap();
        assert_eq!(rev2.assets.len(), 1);
        let hash_two = rev2.assets[0].hash.clone();
        assert!(
            store.asset_blob_exists(&hash_one),
            "one.png blob still cached"
        );

        // --assets all: both blobs travel.
        cmd_pack(dir.join("document.md"), None, false, AssetsMode::All, true).unwrap();
        let dest_all = tmp_dir();
        let bundle_all = dest_all.join("document.verso");
        fs::copy(dir.join("document.verso"), &bundle_all).unwrap();
        cmd_unpack(bundle_all, false, true).unwrap();
        let unpacked_all = Store::open_for_file(&dest_all.join("document.md")).unwrap();
        assert!(unpacked_all.asset_blob_exists(&hash_one));
        assert!(unpacked_all.asset_blob_exists(&hash_two));

        // --assets head: only the current head's own asset blob travels.
        cmd_pack(dir.join("document.md"), None, true, AssetsMode::Head, true).unwrap();
        let dest_head = tmp_dir();
        let bundle_head = dest_head.join("document.verso");
        fs::copy(dir.join("document.verso"), &bundle_head).unwrap();
        cmd_unpack(bundle_head, false, true).unwrap();
        let unpacked_head = Store::open_for_file(&dest_head.join("document.md")).unwrap();
        assert!(
            !unpacked_head.asset_blob_exists(&hash_one),
            "--assets head must not carry an older revision's blob"
        );
        assert!(unpacked_head.asset_blob_exists(&hash_two));

        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&dest_all).unwrap();
        fs::remove_dir_all(&dest_head).unwrap();
    }

    #[test]
    fn test_pack_assets_recent_selects_by_bfs_distance() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        fs::create_dir_all(dir.join("assets")).unwrap();
        fs::write(dir.join("assets/one.png"), b"one").unwrap();
        fs::write(dir.join("assets/two.png"), b"two").unwrap();
        fs::write(dir.join("assets/three.png"), b"three").unwrap();

        store
            .overwrite_working_copy("![x](assets/one.png)\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("one"), true).unwrap();
        let hash_one = store
            .read_revision(&store.read_head().unwrap().unwrap())
            .unwrap()
            .assets[0]
            .hash
            .clone();

        store
            .overwrite_working_copy("![x](assets/two.png)\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("two"), true).unwrap();
        let hash_two = store
            .read_revision(&store.read_head().unwrap().unwrap())
            .unwrap()
            .assets[0]
            .hash
            .clone();

        store
            .overwrite_working_copy("![x](assets/three.png)\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("three"), true).unwrap();
        let hash_three = store
            .read_revision(&store.read_head().unwrap().unwrap())
            .unwrap()
            .assets[0]
            .hash
            .clone();

        // recent:1 -> only HEAD's own blob (three).
        cmd_pack(
            dir.join("document.md"),
            None,
            true,
            AssetsMode::Recent(1),
            true,
        )
        .unwrap();
        let dest1 = tmp_dir();
        let bundle1 = dest1.join("document.verso");
        fs::copy(dir.join("document.verso"), &bundle1).unwrap();
        cmd_unpack(bundle1, false, true).unwrap();
        let unpacked1 = Store::open_for_file(&dest1.join("document.md")).unwrap();
        assert!(unpacked1.asset_blob_exists(&hash_three));
        assert!(!unpacked1.asset_blob_exists(&hash_two));
        assert!(!unpacked1.asset_blob_exists(&hash_one));

        // recent:2 -> HEAD + its immediate parent (three, two), not the
        // oldest ancestor (one).
        cmd_pack(
            dir.join("document.md"),
            None,
            true,
            AssetsMode::Recent(2),
            true,
        )
        .unwrap();
        let dest2 = tmp_dir();
        let bundle2 = dest2.join("document.verso");
        fs::copy(dir.join("document.verso"), &bundle2).unwrap();
        cmd_unpack(bundle2, false, true).unwrap();
        let unpacked2 = Store::open_for_file(&dest2.join("document.md")).unwrap();
        assert!(unpacked2.asset_blob_exists(&hash_three));
        assert!(unpacked2.asset_blob_exists(&hash_two));
        assert!(!unpacked2.asset_blob_exists(&hash_one));

        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&dest1).unwrap();
        fs::remove_dir_all(&dest2).unwrap();
    }

    #[test]
    fn test_unpack_does_not_overwrite_existing_asset() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        fs::create_dir_all(dir.join("assets")).unwrap();
        fs::write(dir.join("assets/pic.png"), b"\x89PNG\r\n\x1a\nFAKE").unwrap();
        store
            .overwrite_working_copy("# Probe\n\n![a picture](assets/pic.png)\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("add asset"), true).unwrap();
        cmd_pack(dir.join("document.md"), None, false, AssetsMode::All, true).unwrap();

        let dest_dir = tmp_dir();
        let dest_bundle = dest_dir.join("document.verso");
        fs::copy(dir.join("document.verso"), &dest_bundle).unwrap();

        // Pre-existing conflicting asset at the destination.
        fs::create_dir_all(dest_dir.join("assets")).unwrap();
        fs::write(
            dest_dir.join("assets/pic.png"),
            b"existing different content",
        )
        .unwrap();

        cmd_unpack(dest_bundle, false, true).unwrap();

        let content = fs::read(dest_dir.join("assets/pic.png")).unwrap();
        assert_eq!(content, b"existing different content");

        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&dest_dir).unwrap();
    }

    #[test]
    fn test_unpack_does_not_follow_dangling_symlink_at_asset_destination() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        fs::create_dir_all(dir.join("assets")).unwrap();
        fs::write(dir.join("assets/pic.png"), b"\x89PNG\r\n\x1a\nFAKE").unwrap();
        store
            .overwrite_working_copy("# Probe\n\n![a picture](assets/pic.png)\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("add asset"), true).unwrap();
        cmd_pack(dir.join("document.md"), None, false, AssetsMode::All, true).unwrap();

        let dest_dir = tmp_dir();
        let dest_bundle = dest_dir.join("document.verso");
        fs::copy(dir.join("document.verso"), &dest_bundle).unwrap();

        // A dangling symlink at the asset's destination path, pointing
        // outside the document root. `exists()` reports `false` for this
        // (the symlink target is missing), so a naive "if !exists, write"
        // check would follow it and write bundle content to the target.
        let outside_target = tmp_dir();
        fs::create_dir_all(dest_dir.join("assets")).unwrap();
        std::os::unix::fs::symlink(
            outside_target.join("evil.png"),
            dest_dir.join("assets/pic.png"),
        )
        .unwrap();

        cmd_unpack(dest_bundle, false, true).unwrap();

        assert!(
            !outside_target.join("evil.png").exists(),
            "unpack must not write through a dangling symlink to a path outside the document"
        );

        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&dest_dir).unwrap();
        fs::remove_dir_all(&outside_target).unwrap();
    }

    #[test]
    fn test_unpack_rejects_tampered_asset_blob() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        fs::create_dir_all(dir.join("assets")).unwrap();
        fs::write(dir.join("assets/pic.png"), b"\x89PNG\r\n\x1a\nFAKE").unwrap();
        store
            .overwrite_working_copy("# Probe\n\n![a picture](assets/pic.png)\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("add asset"), true).unwrap();
        cmd_pack(dir.join("document.md"), None, false, AssetsMode::All, true).unwrap();

        // Re-encode the bundle with the asset-blobs/<hash> entry's bytes
        // swapped for garbage, keeping the same (now-mismatched) filename,
        // to simulate a tampered/corrupt bundle.
        let bundle_bytes = fs::read(dir.join("document.verso")).unwrap();
        let decoder = zstd::Decoder::new(bundle_bytes.as_slice()).unwrap();
        let mut archive = tar::Archive::new(decoder);
        let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            let path = entry.path().unwrap().to_string_lossy().to_string();
            let mut data = Vec::new();
            std::io::Read::read_to_end(&mut entry, &mut data).unwrap();
            if path.starts_with("asset-blobs/") {
                data = b"corrupted bytes".to_vec();
            }
            entries.push((path, data));
        }

        let tampered_path = dir.join("tampered.verso");
        let tmp_file = fs::File::create(&tampered_path).unwrap();
        let encoder = zstd::Encoder::new(tmp_file, 3).unwrap().auto_finish();
        let mut builder = tar::Builder::new(encoder);
        for (path, data) in &entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, path, data.as_slice())
                .unwrap();
        }
        builder.finish().unwrap();

        let result = cmd_unpack(tampered_path, false, true);
        assert!(
            result.is_err(),
            "unpack should reject a tampered asset blob"
        );
        // The partially extracted store must be cleaned up.
        assert!(!dir.join(".verso.tampered").exists());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_unpack_removes_created_asset_directory_when_a_later_asset_fails() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        // Two assets in two different, not-yet-existing subdirectories under
        // the scanned "assets/" dir, so restoring the first
        // (lexicographically: "assets/adir" before "assets/bdir") creates a
        // fresh directory before the second one fails.
        fs::create_dir_all(dir.join("assets/adir")).unwrap();
        fs::create_dir_all(dir.join("assets/bdir")).unwrap();
        fs::write(dir.join("assets/adir/one.png"), b"one").unwrap();
        fs::write(dir.join("assets/bdir/two.png"), b"two").unwrap();
        store
            .overwrite_working_copy("![a](assets/adir/one.png)\n![b](assets/bdir/two.png)\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("two assets"), true).unwrap();
        cmd_pack(dir.join("document.md"), None, false, AssetsMode::All, true).unwrap();

        // Rebuild the bundle with the second asset's asset-blobs/<hash>
        // entry dropped entirely (not corrupted — just absent), so
        // verify_asset_blob_hashes (which only checks what's present)
        // passes, and the failure instead surfaces later, inside the
        // per-asset restore loop, after "assets/adir" has already been
        // created and "assets/adir/one.png" already restored.
        let head = store.read_head().unwrap().unwrap();
        let rev = store.read_revision(&head).unwrap();
        let two_hash = rev
            .assets
            .iter()
            .find(|a| a.path == "assets/bdir/two.png")
            .unwrap()
            .hash
            .clone();

        let bundle_bytes = fs::read(dir.join("document.verso")).unwrap();
        let decoder = zstd::Decoder::new(bundle_bytes.as_slice()).unwrap();
        let mut archive = tar::Archive::new(decoder);
        let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            let path = entry.path().unwrap().to_string_lossy().to_string();
            if path == format!("asset-blobs/{}", two_hash) {
                continue;
            }
            let mut data = Vec::new();
            std::io::Read::read_to_end(&mut entry, &mut data).unwrap();
            entries.push((path, data));
        }

        // Unpack into a fresh directory (not `dir`, which already has
        // assets/adir and assets/bdir from the original document) so
        // restoring "assets/adir/one.png" actually has to create
        // "assets/adir" fresh.
        let dest_dir = tmp_dir();
        let broken_path = dest_dir.join("broken.verso");
        let tmp_file = fs::File::create(&broken_path).unwrap();
        let encoder = zstd::Encoder::new(tmp_file, 3).unwrap().auto_finish();
        let mut builder = tar::Builder::new(encoder);
        for (path, data) in &entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, path, data.as_slice())
                .unwrap();
        }
        builder.finish().unwrap();

        let result = cmd_unpack(broken_path, false, true);
        assert!(
            result.is_err(),
            "unpack should fail on a missing asset blob"
        );

        assert!(!dest_dir.join(".verso.broken").exists());
        assert!(!dest_dir.join("broken.md").exists());
        assert!(
            !dest_dir.join("assets/adir").exists(),
            "the directory created to restore the first asset must be removed \
             when the second asset fails later in the same unpack"
        );

        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&dest_dir).unwrap();
    }

    #[test]
    fn test_restore_asset_working_copy_rejects_path_traversal() {
        let dir = tmp_dir();
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        for bad_path in ["../evil.txt", "/etc/passwd"] {
            let entry = objects::AssetEntry {
                path: bad_path.to_string(),
                hash: "0".repeat(64),
                size: 0,
            };
            let mut created_dirs = Vec::new();
            let result = restore_asset_working_copy(&store, &entry, true, &mut created_dirs);
            assert!(result.is_err(), "expected {:?} to be rejected", bad_path);
        }
        assert!(!dir.join("evil.txt").exists());
        assert!(!dir.parent().unwrap().join("evil.txt").exists());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_restore_asset_working_copy_rejects_symlinked_directory_component() {
        let dir = tmp_dir();
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        // "linkdir" is a symlink to a directory outside the document root.
        // The asset path has a nested directory *under* it
        // ("linkdir/nested/pic.png"), so restoring it needs to create
        // "nested" — a naive `create_dir_all` would walk straight through
        // the "linkdir" symlink and create "nested" outside the document
        // root before any containment check ran.
        let outside_target = tmp_dir();
        std::os::unix::fs::symlink(&outside_target, dir.join("linkdir")).unwrap();

        let entry = objects::AssetEntry {
            path: "linkdir/nested/pic.png".to_string(),
            hash: "0".repeat(64),
            size: 0,
        };
        let mut created_dirs = Vec::new();
        let result = restore_asset_working_copy(&store, &entry, true, &mut created_dirs);
        assert!(
            result.is_err(),
            "expected a symlinked directory component to be rejected"
        );
        assert!(
            !outside_target.join("nested").exists(),
            "must not have created a directory outside the document root through the symlink"
        );

        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&outside_target).unwrap();
    }

    #[test]
    fn test_bundle_parent_dir_bare_file_name_is_dot() {
        assert_eq!(bundle_parent_dir(Path::new("doc.verso")), Path::new("."));
        assert_eq!(bundle_parent_dir(Path::new("a/doc.verso")), Path::new("a"));
        assert_eq!(
            bundle_parent_dir(Path::new("/tmp/doc.verso")),
            Path::new("/tmp")
        );
        assert_eq!(bundle_parent_dir(Path::new("./doc.verso")), Path::new("."));
    }

    #[test]
    fn test_unpack_missing_bundle() {
        let result = cmd_unpack(PathBuf::from("/nonexistent/bundle.verso"), false, true);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("bundle not found"));
    }

    #[test]
    fn test_unpack_invalid_bundle() {
        let dir = tmp_dir();
        let bad_bundle = dir.join("bad.verso");
        fs::write(&bad_bundle, "not a zstd file").unwrap();
        let result = cmd_unpack(bad_bundle, false, true);
        assert!(result.is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    // -- gc tests -------------------------------------------------------

    /// Commit a revision whose working copy references `asset_name` (with
    /// arbitrary bytes derived from `seed` so each asset gets a distinct hash).
    fn commit_with_asset(dir: &Path, asset_name: &str, seed: u8, message: &str) {
        fs::create_dir_all(dir.join("assets")).unwrap();
        fs::write(dir.join("assets").join(asset_name), vec![seed; 32]).unwrap();
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let content = format!("# Doc\n\n![a](assets/{})\n", asset_name);
        store.overwrite_working_copy(&content).unwrap();
        cmd_commit(dir.join("document.md"), Some(message), true).unwrap();
    }

    #[test]
    fn test_gc_requires_assets_flag() {
        let dir = tmp_dir();
        init_in_dir(&dir);
        let result = cmd_gc(dir.join("document.md"), false, None, true);
        assert!(result.unwrap_err().to_string().contains("--assets"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_gc_rejects_keep_recent_zero() {
        let dir = tmp_dir();
        init_in_dir(&dir);
        let result = cmd_gc(dir.join("document.md"), true, Some(0), true);
        assert!(result.unwrap_err().to_string().contains("--keep-recent"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_gc_default_keeps_only_head_referenced_blobs() {
        let dir = tmp_dir();
        init_in_dir(&dir);
        commit_with_asset(&dir, "one.png", 1, "add one");
        commit_with_asset(&dir, "two.png", 2, "swap to two");

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let head = store.read_head().unwrap().unwrap();
        let head_rev = store.read_revision(&head).unwrap();
        assert_eq!(store.list_asset_blob_hashes().unwrap().len(), 2);

        cmd_gc(dir.join("document.md"), true, None, true).unwrap();

        let remaining = store.list_asset_blob_hashes().unwrap();
        assert_eq!(remaining, vec![head_rev.assets[0].hash.clone()]);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_gc_keep_recent_retains_ancestor_blobs() {
        let dir = tmp_dir();
        init_in_dir(&dir);
        commit_with_asset(&dir, "one.png", 1, "add one");
        commit_with_asset(&dir, "two.png", 2, "swap to two");

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        assert_eq!(store.list_asset_blob_hashes().unwrap().len(), 2);

        // Keep the 2 revisions nearest HEAD: both blobs stay.
        cmd_gc(dir.join("document.md"), true, Some(2), true).unwrap();
        assert_eq!(store.list_asset_blob_hashes().unwrap().len(), 2);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_show_assets_reports_unavailable_after_gc() {
        let dir = tmp_dir();
        init_in_dir(&dir);
        commit_with_asset(&dir, "one.png", 1, "add one");
        commit_with_asset(&dir, "two.png", 2, "swap to two");

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let old_head = {
            let head = store.read_head().unwrap().unwrap();
            store.read_revision(&head).unwrap().parents[0].clone()
        };

        cmd_gc(dir.join("document.md"), true, None, true).unwrap();

        // Showing the pruned older revision must not error — it should
        // report the asset as unavailable rather than failing opaquely.
        let result = cmd_show_assets(dir.join("document.md"), old_head, None);
        assert!(result.is_ok());

        fs::remove_dir_all(&dir).unwrap();
    }

    // -- Suggestion tests ---------------------------------------------------

    fn find_suggestion(store: &Store) -> serde_json::Value {
        store
            .read_comments()
            .unwrap()
            .into_iter()
            .find(|c| c.get("type").and_then(|v| v.as_str()) == Some("suggestion"))
            .expect("no suggestion found")
    }

    fn find_suggestion_by_id(store: &Store, exclude_id: &str) -> serde_json::Value {
        store
            .read_comments()
            .unwrap()
            .into_iter()
            .filter(|c| c.get("type").and_then(|v| v.as_str()) == Some("suggestion"))
            .find(|c| c.get("id").and_then(|v| v.as_str()) != Some(exclude_id))
            .expect("no other suggestion found")
    }

    fn setup_doc(content: &str) -> PathBuf {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        store.overwrite_working_copy(content).unwrap();
        cmd_commit(dir.join("document.md"), Some("test content"), true).unwrap();
        dir
    }

    #[test]
    fn test_suggest_create_and_list() {
        let dir = setup_doc("# Title\n\nFirst line.\nSecond line.\n");
        suggest_line(dir.join("document.md"), 3, "Better first line.", true).unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let sug = find_suggestion(&store);
        assert_eq!(sug["status"], "pending");
        assert_eq!(sug["replacement"], "Better first line.");
        assert_eq!(sug["anchor"]["exact"], "First line.");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_anchor_target_arguments() {
        let parses = |command: &str, args: &[&str]| {
            let base = ["verso", command, "doc.md"];
            Cli::try_parse_from(base.iter().chain(args)).is_ok()
        };
        for target in [
            &["--line", "1"][..],
            &["--anchor", "3f9a12cd.2of3"],
            &["--quote", "- x"],
            &["-q", "x", "--occurrence", "2"],
        ] {
            let with = |start: &[&'static str], end: &[&'static str]| [start, target, end].concat();
            assert!(
                parses("suggest", &with(&["create"], &["new"])),
                "{target:?}"
            );
            assert!(parses("suggest", &with(&["create"], &["--delete"])));
            assert!(parses("comment", &with(&["add", "hm"], &[])), "{target:?}");
            assert!(!parses(
                "comment",
                &with(&["add", "hm"], &["--reply-to", "abc"])
            ));
            for other in [["--line", "2"], ["--anchor", "3f9a12cd"], ["--quote", "y"]] {
                assert!(!parses("suggest", &with(&["create", "new"], &other)));
                assert!(!parses("comment", &with(&["add", "hm"], &other)));
            }
        }
        assert!(!parses("suggest", &["create", "new"]));
        for target in [["--line", "1"], ["--anchor", "3f9a12cd"]] {
            let with = |start: &[&'static str]| [start, &target, &["--occurrence", "1"]].concat();
            assert!(!parses("suggest", &with(&["create", "new"])));
            assert!(!parses("comment", &with(&["add", "hm"])));
        }
    }

    #[test]
    fn test_suggest_create_line_out_of_range() {
        let dir = setup_doc("# Title\n\nOne line.\n");
        let result = suggest_line(dir.join("document.md"), 100, "nope", true);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("out of range"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_suggest_create_rejects_fence_line() {
        let dir = setup_doc("# Title\n\n```rust\nfn main() {}\n```\n");
        let doc = dir.join("document.md");
        for line in [3, 5] {
            let err = suggest_line(doc.clone(), line, "", true).unwrap_err();
            assert!(err.to_string().contains("code fence"), "line {line}: {err}");
        }
        // A line inside the block is fine.
        suggest_line(doc.clone(), 4, "fn main() { run() }", true).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fence_delimiter_lines_skips_html_blocks_and_finds_nested_fences() {
        let doc = [
            "<pre>",      // 0: HTML block opens
            "```",        // 1: raw HTML text, not a fence
            "</pre>",     // 2: HTML block closes
            "",           // 3
            "~~~rust",    // 4: opens
            "let x = 1;", // 5
            "~~~",        // 6: closes
            "",           // 7
            "> ```",      // 8: opens, inside a block quote
            "> quoted",   // 9
            "> ```",      // 10: closes
            "",           // 11
            "- item",     // 12
            "",           // 13
            "  ```",      // 14: opens, inside the list item
            "  listed",   // 15
            "  ```",      // 16: closes
            "",           // 17
            "```",        // 18: empty block opens
            "```",        // 19: and closes
        ];
        assert_eq!(
            fence_delimiter_lines(&doc.join("\n")),
            vec![4, 6, 8, 10, 14, 16, 18, 19]
        );
    }

    #[test]
    fn fence_delimiter_lines_skips_frontmatter() {
        for (open, close) in [("---", "---"), ("+++", "+++")] {
            let doc = [
                open,         // 0
                "note: |",    // 1
                "  ```",      // 2: metadata, not a fence
                close,        // 3
                "",           // 4
                "~~~rust",    // 5: opens
                "let x = 1;", // 6
                "~~~",        // 7: closes
            ];
            assert_eq!(fence_delimiter_lines(&doc.join("\n")), vec![5, 7], "{open}");
        }
    }

    #[test]
    fn fence_delimiter_lines_finds_fences_in_footnotes() {
        let doc = [
            "Text.[^1]",      // 0
            "",               // 1
            "[^1]: A note.",  // 2
            "",               // 3
            "    ```rust",    // 4: opens, inside the footnote definition
            "    let x = 1;", // 5
            "    ```",        // 6: closes
        ];
        assert_eq!(fence_delimiter_lines(&doc.join("\n")), vec![4, 6]);
    }

    #[test]
    fn fence_delimiter_lines_crlf() {
        assert_eq!(fence_delimiter_lines("```\r\ncode\r\n```\r\n"), vec![0, 2]);
    }

    #[test]
    fn fence_delimiter_lines_skips_html_comments() {
        let doc = [
            "<!--",         // 0: comment opens
            "```",          // 1: inside the comment
            "-->",          // 2: comment closes
            "",             // 3
            "~~~rust",      // 4: opens
            "<!--",         // 5: code, not a comment
            "~~~",          // 6: closes
            "<!-- ``` -->", // 7: one-line comment
            "```",          // 8: opens
            "```",          // 9: closes
        ];
        assert_eq!(fence_delimiter_lines(&doc.join("\n")), vec![4, 6, 8, 9]);
    }

    #[test]
    fn fence_delimiter_lines_follows_commonmark() {
        let doc = [
            "````md",   // 0: opens (4 backticks)
            "```",      // 1: too short to close: content
            "~~~",      // 2: other char: content
            "````",     // 3: closes
            "text ```", // 4: not at line start
            "    ```",  // 5: indented code, not a fence
            "``` a`b",  // 6: backtick in info string: not a fence
            "~~~ py",   // 7: opens
            "~~~ x",    // 8: closing fence can't have an info string: content
            "~~~~",     // 9: closes (longer is fine)
            "```",      // 10: opens, never closed
            "~~~",      // 11: content
        ];
        assert_eq!(fence_delimiter_lines(&doc.join("\n")), vec![0, 3, 7, 9, 10]);
    }

    #[test]
    fn test_suggest_create_line_zero() {
        let dir = setup_doc("# Title\n");
        let result = suggest_line(dir.join("document.md"), 0, "nope", true);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("1 or greater"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_suggest_apply() {
        let dir = setup_doc("# Title\n\nOld text here.\nKeep this.\n");
        suggest_line(dir.join("document.md"), 3, "New text here.", true).unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let id = find_suggestion(&store)["id"].as_str().unwrap().to_string();

        cmd_suggest_apply(dir.join("document.md"), &id, false, true).unwrap();

        let content = store.read_working_copy().unwrap();
        assert!(content.contains("New text here."));
        assert!(!content.contains("Old text here."));
        assert_eq!(find_suggestion(&store)["status"], "accepted");

        fs::remove_dir_all(&dir).unwrap();
    }

    /// Append a pending suggestion with an arbitrary anchor directly to the
    /// store, bypassing `suggest create --line`'s whole-line anchoring so tests
    /// can exercise phrase-level anchors (e.g. anchors authored in the web UI).
    fn create_suggestion_with_anchor(store: &Store, exact: &str, replacement: &str) -> String {
        let head = store.read_head().unwrap().unwrap();
        let text = crate::ops::head_text(store).unwrap();
        let at = reanchor::find_ws_insensitive_matches(&text, exact);
        let start = at.first().map_or(0, |at| text[..at.start].chars().count());
        let anchor = Anchor {
            rev: head,
            start,
            end: start + exact.chars().count(),
            exact: exact.to_string(),
            prefix: String::new(),
            suffix: String::new(),
        };
        append_suggestion(store, anchor, replacement)
    }

    /// Append a pending suggestion with exactly `anchor` to the store.
    fn append_suggestion(store: &Store, anchor: Anchor, replacement: &str) -> String {
        let (contributor_id, contributor_name, contributor_email) =
            ensure_contributor_in_config(store).unwrap();
        let created_at = now_iso8601();
        let id = compute_suggestion_id(&contributor_id, &created_at, replacement, &anchor);
        let suggestion = Suggestion {
            id: id.clone(),
            obj_type: "suggestion".to_string(),
            contributor: contributor_id,
            contributor_name: Some(contributor_name),
            contributor_email: Some(contributor_email),
            created_at: created_at.clone(),
            last_modified: created_at,
            anchor,
            replacement: replacement.to_string(),
            status: "pending".to_string(),
            applied_at: None,
            applied_in_rev: None,
            accepted_by: None,
            rejected_by: None,
            rejection_reason: None,
        };
        store
            .append_comment(&serde_json::to_string(&suggestion).unwrap())
            .unwrap();
        id
    }

    #[test]
    fn test_find_ws_insensitive_matches_hard_wrap() {
        let content = "Both are served on the graph, so the same job genuinely runs\nboth ways.\n";
        let needle = "the same job genuinely runs both ways";
        let matches = reanchor::find_ws_insensitive_matches(content, needle);
        assert_eq!(matches.len(), 1);
        let range = matches[0].clone();
        assert_eq!(&content[range], "the same job genuinely runs\nboth ways");
    }

    #[test]
    fn test_suggest_apply_hard_line_wrap_anchor() {
        // The anchor was authored against the rendered (unwrapped) phrase,
        // but the source hard-wraps it across two lines.
        let dir = setup_doc(
            "# Title\n\nBoth are served on the graph, so the same job genuinely runs\nboth ways.\n",
        );
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let id = create_suggestion_with_anchor(
            &store,
            "the same job genuinely runs both ways",
            "the same job runs both ways",
        );

        cmd_suggest_apply(dir.join("document.md"), &id, false, true).unwrap();

        let content = store.read_working_copy().unwrap();
        assert!(content.contains("the same job runs both ways"));
        assert!(!content.contains("genuinely"));
        assert_eq!(find_suggestion(&store)["status"], "accepted");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_suggest_apply_hard_line_wrap_anchor_ambiguous() {
        // Two hard-wrapped occurrences of the same phrase: 0 exact matches,
        // 2 whitespace-insensitive matches -> still ambiguous.
        let dir = setup_doc(
            "# Title\n\nsame job genuinely runs\nboth ways here.\n\nsame job genuinely runs\nboth ways there.\n",
        );
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let id = create_suggestion_with_anchor(
            &store,
            "same job genuinely runs both ways",
            "same job runs both ways",
        );

        let result = cmd_suggest_apply(dir.join("document.md"), &id, false, true);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("ambiguous"));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_suggest_apply_hard_line_wrap_anchor_deletion() {
        // Deleting a hard-wrapped anchor should still consume the trailing
        // newline so the whole line is removed rather than left blank.
        let dir =
            setup_doc("# Title\n\nDelete the same job genuinely runs\nboth ways.\nKeep this.\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let id = create_suggestion_with_anchor(
            &store,
            "Delete the same job genuinely runs both ways.",
            "",
        );

        cmd_suggest_apply(dir.join("document.md"), &id, false, true).unwrap();

        let content = store.read_working_copy().unwrap();
        assert_eq!(content, "# Title\n\nKeep this.\n");
        assert_eq!(find_suggestion(&store)["status"], "accepted");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_suggest_apply_deletion_crlf() {
        // On CRLF line endings, deleting an anchored line should consume the
        // full "\r\n" terminator rather than leaving a stray "\r" behind.
        // `cmd_commit` re-canonicalizes (and normalizes line endings in) the
        // working copy, so write the CRLF content directly rather than via
        // `setup_doc`, which commits.
        let dir = setup_doc("# Title\n\nDelete this line.\nKeep this.\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        store
            .overwrite_working_copy("# Title\r\n\r\nDelete this line.\r\nKeep this.\r\n")
            .unwrap();
        let id = create_suggestion_with_anchor(&store, "Delete this line.", "");

        cmd_suggest_apply(dir.join("document.md"), &id, false, true).unwrap();

        let content = store.read_working_copy().unwrap();
        assert_eq!(content, "# Title\r\n\r\nKeep this.\r\n");
        assert_eq!(find_suggestion(&store)["status"], "accepted");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_find_ws_insensitive_matches_whitespace_only_needle_rejected() {
        // A needle that normalizes to whitespace-only must not match every
        // whitespace run in the document.
        let content = "Line one\nLine two\nLine three\n";
        let matches = reanchor::find_ws_insensitive_matches(content, "\n\t");
        assert!(matches.is_empty());
    }

    #[test]
    fn test_suggest_apply_with_commit() {
        let dir = setup_doc("# Title\n\nOld text.\n");
        suggest_line(dir.join("document.md"), 3, "New text.", true).unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let head_before = store.read_head().unwrap().unwrap();
        let id = find_suggestion(&store)["id"].as_str().unwrap().to_string();

        cmd_suggest_apply(dir.join("document.md"), &id, true, true).unwrap();

        let head_after = store.read_head().unwrap().unwrap();
        assert_ne!(head_before, head_after);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_suggest_reject() {
        let dir = setup_doc("# Title\n\nSome line.\n");
        suggest_line(dir.join("document.md"), 3, "Replacement.", true).unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let id = find_suggestion(&store)["id"].as_str().unwrap().to_string();

        cmd_suggest_reject(dir.join("document.md"), &id, None, true).unwrap();

        let sug = find_suggestion(&store);
        let me = ensure_contributor_in_config(&store).unwrap().0;
        assert_eq!(sug["status"], "rejected");
        assert_eq!(sug["rejected_by"], me);
        assert!(sug["rejection_reason"].is_null());
        assert!(sug["accepted_by"].is_null());
        assert!(store.read_working_copy().unwrap().contains("Some line."));

        fs::remove_dir_all(&dir).unwrap();
    }

    /// The rejecter is whoever runs the command, not the suggestion's author.
    #[test]
    fn test_suggest_reject_with_reason_records_the_current_author() {
        let dir = setup_doc("# Title\n\nSome line.\n");
        suggest_line(dir.join("document.md"), 3, "Replacement.", true).unwrap();
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let bob = set_author(&store, "Bob", "bob@example.com");
        let id = find_suggestion(&store)["id"].as_str().unwrap().to_string();

        cmd_suggest_reject(dir.join("document.md"), &id, Some(" Too informal "), true).unwrap();

        let sug = find_suggestion(&store);
        assert_ne!(sug["contributor"], bob);
        assert_eq!(sug["rejected_by"], bob);
        assert_eq!(sug["rejection_reason"], "Too informal");
        assert!(store
            .read_contributors()
            .unwrap()
            .iter()
            .any(|c| c.id == bob));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_suggest_apply_records_the_current_author() {
        for commit in [false, true] {
            let dir = setup_doc("# Title\n\nSome line.\n");
            for text in ["One.", "Two."] {
                suggest_line(dir.join("document.md"), 3, text, true).unwrap();
            }
            let store = Store::open_for_file(&dir.join("document.md")).unwrap();
            let bob = set_author(&store, "Bob", "bob@example.com");
            let id = find_suggestion(&store)["id"].as_str().unwrap().to_string();

            cmd_suggest_apply(dir.join("document.md"), &id, commit, true).unwrap();

            let all = store.read_comments().unwrap();
            let sug = all.iter().find(|s| s["id"] == id.as_str()).unwrap();
            assert_eq!(sug["status"], "accepted");
            assert_ne!(sug["contributor"], bob);
            assert_eq!(sug["accepted_by"], bob);
            assert!(sug["rejected_by"].is_null());
            assert!(sug["rejection_reason"].is_null());
            // The overlapping one was not reviewed by anyone.
            let other = all.iter().find(|s| s["id"] != id.as_str()).unwrap();
            assert_eq!(other["status"], "not_applicable");
            for field in ["accepted_by", "rejected_by", "rejection_reason"] {
                assert!(other[field].is_null(), "{field}");
            }

            fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn test_suggest_reject_parses_reason() {
        for (args, expected) in [
            (&["--reason", "Too informal"][..], Some("Too informal")),
            (&[][..], None),
        ] {
            let argv = ["verso", "suggest", "doc.md", "reject", "9c41e07d"];
            let cli = Cli::try_parse_from(argv.iter().chain(args)).unwrap();
            let Command::Suggest {
                action: SuggestAction::Reject { reason, .. },
                ..
            } = cli.command
            else {
                panic!("expected suggest reject");
            };
            assert_eq!(reason.as_deref(), expected);
        }
    }

    /// Make `name` the document's author, and return their contributor ID.
    fn set_author(store: &Store, name: &str, email: &str) -> String {
        let mut config = store.read_config().unwrap();
        config.author = Some(verso_core::store::AuthorConfig {
            name: name.to_string(),
            email: email.to_string(),
        });
        store.write_config(&config).unwrap();
        compute_contributor_id(email)
    }

    #[test]
    fn test_suggest_apply_already_accepted() {
        let dir = setup_doc("# Title\n\nLine.\n");
        suggest_line(dir.join("document.md"), 3, "New.", true).unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let id = find_suggestion(&store)["id"].as_str().unwrap().to_string();

        cmd_suggest_apply(dir.join("document.md"), &id, false, true).unwrap();
        let result = cmd_suggest_apply(dir.join("document.md"), &id, false, true);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("not pending"));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_suggest_reject_already_rejected() {
        let dir = setup_doc("# Title\n\nLine.\n");
        suggest_line(dir.join("document.md"), 3, "New.", true).unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let id = find_suggestion(&store)["id"].as_str().unwrap().to_string();

        cmd_suggest_reject(dir.join("document.md"), &id, None, true).unwrap();
        let result = cmd_suggest_reject(dir.join("document.md"), &id, None, true);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("not pending"));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_suggest_id_prefix_resolution() {
        let dir = setup_doc("# Title\n\nLine.\n");
        suggest_line(dir.join("document.md"), 3, "New.", true).unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let full_id = find_suggestion(&store)["id"].as_str().unwrap().to_string();

        // Should work with an 8-char prefix (spec minimum)
        let prefix = &full_id[..8];
        let resolved = resolve_suggestion_id(&store, prefix).unwrap();
        assert_eq!(resolved["id"].as_str().unwrap(), full_id);

        // Should fail with too-short prefix (< 8 chars)
        let result = resolve_suggestion_id(&store, &full_id[..4]);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("minimum 8"));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_suggest_apply_ambiguous_text() {
        let dir = setup_doc("# Title\n\nSame line.\nSame line.\n");
        suggest_line(dir.join("document.md"), 4, "Different.", true).unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let id = find_suggestion(&store)["id"].as_str().unwrap().to_string();

        // After an edit, it isn't known which line is which.
        store
            .overwrite_working_copy("# Title\n\nNew.\nSame line.\nSame line.\n")
            .unwrap();
        let result = cmd_suggest_apply(dir.join("document.md"), &id, false, true);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("ambiguous"));

        // Without one, the anchor's position says.
        store
            .overwrite_working_copy("# Title\n\nSame line.\nSame line.\n")
            .unwrap();
        cmd_suggest_apply(dir.join("document.md"), &id, false, true).unwrap();
        assert_eq!(
            store.read_working_copy().unwrap(),
            "# Title\n\nSame line.\nDifferent.\n"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_suggest_apply_with_commit_sets_applied_in_rev() {
        let dir = setup_doc("# Title\n\nOld text.\n");
        suggest_line(dir.join("document.md"), 3, "New text.", true).unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let id = find_suggestion(&store)["id"].as_str().unwrap().to_string();

        cmd_suggest_apply(dir.join("document.md"), &id, true, true).unwrap();

        let sug = find_suggestion(&store);
        assert_eq!(sug["status"], "accepted");
        assert!(sug.get("applied_in_rev").and_then(|v| v.as_str()).is_some());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_suggest_apply_orphaned_anchor() {
        let dir = setup_doc("# Title\n\nOld line.\n");
        suggest_line(dir.join("document.md"), 3, "New line.", true).unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        store
            .overwrite_working_copy("# Title\n\nSomething entirely unrelated.\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("remove line"), true).unwrap();
        assert_eq!(find_suggestion(&store)["anchor_state"], "orphaned");

        let id = find_suggestion(&store)["id"].as_str().unwrap().to_string();

        let err = cmd_suggest_apply(dir.join("document.md"), &id, false, true).unwrap_err();
        assert!(err.to_string().contains("orphaned"), "{err}");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_suggest_apply_after_commit_leaving_anchor_unchanged() {
        let dir = setup_doc("# Title\n\nOld line.\n");
        suggest_line(dir.join("document.md"), 3, "New line.", true).unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        store
            .overwrite_working_copy("# Title\n\nOld line.\nExtra.\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("add extra"), true).unwrap();

        let head = store.read_head().unwrap().unwrap();
        let sug = find_suggestion(&store);
        assert_eq!(sug["anchor"]["rev"], head.as_str());

        let id = sug["id"].as_str().unwrap().to_string();
        cmd_suggest_apply(dir.join("document.md"), &id, false, true).unwrap();
        assert_eq!(
            store.read_working_copy().unwrap(),
            "# Title\n\nNew line.\nExtra.\n"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    /// Editing the line a suggestion replaces, then applying the
    /// suggestion, used to splice its replacement over a fuzzy-matched window of
    /// the edited line, leaving the edit's tail behind ("…of your own.!").
    #[test]
    fn test_suggest_apply_refused_after_anchored_text_edited() {
        let line = "try leaving a comment or a suggestion of your own.";
        let dir = setup_doc(&format!("# Title\n\nOpen this, and\n{line}\n"));
        let doc = dir.join("document.md");
        suggest_line(
            doc.clone(),
            4,
            "try leaving a short comment of your own.",
            true,
        )
        .unwrap();

        let store = Store::open_for_file(&doc).unwrap();
        let edited = format!("# Title\n\nOpen this, and\n{}\n", line.replace('.', "!"));
        store.overwrite_working_copy(&edited).unwrap();
        cmd_commit(doc.clone(), Some("edit"), true).unwrap();

        let sug = find_suggestion(&store);
        assert_eq!(sug["status"], "pending");
        assert_eq!(sug["anchor_state"], "stale");
        assert_eq!(sug["anchor"]["exact"], line);

        let id = sug["id"].as_str().unwrap().to_string();
        let err = cmd_suggest_apply(doc.clone(), &id, false, true).unwrap_err();
        assert!(err.to_string().contains("stale"), "{err}");
        assert_eq!(store.read_working_copy().unwrap(), edited);

        // Restoring the text makes the suggestion applicable again.
        store
            .overwrite_working_copy(&format!("# Title\n\nOpen this, and\n{line}\n"))
            .unwrap();
        cmd_commit(doc.clone(), Some("revert"), true).unwrap();
        assert_eq!(find_suggestion(&store)["anchor_state"], "attached");
        cmd_suggest_apply(doc, &id, false, true).unwrap();
        assert_eq!(
            store.read_working_copy().unwrap(),
            "# Title\n\nOpen this, and\ntry leaving a short comment of your own.\n"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    /// A STALE suggestion keeps the offsets of the revision it was made for, so
    /// they can't be compared with the offsets of a suggestion applied at HEAD.
    /// Applying a suggestion that now sits where the STALE one used to be must
    /// leave the STALE one pending (recoverable), not mark it `not_applicable`.
    #[test]
    fn test_suggest_apply_ignores_stale_offsets_in_overlap_check() {
        let dir = setup_doc("# Title\n\nAlpha line.\nBeta line.\n");
        let doc = dir.join("document.md");
        suggest_line(doc.clone(), 4, "Beta row.", true).unwrap();
        let store = Store::open_for_file(&doc).unwrap();
        let stale_id = find_suggestion(&store)["id"].as_str().unwrap().to_string();

        // Prepend text (shifting Alpha onto Beta's old offsets) and edit Beta.
        store
            .overwrite_working_copy("# Title\n\nSome intro.\n\nAlpha line.\nBeta: line!\n")
            .unwrap();
        cmd_commit(doc.clone(), Some("edit"), true).unwrap();
        assert_ne!(find_suggestion(&store)["anchor_state"], "attached");

        suggest_line(doc.clone(), 5, "Alpha row.", true).unwrap();
        let alpha_id = find_suggestion_by_id(&store, &stale_id)["id"]
            .as_str()
            .unwrap()
            .to_string();
        cmd_suggest_apply(doc, &alpha_id, false, true).unwrap();

        let stale = store
            .read_comments()
            .unwrap()
            .into_iter()
            .find(|c| c["id"] == stale_id.as_str())
            .unwrap();
        assert_eq!(stale["status"], "pending");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A STALE suggestion is refused even when its anchor still names HEAD.
    #[test]
    fn test_suggest_apply_refuses_stale_anchor() {
        let dir = setup_doc("# Title\n\nOld line.\n");
        let doc = dir.join("document.md");
        suggest_line(doc.clone(), 3, "New line.", true).unwrap();
        let store = Store::open_for_file(&doc).unwrap();
        let mut sug = find_suggestion(&store);
        sug["anchor_state"] = serde_json::json!("stale");
        store
            .append_comment(&serde_json::to_string(&sug).unwrap())
            .unwrap();

        let id = sug["id"].as_str().unwrap().to_string();
        let err = cmd_suggest_apply(doc, &id, false, true).unwrap_err();
        assert!(err.to_string().contains("stale"), "{err}");
        assert_eq!(store.read_working_copy().unwrap(), "# Title\n\nOld line.\n");

        fs::remove_dir_all(&dir).unwrap();
    }

    /// The record `suggest create --line 2` wrote for the blank line in
    /// "# Title\n\nOld line.\n" before it refused blank lines: a
    /// zero-length anchor located by its prefix and suffix. Stores may still
    /// hold these, so `suggest apply` keeps handling them.
    fn append_legacy_blank_line_suggestion(store: &Store) -> String {
        let anchor = Anchor {
            rev: store.read_head().unwrap().unwrap(),
            start: 8,
            end: 8,
            exact: String::new(),
            prefix: "# Title\n".to_string(),
            suffix: "\nOld line.\n".to_string(),
        };
        append_suggestion(store, anchor, "Inserted.")
    }

    #[test]
    fn test_suggest_apply_blank_line_after_unrelated_commit() {
        let dir = setup_doc("# Title\n\nOld line.\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        append_legacy_blank_line_suggestion(&store);
        store
            .overwrite_working_copy("# Title\n\nOld line.\n\nMore.\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("append"), true).unwrap();
        let sug = find_suggestion(&store);
        assert_eq!(
            sug["anchor"]["rev"],
            store.read_head().unwrap().unwrap().as_str()
        );

        let id = sug["id"].as_str().unwrap().to_string();
        cmd_suggest_apply(dir.join("document.md"), &id, false, true).unwrap();
        assert_eq!(
            store.read_working_copy().unwrap(),
            "# Title\nInserted.\nOld line.\n\nMore.\n"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_suggest_apply_blank_line_refused_after_context_changes() {
        let dir = setup_doc("# Title\n\nOld line.\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        append_legacy_blank_line_suggestion(&store);
        store
            .overwrite_working_copy("# Title longer\n\nOld line.\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("edit heading"), true).unwrap();
        assert_eq!(find_suggestion(&store)["anchor_state"], "orphaned");

        let id = find_suggestion(&store)["id"].as_str().unwrap().to_string();
        let err = cmd_suggest_apply(dir.join("document.md"), &id, false, true).unwrap_err();
        assert!(err.to_string().contains("orphaned"), "{err}");
        assert_eq!(
            store.read_working_copy().unwrap(),
            "# Title longer\n\nOld line.\n"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_suggest_reject_updates_last_modified() {
        let dir = setup_doc("# Title\n\nLine.\n");
        suggest_line(dir.join("document.md"), 3, "New.", true).unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let id = find_suggestion(&store)["id"].as_str().unwrap().to_string();
        cmd_suggest_reject(dir.join("document.md"), &id, None, true).unwrap();

        let sug = find_suggestion(&store);
        assert!(sug.get("last_modified").and_then(|v| v.as_str()).is_some());
        assert_eq!(sug["status"], "rejected");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_suggest_create_blank_line_rejected() {
        // A blank line gives a zero-length anchor (spec §4.2 forbids it), which
        // `verso serve` can't locate to accept. Refused whether the
        // suggestion would delete the line or replace it.
        let dir = setup_doc("# Title\n\nBlank line above is line 2.\n");
        for replacement in ["", "Inserted."] {
            let err = suggest_line(dir.join("document.md"), 2, replacement, true)
                .unwrap_err()
                .to_string();
            assert!(err.contains("line 2 is blank"), "{err}");
        }
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        assert!(!store
            .read_comments()
            .unwrap()
            .iter()
            .any(|v| v["type"] == "suggestion"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_suggest_create_delete() {
        let dir = setup_doc("# Title\n\nLine to delete.\nKeep this.\n");
        suggest_line(dir.join("document.md"), 3, "", true).unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let sug = find_suggestion(&store);
        assert_eq!(sug["status"], "pending");
        assert_eq!(sug["replacement"], "");
        assert_eq!(sug["anchor"]["exact"], "Line to delete.");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_suggest_apply_deletion() {
        let dir = setup_doc("# Title\n\nLine to delete.\nKeep this.\n");
        suggest_line(dir.join("document.md"), 3, "", true).unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let id = find_suggestion(&store)["id"].as_str().unwrap().to_string();

        cmd_suggest_apply(dir.join("document.md"), &id, false, true).unwrap();

        let content = store.read_working_copy().unwrap();
        // The entire line including its newline must be removed — no orphaned blank line.
        assert_eq!(content, "# Title\n\nKeep this.\n");
        assert_eq!(find_suggestion(&store)["status"], "accepted");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_suggest_apply_deletion_last_line_no_trailing_newline() {
        // A file with no trailing newline: deleting the last line should leave
        // only the preceding content unchanged (no newline to consume).
        let dir = setup_doc("# Title\n\nLast line");
        suggest_line(dir.join("document.md"), 3, "", true).unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let id = find_suggestion(&store)["id"].as_str().unwrap().to_string();

        cmd_suggest_apply(dir.join("document.md"), &id, false, true).unwrap();

        let content = store.read_working_copy().unwrap();
        assert_eq!(content, "# Title\n\n");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_suggest_apply_partial_line_deletion_keeps_newline() {
        // A deletion that starts mid-line and runs to end of line must keep the
        // newline, or the rest of the line merges with the next one.
        let dir = setup_doc("a. tail\nb\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let id = create_suggestion_with_anchor(&store, ". tail", "");

        cmd_suggest_apply(dir.join("document.md"), &id, false, true).unwrap();

        assert_eq!(store.read_working_copy().unwrap(), "a\nb\n");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_suggest_apply_whole_middle_line_deletion_consumes_newline() {
        // A whole-line deletion whose range starts right after a newline
        // removes the line and its newline.
        let dir = setup_doc("a\nb\nc\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let id = create_suggestion_with_anchor(&store, "b", "");

        cmd_suggest_apply(dir.join("document.md"), &id, false, true).unwrap();

        assert_eq!(store.read_working_copy().unwrap(), "a\nc\n");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_suggest_apply_multi_line_deletion_from_mid_line_keeps_newline() {
        // A multi-line deletion that starts mid-line keeps the newline after
        // it, so the first line's remainder doesn't merge with the next line.
        let dir = setup_doc("a. x\ny\nz\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let id = create_suggestion_with_anchor(&store, ". x\ny", "");

        cmd_suggest_apply(dir.join("document.md"), &id, false, true).unwrap();

        assert_eq!(store.read_working_copy().unwrap(), "a\nz\n");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_suggest_apply_partial_line_deletion_keeps_crlf() {
        // Same as above with CRLF line endings: the whole "\r\n" is kept.
        // Write the CRLF content directly, since `setup_doc` commits and
        // normalizes line endings.
        let dir = setup_doc("a. tail\nb\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        store.overwrite_working_copy("a. tail\r\nb\r\n").unwrap();
        let id = create_suggestion_with_anchor(&store, ". tail", "");

        cmd_suggest_apply(dir.join("document.md"), &id, false, true).unwrap();

        assert_eq!(store.read_working_copy().unwrap(), "a\r\nb\r\n");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_suggest_apply_marks_overlapping_not_applicable() {
        let dir = setup_doc("# Title\n\nTarget line here.\nOther line.\n");

        suggest_line(dir.join("document.md"), 3, "First replacement.", true).unwrap();
        suggest_line(dir.join("document.md"), 3, "Second replacement.", true).unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let first_id = find_suggestion(&store)["id"].as_str().unwrap().to_string();

        cmd_suggest_apply(dir.join("document.md"), &first_id, false, true).unwrap();

        let second = find_suggestion_by_id(&store, &first_id);
        assert_eq!(second["status"], "not_applicable");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_suggest_list_filters_pending_by_default() {
        let dir = setup_doc("# Title\n\nLine A.\nLine B.\n");
        suggest_line(dir.join("document.md"), 3, "New A.", true).unwrap();
        suggest_line(dir.join("document.md"), 4, "New B.", true).unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let first_id = find_suggestion(&store)["id"].as_str().unwrap().to_string();

        cmd_suggest_reject(dir.join("document.md"), &first_id, None, true).unwrap();

        let comments = store.read_comments().unwrap();
        let pending: Vec<_> = comments
            .iter()
            .filter(|c| c.get("type").and_then(|v| v.as_str()) == Some("suggestion"))
            .filter(|c| c.get("status").and_then(|v| v.as_str()) == Some("pending"))
            .collect();
        assert_eq!(pending.len(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_suggest_apply_updates_last_modified() {
        let dir = setup_doc("# Title\n\nOld.\n");
        suggest_line(dir.join("document.md"), 3, "New.", true).unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let id = find_suggestion(&store)["id"].as_str().unwrap().to_string();

        cmd_suggest_apply(dir.join("document.md"), &id, false, true).unwrap();

        let sug = find_suggestion(&store);
        assert_eq!(sug["status"], "accepted");
        assert!(sug.get("last_modified").and_then(|v| v.as_str()).is_some());
        assert!(sug.get("applied_at").and_then(|v| v.as_str()).is_some());

        fs::remove_dir_all(&dir).unwrap();
    }

    // -- Push/Pull tests ----------------------------------------------------

    #[test]
    fn test_push_creates_bundle() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");

        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        store
            .overwrite_working_copy("# Push Test\n\nEdited.\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("edit"), true).unwrap();

        let bundle_path = dir.join("shared.verso");
        cmd_pack(
            dir.join("document.md"),
            Some(bundle_path.clone()),
            false,
            AssetsMode::All,
            true,
        )
        .unwrap();
        assert!(bundle_path.exists());

        // Verify it's a valid bundle by unpacking into a new dir
        let unpack_dir = tmp_dir();
        let dest_bundle = unpack_dir.join("document.verso");
        fs::copy(&bundle_path, &dest_bundle).unwrap();
        cmd_unpack(dest_bundle, false, true).unwrap();
        let unpacked_store = Store::open_for_file(&unpack_dir.join("document.md")).unwrap();
        let content = unpacked_store.read_working_copy().unwrap();
        assert!(content.contains("Edited."));

        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&unpack_dir).unwrap();
    }

    /// Another program edits the file while `verso commit` runs: the
    /// commit records what it read, the edit stays, and the next commit
    /// records it on top.
    #[test]
    fn test_commit_keeps_outside_edit_made_meanwhile() {
        // Canonical text, and text the commit would have rewritten.
        for read in ["# T\n\none\n\nmine\n", "# T\r\n\r\none\r\n\r\nmine\r\n"] {
            let dir = setup_doc("# T\n\none\n");
            let doc = dir.join("document.md");
            let store = Store::open_for_file(&doc).unwrap();
            fs::write(&doc, read).unwrap();
            let outside = format!("{read}\nfrom outside\n");

            let _edit = outside_edit::before_next_write(&outside);
            cmd_commit(doc.clone(), Some("mine"), true).unwrap();
            assert_eq!(fs::read_to_string(&doc).unwrap(), outside);
            let head_text = || {
                let head = store.read_head().unwrap().unwrap();
                let rev = store.read_revision(&head).unwrap();
                String::from_utf8(store.read_object(&rev.content_hash).unwrap()).unwrap()
            };
            assert_eq!(head_text(), "# T\n\none\n\nmine\n");

            cmd_commit(doc.clone(), Some("next"), true).unwrap();
            assert_eq!(head_text(), "# T\n\none\n\nmine\n\nfrom outside\n");

            fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// The file is deleted while `verso commit` runs: it stays deleted, the
    /// revision is recorded, and the note doesn't claim text is kept there.
    #[test]
    fn test_commit_of_file_deleted_meanwhile() {
        let dir = setup_doc("one\n");
        let doc = dir.join("document.md");
        let store = Store::open_for_file(&doc).unwrap();
        let head = store.read_head().unwrap();
        fs::write(&doc, "two\n").unwrap();
        assert!(changed_meanwhile_note(&doc, "the commit").contains("kept there"));

        let _edit = outside_edit::before_each_write(|store| {
            let _ = fs::remove_file(store.working_copy_path());
        });
        cmd_commit(doc.clone(), Some("two"), true).unwrap();
        assert!(!doc.exists());
        assert_ne!(store.read_head().unwrap(), head);
        let note = changed_meanwhile_note(&doc, "the commit");
        assert!(note.contains("gone") && !note.contains("kept"), "{note}");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn test_commit_does_not_rewrite_canonical_file() {
        use std::os::unix::fs::MetadataExt;

        let dir = setup_doc("one\n");
        let doc = dir.join("document.md");
        fs::write(&doc, "one\n\ntwo\n").unwrap();
        let before = fs::metadata(&doc).unwrap();
        cmd_commit(doc.clone(), Some("two"), true).unwrap();
        let after = fs::metadata(&doc).unwrap();
        assert_eq!(before.ino(), after.ino(), "the file was replaced");
        assert_eq!(before.modified().unwrap(), after.modified().unwrap());

        // Text that isn't canonical still gets rewritten.
        fs::write(&doc, "one\r\n\r\nthree\r\n").unwrap();
        cmd_commit(doc.clone(), Some("three"), true).unwrap();
        assert_eq!(fs::read_to_string(&doc).unwrap(), "one\n\nthree\n");

        fs::remove_dir_all(&dir).unwrap();
    }

    /// `verso new` on a file that is edited meanwhile keeps the edit.
    #[test]
    fn test_new_keeps_outside_edit_made_meanwhile() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        let doc = dir.join("document.md");
        fs::write(&doc, "one\r\n").unwrap();
        let _edit = outside_edit::before_next_write("one\n\noutside\n");
        cmd_new(&doc, true).unwrap();
        assert_eq!(fs::read_to_string(&doc).unwrap(), "one\n\noutside\n");
        let store = Store::open_for_file(&doc).unwrap();
        assert!(store.read_head().unwrap().is_some());

        fs::remove_dir_all(&dir).unwrap();
    }

    /// Applying a suggestion over a file edited meanwhile is refused, and the
    /// suggestion stays pending.
    #[test]
    fn test_suggest_apply_refuses_outside_edit_made_meanwhile() {
        let dir = setup_doc("one\n\ntwo\n");
        let doc = dir.join("document.md");
        let store = Store::open_for_file(&doc).unwrap();
        let head = store.read_head().unwrap();
        suggest_line(doc.clone(), 1, "ONE", true).unwrap();
        let id = find_suggestion(&store)["id"].as_str().unwrap().to_string();

        let outside = "one\n\ntwo\n\noutside\n";
        let _edit = outside_edit::before_next_write(outside);
        let err = cmd_suggest_apply(doc.clone(), &id, true, true).unwrap_err();
        assert!(is_working_copy_changed(&err), "{err:#}");
        assert_eq!(fs::read_to_string(&doc).unwrap(), outside);
        assert_eq!(store.read_head().unwrap(), head);
        assert_eq!(find_suggestion(&store)["status"], "pending");

        // Run again, it applies to the newer text.
        cmd_suggest_apply(doc.clone(), &id, true, true).unwrap();
        assert_eq!(fs::read_to_string(&doc).unwrap(), "ONE\n\ntwo\n\noutside\n");

        fs::remove_dir_all(&dir).unwrap();
    }

    /// Two copies of a document: B, unpacked from A's first revision, and a
    /// bundle holding A's later "from A" revision.
    fn bundle_ahead_of_copy() -> (PathBuf, PathBuf, PathBuf) {
        let dir_a = setup_doc("one\n\ntwo\n\nthree\n");
        let dir_b = tmp_dir();
        let doc_a = dir_a.join("document.md");
        let bundle = dir_a.join("shared.verso");
        cmd_pack(
            doc_a.clone(),
            Some(bundle.clone()),
            false,
            AssetsMode::All,
            true,
        )
        .unwrap();
        fs::copy(&bundle, dir_b.join("document.verso")).unwrap();
        cmd_unpack(dir_b.join("document.verso"), false, true).unwrap();
        fs::write(&doc_a, "one from A\n\ntwo\n\nthree\n").unwrap();
        cmd_commit(doc_a.clone(), Some("from A"), true).unwrap();
        fs::remove_file(&bundle).unwrap();
        cmd_pack(doc_a, Some(bundle.clone()), false, AssetsMode::All, true).unwrap();
        (dir_a, dir_b, bundle)
    }

    /// Pulling (fast-forward, then a merge) and merging refuse a file edited
    /// meanwhile, leaving it and HEAD alone; the next commit keeps the edit.
    #[test]
    fn test_pull_and_merge_refuse_outside_edit_made_meanwhile() {
        for diverged in [false, true] {
            let (dir_a, dir_b, bundle) = bundle_ahead_of_copy();
            let doc = dir_b.join("document.md");
            let store = Store::open_for_file(&doc).unwrap();
            if diverged {
                fs::write(&doc, "one\n\ntwo\n\nthree from B\n").unwrap();
                cmd_commit(doc.clone(), Some("from B"), true).unwrap();
            }
            let head = store.read_head().unwrap();
            let outside = format!("{}\noutside\n", fs::read_to_string(&doc).unwrap());
            let pull = || {
                cmd_merge(
                    doc.clone(),
                    MergeSource::Copy(bundle.clone()),
                    MergeOptions::default(),
                    true,
                )
            };

            let edit = outside_edit::before_next_write(&outside);
            let err = pull().unwrap_err();
            assert!(is_working_copy_changed(&err), "{err:#}");
            assert_eq!(fs::read_to_string(&doc).unwrap(), outside);
            assert_eq!(store.read_head().unwrap(), head);
            drop(edit);

            // Uncommitted now, so pulling again refuses until it is committed.
            assert!(pull().unwrap_err().to_string().contains("uncommitted"));
            assert_eq!(fs::read_to_string(&doc).unwrap(), outside);
            cmd_commit(doc.clone(), Some("outside"), true).unwrap();

            let head = store.read_head().unwrap();
            let newer = format!("{outside}\nnewer\n");
            let edit = outside_edit::before_next_write(&newer);
            let other = Store::open_for_file(&dir_a.join("document.md"))
                .unwrap()
                .read_head()
                .unwrap()
                .unwrap();
            let err = cmd_merge(
                doc.clone(),
                MergeSource::Revision(other),
                MergeOptions::default(),
                true,
            )
            .unwrap_err();
            assert!(is_working_copy_changed(&err), "{err:#}");
            assert_eq!(fs::read_to_string(&doc).unwrap(), newer);
            assert_eq!(store.read_head().unwrap(), head);
            drop(edit);

            cmd_commit(doc.clone(), Some("newer"), true).unwrap();
            pull().unwrap();
            let text = fs::read_to_string(&doc).unwrap();
            for part in ["one from A", "outside", "newer"] {
                assert!(text.contains(part), "{part} missing: {text}");
            }

            fs::remove_dir_all(&dir_a).unwrap();
            fs::remove_dir_all(&dir_b).unwrap();
        }
    }

    #[test]
    fn test_pull_fast_forward() {
        let dir_a = tmp_dir();
        let dir_b = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");

        // Create doc A with initial content
        init_in_dir(&dir_a);
        let bundle_path = dir_a.join("shared.verso");

        // Push A's initial state, unpack into B
        cmd_pack(
            dir_a.join("document.md"),
            Some(bundle_path.clone()),
            false,
            AssetsMode::All,
            true,
        )
        .unwrap();
        // Unpack into dir_b
        let dest_bundle = dir_b.join("document.verso");
        fs::copy(&bundle_path, &dest_bundle).unwrap();
        cmd_unpack(dest_bundle, false, true).unwrap();

        // A makes a new commit
        let store_a = Store::open_for_file(&dir_a.join("document.md")).unwrap();
        store_a
            .overwrite_working_copy("# Doc\n\nNew content from A.\n")
            .unwrap();
        cmd_commit(dir_a.join("document.md"), Some("A edit"), true).unwrap();

        // Push A again
        let _ = fs::remove_file(&bundle_path);
        cmd_pack(
            dir_a.join("document.md"),
            Some(bundle_path.clone()),
            false,
            AssetsMode::All,
            true,
        )
        .unwrap();

        // Pull into B — should fast-forward
        cmd_merge(
            dir_b.join("document.md"),
            MergeSource::Copy(bundle_path),
            MergeOptions::default(),
            true,
        )
        .unwrap();

        let store_b = Store::open_for_file(&dir_b.join("document.md")).unwrap();
        let content_b = store_b.read_working_copy().unwrap();
        assert!(content_b.contains("New content from A."));

        // Heads should match
        let head_a = store_a.read_head().unwrap().unwrap();
        let head_b = store_b.read_head().unwrap().unwrap();
        assert_eq!(head_a, head_b);

        fs::remove_dir_all(&dir_a).unwrap();
        fs::remove_dir_all(&dir_b).unwrap();
    }

    #[test]
    fn test_merge_bundle_fast_forward_reanchors_local_suggestion() {
        // B suggests on rev 1, then fast-forwards to A's rev 2, which
        // only appends text after the anchor. The suggestion must move to
        // rev 2 so `suggest apply` passes the `anchor.rev == HEAD` check.
        let dir_a = tmp_dir();
        let dir_b = tmp_dir();
        init_in_dir(&dir_a);
        let doc_a = dir_a.join("document.md");
        let doc_b = dir_b.join("document.md");
        let store_a = Store::open_for_file(&doc_a).unwrap();
        store_a
            .overwrite_working_copy("# Title\n\nOld line.\n")
            .unwrap();
        cmd_commit(doc_a.clone(), Some("rev 1"), true).unwrap();

        let bundle_path = dir_a.join("shared.verso");
        cmd_pack(
            doc_a.clone(),
            Some(bundle_path.clone()),
            false,
            AssetsMode::All,
            true,
        )
        .unwrap();
        let dest_bundle = dir_b.join("document.verso");
        fs::copy(&bundle_path, &dest_bundle).unwrap();
        cmd_unpack(dest_bundle, false, true).unwrap();

        let store_b = Store::open_for_file(&doc_b).unwrap();
        suggest_line(doc_b.clone(), 3, "New line.", true).unwrap();

        store_a
            .overwrite_working_copy("# Title\n\nOld line.\nExtra.\n")
            .unwrap();
        cmd_commit(doc_a.clone(), Some("rev 2"), true).unwrap();
        let rev_2 = store_a.read_head().unwrap().unwrap();
        let _ = fs::remove_file(&bundle_path);
        cmd_pack(
            doc_a,
            Some(bundle_path.clone()),
            false,
            AssetsMode::All,
            true,
        )
        .unwrap();

        cmd_merge(
            doc_b.clone(),
            MergeSource::Copy(bundle_path),
            MergeOptions::default(),
            true,
        )
        .unwrap();
        assert_eq!(store_b.read_head().unwrap().unwrap(), rev_2);
        let sug = find_suggestion(&store_b);
        assert_eq!(sug["anchor"]["rev"], rev_2.as_str());

        let id = sug["id"].as_str().unwrap().to_string();
        cmd_suggest_apply(doc_b, &id, false, true).unwrap();
        assert_eq!(
            store_b.read_working_copy().unwrap(),
            "# Title\n\nNew line.\nExtra.\n"
        );

        fs::remove_dir_all(&dir_a).unwrap();
        fs::remove_dir_all(&dir_b).unwrap();
    }

    #[test]
    fn test_merge_reanchors_to_each_revision() {
        // Two commits edit one side of the commented text each. They come to B in one
        // merge, and the comment stays attached as in A, where they were made (issue 151).
        let dir = tmp_dir();
        let (dir_a, dir_b) = (dir.join("a"), dir.join("b"));
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();
        init_in_dir(&dir_a);
        let (doc_a, doc_b) = (dir_a.join("document.md"), dir_b.join("document.md"));
        let store_a = Store::open_for_file(&doc_a).unwrap();
        let commit = |text: &str| {
            store_a.overwrite_working_copy(text).unwrap();
            cmd_commit(doc_a.clone(), Some("edit"), true).unwrap();
        };
        let pack = |name: &str| {
            let bundle = dir.join(name);
            cmd_pack(
                doc_a.clone(),
                Some(bundle.clone()),
                false,
                AssetsMode::All,
                true,
            )
            .unwrap();
            bundle
        };
        let merge = |bundle: PathBuf| {
            let source = MergeSource::Copy(bundle);
            cmd_merge(doc_b.clone(), source, MergeOptions::default(), true).unwrap();
        };
        let quote = || AnchorTarget::Quote {
            text: "20".to_string(),
            occurrence: None,
        };
        let comment = |body: &str| {
            cmd_comment_add(doc_a.clone(), body, Some(quote()), None, None, None, true).unwrap();
        };

        commit("The cost is 20 dollars now.\n");
        comment("before");
        fs::copy(pack("1.verso"), dir_b.join("document.verso")).unwrap();
        cmd_unpack(dir_b.join("document.verso"), false, true).unwrap();
        let store_b = Store::open_for_file(&doc_b).unwrap();

        commit("The cost was 20 dollars now.\n");
        // This one comes along, and is for a revision in the middle.
        comment("on the way");
        commit("The cost was 20 euros now.\n");
        commit("A price was 20 euros now.\n");
        let bundle = pack("2.verso");
        merge(bundle.clone());
        assert_eq!(store_b.read_head().unwrap(), store_a.read_head().unwrap());
        let comments = store_b.read_comments().unwrap();
        assert_eq!(comments.len(), 2);
        for comment in &comments {
            assert_eq!(comment["anchor_state"], "attached", "{comment}");
        }
        assert_eq!(comments, store_a.read_comments().unwrap());

        // Nothing is written if nothing is new.
        let log = || fs::read(store_b.verso_dir().join("comments.jsonl")).unwrap();
        let before = log();
        merge(bundle);
        assert_eq!(log(), before);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comments_for_older_revisions_are_reanchored_to_each_since() {
        let dir = setup_doc("The cost is 20 dollars now.\n");
        let doc = dir.join("document.md");
        let store = Store::open_for_file(&doc).unwrap();
        let commit = |text: &str| {
            store.overwrite_working_copy(text).unwrap();
            cmd_commit(doc.clone(), Some("edit"), true).unwrap();
        };
        let record = |id: &str, state: &str| {
            let first = store.read_head().unwrap().unwrap();
            serde_json::json!({
                "id": id, "type": "comment", "thread_id": id, "parent_comment_id": null,
                "contributor": "c0c0c0c0c0c0c0c0", "body": "note", "status": "active",
                "created_at": "2026-01-01T00:00:00Z", "last_modified": "2026-01-01T00:00:00Z",
                "anchor": { "rev": first, "start": 12, "end": 14, "exact": "20",
                            "prefix": "The cost is ", "suffix": " dollars now." },
                "anchor_state": state,
            })
        };
        let (left, stale) = (
            record("1111111111111111", "attached"),
            record("2222222222222222", "stale"),
        );
        let states = || -> Vec<serde_json::Value> {
            let comments = store.read_comments().unwrap();
            comments.iter().map(|c| c["anchor_state"].clone()).collect()
        };

        // A pull that can't move HEAD leaves what came with it for later.
        commit("The cost was 20 dollars now.\n");
        append_merged_annotations(&store, &[left]).unwrap();
        commit("The cost was 20 euros now.\n");
        assert_eq!(states(), ["attached"]);

        // One from a copy that only re-anchored to the last revision, with the same HEAD.
        append_merged_annotations(&store, &[stale]).unwrap();
        assert_eq!(store.read_unfollowed().unwrap().len(), 1);
        let head = store.read_head().unwrap().unwrap();
        let text = store.read_working_copy().unwrap();
        reanchor_comments(&store, Some(&head), (&head, &text), true).unwrap();
        assert_eq!(states(), ["attached", "attached"]);
        assert!(store.read_unfollowed().unwrap().is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_failed_merge_leaves_no_comment_stale() {
        // A comment comes as stale, from a copy that only re-anchored it to the last of its
        // revisions. The merge fails after storing it, so the next commit re-anchors it, or
        // the second merge, which succeeds.
        for is_commit_between in [true, false] {
            let dir_a = setup_doc("The cost is 20 dollars now.\n");
            let dir_b = tmp_dir();
            let (doc_a, doc_b) = (dir_a.join("document.md"), dir_b.join("document.md"));
            let bundle = dir_b.join("document.verso");
            cmd_pack(
                doc_a.clone(),
                Some(bundle.clone()),
                false,
                AssetsMode::All,
                true,
            )
            .unwrap();
            cmd_unpack(bundle, false, true).unwrap();
            let commit = |doc: &Path, text: &str| {
                let store = Store::open_for_file(doc).unwrap();
                store.overwrite_working_copy(text).unwrap();
                cmd_commit(doc.to_path_buf(), Some("edit"), true).unwrap();
                store
            };

            let first = Store::open_for_file(&doc_a).unwrap().read_head().unwrap();
            let store_a = commit(&doc_a, "The cost is 20 dollars now.\n\nTheirs.\n");
            let id = "1111111111111111";
            let stale = serde_json::json!({
                "id": id, "type": "comment", "thread_id": id, "parent_comment_id": null,
                "contributor": "c0c0c0c0c0c0c0c0", "body": "note", "status": "active",
                "created_at": "2026-01-01T00:00:00Z", "last_modified": "2026-01-01T00:00:00Z",
                "anchor": { "rev": first, "start": 12, "end": 14, "exact": "20",
                            "prefix": "The cost is ", "suffix": " dollars now." },
                "anchor_state": "stale",
            });
            store_a.append_comment(&to_storage_json(&stale)).unwrap();

            commit(&doc_b, "The cost was 20 dollars now.\n");
            let store_b = commit(&doc_b, "The cost was 20 euros now.\n");
            let mine = "The cost was 20 euros now.\n\nMine.\n";
            let merge = || {
                let source = MergeSource::Copy(dir_a.clone());
                cmd_merge(doc_b.clone(), source, MergeOptions::default(), true)
            };
            let edit = outside_edit::before_next_write(mine);
            let err = merge().unwrap_err();
            assert!(is_working_copy_changed(&err), "{err:#}");
            drop(edit);
            assert_eq!(store_b.read_comments().unwrap().len(), 1);
            let is_attached = || {
                let comments = store_b.read_comments().unwrap();
                assert_eq!(comments[0]["anchor_state"], "attached", "{comments:?}");
            };

            if is_commit_between {
                commit(&doc_b, mine);
                is_attached();
            } else {
                store_b
                    .overwrite_working_copy("The cost was 20 euros now.\n")
                    .unwrap();
            }
            merge().unwrap();
            let merged = store_b.read_working_copy().unwrap();
            assert!(merged.contains("Theirs."), "{merged}");
            assert_eq!(merged.contains("Mine."), is_commit_between, "{merged}");
            is_attached();

            fs::remove_dir_all(&dir_a).unwrap();
            fs::remove_dir_all(&dir_b).unwrap();
        }
    }

    #[test]
    fn test_merge_bundle_local_ahead_reanchors_imported_suggestion() {
        // A suggests on rev 1 and bundles it. B is already on rev 2,
        // which only appends text after the anchor. HEAD does not move on
        // pull, but the imported suggestion must still advance to rev 2.
        let dir_a = tmp_dir();
        let dir_b = tmp_dir();
        init_in_dir(&dir_a);
        let doc_a = dir_a.join("document.md");
        let doc_b = dir_b.join("document.md");
        let store_a = Store::open_for_file(&doc_a).unwrap();
        store_a
            .overwrite_working_copy("# Title\n\nOld line.\n")
            .unwrap();
        cmd_commit(doc_a.clone(), Some("rev 1"), true).unwrap();

        let bundle_path = dir_a.join("shared.verso");
        cmd_pack(
            doc_a.clone(),
            Some(bundle_path.clone()),
            false,
            AssetsMode::All,
            true,
        )
        .unwrap();
        let dest_bundle = dir_b.join("document.verso");
        fs::copy(&bundle_path, &dest_bundle).unwrap();
        cmd_unpack(dest_bundle, false, true).unwrap();

        let store_b = Store::open_for_file(&doc_b).unwrap();
        store_b
            .overwrite_working_copy("# Title\n\nOld line.\nExtra.\n")
            .unwrap();
        cmd_commit(doc_b.clone(), Some("rev 2"), true).unwrap();
        let rev_2 = store_b.read_head().unwrap().unwrap();

        suggest_line(doc_a.clone(), 3, "New line.", true).unwrap();
        let _ = fs::remove_file(&bundle_path);
        cmd_pack(
            doc_a,
            Some(bundle_path.clone()),
            false,
            AssetsMode::All,
            true,
        )
        .unwrap();

        cmd_merge(
            doc_b.clone(),
            MergeSource::Copy(bundle_path),
            MergeOptions::default(),
            true,
        )
        .unwrap();
        assert_eq!(store_b.read_head().unwrap().unwrap(), rev_2);
        let sug = find_suggestion(&store_b);
        assert_eq!(sug["anchor"]["rev"], rev_2.as_str());

        let id = sug["id"].as_str().unwrap().to_string();
        cmd_suggest_apply(doc_b, &id, false, true).unwrap();
        assert_eq!(
            store_b.read_working_copy().unwrap(),
            "# Title\n\nNew line.\nExtra.\n"
        );

        fs::remove_dir_all(&dir_a).unwrap();
        fs::remove_dir_all(&dir_b).unwrap();
    }

    #[test]
    fn test_pull_idempotent() {
        let dir_a = tmp_dir();
        let dir_b = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");

        // Create and share doc
        init_in_dir(&dir_a);
        let bundle_path = dir_a.join("shared.verso");
        cmd_pack(
            dir_a.join("document.md"),
            Some(bundle_path.clone()),
            false,
            AssetsMode::All,
            true,
        )
        .unwrap();
        let dest_bundle = dir_b.join("document.verso");
        fs::copy(&bundle_path, &dest_bundle).unwrap();
        cmd_unpack(dest_bundle, false, true).unwrap();

        // Pull the same bundle again — should be a no-op
        cmd_merge(
            dir_b.join("document.md"),
            MergeSource::Copy(bundle_path.clone()),
            MergeOptions::default(),
            true,
        )
        .unwrap();

        let store_a = Store::open_for_file(&dir_a.join("document.md")).unwrap();
        let store_b = Store::open_for_file(&dir_b.join("document.md")).unwrap();
        assert_eq!(
            store_a.read_head().unwrap().unwrap(),
            store_b.read_head().unwrap().unwrap()
        );

        fs::remove_dir_all(&dir_a).unwrap();
        fs::remove_dir_all(&dir_b).unwrap();
    }

    #[test]
    fn test_pull_diverged_clean_merge() {
        let dir_a = tmp_dir();
        let dir_b = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");

        // Create a base doc and share it
        init_in_dir(&dir_a);
        let store_a = Store::open_for_file(&dir_a.join("document.md")).unwrap();
        store_a
            .overwrite_working_copy("The quick brown fox jumped over the lazy dog\n")
            .unwrap();
        cmd_commit(dir_a.join("document.md"), Some("base"), true).unwrap();

        let bundle_path = dir_a.join("shared.verso");
        cmd_pack(
            dir_a.join("document.md"),
            Some(bundle_path.clone()),
            false,
            AssetsMode::All,
            true,
        )
        .unwrap();
        let dest_bundle = dir_b.join("document.verso");
        fs::copy(&bundle_path, &dest_bundle).unwrap();
        cmd_unpack(dest_bundle, false, true).unwrap();

        // A edits: fox -> cat
        store_a
            .overwrite_working_copy("The quick brown cat jumped over the lazy dog\n")
            .unwrap();
        cmd_commit(dir_a.join("document.md"), Some("fox to cat"), true).unwrap();

        // B edits: dog -> hog
        let store_b = Store::open_for_file(&dir_b.join("document.md")).unwrap();
        store_b
            .overwrite_working_copy("The quick brown fox jumped over the lazy hog\n")
            .unwrap();
        cmd_commit(dir_b.join("document.md"), Some("dog to hog"), true).unwrap();

        // Push A's changes
        let _ = fs::remove_file(&bundle_path);
        cmd_pack(
            dir_a.join("document.md"),
            Some(bundle_path.clone()),
            false,
            AssetsMode::All,
            true,
        )
        .unwrap();

        // Pull into B — should auto-merge cleanly
        cmd_merge(
            dir_b.join("document.md"),
            MergeSource::Copy(bundle_path),
            MergeOptions::default(),
            true,
        )
        .unwrap();

        let content_b = store_b.read_working_copy().unwrap();
        assert_eq!(content_b, "The quick brown cat jumped over the lazy hog\n");

        fs::remove_dir_all(&dir_a).unwrap();
        fs::remove_dir_all(&dir_b).unwrap();
    }

    #[test]
    fn test_pull_diverged_merge_carries_asset_list() {
        let dir_a = tmp_dir();
        let dir_b = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");

        init_in_dir(&dir_a);
        let store_a = Store::open_for_file(&dir_a.join("document.md")).unwrap();
        store_a.overwrite_working_copy("# Doc\n\nshared\n").unwrap();
        cmd_commit(dir_a.join("document.md"), Some("base"), true).unwrap();

        let bundle_path = dir_a.join("shared.verso");
        cmd_pack(
            dir_a.join("document.md"),
            Some(bundle_path.clone()),
            false,
            AssetsMode::All,
            true,
        )
        .unwrap();
        let dest_bundle = dir_b.join("document.verso");
        fs::copy(&bundle_path, &dest_bundle).unwrap();
        cmd_unpack(dest_bundle, false, true).unwrap();

        // A adds an asset.
        fs::create_dir_all(dir_a.join("assets")).unwrap();
        fs::write(dir_a.join("assets/a.png"), b"AAA").unwrap();
        store_a
            .overwrite_working_copy("# Doc\n\nshared\n\n![a](assets/a.png)\n")
            .unwrap();
        cmd_commit(dir_a.join("document.md"), Some("A adds asset"), true).unwrap();

        // B adds a different asset.
        let store_b = Store::open_for_file(&dir_b.join("document.md")).unwrap();
        fs::create_dir_all(dir_b.join("assets")).unwrap();
        fs::write(dir_b.join("assets/b.png"), b"BBB").unwrap();
        store_b
            .overwrite_working_copy("# Doc\n\nshared\n\n![b](assets/b.png)\n")
            .unwrap();
        cmd_commit(dir_b.join("document.md"), Some("B adds asset"), true).unwrap();

        // Pack A and merge it into B.
        let _ = fs::remove_file(&bundle_path);
        cmd_pack(
            dir_a.join("document.md"),
            Some(bundle_path.clone()),
            false,
            AssetsMode::All,
            true,
        )
        .unwrap();
        cmd_merge(
            dir_b.join("document.md"),
            MergeSource::Copy(bundle_path),
            MergeOptions::default(),
            true,
        )
        .unwrap();

        let merged_head = store_b.read_head().unwrap().unwrap();
        let merged_rev = store_b.read_revision(&merged_head).unwrap();
        let mut paths: Vec<&str> = merged_rev.assets.iter().map(|a| a.path.as_str()).collect();
        paths.sort();
        assert_eq!(
            paths,
            vec!["assets/a.png", "assets/b.png"],
            "the merge revision must not drop assets from either side"
        );

        fs::remove_dir_all(&dir_a).unwrap();
        fs::remove_dir_all(&dir_b).unwrap();
    }

    #[test]
    fn test_pull_merges_comments() {
        let dir_a = tmp_dir();
        let dir_b = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");

        // Create and share doc
        init_in_dir(&dir_a);
        let bundle_path = dir_a.join("shared.verso");
        cmd_pack(
            dir_a.join("document.md"),
            Some(bundle_path.clone()),
            false,
            AssetsMode::All,
            true,
        )
        .unwrap();
        let dest_bundle = dir_b.join("document.verso");
        fs::copy(&bundle_path, &dest_bundle).unwrap();
        cmd_unpack(dest_bundle, false, true).unwrap();

        // A adds a comment
        let store_a = Store::open_for_file(&dir_a.join("document.md")).unwrap();
        store_a
            .append_comment(r#"{"id":"remote01","type":"comment","status":"active","body":"From A","last_modified":"2026-01-02T00:00:00Z"}"#)
            .unwrap();

        // B adds a different comment
        let store_b = Store::open_for_file(&dir_b.join("document.md")).unwrap();
        store_b
            .append_comment(r#"{"id":"local01","type":"comment","status":"active","body":"From B","last_modified":"2026-01-01T00:00:00Z"}"#)
            .unwrap();

        // Push A and pull into B
        let _ = fs::remove_file(&bundle_path);
        cmd_pack(
            dir_a.join("document.md"),
            Some(bundle_path.clone()),
            false,
            AssetsMode::All,
            true,
        )
        .unwrap();
        cmd_merge(
            dir_b.join("document.md"),
            MergeSource::Copy(bundle_path),
            MergeOptions::default(),
            true,
        )
        .unwrap();

        // B should now have both comments
        let comments = store_b.read_comments().unwrap();
        let ids: Vec<_> = comments.iter().filter_map(|c| c["id"].as_str()).collect();
        assert!(ids.contains(&"local01"), "should have local comment");
        assert!(ids.contains(&"remote01"), "should have remote comment");

        fs::remove_dir_all(&dir_a).unwrap();
        fs::remove_dir_all(&dir_b).unwrap();
    }

    #[test]
    fn test_pull_comment_last_record_wins() {
        let dir_a = tmp_dir();
        let dir_b = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");

        // Create and share doc
        init_in_dir(&dir_a);
        let bundle_path = dir_a.join("shared.verso");
        cmd_pack(
            dir_a.join("document.md"),
            Some(bundle_path.clone()),
            false,
            AssetsMode::All,
            true,
        )
        .unwrap();
        let dest_bundle = dir_b.join("document.verso");
        fs::copy(&bundle_path, &dest_bundle).unwrap();
        cmd_unpack(dest_bundle, false, true).unwrap();

        // Both A and B have the same comment ID, but A's is newer
        let store_a = Store::open_for_file(&dir_a.join("document.md")).unwrap();
        store_a
            .append_comment(r#"{"id":"shared01","type":"comment","status":"resolved","body":"Updated","last_modified":"2026-01-03T00:00:00Z"}"#)
            .unwrap();

        let store_b = Store::open_for_file(&dir_b.join("document.md")).unwrap();
        store_b
            .append_comment(r#"{"id":"shared01","type":"comment","status":"active","body":"Original","last_modified":"2026-01-01T00:00:00Z"}"#)
            .unwrap();

        // Push A and pull into B
        let _ = fs::remove_file(&bundle_path);
        cmd_pack(
            dir_a.join("document.md"),
            Some(bundle_path.clone()),
            false,
            AssetsMode::All,
            true,
        )
        .unwrap();
        cmd_merge(
            dir_b.join("document.md"),
            MergeSource::Copy(bundle_path),
            MergeOptions::default(),
            true,
        )
        .unwrap();

        // The mutable fields should come from the remote (newer) version;
        // `body` is immutable, so the local one stays.
        let comments = store_b.read_comments().unwrap();
        let shared = comments.iter().find(|c| c["id"] == "shared01").unwrap();
        assert_eq!(shared["status"], "resolved");
        assert_eq!(shared["body"], "Original");

        fs::remove_dir_all(&dir_a).unwrap();
        fs::remove_dir_all(&dir_b).unwrap();
    }

    #[test]
    fn test_pull_missing_bundle() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        init_in_dir(&dir);

        let result = cmd_merge(
            dir.join("document.md"),
            MergeSource::Copy(PathBuf::from("/nonexistent/bundle.verso")),
            MergeOptions::default(),
            true,
        );
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("no bundle or directory"));
        fs::remove_dir_all(&dir).unwrap();
    }

    // -- classify_annotations tests (exercises production classification) -----

    /// A past sentinel that precedes any test-created timestamp.
    const BEFORE_ALL: &str = "2000-01-01T00:00:00Z";
    /// A future sentinel for the right bound.
    const AFTER_ALL: &str = "9999-12-31T23:59:59Z";

    #[test]
    fn test_classify_new_comment() {
        let dir = tmp_dir();
        init_doc(&dir);
        cmd_comment_add(
            dir.join("document.md"),
            "New feedback",
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let all_objs = store.read_comments().unwrap();
        let diff = classify_annotations(&all_objs, BEFORE_ALL, AFTER_ALL);
        assert_eq!(diff.new_comments.len(), 1);
        assert_eq!(all_objs[diff.new_comments[0]]["body"], "New feedback");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_classify_resolved_comment() {
        let dir = tmp_dir();
        init_doc(&dir);
        cmd_comment_add(
            dir.join("document.md"),
            "Fix this",
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let comments = store.read_comments().unwrap();
        let comment_id = comments[0]["id"].as_str().unwrap().to_string();
        cmd_comment_resolve(dir.join("document.md"), &comment_id, true).unwrap();

        let all_objs = store.read_comments().unwrap();
        let diff = classify_annotations(&all_objs, BEFORE_ALL, AFTER_ALL);
        assert_eq!(diff.resolved_comments.len(), 1);
        // Should NOT also appear as new (double-counting prevention)
        assert!(diff.new_comments.is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_classify_new_suggestion() {
        let dir = setup_doc("# Title\n\nFirst line.\nSecond line.\n");
        suggest_line(dir.join("document.md"), 3, "Better first line.", true).unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let all_objs = store.read_comments().unwrap();
        let diff = classify_annotations(&all_objs, BEFORE_ALL, AFTER_ALL);
        assert_eq!(diff.new_suggestions.len(), 1);
        assert_eq!(
            all_objs[diff.new_suggestions[0]]["replacement"],
            "Better first line."
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_classify_applied_suggestion() {
        let dir = setup_doc("# Title\n\nFirst line.\nSecond line.\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        suggest_line(dir.join("document.md"), 3, "Better first line.", true).unwrap();
        let sug = find_suggestion(&store);
        let sug_id = sug["id"].as_str().unwrap().to_string();
        cmd_suggest_apply(dir.join("document.md"), &sug_id, true, true).unwrap();

        let all_objs = store.read_comments().unwrap();
        let diff = classify_annotations(&all_objs, BEFORE_ALL, AFTER_ALL);
        assert_eq!(diff.applied_suggestions.len(), 1);
        assert!(diff.new_suggestions.is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_classify_rejected_suggestion() {
        let dir = setup_doc("# Title\n\nFirst line.\nSecond line.\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        suggest_line(dir.join("document.md"), 3, "Better first line.", true).unwrap();
        let sug = find_suggestion(&store);
        let sug_id = sug["id"].as_str().unwrap().to_string();
        cmd_suggest_reject(dir.join("document.md"), &sug_id, None, true).unwrap();

        let all_objs = store.read_comments().unwrap();
        let diff = classify_annotations(&all_objs, BEFORE_ALL, AFTER_ALL);
        assert_eq!(diff.rejected_suggestions.len(), 1);
        assert!(diff.new_suggestions.is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_classify_excludes_items_before_window() {
        let dir = tmp_dir();
        init_doc(&dir);
        cmd_comment_add(
            dir.join("document.md"),
            "Old comment",
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let all_objs = store.read_comments().unwrap();
        // Use a future left bound — nothing should match
        let diff = classify_annotations(&all_objs, AFTER_ALL, AFTER_ALL);
        assert!(diff.is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_diff_no_annotations_when_empty() {
        let dir = tmp_dir();
        init_doc(&dir);

        // No comments or suggestions added — diff should not crash
        let result = cmd_diff(dir.join("document.md"), None, None);
        assert!(result.is_ok());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_diff_annotations_end_to_end() {
        let dir = tmp_dir();
        init_doc(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        // Get initial HEAD
        let head1 = store.read_head().unwrap().unwrap();

        // Add a comment
        cmd_comment_add(
            dir.join("document.md"),
            "Please review",
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap();

        // Make a change and commit
        store
            .overwrite_working_copy("# Test Doc\n\nNew content.\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("add content"), true).unwrap();
        let head2 = store.read_head().unwrap().unwrap();

        // Running diff between head1 and head2 should succeed
        let result = cmd_diff(
            dir.join("document.md"),
            Some(head1[..8].to_string()),
            Some(head2[..8].to_string()),
        );
        assert!(result.is_ok());

        fs::remove_dir_all(&dir).unwrap();
    }

    // -- Asset log/diff indicator tests (§23.4) ------------------------------

    fn asset(path: &str, hash: &str, size: u64) -> objects::AssetEntry {
        objects::AssetEntry {
            path: path.to_string(),
            hash: hash.to_string(),
            size,
        }
    }

    #[test]
    fn test_diff_asset_lists_added_removed_modified() {
        let old = vec![
            asset("assets/diagram.png", "aaaa", 100),
            asset("assets/photo.jpg", "bbbb", 102400),
        ];
        let new = vec![
            asset("assets/diagram-v2.png", "cccc", 25702),
            asset("assets/photo.jpg", "dddd", 104858),
        ];

        let changes = diff_asset_lists(&old, &new);
        assert_eq!(
            changes,
            vec![
                AssetChange::Added {
                    path: "assets/diagram-v2.png".to_string(),
                    size: 25702,
                },
                AssetChange::Removed {
                    path: "assets/diagram.png".to_string(),
                },
                AssetChange::Modified {
                    path: "assets/photo.jpg".to_string(),
                    old_size: 102400,
                    new_size: 104858,
                },
            ]
        );
    }

    #[test]
    fn test_diff_asset_lists_unchanged_is_empty() {
        let assets = vec![asset("assets/photo.jpg", "bbbb", 102400)];
        assert!(diff_asset_lists(&assets, &assets).is_empty());
    }

    #[test]
    fn test_diff_asset_lists_same_path_same_hash_different_size_no_change() {
        // Same path and hash but a different recorded size never happens in
        // practice (hash determines size), but the diff is keyed on hash so
        // it should still report unchanged rather than "modified".
        let old = vec![asset("assets/photo.jpg", "bbbb", 102400)];
        let new = vec![asset("assets/photo.jpg", "bbbb", 999)];
        assert!(diff_asset_lists(&old, &new).is_empty());
    }

    #[test]
    fn test_format_kb() {
        assert_eq!(format_kb(0), "0.0 KB");
        assert_eq!(format_kb(102400), "100.0 KB");
        assert_eq!(format_kb(25702), "25.1 KB");
    }

    #[test]
    fn test_format_asset_diff_block_empty_when_no_changes() {
        assert_eq!(format_asset_diff_block(&[]), "");
    }

    #[test]
    fn test_format_asset_diff_block_groups_by_category() {
        let old = vec![
            asset("assets/diagram.png", "aaaa", 100),
            asset("assets/photo.jpg", "bbbb", 102400),
        ];
        let new = vec![
            asset("assets/diagram-v2.png", "cccc", 25702),
            asset("assets/photo.jpg", "dddd", 104858),
        ];
        let changes = diff_asset_lists(&old, &new);

        assert_eq!(
            format_asset_diff_block(&changes),
            "Assets:\n\
             \x20 added:    assets/diagram-v2.png (25.1 KB)\n\
             \x20 removed:  assets/diagram.png\n\
             \x20 modified: assets/photo.jpg (100.0 KB → 102.4 KB)\n\
             \n"
        );
    }

    #[test]
    fn test_asset_log_line_no_changes_returns_none() {
        let dir = tmp_dir();
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let head = store.read_head().unwrap().unwrap();
        let rev = store.read_revision(&head).unwrap();

        assert_eq!(asset_log_line(&store, &rev), None);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_asset_log_line_degrades_when_parent_unreadable() {
        // A parent can be legitimately absent locally under partial sync
        // (§23.5's `recent:<N>`); `verso log` already tolerates this for the
        // parent's own history via `LogEntry::Unreadable`, so this line must
        // degrade the same way rather than aborting the whole `log` command.
        let dir = tmp_dir();
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        let missing_parent = "a".repeat(64);
        let child_content_hash = "9".repeat(64);
        let child_id = Revision::compute_id(
            std::slice::from_ref(&missing_parent),
            "verso <verso@example.com>",
            None,
            &child_content_hash,
            &[],
        );
        let child = Revision {
            rev_id: child_id,
            parents: vec![missing_parent.clone()],
            contributor: "verso <verso@example.com>".to_string(),
            message: None,
            content_hash: child_content_hash,
            assets: vec![],
            created_at: "2026-01-01T00:00:00Z".to_string(),
            session: None,
        };

        let line = asset_log_line(&store, &child).unwrap();
        assert_eq!(
            line,
            format!(
                "Assets: (unable to diff — parent {} not available locally)",
                abbreviate(&missing_parent)
            )
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_asset_log_line_reports_error_text_for_corrupt_parent() {
        // A NotFound parent is the expected partial-sync case; a parent that
        // exists but fails to parse is a real diagnostic and must not be
        // folded into the same "not available locally" message.
        let dir = tmp_dir();
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        let corrupt_parent = "c".repeat(64);
        let object_path = store.verso_dir().join("objects").join(&corrupt_parent);
        fs::write(&object_path, b"").unwrap();

        let child_content_hash = "9".repeat(64);
        let child_id = Revision::compute_id(
            std::slice::from_ref(&corrupt_parent),
            "verso <verso@example.com>",
            None,
            &child_content_hash,
            &[],
        );
        let child = Revision {
            rev_id: child_id,
            parents: vec![corrupt_parent.clone()],
            contributor: "verso <verso@example.com>".to_string(),
            message: None,
            content_hash: child_content_hash,
            assets: vec![],
            created_at: "2026-01-01T00:00:00Z".to_string(),
            session: None,
        };

        let line = asset_log_line(&store, &child).unwrap();
        assert!(
            line.starts_with(&format!(
                "Assets: (unable to diff — parent {} unreadable: ",
                abbreviate(&corrupt_parent)
            )),
            "{}",
            line
        );
        assert!(line.contains("truncated"), "{}", line);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_asset_log_line_degrades_when_merge_first_parent_unreadable() {
        // Same degradation as the single-parent case above, but for a merge
        // revision (parents.len() > 1) — the `Err(_)` arm in `asset_log_line`
        // is taken before the merge-specific "vs parent" formatting, so a
        // merge whose first parent (post §4.1.1 sort) is unreadable must
        // degrade the same way rather than panicking or misformatting.
        let dir = tmp_dir();
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        let missing_parent_a = "a".repeat(64);
        let missing_parent_b = "b".repeat(64);
        let mut merge_parents = vec![missing_parent_a.clone(), missing_parent_b.clone()];
        merge_parents.sort();
        let first_parent = merge_parents[0].clone();

        let merge_content_hash = "9".repeat(64);
        let merge_id = Revision::compute_id(
            &merge_parents,
            "verso-merge",
            Some("auto-merge"),
            &merge_content_hash,
            &[],
        );
        let merge = Revision {
            rev_id: merge_id,
            parents: merge_parents,
            contributor: "verso-merge".to_string(),
            message: Some("auto-merge".to_string()),
            content_hash: merge_content_hash,
            assets: vec![],
            created_at: "2026-01-01T00:00:00Z".to_string(),
            session: None,
        };

        let line = asset_log_line(&store, &merge).unwrap();
        assert_eq!(
            line,
            format!(
                "Assets: (unable to diff — parent {} not available locally)",
                abbreviate(&first_parent)
            )
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_asset_log_line_root_revision_reports_all_as_added() {
        let dir = tmp_dir();
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        let root = Revision {
            rev_id: "root".to_string(),
            parents: vec![],
            contributor: "verso <verso@example.com>".to_string(),
            message: None,
            content_hash: "x".repeat(64),
            assets: vec![asset("assets/a.png", &"a1".repeat(32), 1024)],
            created_at: "2026-01-01T00:00:00Z".to_string(),
            session: None,
        };

        let line = asset_log_line(&store, &root).unwrap();
        assert_eq!(line, "Assets: +assets/a.png (1.0 KB)");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_asset_log_line_merge_notes_diffed_parent() {
        let dir = tmp_dir();
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        // Each candidate parent has its own asset, so whichever one §4.1.1's
        // lexicographic sort picks as "first", the merge's diff against it is
        // non-empty and identifiable — no need to assume which parent that is.
        let x_assets = vec![asset("assets/x.png", &"a1".repeat(32), 1024)];
        let x_content_hash = "1".repeat(64);
        let x_id = Revision::compute_id(
            &[],
            "verso <verso@example.com>",
            None,
            &x_content_hash,
            &x_assets,
        );
        let parent_x = Revision {
            rev_id: x_id,
            parents: vec![],
            contributor: "verso <verso@example.com>".to_string(),
            message: None,
            content_hash: x_content_hash,
            assets: x_assets,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            session: None,
        };
        let y_assets = vec![asset("assets/y.png", &"b2".repeat(32), 2048)];
        let y_content_hash = "2".repeat(64);
        let y_id = Revision::compute_id(
            &[],
            "verso <verso@example.com>",
            None,
            &y_content_hash,
            &y_assets,
        );
        let parent_y = Revision {
            rev_id: y_id,
            parents: vec![],
            contributor: "verso <verso@example.com>".to_string(),
            message: None,
            content_hash: y_content_hash,
            assets: y_assets,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            session: None,
        };
        store.store_revision(&parent_x).unwrap();
        store.store_revision(&parent_y).unwrap();

        let mut merge_parents = vec![parent_x.rev_id.clone(), parent_y.rev_id.clone()];
        merge_parents.sort();
        let expected_first_parent = merge_parents[0].clone();
        let expected_diffed_asset = if expected_first_parent == parent_x.rev_id {
            "assets/x.png"
        } else {
            "assets/y.png"
        };
        let merge_content_hash = "3".repeat(64);
        let merge_id = Revision::compute_id(
            &merge_parents,
            "verso-merge",
            Some("auto-merge"),
            &merge_content_hash,
            &[],
        );
        let merge = Revision {
            rev_id: merge_id,
            parents: merge_parents,
            contributor: "verso-merge".to_string(),
            message: Some("auto-merge".to_string()),
            content_hash: merge_content_hash,
            assets: vec![],
            created_at: "2026-01-01T00:00:00Z".to_string(),
            session: None,
        };

        let line = asset_log_line(&store, &merge).unwrap();
        assert_eq!(
            line,
            format!(
                "Assets (vs parent {}): -{}",
                abbreviate(&expected_first_parent),
                expected_diffed_asset
            )
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_diff_reports_asset_only_change_with_no_text_hunks() {
        let dir = tmp_dir();
        init_doc(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();

        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        fs::create_dir_all(dir.join("assets")).unwrap();
        fs::write(dir.join("assets/pic.png"), b"\x89PNG\r\n\x1a\nFAKE").unwrap();
        store
            .overwrite_working_copy("# Test Doc\n\n![a picture](assets/pic.png)\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("add asset"), true).unwrap();

        // Now change only the image bytes; text (and content_hash) stays put.
        fs::write(dir.join("assets/pic.png"), b"\x89PNG\r\n\x1a\nFAKE-CHANGED").unwrap();
        cmd_commit(dir.join("document.md"), Some("swap image"), true).unwrap();

        let head = store.read_head().unwrap().unwrap();
        let head_rev = store.read_revision(&head).unwrap();
        let parent_rev = store.read_revision(&head_rev.parents[0]).unwrap();
        assert_eq!(head_rev.content_hash, parent_rev.content_hash);

        let line = asset_log_line(&store, &head_rev).unwrap();
        assert!(line.starts_with("Assets: ~assets/pic.png"), "{}", line);

        // `cmd_diff` prints the same block `format_asset_diff_block` builds,
        // so drive it directly to assert on the exact text it would emit —
        // an "Assets:" block with the modified entry, and (since content_hash
        // is unchanged above) no text hunks.
        let changes = diff_asset_lists(&parent_rev.assets, &head_rev.assets);
        let block = format_asset_diff_block(&changes);
        assert!(block.starts_with("Assets:\n"), "{}", block);
        assert!(block.contains("modified: assets/pic.png"), "{}", block);
        assert!(!block.contains("added:"), "{}", block);
        assert!(!block.contains("removed:"), "{}", block);

        let result = cmd_diff(
            dir.join("document.md"),
            Some(head_rev.parents[0].clone()),
            Some(head),
        );
        assert!(result.is_ok());

        fs::remove_dir_all(&dir).unwrap();
    }

    // -- Re-anchoring tests -------------------------------------------------

    #[test]
    fn test_reanchor_on_commit() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");

        // Create doc with some content
        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        store
            .overwrite_working_copy("# My Doc\n\nHello world\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("add content"), true).unwrap();

        // Add a line-anchored comment on "Hello world" (line 3)
        cmd_comment_add(
            dir.join("document.md"),
            "nice greeting",
            Some(AnchorTarget::Line(3)),
            None,
            None,
            None,
            true,
        )
        .unwrap();

        // Verify comment was added with anchor
        let comments = store.read_comments().unwrap();
        let comment = comments.iter().find(|c| c["type"] == "comment").unwrap();
        let anchor = comment.get("anchor").unwrap();
        assert!(!anchor.is_null());
        assert_eq!(anchor["exact"], "Hello world");
        let old_rev = anchor["rev"].as_str().unwrap().to_string();

        // Now edit the document (insert a line before the anchored text)
        store
            .overwrite_working_copy("# My Doc\n\nNew line here\n\nHello world\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("insert line"), true).unwrap();

        // Check that the comment was re-anchored to the new revision
        let comments = store.read_comments().unwrap();
        let comment = comments
            .iter()
            .rfind(|c| c["type"] == "comment") // last-record-wins gives us the updated version
            .unwrap();
        let anchor = comment.get("anchor").unwrap();
        assert!(!anchor.is_null());
        assert_eq!(anchor["exact"], "Hello world");
        // anchor.rev should be the new HEAD, not the old one
        let new_rev = anchor["rev"].as_str().unwrap();
        assert_ne!(new_rev, old_rev);
        // anchor_state should be attached
        assert_eq!(
            comment.get("anchor_state").and_then(|v| v.as_str()),
            Some("attached")
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_format_comment_location_with_anchor() {
        let obj: serde_json::Value = serde_json::json!({
            "anchor": {
                "exact": "some text here",
                "rev": "abc",
                "start": 0,
                "end": 14,
                "prefix": "",
                "suffix": ""
            }
        });
        let loc = format_comment_location(&obj);
        assert_eq!(loc, " | \"some text here\"");
    }

    #[test]
    fn test_format_comment_location_document_level() {
        let obj: serde_json::Value = serde_json::json!({
            "anchor": null
        });
        let loc = format_comment_location(&obj);
        assert_eq!(loc, " | (document-level)");
    }

    #[test]
    fn test_format_comment_location_reply() {
        let obj: serde_json::Value = serde_json::json!({
            "anchor": null,
            "thread_id": "2c696344abcdef01",
            "parent_comment_id": "2c696344abcdef01"
        });
        let loc = format_comment_location(&obj);
        assert_eq!(loc, " | (reply to 2c696344)");
    }

    #[test]
    fn test_format_comment_location_document_level_with_null_parent() {
        let obj: serde_json::Value = serde_json::json!({
            "anchor": null,
            "parent_comment_id": null
        });
        let loc = format_comment_location(&obj);
        assert_eq!(loc, " | (document-level)");
    }

    #[test]
    fn test_format_comment_location_truncates_long_text() {
        let long_text = "a".repeat(60);
        let obj: serde_json::Value = serde_json::json!({
            "anchor": {
                "exact": long_text,
                "rev": "abc",
                "start": 0,
                "end": 60,
                "prefix": "",
                "suffix": ""
            }
        });
        let loc = format_comment_location(&obj);
        let expected_preview: String = long_text.chars().take(40).collect();
        assert_eq!(loc, format!(" | \"{}\"", expected_preview));
    }

    // -- timestamp normalization tests --

    #[test]
    fn test_normalize_timestamp_second_precision() {
        assert_eq!(
            normalize_timestamp("2026-03-09T14:00:00Z"),
            "2026-03-09T14:00:00.000Z"
        );
    }

    #[test]
    fn test_normalize_timestamp_millisecond_precision_passthrough() {
        assert_eq!(
            normalize_timestamp("2026-03-09T14:00:00.123Z"),
            "2026-03-09T14:00:00.123Z"
        );
    }

    #[test]
    fn test_normalize_timestamp_upper_second_precision() {
        assert_eq!(
            normalize_timestamp_upper("2026-03-09T14:00:00Z"),
            "2026-03-09T14:00:00.999Z"
        );
    }

    #[test]
    fn test_normalize_timestamp_upper_millisecond_passthrough() {
        assert_eq!(
            normalize_timestamp_upper("2026-03-09T14:00:00.500Z"),
            "2026-03-09T14:00:00.500Z"
        );
    }

    #[test]
    fn test_normalize_timestamp_ordering() {
        // A millisecond timestamp in the same second must be >= the .000 lower bound
        // and <= the .999 upper bound
        let lower = normalize_timestamp("2026-03-09T14:00:00Z");
        let upper = normalize_timestamp_upper("2026-03-09T14:00:00Z");
        let mid = normalize_timestamp("2026-03-09T14:00:00.500Z");

        assert!(mid >= lower, "{} should be >= {}", mid, lower);
        assert!(mid <= upper, "{} should be <= {}", mid, upper);
    }

    #[test]
    fn test_reanchor_orphaned_on_commit() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");

        init_in_dir(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        store
            .overwrite_working_copy("# My Doc\n\nHello world\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("add content"), true).unwrap();

        // Add a comment on "Hello world"
        cmd_comment_add(
            dir.join("document.md"),
            "will be orphaned",
            Some(AnchorTarget::Line(3)),
            None,
            None,
            None,
            true,
        )
        .unwrap();

        // Remove the anchored text entirely
        store
            .overwrite_working_copy("# My Doc\n\nCompletely different text\n")
            .unwrap();
        cmd_commit(dir.join("document.md"), Some("remove text"), false).unwrap();

        // The comment should now be orphaned
        let comments = store.read_comments().unwrap();
        let comment = comments
            .iter()
            .rfind(|c| c["type"] == "comment" && c["body"] == "will be orphaned")
            .unwrap();
        assert_eq!(
            comment.get("anchor_state").and_then(|v| v.as_str()),
            Some("orphaned")
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_contributor_display_from_store() {
        let dir = tmp_dir();
        init_doc(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        store
            .append_contributor(&Contributor {
                id: "abc123".to_string(),
                name: "Alice".to_string(),
                email: "alice@example.com".to_string(),
                agent: None,
            })
            .unwrap();
        // Store lookup takes priority over inline fallback
        let display = format_contributor_display_with_fallback(
            &store,
            "abc123",
            Some("Bob"),
            Some("bob@example.com"),
        );
        assert_eq!(display, "Alice <alice@example.com>");

        // Store contributor with empty email (anonymous) shows name only
        store
            .append_contributor(&Contributor {
                id: "anon1".to_string(),
                name: "Anonymous".to_string(),
                email: "".to_string(),
                agent: None,
            })
            .unwrap();
        let display = format_contributor_display_with_fallback(&store, "anon1", None, None);
        assert_eq!(display, "Anonymous");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_contributor_display_inline_fallback() {
        let dir = tmp_dir();
        init_doc(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        // No contributor in store — should fall back to inline fields
        let display = format_contributor_display_with_fallback(
            &store,
            "unknown123",
            Some("Charlie"),
            Some("charlie@example.com"),
        );
        assert_eq!(display, "Charlie <charlie@example.com>");

        // Name only, no email
        let display =
            format_contributor_display_with_fallback(&store, "unknown123", Some("Charlie"), None);
        assert_eq!(display, "Charlie");

        // Empty strings treated as absent
        let display = format_contributor_display_with_fallback(
            &store,
            "unknown123",
            Some("Charlie"),
            Some(""),
        );
        assert_eq!(display, "Charlie");

        // No inline fields — raw ID
        let display = format_contributor_display_with_fallback(&store, "unknown123", None, None);
        assert_eq!(display, "unknown123");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_contributor_display_verso_merge() {
        let dir = tmp_dir();
        init_doc(&dir);
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let display =
            format_contributor_display_with_fallback(&store, "verso-merge", Some("X"), Some("x@y"));
        assert_eq!(display, "verso-merge (auto)");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_comment_stores_contributor_name() {
        let dir = tmp_dir();
        init_doc(&dir);
        cmd_comment_add(
            dir.join("document.md"),
            "Test comment",
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap();
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let comments = store.read_comments().unwrap();
        let comment = &comments[0];
        // New comments should have contributor_name and contributor_email fields
        assert!(comment
            .get("contributor_name")
            .and_then(|v| v.as_str())
            .is_some());
        assert!(comment
            .get("contributor_email")
            .and_then(|v| v.as_str())
            .is_some());
        fs::remove_dir_all(&dir).unwrap();
    }

    // ----- parse_verso_url tests -----

    #[test]
    fn test_parse_verso_url_basic() {
        let (server, doc_id, slug) =
            parse_verso_url("https://vso.pub/d/abc123xyz456/my-doc").unwrap();
        assert_eq!(server, "https://vso.pub");
        assert_eq!(doc_id, "abc123xyz456");
        assert_eq!(slug.as_deref(), Some("my-doc"));
    }

    #[test]
    fn test_parse_verso_url_no_slug() {
        let (server, doc_id, slug) = parse_verso_url("https://vso.pub/d/abc123xyz456").unwrap();
        assert_eq!(server, "https://vso.pub");
        assert_eq!(doc_id, "abc123xyz456");
        assert!(slug.is_none());
    }

    #[test]
    fn test_parse_verso_url_http_with_port() {
        let (server, doc_id, slug) =
            parse_verso_url("http://localhost:3773/d/testDocId12/notes").unwrap();
        assert_eq!(server, "http://localhost:3773");
        assert_eq!(doc_id, "testDocId12");
        assert_eq!(slug.as_deref(), Some("notes"));
    }

    #[test]
    fn test_parse_verso_url_slug_with_md_extension() {
        let (server, doc_id, slug) =
            parse_verso_url("https://vso.pub/d/abc123xyz456/my-doc.md").unwrap();
        assert_eq!(server, "https://vso.pub");
        assert_eq!(doc_id, "abc123xyz456");
        assert_eq!(slug.as_deref(), Some("my-doc.md"));
    }

    #[test]
    fn test_parse_verso_url_base_with_path() {
        let (server, doc_id, slug) = parse_verso_url("https://host/base/d/abc/my-doc").unwrap();
        assert_eq!(server, "https://host/base");
        assert_eq!(doc_id, "abc");
        assert_eq!(slug.as_deref(), Some("my-doc"));
        let (server, doc_id, slug) = parse_verso_url("https://host/a/b/d/abc/").unwrap();
        assert_eq!(server, "https://host/a/b");
        assert_eq!(doc_id, "abc");
        assert_eq!(slug, None);
    }

    #[test]
    fn test_parse_verso_url_base_ending_in_d() {
        let (server, doc_id, slug) = parse_verso_url("https://host/base/d/d/abc123").unwrap();
        assert_eq!(server, "https://host/base/d");
        assert_eq!(doc_id, "abc123");
        assert_eq!(slug, None);
        let (server, doc_id, slug) = parse_verso_url("https://host/d/d/abc123/doc").unwrap();
        assert_eq!(server, "https://host/d");
        assert_eq!(doc_id, "abc123");
        assert_eq!(slug.as_deref(), Some("doc"));
    }

    #[test]
    fn test_parse_verso_url_rejects_missing_doc_id() {
        for bad in ["https://host/d/", "https://host/d//x"] {
            let err = parse_verso_url(bad).unwrap_err().to_string();
            assert!(err.contains("missing doc_id"), "{}: {}", bad, err);
        }
        let err = parse_verso_url("https://host/d/abc/x/y")
            .unwrap_err()
            .to_string();
        assert!(err.contains("nothing after the slug"), "{}", err);
    }

    #[test]
    fn test_parse_verso_url_checks_doc_id_characters() {
        let (_, doc_id, _) = parse_verso_url("https://host/d/aZ09_-/doc").unwrap();
        assert_eq!(doc_id, "aZ09_-");
        for bad in ["a.b", "..", "a%2Fb", "a b", "a~b", "a:b", "\u{e9}t\u{e9}"] {
            for url in [
                format!("https://host/d/{bad}"),
                format!("https://host/d/{bad}/doc"),
            ] {
                let err = parse_verso_url(&url).unwrap_err().to_string();
                assert!(err.contains("invalid document ID"), "{}: {}", url, err);
            }
        }
    }

    #[test]
    fn test_parse_verso_url_rejects_non_url() {
        assert!(parse_verso_url("ftp://vso.pub/d/abc123/doc").is_err());
        assert!(parse_verso_url("not-a-url").is_err());
    }

    #[test]
    fn test_parse_verso_url_rejects_missing_d_segment() {
        assert!(parse_verso_url("https://vso.pub/abc123/doc").is_err());
    }

    #[test]
    fn test_parse_verso_url_strips_query_and_fragment() {
        // Query string after doc_id
        let (_, doc_id, slug) =
            parse_verso_url("https://vso.pub/d/abc123xyz456?ref=share").unwrap();
        assert_eq!(doc_id, "abc123xyz456");
        assert!(slug.is_none());

        // Fragment after slug
        let (_, doc_id2, slug2) =
            parse_verso_url("https://vso.pub/d/abc123xyz456/my-doc#section").unwrap();
        assert_eq!(doc_id2, "abc123xyz456");
        assert_eq!(slug2.as_deref(), Some("my-doc"));
    }

    #[test]
    fn test_sanitize_slug_basic() {
        assert_eq!(sanitize_slug("my-doc").unwrap(), "my-doc");
        assert_eq!(sanitize_slug("my-doc.md").unwrap(), "my-doc");
        assert_eq!(sanitize_slug("notes").unwrap(), "notes");
    }

    #[test]
    fn test_sanitize_slug_rejects_traversal() {
        assert!(sanitize_slug("../evil").is_err());
        assert!(sanitize_slug("/etc/passwd").is_err());
        assert!(sanitize_slug(".hidden").is_err());
        assert!(sanitize_slug("").is_err());
    }

    #[test]
    fn test_server_url_from_arg_strips_path() {
        assert_eq!(
            server_url_from_arg("https://vso.pub/d/abc123/my-doc").unwrap(),
            "https://vso.pub"
        );
        assert_eq!(
            server_url_from_arg("https://vso.pub").unwrap(),
            "https://vso.pub"
        );
        assert_eq!(
            server_url_from_arg("http://localhost:3773/d/abc123").unwrap(),
            "http://localhost:3773"
        );
        // Query string and fragment with no path component
        assert_eq!(
            server_url_from_arg("https://vso.pub?ref=share").unwrap(),
            "https://vso.pub"
        );
        assert_eq!(
            server_url_from_arg("https://vso.pub#section").unwrap(),
            "https://vso.pub"
        );
    }

    #[test]
    fn test_url_without_userinfo() {
        for (url, shown) in [
            ("https://me:pw@host:8443/base/", "https://host:8443/base"),
            (" http://token@HOST ", "http://host"),
            ("https://vso.pub", "https://vso.pub"),
            (r"https://evil\@vso.pub", "https://evil/@vso.pub"),
            ("https://evil\n/@vso.pub", "https://evil/@vso.pub"),
        ] {
            assert_eq!(url_without_userinfo(url).as_deref(), Some(shown), "{url:?}");
        }
        for url in ["", "vso.pub", "https://", "mailto:me@host"] {
            assert_eq!(url_without_userinfo(url), None, "{url:?}");
        }
    }

    #[test]
    fn test_only_unencrypted_requests_to_other_machines_are_exposed() {
        for url in [
            "http://host/graphql",
            "http://192.168.1.2:3000",
            "http://localhost.example",
            "http://localhost@host",
            "http://[2001:db8::1]",
            "http://0.0.0.0.example",
        ] {
            assert!(is_exposed(url), "{url}");
        }
        for url in [
            "https://host",
            "http://localhost:3000",
            "http://a.localhost",
            "http://127.0.0.1:1/graphql",
            "http://127.1.2.3",
            "http://[::1]:1",
            "http://[::ffff:127.0.0.1]",
            "not a url",
        ] {
            assert!(!is_exposed(url), "{url}");
        }
    }

    #[test]
    fn test_misleading_urls_are_rejected() {
        for (url, what) in [
            (r"https://evil\@vso.pub", "a backslash"),
            ("https://evil\t/@vso.pub", "a control character"),
            ("https://vso\n.pub", "a control character"),
        ] {
            let errors = [
                validate_server_url(url, "--server").unwrap_err(),
                parse_verso_url(&format!("{url}/d/abc")).unwrap_err(),
            ];
            for err in errors {
                let err = err.to_string();
                assert!(err.contains(what), "{url:?}: {err}");
                assert!(!err.contains(char::is_control), "{err:?}");
            }
        }
    }

    #[test]
    fn test_validate_server_url() {
        for good in [
            "https://vso.pub",
            "https://host/base",
            "http://localhost:3773/",
        ] {
            validate_server_url(good, "--server").unwrap();
        }
        for (bad, what) in [
            ("https://host?tenant=x", "a query string"),
            ("https://host/base?", "a query string"),
            ("https://host#frag", "a fragment"),
            ("https://host?x=1#f", "a query string and a fragment"),
        ] {
            let err = validate_server_url(bad, "VERSO_SERVER")
                .unwrap_err()
                .to_string();
            assert!(err.contains(what), "{}: {}", bad, err);
            assert!(err.contains("VERSO_SERVER"), "{}: {}", bad, err);
            assert!(err.contains("https://vso.pub"), "{}: {}", bad, err);
            assert!(err.contains("https://host/base"), "{}: {}", bad, err);
        }
    }

    #[test]
    fn test_share_server_override() {
        let s = |v: &str| Some(v.to_string());
        assert_eq!(share_server_override(None, None).unwrap(), None);
        assert_eq!(
            share_server_override(s("https://vso.pub/d/abc/slug"), None).unwrap(),
            Some(("https://vso.pub".to_string(), ServerSource::Positional))
        );
        assert_eq!(
            share_server_override(None, s("https://host/base")).unwrap(),
            Some(("https://host/base".to_string(), ServerSource::Flag))
        );
        let err = share_server_override(s("https://a"), s("https://b"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("cannot specify both"), "{}", err);

        let err = share_server_override(s("https://vso.pub/d/abc/slug?ref=x"), None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("the URL argument"), "{}", err);
        assert!(err.contains("pasted a share link"), "{}", err);

        let err = share_server_override(None, s("https://host#f"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("--server"), "{}", err);
        assert!(!err.contains("pasted a share link"), "{}", err);
    }

    #[test]
    fn test_resolve_server_url_rejects_env_with_query() {
        let dir = setup_doc("# Hi\n");
        let file = dir.join("document.md");
        let store = Store::open_for_file(&file).unwrap();
        let err = resolve_server_url(
            &store,
            "origin",
            None,
            Some("https://host?tenant=x"),
            &|| Ok(UserConfig::default()),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("VERSO_SERVER"), "{}", err);

        // A stored remote written before validation existed is rejected too.
        write_remote(
            &store,
            "origin",
            &verso_core::store::RemoteConfig {
                url: "https://host?tenant=x".to_string(),
                doc_id: String::new(),
                ..Default::default()
            },
        )
        .unwrap();
        let err = resolve_server_url(&store, "origin", None, None, &|| Ok(UserConfig::default()))
            .unwrap_err()
            .to_string();
        assert!(err.contains("remote 'origin'"), "{}", err);
    }

    #[test]
    fn test_remote_add_rejects_query_and_fragment() {
        let dir = setup_doc("# Hi\n");
        let file = dir.join("document.md");
        for bad in ["https://host?tenant=x", "https://host#f"] {
            let err = cmd_remote_add(file.clone(), "origin", bad, None, true)
                .unwrap_err()
                .to_string();
            assert!(err.contains("plain base URL"), "{}: {}", bad, err);
        }
        let store = Store::open_for_file(&file).unwrap();
        assert!(store.read_config().unwrap().remotes.is_empty());
    }

    #[test]
    fn test_remote_add_splits_a_document_url() {
        for url in [
            "https://host/d/abc123/my-doc",
            "https://host/d/abc123",
            "https://host/d/abc123/",
        ] {
            let dir = setup_doc("# Hi\n");
            let file = dir.join("document.md");
            cmd_remote_add(file.clone(), "origin", url, None, true).unwrap();
            let store = Store::open_for_file(&file).unwrap();
            let remote = read_remote(&store, "origin").unwrap();
            assert_eq!(remote.url, "https://host", "{}", url);
            assert_eq!(remote.doc_id, "abc123", "{}", url);
        }
    }

    #[test]
    fn test_remote_add_document_url_on_a_path_base() {
        let dir = setup_doc("# Hi\n");
        let file = dir.join("document.md");
        cmd_remote_add(
            file.clone(),
            "origin",
            "https://host/base/d/abc/slug",
            None,
            true,
        )
        .unwrap();
        let store = Store::open_for_file(&file).unwrap();
        let remote = read_remote(&store, "origin").unwrap();
        assert_eq!(remote.url, "https://host/base");
        assert_eq!(remote.doc_id, "abc");
    }

    #[test]
    fn test_remote_add_rejects_broken_document_url_and_query() {
        let dir = setup_doc("# Hi\n");
        let file = dir.join("document.md");
        for bad in [
            "https://host/d/",
            "https://host/d//x",
            "https://host/d/abc?ref=share",
            "https://host/d/abc/doc?rev=0123456789abcdef",
            "https://host/d/abc#top",
        ] {
            assert!(
                cmd_remote_add(file.clone(), "origin", bad, None, true).is_err(),
                "{}",
                bad
            );
        }
        let err = cmd_remote_add(
            file.clone(),
            "origin",
            "https://host/d/abc?ref=x",
            None,
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("if you pasted a document link"), "{}", err);
        let err = cmd_remote_add(file.clone(), "origin", "https://host?x", None, true)
            .unwrap_err()
            .to_string();
        assert!(!err.contains("document link"), "{}", err);
        let store = Store::open_for_file(&file).unwrap();
        assert!(store.read_config().unwrap().remotes.is_empty());
    }

    #[test]
    fn test_remote_add_rejects_invalid_doc_id() {
        let dir = setup_doc("# Hi\n");
        let file = dir.join("document.md");
        for (url, flag) in [
            // Not kept as a server base URL either.
            ("https://host/d/a.b", None),
            ("https://host/d/a.b/doc", None),
            ("https://host/d/a.b", Some("a.b")),
            ("https://host", Some("a/b")),
            ("https://host/d/d", None),
            ("https://host", Some("d")),
            // Not the same as leaving the flag out.
            ("https://host", Some("")),
        ] {
            let err = cmd_remote_add(file.clone(), "origin", url, flag, true)
                .unwrap_err()
                .to_string();
            assert!(err.contains("invalid document ID"), "{}: {}", url, err);
        }
        let store = Store::open_for_file(&file).unwrap();
        assert!(store.read_config().unwrap().remotes.is_empty());
    }

    #[test]
    fn test_remote_add_keeps_base_url_containing_d_segment() {
        let dir = setup_doc("# Hi\n");
        let file = dir.join("document.md");
        cmd_remote_add(
            file.clone(),
            "work",
            "https://host/apps/d/team/api/v1",
            Some("abc123"),
            true,
        )
        .unwrap();
        let store = Store::open_for_file(&file).unwrap();
        let remote = read_remote(&store, "work").unwrap();
        assert_eq!(remote.url, "https://host/apps/d/team/api/v1");
        assert_eq!(remote.doc_id, "abc123");
    }

    #[cfg(unix)]
    #[test]
    fn test_display_doc_path_keeps_symlink_name() {
        // `demo.md -> document.md`, with the store under `demo`'s stem.
        let dir = setup_doc("# Hi\n");
        std::fs::rename(dir.join(".verso.document"), dir.join(".verso.demo")).unwrap();
        std::os::unix::fs::symlink(dir.join("document.md"), dir.join("demo.md")).unwrap();
        let store = Store::open_for_file(&dir.join("demo.md")).unwrap();
        let shown = display_doc_path(&store);
        assert!(shown.ends_with("/demo.md"), "{}", shown);
    }

    #[test]
    fn test_missing_doc_id_messages_redact_credentials() {
        let url = "https://user:secret@host/base";
        for msg in [
            push_missing_doc_id_message("doc.md", "work", url, false),
            pull_missing_doc_id_message("doc.md", "work", url, false),
        ] {
            assert!(!msg.contains("secret"), "{}", msg);
            assert!(msg.contains("https://host/base"), "{}", msg);
        }
    }

    #[test]
    fn test_remote_add_document_url_with_matching_doc_id_flag() {
        let dir = setup_doc("# Hi\n");
        let file = dir.join("document.md");
        cmd_remote_add(
            file.clone(),
            "work",
            "http://localhost:8080/d/abc123/x",
            Some("abc123"),
            true,
        )
        .unwrap();
        let store = Store::open_for_file(&file).unwrap();
        let remote = read_remote(&store, "work").unwrap();
        assert_eq!(remote.url, "http://localhost:8080");
        assert_eq!(remote.doc_id, "abc123");
    }

    #[test]
    fn test_remote_add_conflicting_doc_id_fails_without_writing() {
        let dir = setup_doc("# Hi\n");
        let file = dir.join("document.md");
        let err = cmd_remote_add(
            file.clone(),
            "origin",
            "https://host/d/abc123/my-doc",
            Some("other"),
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("--doc-id other"), "{}", err);
        assert!(err.contains("abc123"), "{}", err);
        let store = Store::open_for_file(&file).unwrap();
        assert!(store.read_config().unwrap().remotes.is_empty());
    }

    #[test]
    fn test_remote_add_base_url_keeps_doc_id_flag() {
        let dir = setup_doc("# Hi\n");
        let file = dir.join("document.md");
        cmd_remote_add(file.clone(), "a", "https://host", Some("abc123"), true).unwrap();
        cmd_remote_add(file.clone(), "b", "https://host/", None, true).unwrap();
        let store = Store::open_for_file(&file).unwrap();
        let a = read_remote(&store, "a").unwrap();
        assert_eq!(
            (a.url.as_str(), a.doc_id.as_str()),
            ("https://host", "abc123")
        );
        let b = read_remote(&store, "b").unwrap();
        assert_eq!((b.url.as_str(), b.doc_id.as_str()), ("https://host/", ""));
    }

    #[test]
    fn test_push_missing_doc_id_message() {
        assert_eq!(
            push_missing_doc_id_message("doc.md", "work", "https://host", false),
            "remote 'work' has no doc_id; run `verso share doc.md --remote=work` \
             to create the document on https://host"
        );
        assert_eq!(
            push_missing_doc_id_message("my doc.md", "origin", "https://host", false),
            "remote 'origin' has no doc_id; run `verso share 'my doc.md'` \
             to create the document on https://host"
        );
    }

    #[test]
    fn test_pull_missing_doc_id_message() {
        let msg = pull_missing_doc_id_message("doc.md", "work", "https://host", false);
        assert!(msg.starts_with("remote 'work' has no doc_id; "), "{}", msg);
        assert!(msg.contains("`verso remote doc.md remove work`"), "{}", msg);
        assert!(
            msg.contains("`verso remote doc.md add work <document-url>`"),
            "{}",
            msg
        );
        assert!(msg.contains("https://host/d/<id>"), "{}", msg);
        assert!(msg.contains("--doc-id <id>"), "{}", msg);
        // `share` is offered only for a document not yet on the server, and
        // after the attach advice.
        let share = msg.find("`verso share doc.md --remote=work`").unwrap();
        assert!(share > msg.find("remove work").unwrap(), "{}", msg);
        assert!(msg[..share].contains("isn't on the server yet"), "{}", msg);

        let msg = pull_missing_doc_id_message("doc.md", "-r", "https://host", false);
        assert!(
            msg.contains("`verso remote doc.md remove -- -r`"),
            "{}",
            msg
        );

        let msg = pull_missing_doc_id_message("it's.md", "work", "https://host", true);
        assert!(
            msg.contains("`verso remote 'it''s.md' remove work`"),
            "{}",
            msg
        );
        assert!(
            push_missing_doc_id_message("my doc.md", "work", "https://host", true)
                .contains("`verso share 'my doc.md' --remote=work`")
        );
    }

    #[tokio::test]
    async fn test_push_and_pull_without_doc_id_name_the_remote() {
        let dir = setup_doc("# Hi\n");
        let file = dir.join("document.md");
        cmd_remote_add(file.clone(), "work", "https://host", None, true).unwrap();
        let store = Store::open_for_file(&file).unwrap();

        let Err(err) = push_to_remote(&store, "work").await else {
            panic!("push without doc_id should fail");
        };
        assert!(err.downcast_ref::<MissingDocIdError>().is_some());
        let msg = err.to_string();
        assert!(msg.starts_with("remote 'work' has no doc_id"), "{}", msg);
        assert!(msg.contains("--remote=work"), "{}", msg);
        assert!(msg.contains("document.md"), "{}", msg);

        let Err(err) = pull_from_remote(&store, "work").await else {
            panic!("pull without doc_id should fail");
        };
        assert!(err.downcast_ref::<MissingDocIdError>().is_some());
        let msg = err.to_string();
        assert!(msg.starts_with("remote 'work' has no doc_id"), "{}", msg);
        assert!(msg.contains("remove work"), "{}", msg);
    }

    #[test]
    fn test_is_verso_url() {
        assert!(is_verso_url("https://vso.pub/d/abc123"));
        assert!(is_verso_url("http://localhost:3773/d/abc123"));
        assert!(!is_verso_url("origin"));
        assert!(!is_verso_url("my-remote"));
        assert!(!is_verso_url(""));
    }

    #[test]
    fn test_choose_local_path_in_home_no_collision() {
        let dir = tempfile::tempdir().unwrap();
        let result = choose_local_path_in_home(dir.path(), "my-doc", "docid12345");
        assert_eq!(result, dir.path().join("my-doc.md"));
    }

    #[test]
    fn test_choose_local_path_in_home_collision_different_doc() {
        let dir = tempfile::tempdir().unwrap();
        // Create a file that looks like an existing document with no verso store
        std::fs::write(dir.path().join("my-doc.md"), "# Existing doc\n").unwrap();
        let result = choose_local_path_in_home(dir.path(), "my-doc", "newdocid12");
        // Should use subdirectory since we can't confirm same doc_id
        assert_eq!(result, dir.path().join("my-doc-newdocid").join("my-doc.md"));
    }

    // ----- ensure_remote_for_doc tests -----
    // Use Store::init directly — these tests only exercise remote config
    // and don't need author identity or a HEAD revision.

    #[test]
    fn test_ensure_remote_for_doc_uses_origin_when_empty() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::init(dir.path(), "doc").unwrap();

        let name = ensure_remote_for_doc(&store, "https://vso.pub", "abcdef123456").unwrap();
        assert_eq!(name, "origin");
        let config = store.read_config().unwrap();
        assert_eq!(config.remotes["origin"].doc_id, "abcdef123456");
    }

    #[cfg(unix)]
    #[test]
    fn test_ensure_remote_for_doc_finds_a_known_remote_in_a_read_only_store() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::init(dir.path(), "doc").unwrap();
        ensure_remote_for_doc(&store, "https://vso.pub", "abcdef123456").unwrap();
        fs::remove_file(store.lock_path()).unwrap();
        let set_mode = |mode| {
            fs::set_permissions(store.verso_dir(), fs::Permissions::from_mode(mode)).unwrap()
        };
        set_mode(0o555);
        let name = ensure_remote_for_doc(&store, "https://vso.pub", "abcdef123456");
        set_mode(0o755);
        assert_eq!(name.unwrap(), "origin");
    }

    #[test]
    fn test_ensure_remote_for_doc_avoids_clobbering_origin() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::init(dir.path(), "doc").unwrap();
        // Pre-configure "origin" pointing at a different document.
        write_remote(
            &store,
            "origin",
            &verso_core::store::RemoteConfig {
                url: "https://vso.pub".to_string(),
                doc_id: "existingdoc1".to_string(),
                ..Default::default()
            },
        )
        .unwrap();

        let name = ensure_remote_for_doc(&store, "https://vso.pub", "newdocid1234").unwrap();
        // Should not overwrite "origin"; uses a derived name instead.
        assert_ne!(name, "origin");
        assert!(name.starts_with("remote-"));
        let config = store.read_config().unwrap();
        // "origin" still points at the original document.
        assert_eq!(config.remotes["origin"].doc_id, "existingdoc1");
        assert_eq!(config.remotes[&name].doc_id, "newdocid1234");
    }

    #[test]
    fn test_ensure_remote_for_doc_reuses_existing_remote_for_same_doc() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::init(dir.path(), "doc").unwrap();
        write_remote(
            &store,
            "upstream",
            &verso_core::store::RemoteConfig {
                url: "https://old.example.com".to_string(),
                doc_id: "samedocidXX12".to_string(),
                ..Default::default()
            },
        )
        .unwrap();

        let name =
            ensure_remote_for_doc(&store, "https://new.example.com", "samedocidXX12").unwrap();
        // Should reuse the existing remote name and update the URL.
        assert_eq!(name, "upstream");
        let config = store.read_config().unwrap();
        assert_eq!(config.remotes["upstream"].url, "https://new.example.com");
    }

    // ----- share_url tests -----

    #[test]
    fn test_share_url_formatting() {
        assert_eq!(
            share_url("https://example.com", "abc123", None),
            "https://example.com/d/abc123"
        );
        assert_eq!(
            share_url("https://example.com/", "abc123", None),
            "https://example.com/d/abc123"
        );
        assert_eq!(
            share_url("https://example.com", "abc123", Some("audit-report")),
            "https://example.com/d/abc123/audit-report"
        );
        assert_eq!(
            share_url("https://example.com/", "abc123", Some("audit-report")),
            "https://example.com/d/abc123/audit-report"
        );
        // Multi-dot filename: only final extension stripped, dots preserved
        assert_eq!(
            share_url("https://example.com", "abc123", Some("foo.bar")),
            "https://example.com/d/abc123/foo.bar"
        );
        // Filename with space: percent-encoded
        assert_eq!(
            share_url("https://example.com", "abc123", Some("my report")),
            "https://example.com/d/abc123/my%20report"
        );
        // Empty string falls back to bare URL
        assert_eq!(
            share_url("https://example.com", "abc123", Some("")),
            "https://example.com/d/abc123"
        );
    }

    /// Non-interactive share options with nothing explicit set.
    fn empty_user_config() -> Result<UserConfig> {
        Ok(UserConfig::default())
    }

    fn share_opts(server: Option<(String, ServerSource)>) -> ShareOpts<'static> {
        ShareOpts {
            server,
            user_config: &empty_user_config,
            remote_name: "origin",
            yes: false,
            owner_key: true,
            env_server: None,
            is_tty: false,
            quiet: true,
        }
    }

    #[test]
    fn test_same_server_url() {
        for (a, b) in [
            ("https://vso.pub", "https://vso.pub/"),
            ("https://vso.pub:443", "https://vso.pub"),
            ("https://VSO.pub", "https://vso.pub"),
            ("http://127.0.0.1:80/", "http://127.0.0.1"),
            ("https://host/base/", "https://host/base"),
        ] {
            assert!(same_server_url(a, b), "{} vs {}", a, b);
        }
        for (a, b) in [
            ("https://vso.pub", "http://vso.pub"),
            ("https://vso.pub", "https://vso.pub:8443"),
            ("https://host/a", "https://host/b"),
            ("https://host/base", "https://host"),
            ("http://127.0.0.1:3000", "http://127.0.0.1:3001"),
        ] {
            assert!(!same_server_url(a, b), "{} vs {}", a, b);
        }
    }

    #[test]
    fn test_validate_remote_name_rejects_urls() {
        for bad in [
            "http://localhost:3894",
            "https://vso.pub",
            "HTTP://X",
            "localhost:1234",
            "vso.pub/d/abc",
            "127.0.0.1:3894",
            "[::1]:3894",
            "example.com:8080",
            "vso.pub",
            "local.dev",
        ] {
            let err = validate_remote_name(bad, "--remote", REMOTE_FLAG_URL_HINT)
                .unwrap_err()
                .to_string();
            assert!(err.contains("--server <url>"), "{}: {}", bad, err);
            assert!(err.contains("origin"), "{}: {}", bad, err);
        }
        // Invalid but not URL-like: no URL hint.
        for bad in ["", "my remote", "a@b"] {
            let err = validate_remote_name(bad, "--remote", REMOTE_FLAG_URL_HINT)
                .unwrap_err()
                .to_string();
            assert!(err.contains("invalid remote name"), "{:?}: {}", bad, err);
            assert!(!err.contains("URL"), "{:?}: {}", bad, err);
        }
        for good in ["origin", "staging", "my-remote_2", "Prod"] {
            validate_remote_name(good, "--remote", REMOTE_FLAG_URL_HINT).unwrap();
        }
    }

    fn user_config(toml_src: &str) -> UserConfig {
        toml::from_str(toml_src).unwrap()
    }

    fn resolved(url: &str, source: ServerSource, name: Option<&str>) -> ResolvedServer {
        ResolvedServer {
            url: url.to_string(),
            source,
            name: name.map(str::to_string),
        }
    }

    #[test]
    fn test_resolve_server_url_order() {
        let dir = setup_doc("# Hi\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let none = UserConfig::default();
        let user = user_config(
            "default_server = \"http://user-default\"\n[servers]\nlocal = \"http://local\"\n",
        );

        // Built-in default when nothing is configured.
        let r = resolve_server_url(&store, "origin", None, None, &|| Ok(none.clone())).unwrap();
        assert_eq!(r, resolved(DEFAULT_SERVER_URL, ServerSource::Default, None));
        let r =
            resolve_server_url(&store, "origin", None, Some("  "), &|| Ok(none.clone())).unwrap();
        assert_eq!(
            r.source,
            ServerSource::Default,
            "blank VERSO_SERVER is ignored"
        );

        // User config default_server beats the built-in default.
        let r = resolve_server_url(&store, "origin", None, None, &|| Ok(user.clone())).unwrap();
        assert_eq!(
            r,
            resolved("http://user-default", ServerSource::UserDefault, None)
        );
        let blank = user_config("default_server = \" \"\n");
        let r = resolve_server_url(&store, "origin", None, None, &|| Ok(blank.clone())).unwrap();
        assert_eq!(
            r.source,
            ServerSource::Default,
            "blank default_server is ignored"
        );

        // VERSO_SERVER beats default_server, and may be a name.
        let r = resolve_server_url(&store, "origin", None, Some(" http://env "), &|| {
            Ok(user.clone())
        })
        .unwrap();
        assert_eq!(r, resolved("http://env", ServerSource::Env, None));
        let r = resolve_server_url(&store, "origin", None, Some("local"), &|| Ok(user.clone()))
            .unwrap();
        assert_eq!(
            r,
            resolved("http://local", ServerSource::Env, Some("local"))
        );

        // Document remote beats VERSO_SERVER.
        write_remote(
            &store,
            "origin",
            &verso_core::store::RemoteConfig {
                url: "http://remote".to_string(),
                doc_id: String::new(),
                ..Default::default()
            },
        )
        .unwrap();
        let r = resolve_server_url(&store, "origin", None, Some("http://env"), &|| {
            Ok(user.clone())
        })
        .unwrap();
        assert_eq!(
            r,
            resolved(
                "http://remote",
                ServerSource::Remote("origin".to_string()),
                None
            )
        );

        // An explicit override beats everything.
        let flag = resolved("http://flag", ServerSource::Flag, None);
        let r = resolve_server_url(
            &store,
            "origin",
            Some(flag.clone()),
            Some("http://env"),
            &|| Ok(user.clone()),
        )
        .unwrap();
        assert_eq!(r, flag);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_named_server_with_query_or_fragment_is_rejected() {
        let dir = setup_doc("# Hi\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let user = user_config(
            "default_server = \"q\"\n[servers]\nq = \"http://host?x=1\"\nf = \"http://host#a\"\n",
        );
        let err = resolve_server_url(&store, "origin", None, None, &|| Ok(user.clone()))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("server 'q' in ~/.verso/config.toml"),
            "{}",
            err
        );
        assert!(err.contains("a query string"), "{}", err);
        let err = resolve_server_url(&store, "origin", None, Some("f"), &|| Ok(user.clone()))
            .unwrap_err()
            .to_string();
        assert!(err.contains("a fragment"), "{}", err);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_default_server_may_name_a_server() {
        let dir = setup_doc("# Hi\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let user = user_config("default_server = \"local\"\n[servers]\nlocal = \"http://local\"\n");
        let r = resolve_server_url(&store, "origin", None, None, &|| Ok(user.clone())).unwrap();
        assert_eq!(
            r,
            resolved("http://local", ServerSource::UserDefault, Some("local"))
        );

        let bad = user_config("default_server = \"nope\"\n");
        let err = resolve_server_url(&store, "origin", None, None, &|| Ok(bad.clone()))
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown server 'nope'"), "{}", err);
        assert!(err.contains("default_server"), "{}", err);

        let bad = user_config("[servers]\nx = \"y\"\n");
        let err = resolve_server_url(&store, "origin", None, Some("nope"), &|| Ok(bad.clone()))
            .unwrap_err()
            .to_string();
        assert!(err.contains("VERSO_SERVER"), "{}", err);
        assert!(
            err.contains("servers defined in ~/.verso/config.toml: x"),
            "{}",
            err
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_user_config_resolve_server() {
        let user =
            user_config("[servers]\nlocal = \"http://localhost:3894\"\nbad = \"localhost:1\"\n");
        assert_eq!(
            user.resolve_server("local").unwrap(),
            (
                "http://localhost:3894".to_string(),
                Some("local".to_string())
            )
        );
        // A value with a scheme is a URL, even if it matches nothing.
        assert_eq!(
            user.resolve_server("http://other:1").unwrap(),
            ("http://other:1".to_string(), None)
        );
        // Unknown names are errors, never a fallback.
        let err = user.resolve_server("staging").unwrap_err().to_string();
        assert!(err.contains("unknown server 'staging'"), "{}", err);
        assert!(err.contains("bad, local"), "{}", err);
        let err = UserConfig::default()
            .resolve_server("localhost:3894")
            .unwrap_err()
            .to_string();
        assert!(err.contains("no servers are defined"), "{}", err);
        // Only http(s) URLs are accepted.
        let err = user.resolve_server("ftp://x").unwrap_err().to_string();
        assert!(err.contains("http:// or https://"), "{}", err);
        // Entries must be http(s) URLs.
        let err = user.resolve_server("bad").unwrap_err().to_string();
        assert!(
            err.contains("must be an http:// or https:// URL"),
            "{}",
            err
        );
    }

    #[test]
    fn test_load_user_config_from() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // Missing file: empty config.
        let cfg = load_user_config_from(&path).unwrap();
        assert!(cfg.default_server.is_none() && cfg.servers.is_empty() && cfg.author.is_none());

        fs::write(
            &path,
            "default_server = \"local\"\n\n[servers]\nlocal = \"http://localhost:3894\"\n\n\
             [author]\nname = \"Ann\"\nemail = \"ann@example.com\"\n\n[defaults]\nhome = \"/tmp/v\"\n",
        )
        .unwrap();
        let cfg = load_user_config_from(&path).unwrap();
        assert_eq!(cfg.default_server.as_deref(), Some("local"));
        assert_eq!(cfg.servers["local"], "http://localhost:3894");
        assert_eq!(
            cfg.author.as_ref().unwrap().email.as_deref(),
            Some("ann@example.com")
        );
        assert_eq!(cfg.defaults.home.as_deref(), Some("/tmp/v"));

        // A half-filled [author] still parses (it is just not used).
        fs::write(&path, "[author]\nname = \"Ann\"\n").unwrap();
        let cfg = load_user_config_from(&path).unwrap();
        assert!(cfg.author.unwrap().email.is_none());

        // A malformed file is an error naming the file, not an empty config.
        fs::write(&path, "default_server = \n").unwrap();
        let err = format!("{:#}", load_user_config_from(&path).unwrap_err());
        assert!(err.contains("invalid user config"), "{}", err);
        assert!(err.contains("config.toml"), "{}", err);
    }

    #[test]
    fn test_confirm_default_publish() {
        let url = DEFAULT_SERVER_URL;
        let empty = || std::io::Cursor::new(Vec::<u8>::new());
        // Explicit sources never prompt or fail, even off a terminal.
        for src in [
            ServerSource::Flag,
            ServerSource::Positional,
            ServerSource::Remote("origin".into()),
            ServerSource::Env,
        ] {
            let r = resolved(url, src, None);
            confirm_default_publish(&r, "d.md", false, false, &mut empty()).unwrap();
        }
        for d in [
            resolved(url, ServerSource::Default, None),
            resolved("http://mine", ServerSource::UserDefault, Some("mine")),
        ] {
            // --yes skips the prompt.
            confirm_default_publish(&d, "d.md", true, false, &mut empty()).unwrap();
            // Non-interactive without --yes fails with a hint naming the server.
            let err = confirm_default_publish(&d, "d.md", false, false, &mut empty())
                .unwrap_err()
                .to_string();
            assert!(err.contains("--yes") && err.contains("--server"), "{}", err);
            assert!(err.contains(&d.url), "{}", err);
            // Terminal: only y/yes confirms.
            for ok in ["y\n", "YES\n", " y \n"] {
                let mut input = std::io::Cursor::new(ok.as_bytes().to_vec());
                confirm_default_publish(&d, "d.md", false, true, &mut input).unwrap();
            }
            for no in ["\n", "n\n", "nope\n", ""] {
                let mut input = std::io::Cursor::new(no.as_bytes().to_vec());
                let err = confirm_default_publish(&d, "d.md", false, true, &mut input)
                    .unwrap_err()
                    .to_string();
                assert!(err.contains("nothing was uploaded"), "{:?}: {}", no, err);
            }
        }
        let user_default = resolved("http://mine", ServerSource::UserDefault, Some("mine"));
        let err = confirm_default_publish(&user_default, "d.md", false, false, &mut empty())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("default_server in ~/.verso/config.toml"),
            "{}",
            err
        );
    }

    /// Serve a canned `createDocument` response on an ephemeral port and
    /// return its base URL plus a counter of requests received.
    async fn mock_create_server() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hits = std::sync::Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let app = axum::Router::new().route(
            "/graphql",
            axum::routing::post(move |axum::Json(req): axum::Json<serde_json::Value>| {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let head = &req["variables"]["input"]["initialHead"];
                    axum::Json(serde_json::json!({
                        "data": { "createDocument": { "id": "mockdoc12345", "head": head } }
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{}", addr), hits)
    }

    const FULL_MESSAGE: &str = "Document is full: this server allows 3 revisions per document \
        and this change would bring it to 4. Changes that would take it past that are rejected; \
        reading it still works. Run `verso pack` to export it with full history.";

    /// Serve a server that answers reads with an unknown document and rejects
    /// every mutation with `DOCUMENT_FULL`, as the hosted server does for a
    /// document over its storage caps.
    async fn mock_full_server() -> String {
        mock_mutation_error_server(FULL_MESSAGE, "DOCUMENT_FULL").await
    }

    const RATE_LIMITED_MESSAGE: &str =
        "rate limited: too many documents created from your address; try again in 20 minutes";

    /// Serve a server that answers reads with an unknown document and rejects
    /// every mutation with `message` and `extensions.code` = `code`.
    async fn mock_mutation_error_server(message: &'static str, code: &'static str) -> String {
        let app = axum::Router::new().route(
            "/graphql",
            axum::routing::post(
                move |axum::Json(req): axum::Json<serde_json::Value>| async move {
                    let query = req["query"].as_str().unwrap_or("");
                    if query.trim_start().starts_with("mutation") {
                        axum::Json(serde_json::json!({
                            "data": null,
                            "errors": [{
                                "message": message,
                                "extensions": { "code": code, "retryAfter": 1200 },
                            }],
                        }))
                    } else {
                        axum::Json(serde_json::json!({ "data": { "document": null } }))
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{}", addr)
    }

    #[tokio::test]
    async fn test_share_shows_document_full_message_unchanged() {
        let dir = setup_doc("# Hi\n");
        let doc = dir.join("document.md");
        let url = mock_full_server().await;
        let mut opts = share_opts(None);
        opts.server = Some((url, ServerSource::Flag));
        let err = cmd_share_inner(doc, opts, &mut std::io::empty())
            .await
            .unwrap_err();
        assert_eq!(format!("{:#}", err), FULL_MESSAGE);
        fs::remove_dir_all(&dir).unwrap();
    }

    const STORAGE_FULL_MESSAGE: &str = "This server is out of storage and is read-only for now. \
        Reading documents still works, and `verso pack` still exports a local copy.";

    #[tokio::test]
    async fn test_share_shows_storage_full_message_unchanged() {
        let dir = setup_doc("# Hi\n");
        let doc = dir.join("document.md");
        let url = mock_mutation_error_server(STORAGE_FULL_MESSAGE, "STORAGE_FULL").await;
        let mut opts = share_opts(None);
        opts.server = Some((url, ServerSource::Flag));
        let err = cmd_share_inner(doc, opts, &mut std::io::empty())
            .await
            .unwrap_err();
        assert_eq!(format!("{:#}", err), STORAGE_FULL_MESSAGE);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn test_share_shows_rate_limited_message_unchanged() {
        let dir = setup_doc("# Hi\n");
        let doc = dir.join("document.md");
        let url = mock_mutation_error_server(RATE_LIMITED_MESSAGE, "RATE_LIMITED").await;
        let mut opts = share_opts(None);
        opts.server = Some((url, ServerSource::Flag));
        let err = cmd_share_inner(doc, opts, &mut std::io::empty())
            .await
            .unwrap_err();
        assert_eq!(format!("{:#}", err), RATE_LIMITED_MESSAGE);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn test_push_shows_document_full_message_unchanged() {
        let dir = setup_doc("# Hi\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let url = mock_full_server().await;
        write_remote(
            &store,
            "origin",
            &verso_core::store::RemoteConfig {
                url,
                doc_id: "doc123456789".to_string(),
                ..Default::default()
            },
        )
        .unwrap();
        let err = match push_to_remote(&store, "origin").await {
            Ok(_) => panic!("push to a full document must fail"),
            Err(e) => e,
        };
        assert_eq!(format!("{:#}", err), FULL_MESSAGE);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn test_push_shows_storage_full_message_unchanged() {
        let dir = setup_doc("# Hi\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let url = mock_mutation_error_server(STORAGE_FULL_MESSAGE, "STORAGE_FULL").await;
        write_remote(
            &store,
            "origin",
            &verso_core::store::RemoteConfig {
                url,
                doc_id: "doc123456789".to_string(),
                ..Default::default()
            },
        )
        .unwrap();
        let err = match push_to_remote(&store, "origin").await {
            Ok(_) => panic!("push to a full server must fail"),
            Err(e) => e,
        };
        assert_eq!(format!("{:#}", err), STORAGE_FULL_MESSAGE);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn test_push_shows_too_large_message_unchanged() {
        let dir = setup_doc("# Hi\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let message = "This push has too many revisions and open comments at once.";
        let remote = verso_core::store::RemoteConfig {
            url: mock_mutation_error_server(message, "PUSH_TOO_LARGE").await,
            doc_id: "doc123456789".to_string(),
            ..Default::default()
        };
        write_remote(&store, "origin", &remote).unwrap();
        let err = push_to_remote(&store, "origin").await.err().unwrap();
        assert_eq!(format!("{err:#}"), message);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn test_cmd_share_explicit_servers_publish_without_prompt() {
        use std::sync::atomic::Ordering;
        // Each explicit source publishes non-interactively without --yes.
        for case in ["flag", "positional", "remote", "env"] {
            let dir = setup_doc("# Hi\n");
            let doc = dir.join("document.md");
            let store = Store::open_for_file(&doc).unwrap();
            let (url, hits) = mock_create_server().await;
            let mut opts = share_opts(None);
            let env = url.clone();
            match case {
                "flag" => opts.server = Some((url.clone(), ServerSource::Flag)),
                "positional" => opts.server = Some((url.clone(), ServerSource::Positional)),
                "remote" => write_remote(
                    &store,
                    "origin",
                    &verso_core::store::RemoteConfig {
                        url: url.clone(),
                        doc_id: String::new(),
                        ..Default::default()
                    },
                )
                .unwrap(),
                _ => opts.env_server = Some(env.as_str()),
            }
            cmd_share_inner(doc, opts, &mut std::io::empty())
                .await
                .unwrap_or_else(|e| panic!("{}: {}", case, e));
            // It is asked what it supports first.
            assert_eq!(hits.load(Ordering::SeqCst), 2, "{}", case);
            let remote = read_remote(&store, "origin").unwrap();
            assert_eq!(remote.url, url, "{}", case);
            assert_eq!(remote.doc_id, "mockdoc12345", "{}", case);
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[tokio::test]
    async fn test_cmd_share_default_server_requires_confirmation() {
        // Nothing explicit, not a terminal, no --yes: fails before any
        // network call and records no remote.
        let dir = setup_doc("# Hi\n");
        let doc = dir.join("document.md");
        let err = cmd_share_inner(doc.clone(), share_opts(None), &mut std::io::empty())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("--yes"), "{}", err);
        let store = Store::open_for_file(&doc).unwrap();
        assert!(read_remote(&store, "origin").is_err());

        // Terminal, user declines: same outcome.
        let opts = ShareOpts {
            is_tty: true,
            ..share_opts(None)
        };
        let mut input = std::io::Cursor::new(b"n\n".to_vec());
        let err = cmd_share_inner(doc, opts, &mut input)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("nothing was uploaded"), "{}", err);
        assert!(read_remote(&store, "origin").is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Serve a canned `pull` GraphQL response on an ephemeral port and register
    /// it as the store's `origin` remote.
    async fn mock_pull_remote(store: &Store, pull: serde_json::Value) {
        let body = serde_json::json!({ "data": { "pull": pull } });
        let app = axum::Router::new().route(
            "/graphql",
            axum::routing::post(move || {
                let body = body.clone();
                async move { axum::Json(body) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        write_remote(
            store,
            "origin",
            &verso_core::store::RemoteConfig {
                url: format!("http://{}", addr),
                doc_id: "doc123456789".to_string(),
                ..Default::default()
            },
        )
        .unwrap();
    }

    /// A server-side record anchored to "Old line." in "# Title\n\nOld line.\n"
    /// (the `setup_doc` content used by the `test_server_pull_*` tests). The
    /// offsets 9..18 are USV offsets into that text; update them if it changes.
    fn remote_anchored_item(
        kind: &str,
        id: &str,
        rev: &str,
        contributor: &str,
    ) -> serde_json::Value {
        let mut item = serde_json::json!({
            "id": id,
            "type": kind,
            "contributor": contributor,
            "created_at": "2026-01-01T00:00:00.000Z",
            "last_modified": "2026-01-01T00:00:00.000Z",
            "anchor": {
                "rev": rev, "start": 9, "end": 18,
                "exact": "Old line.", "prefix": "", "suffix": "\n"
            },
        });
        if kind == "suggestion" {
            item["replacement"] = "New line.".into();
            item["status"] = "pending".into();
            item["applied_at"] = serde_json::Value::Null;
            item["applied_in_rev"] = serde_json::Value::Null;
        } else {
            item["thread_id"] = id.into();
            item["parent_comment_id"] = serde_json::Value::Null;
            item["body"] = "note".into();
            item["status"] = "active".into();
            item["resolved_at"] = serde_json::Value::Null;
            item["resolved_by"] = serde_json::Value::Null;
            item["deleted_at"] = serde_json::Value::Null;
        }
        item
    }

    fn comments_jsonl_lines(store: &Store) -> usize {
        fs::read_to_string(store.root.join("comments.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .count()
    }

    /// Local commit B (child of A) was pushed; the server still holds a
    /// suggestion anchored to A. Pull is "up to date" for revisions but must
    /// re-anchor the suggestion to B so it can be applied.
    #[tokio::test]
    async fn test_server_pull_reanchors_suggestion_to_local_head() {
        let dir = setup_doc("# Title\n\nOld line.\n");
        let doc = dir.join("document.md");
        let store = Store::open_for_file(&doc).unwrap();
        let rev_a = store.read_head().unwrap().unwrap();
        store
            .overwrite_working_copy("# Title\n\nOld line.\nExtra.\n")
            .unwrap();
        cmd_commit(doc.clone(), Some("B"), true).unwrap();
        let rev_b = store.read_head().unwrap().unwrap();
        let contributor = store.read_contributors().unwrap()[0].clone();

        mock_pull_remote(
            &store,
            serde_json::json!({
                "head": rev_b,
                "objects": [],
                "comments": [remote_anchored_item("comment", "c1c1c1c1c1c1c1c1", &rev_a, &contributor.id)],
                "suggestions": [remote_anchored_item("suggestion", "5a5a5a5a5a5a5a5a", &rev_a, &contributor.id)],
                "contributors": [contributor],
            }),
        )
        .await;

        let outcome = pull_from_remote(&store, "origin").await.unwrap();
        assert!(matches!(outcome, PullOutcome::UpToDate { .. }));
        let sug = find_suggestion(&store);
        assert_eq!(sug["anchor"]["rev"], rev_b.as_str());
        assert_eq!(sug["anchor_state"], "attached");

        // Re-pulling the same server state appends nothing (comments or suggestions).
        let lines = comments_jsonl_lines(&store);
        pull_from_remote(&store, "origin").await.unwrap();
        assert_eq!(comments_jsonl_lines(&store), lines);

        cmd_suggest_apply(doc, "5a5a5a5a5a5a5a5a", false, true).unwrap();
        assert_eq!(
            store.read_working_copy().unwrap(),
            "# Title\n\nNew line.\nExtra.\n"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    /// Pull stores each asset blob the server returns under `asset-blobs/`,
    /// and skips (without failing the pull) entries whose content doesn't
    /// match their hash.
    #[tokio::test]
    async fn test_server_pull_stores_asset_blobs() {
        use sha2::Digest;
        let dir = setup_doc("# Title\n\nOld line.\n");
        let doc = dir.join("document.md");
        let store = Store::open_for_file(&doc).unwrap();
        let head = store.read_head().unwrap().unwrap();
        let contributor = store.read_contributors().unwrap()[0].clone();

        let png = b"\x89PNG fake image bytes".to_vec();
        let hash = hex::encode(sha2::Sha256::digest(&png));
        let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
        let bad_hash = "0".repeat(64);
        mock_pull_remote(
            &store,
            serde_json::json!({
                "head": head,
                "objects": [],
                "comments": [],
                "suggestions": [],
                "assetBlobs": [
                    { "hash": hash, "size": png.len(), "content": b64(&png) },
                    { "hash": bad_hash, "size": 5, "content": b64(b"other") },
                ],
                "contributors": [contributor],
            }),
        )
        .await;

        let outcome = pull_from_remote(&store, "origin").await.unwrap();
        assert!(matches!(outcome, PullOutcome::UpToDate { .. }));
        assert_eq!(store.read_asset_blob(&hash).unwrap(), png);
        assert!(!store.asset_blob_exists(&bad_hash));

        // Re-pulling is a no-op for blobs already on disk.
        pull_from_remote(&store, "origin").await.unwrap();
        assert_eq!(store.read_asset_blob(&hash).unwrap(), png);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_store_pulled_assets_warns_on_bad_entries() {
        let dir = setup_doc("# Title\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        use sha2::Digest;
        let upper = hex::encode(sha2::Sha256::digest(b"")).to_uppercase();
        let warnings = store_pulled_assets(
            &store,
            &[
                serde_json::json!({ "hash": "0".repeat(64), "content": "!!" }),
                serde_json::json!({ "content": "" }),
                // Not a valid object name, so `asset_blob_exists` is false and it
                // fails the SHA256 comparison; there is no separate name check.
                serde_json::json!({ "hash": "../HEAD", "content": "" }),
                serde_json::json!({ "hash": upper, "content": "" }),
            ],
        )
        .unwrap();
        assert_eq!(warnings.len(), 4, "{:?}", warnings);
        assert!(warnings[0].contains("base64"));
        assert!(warnings[1].contains("missing hash or content"));
        assert!(warnings[2].contains("does not match"));
        assert!(warnings[3].contains("does not match"));
        assert!(store.list_asset_blob_hashes().unwrap().is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_store_pulled_assets_rejects_bad_declared_size() {
        let dir = setup_doc("# Title\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        use sha2::Digest;
        let data = b"hello";
        let hash = hex::encode(sha2::Sha256::digest(data));
        let content = base64::engine::general_purpose::STANDARD.encode(data);
        let warnings = store_pulled_assets(
            &store,
            &[
                serde_json::json!({ "hash": hash, "content": content }),
                serde_json::json!({ "hash": hash, "size": 4, "content": content }),
                serde_json::json!({ "hash": hash, "size": -5, "content": content }),
            ],
        )
        .unwrap();
        assert_eq!(warnings.len(), 3, "{:?}", warnings);
        assert!(warnings.iter().all(|w| w.contains("declared size")));
        assert!(!store.asset_blob_exists(&hash));

        let ok = store_pulled_assets(
            &store,
            &[serde_json::json!({ "hash": hash, "size": 5, "content": content })],
        )
        .unwrap();
        assert!(ok.is_empty());
        assert!(store.asset_blob_exists(&hash));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn test_server_pull_local_ahead_reanchors_to_local_head() {
        let dir = setup_doc("# Title\n\nOld line.\n");
        let doc = dir.join("document.md");
        let store = Store::open_for_file(&doc).unwrap();
        let rev_a = store.read_head().unwrap().unwrap();
        store
            .overwrite_working_copy("# Title\n\nIntro.\n\nOld line.\n")
            .unwrap();
        cmd_commit(doc.clone(), Some("B (unpushed)"), true).unwrap();
        let rev_b = store.read_head().unwrap().unwrap();
        let contributor = store.read_contributors().unwrap()[0].clone();

        mock_pull_remote(
            &store,
            serde_json::json!({
                "head": rev_a,
                "objects": [],
                "comments": [],
                "suggestions": [remote_anchored_item("suggestion", "5a5a5a5a5a5a5a5a", &rev_a, &contributor.id)],
                "contributors": [contributor],
            }),
        )
        .await;

        let outcome = pull_from_remote(&store, "origin").await.unwrap();
        assert!(matches!(outcome, PullOutcome::LocalAhead));
        assert_eq!(store.read_head().unwrap().unwrap(), rev_b);
        let sug = find_suggestion(&store);
        assert_eq!(sug["anchor"]["rev"], rev_b.as_str());
        assert_eq!(sug["anchor"]["start"], 17);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn test_server_pull_orphans_suggestion_missing_from_local_head() {
        let dir = setup_doc("# Title\n\nOld line.\n");
        let doc = dir.join("document.md");
        let store = Store::open_for_file(&doc).unwrap();
        let rev_a = store.read_head().unwrap().unwrap();
        store
            .overwrite_working_copy("# Title\n\nSomething entirely unrelated.\n")
            .unwrap();
        cmd_commit(doc.clone(), Some("B"), true).unwrap();
        let rev_b = store.read_head().unwrap().unwrap();
        let contributor = store.read_contributors().unwrap()[0].clone();

        mock_pull_remote(
            &store,
            serde_json::json!({
                "head": rev_b,
                "objects": [],
                "comments": [],
                "suggestions": [remote_anchored_item("suggestion", "5a5a5a5a5a5a5a5a", &rev_a, &contributor.id)],
                "contributors": [contributor],
            }),
        )
        .await;

        pull_from_remote(&store, "origin").await.unwrap();
        assert_eq!(find_suggestion(&store)["anchor_state"], "orphaned");

        // The orphaned record keeps its old rev; re-pulling must not rewrite it.
        let lines = comments_jsonl_lines(&store);
        pull_from_remote(&store, "origin").await.unwrap();
        assert_eq!(comments_jsonl_lines(&store), lines);

        let err = cmd_suggest_apply(doc, "5a5a5a5a5a5a5a5a", false, true).unwrap_err();
        assert!(
            err.to_string().contains("orphaned"),
            "unexpected error: {}",
            err
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn test_server_pull_diverged_leaves_remote_anchors_for_merge() {
        let dir = setup_doc("# Title\n\nOld line.\n");
        let doc = dir.join("document.md");
        let store = Store::open_for_file(&doc).unwrap();
        let rev_a = store.read_head().unwrap().unwrap();
        let content_a = store.read_working_copy().unwrap();

        // Remote branch C, then rewind and commit local branch B.
        store
            .overwrite_working_copy("# Title\n\nOld line.\nRemote.\n")
            .unwrap();
        cmd_commit(doc.clone(), Some("C"), true).unwrap();
        let rev_c = store.read_head().unwrap().unwrap();
        let c = store.read_revision(&rev_c).unwrap();
        let c_content = store.read_object(&c.content_hash).unwrap();
        store.write_head(&rev_a).unwrap();
        store.overwrite_working_copy(&content_a).unwrap();
        store
            .overwrite_working_copy("Local.\n# Title\n\nOld line.\n")
            .unwrap();
        cmd_commit(doc.clone(), Some("B"), true).unwrap();
        let contributor = store.read_contributors().unwrap()[0].clone();

        let mut sug =
            remote_anchored_item("suggestion", "5a5a5a5a5a5a5a5a", &rev_a, &contributor.id);
        sug["anchor"]["rev"] = rev_c.clone().into();
        mock_pull_remote(
            &store,
            serde_json::json!({
                "head": rev_c,
                "objects": [{
                    "revisionData": c.to_storage_format(),
                    "contentBlob": base64::engine::general_purpose::STANDARD.encode(&c_content),
                }],
                "comments": [],
                "suggestions": [sug],
                "contributors": [contributor],
            }),
        )
        .await;

        let outcome = pull_from_remote(&store, "origin").await.unwrap();
        assert!(matches!(outcome, PullOutcome::Diverged { .. }));
        let pulled = find_suggestion(&store);
        assert_eq!(pulled["anchor"]["rev"], rev_c.as_str());
        assert_eq!(pulled["anchor"]["start"], 9);

        fs::remove_dir_all(&dir).unwrap();
    }

    /// Pull into a store holding `local` from a server holding `remote`, at
    /// the same head, and return the store's record afterwards.
    async fn pull_conflicting_record(
        kind: &str,
        edit_local: impl FnOnce(&mut serde_json::Value),
        edit_remote: impl FnOnce(&mut serde_json::Value),
    ) -> (serde_json::Value, serde_json::Value, serde_json::Value) {
        let dir = setup_doc("# Title\n\nOld line.\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let head = store.read_head().unwrap().unwrap();
        let contributor = store.read_contributors().unwrap()[0].clone();
        let mut local = remote_anchored_item(kind, "abababababababab", &head, &contributor.id);
        let mut remote = local.clone();
        remote["anchor"]["rev"] = "f".repeat(64).into();
        remote["anchor"]["start"] = 0.into();
        edit_local(&mut local);
        edit_remote(&mut remote);
        store.append_comment(&local.to_string()).unwrap();

        let (comments, suggestions) = if kind == "comment" {
            (vec![&remote], vec![])
        } else {
            (vec![], vec![&remote])
        };
        mock_pull_remote(
            &store,
            serde_json::json!({
                "head": head, "objects": [], "comments": comments,
                "suggestions": suggestions, "contributors": [contributor],
            }),
        )
        .await;
        pull_from_remote(&store, "origin").await.unwrap();
        let merged = store.read_comments().unwrap();
        assert_eq!(merged.len(), 1);
        // A second pull has nothing to add.
        let lines = comments_jsonl_lines(&store);
        pull_from_remote(&store, "origin").await.unwrap();
        assert_eq!(comments_jsonl_lines(&store), lines);

        fs::remove_dir_all(&dir).unwrap();
        (local, remote, merged[0].clone())
    }

    #[tokio::test]
    async fn test_server_pull_equal_timestamp_conflict_takes_the_greater_record() {
        // "resolved" > "active", so the server's comment wins; the anchor
        // stays local and the digests match without a push.
        let (local, remote, merged) =
            pull_conflicting_record("comment", |_| {}, |r| r["status"] = "resolved".into()).await;
        assert_eq!(merged["status"], "resolved");
        assert_eq!(merged["anchor"], local["anchor"]);
        assert_ne!(merged["anchor"], remote["anchor"]);
        assert_eq!(
            verso_core::annotations::compute_comments_digest([&merged]),
            verso_core::annotations::compute_comments_digest([&remote])
        );

        // "accepted" < "rejected": the local suggestion wins.
        let (local, _, merged) = pull_conflicting_record(
            "suggestion",
            |l| l["status"] = "rejected".into(),
            |r| r["status"] = "accepted".into(),
        )
        .await;
        assert_eq!(merged, local);
    }

    #[tokio::test]
    async fn test_server_pull_compares_comment_timestamps_as_instants() {
        // As strings, "00Z" sorts after "00.500Z".
        let (_, _, merged) = pull_conflicting_record(
            "comment",
            |l| l["last_modified"] = "2026-01-01T00:00:00Z".into(),
            |r| {
                r["last_modified"] = "2026-01-01T00:00:00.500Z".into();
                r["status"] = "deleted".into();
            },
        )
        .await;
        assert_eq!(merged["status"], "deleted");
    }

    #[test]
    fn test_bundle_merge_uses_the_last_remote_line_and_keeps_local_anchor() {
        let dir_a = setup_doc("# A\n");
        let dir_b = setup_doc("# B\n");
        let local = Store::open_for_file(&dir_a.join("document.md")).unwrap();
        let remote = Store::open_for_file(&dir_b.join("document.md")).unwrap();
        let shared = remote_anchored_item("comment", "aaaaaaaaaaaaaaaa", "local", "c");
        local.append_comment(&shared.to_string()).unwrap();

        let mut newer = shared.clone();
        newer["status"] = "resolved".into();
        newer["last_modified"] = "2026-01-02T00:00:00.000Z".into();
        newer["anchor"]["rev"] = "remote".into();
        let added = remote_anchored_item("suggestion", "bbbbbbbbbbbbbbbb", "old", "c");
        let mut reanchored = added.clone();
        reanchored["anchor"]["rev"] = "new".into();
        for line in [
            newer.to_string(),
            "not json".to_string(),
            added.to_string(),
            reanchored.to_string(),
        ] {
            remote.append_comment(&line).unwrap();
        }

        merge_annotations(&local, &remote).unwrap();
        newer["anchor"] = shared["anchor"].clone();
        assert_eq!(local.read_comments().unwrap(), [newer, reanchored]);
        // Both the updated and the added record are written in spec key order.
        let written = fs::read_to_string(local.verso_dir().join("comments.jsonl")).unwrap();
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[1].starts_with(r#"{"id":"aaaaaaaaaaaaaaaa","type":"comment","thread_id":"#));
        assert!(lines[1].contains(r#""anchor":{"rev":"local","start":"#));
        assert!(
            lines[2].starts_with(r#"{"id":"bbbbbbbbbbbbbbbb","type":"suggestion","contributor":"#)
        );

        fs::remove_dir_all(&dir_a).unwrap();
        fs::remove_dir_all(&dir_b).unwrap();
    }

    #[tokio::test]
    async fn test_server_pull_author_can_apply_own_suggestion_after_unrelated_push() {
        // The author pushed a suggestion on A, then someone else pushed
        // B, which only appends text after the anchor. The server re-anchors
        // its copy to B without bumping `last_modified`, so the pull merge
        // keeps the author's local record (still on A). The post-pull
        // re-anchor must still advance it to B so `suggest apply` accepts it.
        let dir = setup_doc("# Title\n\nOld line.\n");
        let doc = dir.join("document.md");
        let store = Store::open_for_file(&doc).unwrap();
        let rev_a = store.read_head().unwrap().unwrap();
        let content_a = store.read_working_copy().unwrap();
        let contributor = store.read_contributors().unwrap()[0].clone();
        let sid = "5a5a5a5a5a5a5a5a";
        let local = remote_anchored_item("suggestion", sid, &rev_a, &contributor.id);
        store
            .append_comment(&serde_json::to_string(&local).unwrap())
            .unwrap();

        // Build B, then rewind local HEAD to A so the pull fast-forwards.
        store
            .overwrite_working_copy("# Title\n\nOld line.\nExtra.\n")
            .unwrap();
        cmd_commit(doc.clone(), Some("B"), true).unwrap();
        let rev_b = store.read_head().unwrap().unwrap();
        let b = store.read_revision(&rev_b).unwrap();
        let b_content = store.read_object(&b.content_hash).unwrap();
        store.write_head(&rev_a).unwrap();
        store.overwrite_working_copy(&content_a).unwrap();
        // Committing B re-anchored the local record to B; restore the
        // author's copy on A so the test exercises the post-pull re-anchor.
        store
            .append_comment(&serde_json::to_string(&local).unwrap())
            .unwrap();
        assert_eq!(find_suggestion(&store)["anchor"]["rev"], rev_a.as_str());

        let mut server_copy = local.clone();
        server_copy["anchor"]["rev"] = rev_b.as_str().into();
        mock_pull_remote(
            &store,
            serde_json::json!({
                "head": rev_b,
                "objects": [{
                    "revisionData": b.to_storage_format(),
                    "contentBlob": base64::engine::general_purpose::STANDARD.encode(&b_content),
                }],
                "comments": [],
                "suggestions": [server_copy],
                "contributors": [contributor],
            }),
        )
        .await;

        let outcome = pull_from_remote(&store, "origin").await.unwrap();
        assert!(matches!(outcome, PullOutcome::FastForwarded { .. }));
        let sug = find_suggestion(&store);
        assert_eq!(sug["anchor"]["rev"], rev_b.as_str());
        assert_eq!(sug["anchor"]["start"], 9);

        cmd_suggest_apply(doc, sid, false, true).unwrap();
        assert_eq!(
            store.read_working_copy().unwrap(),
            "# Title\n\nNew line.\nExtra.\n"
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn test_server_pull_fast_forward_reanchors_to_new_head() {
        let dir = setup_doc("# Title\n\nOld line.\n");
        let doc = dir.join("document.md");
        let store = Store::open_for_file(&doc).unwrap();
        let rev_a = store.read_head().unwrap().unwrap();
        let content_a = store.read_working_copy().unwrap();

        // Build B (moves the anchored text), then rewind local HEAD to A so
        // the pull fast-forwards.
        store
            .overwrite_working_copy("# Title\n\nIntro.\n\nOld line.\n")
            .unwrap();
        cmd_commit(doc.clone(), Some("B"), true).unwrap();
        let rev_b = store.read_head().unwrap().unwrap();
        let b = store.read_revision(&rev_b).unwrap();
        let b_content = store.read_object(&b.content_hash).unwrap();
        store.write_head(&rev_a).unwrap();
        store.overwrite_working_copy(&content_a).unwrap();
        let contributor = store.read_contributors().unwrap()[0].clone();

        mock_pull_remote(
            &store,
            serde_json::json!({
                "head": rev_b,
                "objects": [{
                    "revisionData": b.to_storage_format(),
                    "contentBlob": base64::engine::general_purpose::STANDARD.encode(&b_content),
                }],
                "comments": [remote_anchored_item("comment", "c1c1c1c1c1c1c1c1", &rev_a, &contributor.id)],
                "suggestions": [remote_anchored_item("suggestion", "5a5a5a5a5a5a5a5a", &rev_a, &contributor.id)],
                "contributors": [contributor],
            }),
        )
        .await;

        // The file is edited while the pull runs: it and HEAD stay.
        let outside = format!("{content_a}\noutside\n");
        let edit = outside_edit::before_next_write(&outside);
        let err = pull_from_remote(&store, "origin").await.unwrap_err();
        assert!(is_working_copy_changed(&err), "{err:#}");
        assert_eq!(store.read_working_copy().unwrap(), outside);
        assert_eq!(store.read_head().unwrap().unwrap(), rev_a);
        drop(edit);
        store.overwrite_working_copy(&content_a).unwrap();

        let outcome = pull_from_remote(&store, "origin").await.unwrap();
        assert!(matches!(outcome, PullOutcome::FastForwarded { .. }));
        assert_eq!(store.read_head().unwrap().unwrap(), rev_b);

        let records = store.read_comments().unwrap();
        for id in ["c1c1c1c1c1c1c1c1", "5a5a5a5a5a5a5a5a"] {
            let rec = records.iter().find(|r| r["id"] == id).unwrap();
            assert_eq!(
                rec["anchor"]["rev"],
                rev_b.as_str(),
                "{} not re-anchored",
                id
            );
            assert_eq!(rec["anchor"]["start"], 17, "{} offset not updated", id);
        }

        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn test_server_pull_reanchors_to_each_revision() {
        // The example of issue 151: each of two revisions edits one side of the text.
        let dir = setup_doc("The cost is 20 dollars now.\n");
        let doc = dir.join("document.md");
        let store = Store::open_for_file(&doc).unwrap();
        let quote = AnchorTarget::Quote {
            text: "20".to_string(),
            occurrence: None,
        };
        cmd_comment_add(doc.clone(), "note", Some(quote), None, None, None, true).unwrap();
        let rev_a = store.read_head().unwrap().unwrap();
        let content_a = store.read_working_copy().unwrap();
        let comments_path = store.verso_dir().join("comments.jsonl");
        let comments_a = fs::read(&comments_path).unwrap();

        let mut objects = Vec::new();
        for text in [
            "The cost was 20 dollars now.\n",
            "The cost was 20 euros now.\n",
        ] {
            store.overwrite_working_copy(text).unwrap();
            cmd_commit(doc.clone(), Some("edit"), true).unwrap();
            let rev = store.read_revision(&store.read_head().unwrap().unwrap());
            objects.push(serde_json::json!({
                "revisionData": rev.unwrap().to_storage_format(),
                "contentBlob": base64::engine::general_purpose::STANDARD.encode(text),
            }));
        }
        let rev_c = store.read_head().unwrap().unwrap();
        let one_by_one = store.read_comments().unwrap();
        assert_eq!(one_by_one[0]["anchor_state"], "attached");

        store.write_head(&rev_a).unwrap();
        store.overwrite_working_copy(&content_a).unwrap();
        fs::write(&comments_path, &comments_a).unwrap();
        let contributors = store.read_contributors().unwrap();
        mock_pull_remote(
            &store,
            serde_json::json!({
                "head": rev_c, "objects": objects, "comments": [], "suggestions": [],
                "contributors": contributors,
            }),
        )
        .await;
        let outcome = pull_from_remote(&store, "origin").await.unwrap();
        assert!(matches!(outcome, PullOutcome::FastForwarded { .. }));
        assert_eq!(store.read_comments().unwrap(), one_by_one);

        // The comment comes as stale, from a server that only re-anchored it to the last of its
        // revisions. The pull can't move HEAD, so it is the next commit that re-anchors it.
        store.write_head(&rev_a).unwrap();
        fs::write(&comments_path, "").unwrap();
        let theirs = "The cost is 20 dollars now.\n\nTheirs.\n";
        store.overwrite_working_copy(theirs).unwrap();
        cmd_commit(doc.clone(), Some("theirs"), true).unwrap();
        let rev_d = store.read_head().unwrap().unwrap();
        let d = store.read_revision(&rev_d).unwrap();
        store.write_head(&rev_c).unwrap();
        store
            .overwrite_working_copy("The cost was 20 euros now.\n")
            .unwrap();
        let mut stale: serde_json::Value = serde_json::from_slice(&comments_a).unwrap();
        stale["anchor_state"] = "stale".into();
        mock_pull_remote(
            &store,
            serde_json::json!({
                "head": rev_d, "comments": [stale], "suggestions": [],
                "objects": [{
                    "revisionData": d.to_storage_format(),
                    "contentBlob": base64::engine::general_purpose::STANDARD.encode(theirs),
                }],
                "contributors": store.read_contributors().unwrap(),
            }),
        )
        .await;
        let outcome = pull_from_remote(&store, "origin").await.unwrap();
        assert!(matches!(outcome, PullOutcome::Diverged { .. }));
        store
            .overwrite_working_copy("The cost was 20 euros now.\n\nMine.\n")
            .unwrap();
        cmd_commit(doc, Some("mine"), true).unwrap();
        let comments = store.read_comments().unwrap();
        assert_eq!(comments[0]["anchor_state"], "attached", "{comments:?}");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn test_diverged_pull_keeps_the_state_of_a_comment() {
        // The remote has a stale comment for a revision of its own. The local text has what it
        // was on twice, elsewhere, so neither the pull nor a commit may attach it there.
        let dir = setup_doc("Intro.\n");
        let doc = dir.join("document.md");
        let store = Store::open_for_file(&doc).unwrap();
        let base = store.read_head().unwrap().unwrap();
        let commit = |text: &str| {
            store.overwrite_working_copy(text).unwrap();
            cmd_commit(doc.clone(), Some("edit"), true).unwrap();
            store.read_head().unwrap().unwrap()
        };
        let texts = ["Intro.\n\nLimit: 20\n", "Intro.\n\nLimit: 30\n"];
        let revs = texts.map(commit);
        let objects: Vec<serde_json::Value> = (revs.iter().zip(texts))
            .map(|(rev, text)| {
                serde_json::json!({
                    "revisionData": store.read_revision(rev).unwrap().to_storage_format(),
                    "contentBlob": base64::engine::general_purpose::STANDARD.encode(text),
                })
            })
            .collect();
        store.write_head(&base).unwrap();
        commit("Ours.\n\nMore.\n\nLimit: 20\n\nLimit: 20\n");

        let contributors = store.read_contributors().unwrap();
        let mut comment =
            remote_anchored_item("comment", "c1c1c1c1c1c1c1c1", &revs[0], &contributors[0].id);
        comment["anchor"] = serde_json::json!({
            "rev": revs[0], "start": 15, "end": 17, "exact": "20",
            "prefix": "Limit: ", "suffix": "",
        });
        comment["anchor_state"] = "stale".into();
        mock_pull_remote(
            &store,
            serde_json::json!({
                "head": revs[1], "objects": objects, "comments": [comment], "suggestions": [],
                "contributors": contributors,
            }),
        )
        .await;
        let outcome = pull_from_remote(&store, "origin").await.unwrap();
        assert!(matches!(outcome, PullOutcome::Diverged { .. }));
        let state = || store.read_comments().unwrap()[0]["anchor_state"].clone();
        assert_eq!(state(), "stale");
        assert_eq!(store.read_unfollowed().unwrap().len(), 1);
        commit("Ours.\n\nMore and more.\n\nLimit: 20\n\nLimit: 20\n");
        assert_eq!(state(), "stale");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn test_server_pull_fast_forward_keeps_uncommitted_edits() {
        let dir = setup_doc("# Title\n\nOld line.\n");
        let doc = dir.join("document.md");
        let store = Store::open_for_file(&doc).unwrap();
        let rev_a = store.read_head().unwrap().unwrap();
        let content_a = store.read_working_copy().unwrap();

        store
            .overwrite_working_copy("# Title\n\nRemote line.\n")
            .unwrap();
        cmd_commit(doc.clone(), Some("B"), true).unwrap();
        let rev_b = store.read_head().unwrap().unwrap();
        let b = store.read_revision(&rev_b).unwrap();
        let b_content = store.read_object(&b.content_hash).unwrap();
        store.write_head(&rev_a).unwrap();
        // Uncommitted local edit on top of A.
        let edited = format!("{content_a}Unsaved local line.\n");
        store.overwrite_working_copy(&edited).unwrap();

        mock_pull_remote(
            &store,
            serde_json::json!({
                "head": rev_b,
                "objects": [{
                    "revisionData": b.to_storage_format(),
                    "contentBlob": base64::engine::general_purpose::STANDARD.encode(&b_content),
                }],
                "comments": [],
                "suggestions": [],
                "contributors": [],
            }),
        )
        .await;

        let err = format!(
            "{:#}",
            pull_from_remote(&store, "origin").await.unwrap_err()
        );
        assert!(err.contains("uncommitted changes"), "{err}");
        assert!(err.ends_with("see: verso guide merge"), "{err}");
        assert_eq!(store.read_head().unwrap().unwrap(), rev_a);
        assert_eq!(store.read_working_copy().unwrap(), edited);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_fast_forward_guard_missing_vs_unreadable_working_copy() {
        let dir = setup_doc("# Title\n\nLine.\n");
        let doc = dir.join("document.md");
        let store = Store::open_for_file(&doc).unwrap();
        let head = store.read_head().unwrap().unwrap();

        read_clean_for_pull(&store, &head).unwrap();

        // Invalid UTF-8 can't be compared, and the bytes would be lost.
        fs::write(&doc, b"# Title\n\xff\xfe edited\n").unwrap();
        let err = format!("{:#}", read_clean_for_pull(&store, &head).unwrap_err());
        assert!(err.contains("cannot check the working copy"), "{err}");

        // Missing file: nothing to lose.
        fs::remove_file(&doc).unwrap();
        read_clean_for_pull(&store, &head).unwrap();

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_validate_clean_document() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");

        cmd_new(&dir.join("document.md"), true).unwrap();
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        store.overwrite_working_copy("# Hello\n").unwrap();
        cmd_commit(dir.join("document.md"), Some("initial"), true).unwrap();

        // validate should succeed on a clean document (no errors)
        cmd_validate(dir.join("document.md"), false, false).unwrap();

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_validate_empty_assets_dir_warns() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");

        cmd_new(&dir.join("document.md"), true).unwrap();

        // Write a config with an empty assets_dirs entry
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let mut config = store.read_config().unwrap();
        config.document.assets_dirs = Some(vec![String::new()]);
        store.write_config(&config).unwrap();

        // validate should succeed but emit at least one warning about the empty assets_dir
        let warning_count = cmd_validate(dir.join("document.md"), false, false).unwrap();
        assert!(
            warning_count >= 1,
            "expected at least one warning for empty assets_dir, got {}",
            warning_count
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_validate_missing_asset_blobs_dir_is_empty_cache() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");

        cmd_new(&dir.join("document.md"), true).unwrap();
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        store.overwrite_working_copy("# Hello\n").unwrap();
        cmd_commit(dir.join("document.md"), Some("initial"), true).unwrap();

        // Simulate a fresh git clone: the empty asset-blobs/ is not tracked.
        fs::remove_dir(store.asset_blobs_dir()).unwrap();

        cmd_validate(dir.join("document.md"), false, false).unwrap();

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn test_validate_dangling_asset_blobs_symlink_errors() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");

        cmd_new(&dir.join("document.md"), true).unwrap();
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        store.overwrite_working_copy("# Hello\n").unwrap();
        cmd_commit(dir.join("document.md"), Some("initial"), true).unwrap();

        // A dangling symlink also reads as NotFound, but it is a broken store,
        // not an empty asset cache.
        fs::remove_dir(store.asset_blobs_dir()).unwrap();
        std::os::unix::fs::symlink(dir.join("does-not-exist"), store.asset_blobs_dir()).unwrap();

        assert!(cmd_validate(dir.join("document.md"), false, false).is_err());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_validate_dead_heading_link_warns_and_fails_strict() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");

        let file = dir.join("document.md");
        cmd_new(&file, true).unwrap();
        let store = Store::open_for_file(&file).unwrap();
        // Validate scans the working copy, committed or not.
        store
            .overwrite_working_copy("# Installation\n\nSee [x](#instalation).\n")
            .unwrap();

        assert_eq!(cmd_validate(file.clone(), false, false).unwrap(), 1);
        assert_eq!(cmd_validate(file.clone(), false, true).unwrap(), 1);
        let err = cmd_validate(file.clone(), true, false).unwrap_err();
        assert!(err.to_string().contains("--strict"), "{}", err);
        assert!(cmd_validate(file.clone(), true, true).is_err());

        fs::remove_dir_all(&dir).unwrap();
    }

    /// (rule, line) of each asset finding for `document.md` as it stands.
    fn asset_findings(dir: &Path) -> Vec<(&'static str, Option<usize>)> {
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let head = store.read_head().unwrap().unwrap();
        let assets = store.read_revision(&head).unwrap().assets;
        let markdown = store.read_working_copy().unwrap();
        check_asset_references(&store, &markdown, &assets)
            .unwrap()
            .findings
            .iter()
            .map(|f| {
                assert!(f.severity == Severity::Warning);
                let rule = match f.rule {
                    Rule::V01 => "V-01",
                    Rule::V03 => "V-03",
                    _ => panic!("unexpected rule: {}", f.message),
                };
                (rule, f.line)
            })
            .collect()
    }

    #[test]
    fn test_validate_asset_on_disk_is_clean() {
        let dir = tmp_dir();
        init_in_dir(&dir);
        let file = dir.join("document.md");
        commit_with_asset(&dir, "one.png", 1, "add one");
        assert_eq!(asset_findings(&dir), []);
        assert_eq!(cmd_validate(file.clone(), true, false).unwrap(), 0);

        // On disk but not committed yet is a normal working state.
        fs::write(dir.join("assets/new.png"), b"new").unwrap();
        fs::write(&file, "![a](assets/one.png)\n![n](assets/new.png)\n").unwrap();
        assert_eq!(asset_findings(&dir), []);
        assert_eq!(cmd_validate(file, true, false).unwrap(), 0);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_validate_v03_asset_recoverable_from_store() {
        let dir = tmp_dir();
        init_in_dir(&dir);
        let file = dir.join("document.md");
        commit_with_asset(&dir, "one.png", 1, "add one");
        fs::remove_file(dir.join("assets/one.png")).unwrap();

        assert_eq!(asset_findings(&dir), [("V-03", Some(3))]);
        assert_eq!(cmd_validate(file.clone(), false, false).unwrap(), 1);
        assert_eq!(cmd_validate(file.clone(), false, true).unwrap(), 1);
        for json in [false, true] {
            let err = cmd_validate(file.clone(), true, json).unwrap_err();
            assert!(err.to_string().contains("--strict"), "{}", err);
        }

        // Narrowing assets_dirs doesn't hide an asset HEAD already tracks,
        // because a commit would keep tracking it.
        let store = Store::open_for_file(&file).unwrap();
        let mut config = store.read_config().unwrap();
        config.document.assets_dirs = Some(vec!["media".into()]);
        store.write_config(&config).unwrap();
        assert_eq!(asset_findings(&dir), [("V-03", Some(3))]);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_validate_v03_names_the_blob_to_copy() {
        let dir = tmp_dir();
        init_in_dir(&dir);
        commit_with_asset(&dir, "one.png", 1, "add one");
        fs::remove_file(dir.join("assets/one.png")).unwrap();

        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let head = store.read_head().unwrap().unwrap();
        let assets = store.read_revision(&head).unwrap().assets;
        let markdown = store.read_working_copy().unwrap();
        let report = check_asset_references(&store, &markdown, &assets).unwrap();
        assert_eq!((report.checked, report.absent), (1, 1));
        let findings = report.findings;
        // The path in the message is the real blob.
        let blob = findings[0].message.split("copy it from ").nth(1).unwrap();
        assert_eq!(fs::read(dir.join(blob)).unwrap(), vec![1; 32]);
        assert_eq!(
            validate_json(&[], &[], &findings),
            serde_json::json!([
                {"rule": "V-03", "severity": "warning", "line": 3, "message": findings[0].message},
            ])
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_validate_v01_asset_missing_and_not_in_head() {
        let dir = tmp_dir();
        init_in_dir(&dir);
        let file = dir.join("document.md");
        commit_with_asset(&dir, "one.png", 1, "add one");
        // Line numbers are the file's own: canonicalization would collapse
        // these blank lines and CRLFs. A plain link and an invalid path are
        // not tracked references.
        fs::write(
            &file,
            "# Doc\r\n\r\n\r\n\r\n\r\n![a](assets/one.png)\r\n\
             <img src=\"assets/gone.png\">\r\n![g](assets/gone.png)\r\n\
             ![b](./assets/a-gone.png)\r\n\
             [l](assets/link.png) ![up](assets/../../up.png)\r\n",
        )
        .unwrap();

        assert_eq!(asset_findings(&dir), [("V-01", Some(7)), ("V-01", Some(9))]);
        assert_eq!(cmd_validate(file.clone(), false, false).unwrap(), 2);
        assert_eq!(cmd_validate(file.clone(), false, true).unwrap(), 2);
        assert!(cmd_validate(file, true, true).is_err());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_validate_v01_before_first_commit() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        let file = dir.join("document.md");
        cmd_new(&file, true).unwrap();
        fs::write(&file, "![a](assets/a.png)\n").unwrap();
        assert_eq!(cmd_validate(file, false, false).unwrap(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_validate_asset_line_found_for_decomposed_path() {
        let dir = tmp_dir();
        init_in_dir(&dir);
        commit_with_asset(&dir, "one.png", 1, "add one");
        // "é" written as e + combining accent; a commit records it composed.
        fs::write(dir.join("document.md"), "\n![a](assets/cafe\u{301}.png)\n").unwrap();
        assert_eq!(asset_findings(&dir), [("V-01", Some(2))]);

        // The same for a directory name, which the scan matches literally.
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let mut config = store.read_config().unwrap();
        config.document.assets_dirs = Some(vec!["m\u{e9}dias".into()]);
        store.write_config(&config).unwrap();
        fs::write(
            dir.join("document.md"),
            "\n![a](me\u{301}dias/a.png)\n![a](m\u{e9}dias/a.png)\n",
        )
        .unwrap();
        assert_eq!(asset_findings(&dir), [("V-01", Some(2))]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_validate_missing_head_asset_blob_is_an_error() {
        let dir = tmp_dir();
        init_in_dir(&dir);
        let file = dir.join("document.md");
        commit_with_asset(&dir, "one.png", 1, "add one");
        let store = Store::open_for_file(&file).unwrap();
        for hash in store.list_asset_blob_hashes().unwrap() {
            store.delete_asset_blob(&hash).unwrap();
        }

        let is_integrity_error = |json| {
            let err = cmd_validate(file.clone(), false, json).unwrap_err();
            assert!(err.to_string().contains("integrity errors"), "{}", err);
        };
        // The file being on disk doesn't excuse the missing blob.
        is_integrity_error(false);
        is_integrity_error(true);

        // The error says how to put the blob back while the file is intact.
        let head = store.read_head().unwrap().unwrap();
        let assets = store.read_revision(&head).unwrap().assets;
        let error = || {
            let errors = missing_head_blobs(&store, &assets);
            assert_eq!(errors.len(), 1);
            assert!(errors[0].contains(&assets[0].hash), "{}", errors[0]);
            errors[0].clone()
        };
        let message = error();
        let (from, to) = message
            .split_once("; to restore it, copy ")
            .and_then(|(_, hint)| hint.split_once(" to "))
            .unwrap();
        fs::copy(from, to).unwrap();
        assert_eq!(cmd_validate(file.clone(), true, false).unwrap(), 0);
        store.delete_asset_blob(&assets[0].hash).unwrap();

        // An edited file can't restore it, so there is no hint.
        fs::write(dir.join("assets/one.png"), b"edited").unwrap();
        assert!(!error().contains("to restore it"));

        // Gone from disk too: still the store error, and no V-01 or V-03, but
        // the file counts as absent so the progress line isn't a tick.
        fs::remove_file(dir.join("assets/one.png")).unwrap();
        assert!(!error().contains("to restore it"));
        let markdown = store.read_working_copy().unwrap();
        let report = check_asset_references(&store, &markdown, &assets).unwrap();
        assert_eq!((report.checked, report.absent), (1, 1));
        assert!(report.findings.is_empty());
        is_integrity_error(false);

        // Reported whether or not the Markdown still references the path.
        fs::write(&file, "# Doc\n").unwrap();
        is_integrity_error(false);

        // An absent asset-blobs/ is only an empty cache when HEAD lists nothing.
        fs::remove_dir(store.asset_blobs_dir()).unwrap();
        is_integrity_error(false);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_validate_directory_in_place_of_head_blob_is_an_error() {
        let dir = tmp_dir();
        init_in_dir(&dir);
        let file = dir.join("document.md");
        commit_with_asset(&dir, "one.png", 1, "add one");
        let store = Store::open_for_file(&file).unwrap();
        let head = store.read_head().unwrap().unwrap();
        let assets = store.read_revision(&head).unwrap().assets;
        store.delete_asset_blob(&assets[0].hash).unwrap();
        fs::create_dir(store.asset_blob_path(&assets[0].hash)).unwrap();

        // An error with the working file present...
        let err = cmd_validate(file.clone(), false, false).unwrap_err();
        assert!(err.to_string().contains("integrity errors"), "{}", err);
        let errors = missing_head_blobs(&store, &assets);
        assert_eq!(errors.len(), 1);
        let blob_path = store.asset_blob_path(&assets[0].hash);
        let hint = format!(
            "; what is at {blob} is not a file and must be removed; to restore it, copy {file} to {blob}",
            blob = blob_path.display(),
            file = store.root.join("assets/one.png").display(),
        );
        assert!(errors[0].ends_with(&hint), "{}", errors[0]);

        // ...and without it, where V-03 must not suggest copying a directory.
        fs::remove_file(dir.join("assets/one.png")).unwrap();
        assert_eq!(asset_findings(&dir), []);
        assert!(cmd_validate(file, false, false).is_err());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_validate_ignores_blobs_only_older_revisions_list() {
        let dir = tmp_dir();
        init_in_dir(&dir);
        let file = dir.join("document.md");
        commit_with_asset(&dir, "one.png", 1, "add one");
        commit_with_asset(&dir, "two.png", 2, "swap to two");
        fs::remove_file(dir.join("assets/one.png")).unwrap();

        // The old blob is kept with no file on disk: nothing to report.
        let store = Store::open_for_file(&file).unwrap();
        assert_eq!(store.list_asset_blob_hashes().unwrap().len(), 2);
        assert_eq!(cmd_validate(file.clone(), true, false).unwrap(), 0);

        // Nor is it a problem once gc prunes it.
        cmd_gc(file.clone(), true, None, true).unwrap();
        assert_eq!(store.list_asset_blob_hashes().unwrap().len(), 1);
        assert_eq!(cmd_validate(file, true, false).unwrap(), 0);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_validate_shared_assets_dir_has_no_cross_document_warnings() {
        let dir = tmp_dir();
        init_in_dir(&dir);
        commit_with_asset(&dir, "one.png", 1, "add one");

        let other = dir.join("other.md");
        cmd_new(&other, true).unwrap();
        fs::write(dir.join("assets/two.png"), b"two").unwrap();
        fs::write(&other, "![b](assets/two.png)\n").unwrap();
        cmd_commit(other.clone(), Some("add two"), true).unwrap();

        let document = dir.join("document.md");
        assert_eq!(cmd_validate(document.clone(), true, false).unwrap(), 0);
        assert_eq!(cmd_validate(other.clone(), true, false).unwrap(), 0);

        // Losing one document's asset is that document's problem only.
        fs::remove_file(dir.join("assets/two.png")).unwrap();
        assert_eq!(cmd_validate(document, true, false).unwrap(), 0);
        assert_eq!(cmd_validate(other, false, false).unwrap(), 1);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_validate_bad_assets_dirs_reports_config_error() {
        let dir = tmp_dir();
        init_in_dir(&dir);
        let file = dir.join("document.md");
        let store = Store::open_for_file(&file).unwrap();
        let mut config = store.read_config().unwrap();
        config.document.assets_dirs = Some(vec!["/elsewhere".into()]);
        store.write_config(&config).unwrap();
        fs::write(&file, "![a](assets/a.png)\n").unwrap();

        let err = cmd_validate(file, false, false).unwrap_err();
        assert!(err.to_string().contains("integrity errors"), "{}", err);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_validate_head_pointing_at_a_content_blob_is_an_error() {
        let dir = tmp_dir();
        init_in_dir(&dir);
        let file = dir.join("document.md");
        commit_with_asset(&dir, "one.png", 1, "add one");
        let store = Store::open_for_file(&file).unwrap();
        let head = store.read_head().unwrap().unwrap();
        let content_hash = store.read_revision(&head).unwrap().content_hash;
        fs::write(store.verso_dir().join("HEAD"), content_hash).unwrap();

        assert!(cmd_validate(file, false, false).is_err());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_validate_json_shape() {
        let findings = [
            ValidateFinding {
                rule: Rule::V02,
                severity: Severity::Warning,
                line: Some(3),
                message: "link #instalation matches no heading".into(),
                suggestion: Some("#installation".into()),
            },
            ValidateFinding {
                rule: Rule::Content,
                severity: Severity::Warning,
                line: Some(9),
                message: "link #zzz matches no heading".into(),
                suggestion: None,
            },
            ValidateFinding {
                rule: Rule::Store,
                severity: Severity::Info,
                line: None,
                message: "note".into(),
                suggestion: None,
            },
        ];
        let json = validate_json(&["bad object".into()], &["missing file".into()], &findings);
        assert_eq!(
            json,
            serde_json::json!([
                {"rule": "store", "severity": "error", "line": null, "message": "bad object"},
                {"rule": "store", "severity": "warning", "line": null, "message": "missing file"},
                {"rule": "V-02", "severity": "warning", "line": 3,
                 "message": "link #instalation matches no heading", "suggestion": "#installation"},
                {"rule": "content", "severity": "warning", "line": 9,
                 "message": "link #zzz matches no heading"},
                {"rule": "store", "severity": "info", "line": null, "message": "note"},
            ])
        );
    }

    #[test]
    fn test_validate_strict_passes_fresh_document() {
        // A new document has no assets dir yet; that note must not trip --strict.
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");

        let file = dir.join("document.md");
        cmd_new(&file, true).unwrap();
        let store = Store::open_for_file(&file).unwrap();
        store
            .overwrite_working_copy("# Setup\n\n## Setup\n\n[a](#setup) [b](#setup-1)\n")
            .unwrap();
        cmd_commit(file.clone(), Some("initial"), true).unwrap();

        assert_eq!(cmd_validate(file.clone(), true, false).unwrap(), 0);
        assert_eq!(cmd_validate(file, true, true).unwrap(), 0);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_validate_missing_working_copy_warns() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");

        let file = dir.join("document.md");
        cmd_new(&file, true).unwrap();
        fs::remove_file(&file).unwrap();

        assert_eq!(cmd_validate(file, false, false).unwrap(), 1);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_validate_no_store_returns_error() {
        let dir = tmp_dir();
        // No store initialized — open_for_file should fail
        let result = cmd_validate(dir.join("document.md"), false, false);
        assert!(result.is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    // ---------------------------------------------------------------------------
    // push_is_up_to_date tests
    // ---------------------------------------------------------------------------

    #[test]
    fn test_push_up_to_date_when_nothing_to_push() {
        assert!(push_is_up_to_date(&[], Some("abc"), "abc", &[], &[], &[]));
    }

    #[test]
    fn test_push_not_up_to_date_when_has_new_revisions() {
        let rev = serde_json::json!({"revisionData": "x", "contentBlob": "y"});
        assert!(!push_is_up_to_date(
            &[rev],
            Some("abc"),
            "abc",
            &[],
            &[],
            &[]
        ));
    }

    #[test]
    fn test_push_not_up_to_date_when_heads_differ() {
        assert!(!push_is_up_to_date(&[], Some("old"), "new", &[], &[], &[]));
    }

    #[test]
    fn test_push_not_up_to_date_when_server_head_missing() {
        assert!(!push_is_up_to_date(&[], None, "abc", &[], &[], &[]));
    }

    #[test]
    fn test_push_not_up_to_date_when_has_comments() {
        // Regression: comments exist locally but no new revisions — must push.
        let comment = serde_json::json!({"id": "c1", "body": "hi"});
        assert!(!push_is_up_to_date(
            &[],
            Some("abc"),
            "abc",
            &[comment],
            &[],
            &[]
        ));
    }

    #[test]
    fn test_push_not_up_to_date_when_has_suggestions() {
        let suggestion = serde_json::json!({"id": "s1", "type": "suggestion"});
        assert!(!push_is_up_to_date(
            &[],
            Some("abc"),
            "abc",
            &[],
            &[suggestion],
            &[]
        ));
    }

    #[test]
    fn test_push_not_up_to_date_when_has_assets() {
        let asset = serde_json::json!({"hash": "abc", "size": 10, "content": ""});
        assert!(!push_is_up_to_date(
            &[],
            Some("abc"),
            "abc",
            &[],
            &[],
            &[asset]
        ));
    }

    // ---------------------------------------------------------------------------
    // format_first_share_result tests
    // ---------------------------------------------------------------------------

    #[test]
    fn test_format_first_share_result_url_is_first_line() {
        let output = format_first_share_result(
            "https://vso.pub/d/abc123/doc",
            Path::new("doc.md"),
            "origin",
        );
        let mut lines = output.lines();
        assert_eq!(lines.next().unwrap(), "https://vso.pub/d/abc123/doc");
        assert_eq!(
            lines.next().unwrap(),
            "Pull comments back with: verso pull doc.md"
        );
        assert!(lines.next().is_none());
    }

    #[test]
    fn test_pull_hint_names_a_non_default_remote() {
        assert_eq!(
            pull_hint(Path::new("doc.md"), "review", false),
            "verso pull doc.md review"
        );
        assert_eq!(
            pull_hint(Path::new("doc.md"), "origin", false),
            "verso pull doc.md"
        );
    }

    #[test]
    fn test_pull_hint_ends_options_before_a_leading_hyphen() {
        assert_eq!(
            pull_hint(Path::new("-draft.md"), "origin", false),
            "verso pull -- -draft.md"
        );
        assert_eq!(
            pull_hint(Path::new("doc.md"), "-r", false),
            "verso pull -- doc.md -r"
        );
    }

    #[test]
    fn test_pull_hint_posix_quoting() {
        assert_eq!(
            pull_hint(Path::new("my notes.md"), "origin", false),
            "verso pull 'my notes.md'"
        );
        assert_eq!(
            pull_hint(Path::new("it's.md"), "origin", false),
            "verso pull 'it'\\''s.md'"
        );
        assert_eq!(
            pull_hint(Path::new("a&b.md"), "origin", false),
            "verso pull 'a&b.md'"
        );
    }

    #[test]
    fn test_pull_hint_powershell_quoting() {
        assert_eq!(
            pull_hint(Path::new("notes&draft.md"), "origin", true),
            "verso pull 'notes&draft.md'"
        );
        assert_eq!(
            pull_hint(Path::new("it's.md"), "origin", true),
            "verso pull 'it''s.md'"
        );
        assert_eq!(
            pull_hint(Path::new("my notes.md"), "origin", true),
            "verso pull 'my notes.md'"
        );
        assert_eq!(
            pull_hint(Path::new("@draft.md"), "origin", true),
            "verso pull '@draft.md'"
        );
        assert_eq!(
            pull_hint(Path::new("@draft.md"), "origin", false),
            "verso pull @draft.md"
        );
    }

    // ---------------------------------------------------------------------------
    // format_push_result tests
    // ---------------------------------------------------------------------------

    fn not_fast_forward() -> anyhow::Error {
        let message = "server error: not a fast-forward: 648b4aba72ad is not a descendant of \
                       1c14f8e8d57b";
        NotFastForward {
            message: message.to_string(),
        }
        .into()
    }

    /// What `verso push` fails with when the server answers with `errors`.
    async fn push_error(errors: serde_json::Value) -> String {
        let app = axum::Router::new().route(
            "/graphql",
            axum::routing::post(move |axum::Json(req): axum::Json<serde_json::Value>| {
                let push = req["query"].as_str().unwrap().contains("push(");
                let answer = match push {
                    true => serde_json::json!({ "data": null, "errors": errors }),
                    false => serde_json::json!({ "data": { "document": { "head": null } } }),
                };
                async move { axum::Json(answer) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let dir = setup_doc("# Hi\n");
        let doc = dir.join("document.md");
        let remote = verso_core::store::RemoteConfig {
            url,
            doc_id: "doc123456789".to_string(),
            ..Default::default()
        };
        write_remote(&Store::open_for_file(&doc).unwrap(), "origin", &remote).unwrap();
        let err = cmd_server_push(doc, None, true).await.unwrap_err();
        fs::remove_dir_all(&dir).unwrap();
        format!("{err:#}")
    }

    #[tokio::test]
    async fn test_push_recognizes_a_conflict_by_code_or_old_text() {
        let old = "not a fast-forward: a is not a descendant of b";
        for error in [
            serde_json::json!({ "message": "Zu spät", "extensions": { "code": "CONFLICT" } }),
            serde_json::json!({ "message": old }),
            serde_json::json!({ "message": old, "extensions": { "code": null } }),
        ] {
            let msg = push_error(serde_json::json!([error])).await;
            let text = error["message"].as_str().unwrap();
            assert!(
                msg.starts_with(&format!("push rejected: server error: {text}\n")),
                "{msg}"
            );
            assert!(msg.contains("    verso pull "), "{msg}");
            assert!(msg.ends_with("see: verso guide merge"), "{msg}");
        }
    }

    #[tokio::test]
    async fn test_push_recognizes_a_conflict_among_several_errors() {
        let msg = push_error(serde_json::json!([
            { "message": "first" },
            { "message": "second", "extensions": { "code": "CONFLICT" } },
        ]))
        .await;
        assert!(
            msg.starts_with("push rejected: server error: first; second\n"),
            "{msg}"
        );
    }

    #[tokio::test]
    async fn test_push_leaves_errors_that_quote_a_conflict_alone() {
        let old = "not a fast-forward: a is not a descendant of b";
        for code in ["SOMETHING_NEW", "TOO_MANY_IDS"] {
            let error = serde_json::json!({ "message": old, "extensions": { "code": code } });
            let msg = push_error(serde_json::json!([error])).await;
            assert_eq!(msg, format!("server error: {old}"));
        }
        // Without a code, the text counts only at the start.
        let quoted = "bad file name 'not a fast-forward: notes.md'";
        let msg = push_error(serde_json::json!([{ "message": quoted }])).await;
        assert_eq!(msg, format!("server error: {quoted}"));
    }

    #[test]
    fn test_push_rejection_hint_names_recovery_and_guide() {
        let e = not_fast_forward();
        let msg = format!(
            "{:#}",
            push_rejection_hint(e, Path::new("my doc.md"), "origin", false)
        );
        assert!(msg.contains("not a fast-forward: 648b4aba72ad"), "{msg}");
        assert!(msg.contains("\n    verso pull 'my doc.md'\n"), "{msg}");
        assert!(msg.contains("if pull reports Diverged"), "{msg}");
        assert!(
            msg.contains("\n    verso merge 'my doc.md' <remote-rev>\n"),
            "{msg}"
        );
        assert!(msg.contains("\n    verso push 'my doc.md'\n"), "{msg}");
        assert!(msg.ends_with("see: verso guide merge"), "{msg}");
    }

    #[test]
    fn test_push_rejection_hint_keeps_remote_and_guards_hyphens() {
        let e = not_fast_forward();
        let msg = format!(
            "{:#}",
            push_rejection_hint(e, Path::new("-draft.md"), "-r", false)
        );
        assert!(msg.contains("verso pull -- -draft.md -r\n"), "{msg}");
        assert!(
            msg.contains("verso merge -- -draft.md <remote-rev>"),
            "{msg}"
        );
        assert!(msg.contains("verso push -- -draft.md -r\n"), "{msg}");

        let e = not_fast_forward();
        let msg = format!(
            "{:#}",
            push_rejection_hint(e, Path::new("doc.md"), "backup", false)
        );
        assert!(msg.contains("verso pull doc.md backup\n"), "{msg}");
        assert!(msg.contains("verso push doc.md backup\n"), "{msg}");
    }

    #[test]
    fn test_push_rejection_hint_uses_powershell_quoting_on_windows() {
        let e = not_fast_forward();
        let msg = format!(
            "{:#}",
            push_rejection_hint(e, Path::new("it's.md"), "origin", true)
        );
        assert!(msg.contains("verso pull 'it''s.md'\n"), "{msg}");
        assert!(msg.contains("verso merge 'it''s.md' <remote-rev>"), "{msg}");

        let e = not_fast_forward();
        let msg = format!(
            "{:#}",
            push_rejection_hint(e, Path::new("@draft.md"), "origin", true)
        );
        assert!(msg.contains("verso push '@draft.md'\n"), "{msg}");
    }

    #[test]
    fn test_push_rejection_hint_needs_a_server_error() {
        // Only the server's rejection counts, not the phrase anywhere.
        let e = anyhow::anyhow!("failed to read 'not a fast-forward: notes.md'");
        let msg = format!(
            "{:#}",
            push_rejection_hint(e, Path::new("doc.md"), "origin", false)
        );
        assert_eq!(msg, "failed to read 'not a fast-forward: notes.md'");
    }

    #[test]
    fn test_divergence_message_names_the_file() {
        let local = "648b4aba72ad".repeat(5);
        let remote = "1c14f8e8d57b".repeat(5);
        assert_eq!(
            format_divergence(
                Path::new("notes/my doc.md"),
                "origin",
                &local,
                &remote,
                HistoryRelation::Related,
                false
            ),
            "Diverged: local 648b4aba72ad and remote 1c14f8e8d57b\n\
             Run `verso merge 'notes/my doc.md' 1c14f8e8d57b` to reconcile, \
             then `verso push 'notes/my doc.md'`.\n\
             see: verso guide merge\n"
        );
        assert!(format_divergence(
            Path::new("it's.md"),
            "origin",
            &local,
            &remote,
            HistoryRelation::Related,
            true
        )
        .contains(
            "`verso merge 'it''s.md' 1c14f8e8d57b` to reconcile, then `verso push 'it''s.md'`"
        ),);
        assert!(format_divergence(
            Path::new("-d.md"),
            "-r",
            &local,
            &remote,
            HistoryRelation::Related,
            false
        )
        .contains(
            "`verso merge -- -d.md 1c14f8e8d57b` to reconcile, then `verso push -- -d.md -r`"
        ),);
    }

    #[test]
    fn test_push_rejection_hint_leaves_other_errors_alone() {
        let e = anyhow::anyhow!("failed to reach server");
        let msg = format!(
            "{:#}",
            push_rejection_hint(e, Path::new("doc.md"), "origin", false)
        );
        assert_eq!(msg, "failed to reach server");
    }

    #[test]
    fn test_missing_remote_errors_name_guide() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::init(dir.path(), "doc").unwrap();
        let err = format!("{:#}", read_remote(&store, "origin").unwrap_err());
        assert!(err.ends_with("see: verso guide remotes"), "{err}");
        let err = format!("{:#}", remove_remote(&store, "origin").unwrap_err());
        assert_eq!(
            err,
            "remote 'origin' not found (this document has no remotes)"
        );
        for name in ["origin", "backup"] {
            write_remote(
                &store,
                name,
                &verso_core::store::RemoteConfig {
                    url: "https://vso.pub".into(),
                    doc_id: "abc".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        let err = format!("{:#}", remove_remote(&store, "orign").unwrap_err());
        assert_eq!(err, "remote 'orign' not found (configured: backup, origin)");
    }

    #[test]
    fn test_format_push_result_prints_bare_url_when_already_up_to_date() {
        let result = PushToRemoteResult {
            url: "https://vso.pub/d/abc123/doc".to_string(),
            already_up_to_date: true,
            server_head: "abc123".to_string(),
        };
        let output = format_push_result(&result);
        assert_eq!(output.trim(), "https://vso.pub/d/abc123/doc");
    }

    #[test]
    fn test_format_push_result_prints_bare_url_when_pushed() {
        let result = PushToRemoteResult {
            url: "https://vso.pub/d/abc123/doc".to_string(),
            already_up_to_date: false,
            server_head: "deadbeef".to_string(),
        };
        let output = format_push_result(&result);
        assert_eq!(output.trim(), "https://vso.pub/d/abc123/doc");
    }

    // ---------------------------------------------------------------------------
    // collect_asset_blobs tests
    // ---------------------------------------------------------------------------

    fn asset_rev_object(entries: &[(&str, &str, u64)]) -> serde_json::Value {
        let assets: Vec<verso_core::objects::AssetEntry> = entries
            .iter()
            .map(|(p, h, n)| verso_core::objects::AssetEntry {
                path: p.to_string(),
                hash: h.to_string(),
                size: *n,
            })
            .collect();
        let rev = verso_core::objects::Revision {
            rev_id: "r".repeat(64),
            parents: vec![],
            contributor: "alice".into(),
            message: None,
            content_hash: "c".repeat(64),
            assets,
            created_at: "2025-01-01T00:00:00Z".into(),
            session: None,
        };
        serde_json::json!({ "revisionData": rev.to_storage_format(), "contentBlob": "" })
    }

    #[test]
    fn test_collect_asset_blobs_reads_referenced_blobs_once() {
        let dir = setup_doc("# Title\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let data = b"fake-image-bytes";
        let (hash, _) = verso_core::objects::compute_asset_hash(data);
        store.store_asset_blob(&hash, data).unwrap();

        let objects = [
            asset_rev_object(&[("a.png", &hash, data.len() as u64)]),
            asset_rev_object(&[("copy/a.png", &hash, data.len() as u64)]),
        ];
        let blobs = collect_asset_blobs(&store, &objects, true, &Default::default()).unwrap();
        assert_eq!(blobs.len(), 1);
        assert_eq!(blobs[0]["hash"], hash);
        assert_eq!(blobs[0]["size"], data.len() as i64);
        assert_eq!(
            blobs[0]["content"],
            base64::engine::general_purpose::STANDARD.encode(data)
        );
        assert!(blobs[0].get("path").is_none());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_collect_asset_blobs_excludes_remote_known_hashes() {
        let dir = setup_doc("# Title\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let (old, new) = (b"old-image".as_slice(), b"new-image".as_slice());
        let (old_hash, _) = verso_core::objects::compute_asset_hash(old);
        let (new_hash, _) = verso_core::objects::compute_asset_hash(new);
        store.store_asset_blob(&old_hash, old).unwrap();
        store.store_asset_blob(&new_hash, new).unwrap();
        let objects = [asset_rev_object(&[
            ("a.png", &old_hash, old.len() as u64),
            ("b.png", &new_hash, new.len() as u64),
        ])];
        let known: std::collections::HashSet<String> = [old_hash].into();
        let blobs = collect_asset_blobs(&store, &objects, false, &known).unwrap();
        assert_eq!(blobs.len(), 1);
        assert_eq!(blobs[0]["hash"], new_hash);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_restore_fast_forward_assets() {
        let dir = setup_doc("# Title\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let head = store.read_head().unwrap().unwrap();
        let base = store.read_revision(&head).unwrap();
        let mk = |parent: &str, data: &[u8]| {
            let (hash, size) = verso_core::objects::compute_asset_hash(data);
            store.store_asset_blob(&hash, data).unwrap();
            let assets = vec![verso_core::objects::AssetEntry {
                path: "img/a.png".into(),
                hash,
                size,
            }];
            let parents = vec![parent.to_string()];
            let rev_id = verso_core::objects::Revision::compute_id(
                &parents,
                &base.contributor,
                base.message.as_deref(),
                &base.content_hash,
                &assets,
            );
            let rev = verso_core::objects::Revision {
                rev_id: rev_id.clone(),
                parents,
                assets,
                ..base.clone()
            };
            store.store_revision(&rev).unwrap();
            rev_id
        };
        let r1 = mk(&head, b"v1");
        let r2 = mk(&r1, b"v2");
        let file = dir.join("img/a.png");

        // Fresh store: the missing file is written.
        restore_fast_forward_assets(&store, None, &r1).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"v1");
        // Unmodified file is replaced by the new revision's bytes.
        restore_fast_forward_assets(&store, Some(&r1), &r2).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"v2");
        // A locally modified file is kept.
        fs::write(&file, b"mine").unwrap();
        restore_fast_forward_assets(&store, Some(&r2), &r1).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"mine");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Store a revision child of `parent` listing one asset, plus its blob.
    fn mk_asset_rev(store: &Store, parent: &str, path: &str, data: &[u8]) -> String {
        let base = store.read_revision(parent).unwrap();
        let (hash, size) = verso_core::objects::compute_asset_hash(data);
        store.store_asset_blob(&hash, data).unwrap();
        let assets = vec![verso_core::objects::AssetEntry {
            path: path.into(),
            hash,
            size,
        }];
        let parents = vec![parent.to_string()];
        let rev_id = verso_core::objects::Revision::compute_id(
            &parents,
            &base.contributor,
            base.message.as_deref(),
            &base.content_hash,
            &assets,
        );
        let rev = verso_core::objects::Revision {
            rev_id: rev_id.clone(),
            parents,
            assets,
            ..base
        };
        store.store_revision(&rev).unwrap();
        rev_id
    }

    /// Mock server: answers `document` queries with `server_head` (null when
    /// None), `pull` with `pull`, and the other operations with fixed results;
    /// records each request's JSON body.
    async fn recording_remote(
        store: &Store,
        server_head: Option<String>,
        pull: serde_json::Value,
    ) -> std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>> {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log2 = log.clone();
        let app = axum::Router::new().route(
            "/graphql",
            axum::routing::post(move |axum::Json(req): axum::Json<serde_json::Value>| {
                let log = log2.clone();
                let server_head = server_head.clone();
                let pull = pull.clone();
                async move {
                    let q = req["query"].as_str().unwrap_or("").to_string();
                    let input = req["variables"]["input"].clone();
                    log.lock().unwrap().push(req);
                    let data = if q.contains("document(") {
                        let document = server_head.map(|head| serde_json::json!({ "head": head }));
                        serde_json::json!({ "document": document })
                    } else if q.contains("push(") {
                        serde_json::json!({ "push": { "head": input["newHead"], "revisionCount": 1 } })
                    } else if q.contains("createDocument(") {
                        let head = &input["initialHead"];
                        serde_json::json!({ "createDocument": { "id": "new123456789", "head": head } })
                    } else if q.contains("capabilities") {
                        serde_json::json!({ "capabilities": { "features": ["ownerKeys"] } })
                    } else if q.contains("documentByOwnerKey(") {
                        serde_json::json!({ "documentByOwnerKey": { "id": "new123456789" } })
                    } else if q.contains("deleteDocument(") {
                        serde_json::json!({ "deleteDocument": { "id": "new123456789" } })
                    } else if q.contains("documentSyncStates(") {
                        serde_json::json!({ "documentSyncStates": [
                            { "docId": "doc123456789", "head": null, "commentsDigest": "d" },
                        ] })
                    } else {
                        serde_json::json!({ "pull": pull })
                    };
                    axum::Json(serde_json::json!({ "data": data }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        write_remote(
            store,
            "origin",
            &verso_core::store::RemoteConfig {
                url: format!("http://{}", addr),
                doc_id: "doc123456789".to_string(),
                ..Default::default()
            },
        )
        .unwrap();
        log
    }

    #[tokio::test]
    async fn test_push_uploads_missing_blobs_and_second_push_uploads_none() {
        let dir = setup_doc("# Title\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let head = store.read_head().unwrap().unwrap();
        let r1 = mk_asset_rev(&store, &head, "a.png", b"v1");
        let r2 = mk_asset_rev(&store, &r1, "a.png", b"v2");
        store.write_head(&r2).unwrap();
        let hash = |d: &[u8]| verso_core::objects::compute_asset_hash(d).0;
        let sent = |log: &std::sync::Mutex<Vec<serde_json::Value>>| -> Vec<String> {
            let log = log.lock().unwrap();
            let req = log
                .iter()
                .rev()
                .find(|r| r["query"].as_str().unwrap().contains("push("))
                .unwrap();
            let mut v: Vec<String> = req["variables"]["input"]["assetBlobs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|b| b["hash"].as_str().unwrap().to_string())
                .collect();
            v.sort();
            v
        };

        // Fresh server: every referenced blob uploads.
        let log = recording_remote(&store, None, serde_json::json!({})).await;
        push_to_remote(&store, "origin").await.unwrap();
        let mut want = vec![hash(b"v1"), hash(b"v2")];
        want.sort();
        assert_eq!(sent(&log), want);

        // Server already holds r1 (and its blob): only v2 uploads.
        let log = recording_remote(&store, Some(r1.clone()), serde_json::json!({})).await;
        push_to_remote(&store, "origin").await.unwrap();
        assert_eq!(sent(&log), vec![hash(b"v2")]);

        // Server already at HEAD: nothing is uploaded (and no push is sent).
        let log = recording_remote(&store, Some(r2.clone()), serde_json::json!({})).await;
        let res = push_to_remote(&store, "origin").await.unwrap();
        assert!(res.already_up_to_date);
        assert!(!log
            .lock()
            .unwrap()
            .iter()
            .any(|r| r["query"].as_str().unwrap().contains("push(")));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_batch_assets_fills_up_to_the_limit() {
        // Encoded sizes: a = 4, b = 4, c = 8, d = 400 (over the limit alone).
        let assets = [("a", 3), ("b", 1), ("c", 6), ("d", 300)]
            .map(|(h, n)| (h.to_string(), n))
            .into();
        assert_eq!(
            batch_assets(&assets, 8),
            vec![vec!["d"], vec!["c"], vec!["a", "b"]]
        );
        assert!(batch_assets(&Default::default(), 8).is_empty());

        // Many tiny blobs are also split by count.
        let empty = (0..=MAX_BATCH_HASHES).map(|n| (format!("{n:064}"), 0));
        let sizes: Vec<usize> = batch_assets(&empty.collect(), 8)
            .iter()
            .map(Vec::len)
            .collect();
        assert_eq!(sizes, vec![MAX_BATCH_HASHES, 1]);
    }

    /// A server capping assets at `limit` encoded bytes per request. It holds
    /// `src`'s history, with `heads[0]` as its head; each later head takes
    /// over after one more pull that returned blobs. Returns the store of a
    /// client that has nothing yet, and the request log.
    async fn capped_remote(
        src: Store,
        heads: Vec<String>,
        limit: usize,
    ) -> (
        tempfile::TempDir,
        Store,
        std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    ) {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log2 = log.clone();
        let src = std::sync::Arc::new(src);
        let served = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let app = axum::Router::new().route(
            "/graphql",
            axum::routing::post(move |axum::Json(req): axum::Json<serde_json::Value>| {
                let (src, log, served, heads) =
                    (src.clone(), log2.clone(), served.clone(), heads.clone());
                async move {
                    use std::sync::atomic::Ordering;
                    let n = served.load(Ordering::SeqCst).min(heads.len() - 1);
                    let head = &heads[n];
                    let input = &req["variables"]["input"];
                    let hashes = |k: &str| -> Option<Vec<String>> {
                        serde_json::from_value(input[k].clone()).unwrap()
                    };
                    let skip = hashes("haveAssetHashes").unwrap_or_default();
                    let want = hashes("wantAssetHashes");
                    let revs = match parse_assets_mode(input["assetsScope"].as_str().unwrap()) {
                        Ok(AssetsMode::Head) => vec![head.clone()],
                        Ok(AssetsMode::Recent(n)) => {
                            graph::select_recent(&src, head, n as usize).unwrap()
                        }
                        _ => collect_revision_ids(&src, head).unwrap(),
                    };
                    let mut blobs = std::collections::BTreeMap::new();
                    if req["query"].as_str().unwrap().contains("assetBlobs") {
                        for a in revs
                            .iter()
                            .flat_map(|r| src.read_revision(r).unwrap().assets)
                            .filter(|a| !skip.contains(&a.hash))
                            .filter(|a| want.as_ref().is_none_or(|w| w.contains(&a.hash)))
                        {
                            let bytes = fs::read(src.asset_blob_path(&a.hash)).unwrap();
                            let content = base64::engine::general_purpose::STANDARD.encode(&bytes);
                            blobs.insert(a.hash, (bytes.len(), content));
                        }
                    }
                    log.lock().unwrap().push(req.clone());
                    if blobs.values().map(|(_, c)| c.len()).sum::<usize>() > limit {
                        return axum::Json(serde_json::json!({ "data": null, "errors": [{
                            "message": "Pull is too large",
                            "extensions": { "code": "PULL_TOO_LARGE", "limit": limit },
                        }]}));
                    }
                    if !blobs.is_empty() {
                        served.fetch_add(1, Ordering::SeqCst);
                    }
                    let blobs: Vec<_> = blobs
                        .iter()
                        .map(|(h, (n, c))| serde_json::json!({"hash": h, "size": n, "content": c}))
                        .collect();
                    axum::Json(serde_json::json!({ "data": { "pull": {
                        "head": head,
                        "objects": collect_revision_objects(&src, head, None).unwrap(),
                        "comments": [], "suggestions": [], "contributors": [],
                        "assetBlobs": blobs,
                    }}}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let store = Store::init(dir.path(), "document").unwrap();
        write_remote(
            &store,
            "origin",
            &verso_core::store::RemoteConfig {
                url: format!("http://{}", addr),
                doc_id: "doc123456789".to_string(),
                ..Default::default()
            },
        )
        .unwrap();
        (dir, store, log)
    }

    /// `[r1, r2, r3]`, each replacing one asset with `v1`, `v2`, `v3`
    /// (4 encoded bytes each).
    fn three_asset_revs(dir: &Path) -> (Store, Vec<String>) {
        let src = Store::open_for_file(&dir.join("document.md")).unwrap();
        let mut parent = src.read_head().unwrap().unwrap();
        let mut revs = Vec::new();
        for data in [b"v1", b"v2", b"v3"] {
            parent = mk_asset_rev(&src, &parent, "assets/a.png", data);
            revs.push(parent.clone());
        }
        (src, revs)
    }

    fn blob_hashes(data: &[&[u8]]) -> std::collections::BTreeSet<String> {
        data.iter()
            .map(|d| verso_core::objects::compute_asset_hash(d).0)
            .collect()
    }

    fn cached(store: &Store) -> std::collections::BTreeSet<String> {
        store
            .list_asset_blob_hashes()
            .unwrap()
            .into_iter()
            .collect()
    }

    #[tokio::test]
    async fn test_pull_falls_back_to_batches_when_too_large() {
        let dir = setup_doc("# Title\n");
        let (src, revs) = three_asset_revs(&dir);
        let (_tmp, store, _) = capped_remote(src, vec![revs[2].clone()], 4).await;
        let outcome = pull_from_remote(&store, "origin").await.unwrap();
        assert!(matches!(outcome, PullOutcome::FastForwarded { .. }));
        assert_eq!(cached(&store), blob_hashes(&[b"v1", b"v2", b"v3"]));
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Sends every operation in `remote_api`, with every kind of input object.
    /// `graphql_post` checks each request against `spec/sync.graphql`.
    #[tokio::test]
    async fn test_every_operation_sends_valid_input() {
        let dir = setup_doc("# Title\n\nA line.\n");
        let doc = dir.join("document.md");
        cmd_comment_add(doc.clone(), "Hm", None, None, None, None, true).unwrap();
        cmd_suggest_create(doc.clone(), &AnchorTarget::Line(3), "Another line.", true).unwrap();
        let (src, revs) = three_asset_revs(&dir);
        src.write_head(&revs[2]).unwrap();
        src.append_contributor(&Contributor {
            id: verso_core::objects::compute_agent_contributor_id("test@test.com", "claude"),
            name: "Test".to_string(),
            email: "test@test.com".to_string(),
            agent: Some("claude".to_string()),
        })
        .unwrap();
        // Sent without its malformed agent.
        src.append_contributor(&Contributor {
            id: verso_core::objects::compute_contributor_id("bob@test.com"),
            name: "Bob".to_string(),
            email: "bob@test.com".to_string(),
            agent: Some(" claude".to_string()),
        })
        .unwrap();
        // Not sent: servers reject a record for a reserved identity.
        src.append_contributor(&Contributor {
            id: "anonymous".to_string(),
            name: "Anonymous".to_string(),
            email: String::new(),
            agent: None,
        })
        .unwrap();

        let log = recording_remote(&src, None, serde_json::json!({})).await;
        let url = read_remote(&src, "origin").unwrap().url;
        let mut opts = share_opts(Some((url.clone(), ServerSource::Flag)));
        opts.remote_name = "new";
        cmd_share_inner(doc, opts, &mut std::io::empty())
            .await
            .unwrap();
        let key = owner_keys::find(&url, "new123456789").unwrap().unwrap().key;
        let found = owner_keys::document_of(&graphql_url(&url), &key).await;
        assert_eq!(found.unwrap().as_deref(), Some("new123456789"));
        let target = format!("{url}/d/new123456789");
        crate::unshare::run(&target, None, true, true)
            .await
            .unwrap();
        push_to_remote(&src, "origin").await.unwrap();
        let ids = std::collections::HashSet::from(["doc123456789"]);
        let states = crate::coordinator::fetch_states(&url, &ids).await.unwrap();
        assert_eq!(states["doc123456789"].head, None);
        let mut sent = log.lock().unwrap().clone();

        // A pull over the server's cap, so that it is repeated in batches.
        let (_tmp, store, log) = capped_remote(src, vec![revs[2].clone()], 4).await;
        pull_from_remote(&store, "origin").await.unwrap();
        sent.extend(log.lock().unwrap().iter().cloned());

        let texts: std::collections::BTreeSet<&str> =
            sent.iter().map(|r| r["query"].as_str().unwrap()).collect();
        for operation in remote_api::ALL {
            assert!(texts.contains(operation.text()), "not sent: {operation:?}");
        }
        // An empty list would hide a mistake in its items.
        for operation in [remote_api::CREATE_DOCUMENT, remote_api::PUSH] {
            let request = sent.iter().find(|r| r["query"] == operation.text());
            let input = &request.unwrap()["variables"]["input"];
            for list in [
                "objects",
                "comments",
                "suggestions",
                "assetBlobs",
                "contributors",
            ] {
                let items = input[list].as_array().unwrap();
                assert!(!items.is_empty(), "{list} in {operation:?}");
            }
            let contributors = input["contributors"].as_array().unwrap();
            assert!(contributors.iter().all(|c| c["id"] != "anonymous"));
            let bob = contributors.iter().find(|c| c["name"] == "Bob").unwrap();
            assert!(bob.get("agent").is_none(), "{bob}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A push landing between batches: the pull finishes at the head it
    /// started from, with that head's blobs and no extra requests.
    #[tokio::test]
    async fn test_batched_pull_is_unaffected_by_a_moving_head() {
        for scope in [AssetsMode::All, AssetsMode::Head] {
            let dir = setup_doc("# Title\n");
            let (src, revs) = three_asset_revs(&dir);
            let old = add_two_asset_head(&src, &revs[2], None);
            let new = mk_asset_rev(&src, &old, "assets/a.png", b"y1");
            let (_tmp, store, log) = capped_remote(src, vec![old.clone(), new], 4).await;
            let PullOutcome::FastForwarded { to, .. } =
                pull_from_remote_scoped(&store, "origin", &scope)
                    .await
                    .unwrap()
            else {
                panic!("expected a fast-forward");
            };
            assert_eq!(to, old);
            let want = match scope {
                AssetsMode::Head => blob_hashes(&[b"x1", b"x2"]),
                _ => blob_hashes(&[b"v1", b"v2", b"v3", b"x1", b"x2"]),
            };
            assert_eq!(cached(&store), want);
            assert_eq!(log.lock().unwrap().len(), 2 + want.len());
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// Give the head two assets, so that `head` alone is over the cap.
    fn add_two_asset_head(src: &Store, parent: &str, sizes: Option<u64>) -> String {
        let one = src
            .read_revision(&mk_asset_rev(src, parent, "assets/a.png", b"x1"))
            .unwrap();
        let two = src
            .read_revision(&mk_asset_rev(src, parent, "assets/b.png", b"x2"))
            .unwrap();
        let mut assets = [one.assets.clone(), two.assets].concat();
        for a in &mut assets {
            a.size = sizes.unwrap_or(a.size);
        }
        let rev_id = Revision::compute_id(
            &one.parents,
            &one.contributor,
            one.message.as_deref(),
            &one.content_hash,
            &assets,
        );
        src.store_revision(&Revision {
            rev_id: rev_id.clone(),
            assets,
            ..one
        })
        .unwrap();
        rev_id
    }

    #[tokio::test]
    async fn test_batched_pull_with_head_scope_only_asks_for_head_blobs() {
        let dir = setup_doc("# Title\n");
        let (src, revs) = three_asset_revs(&dir);
        let head = add_two_asset_head(&src, &revs[2], None);
        let (_tmp, store, log) = capped_remote(src, vec![head], 4).await;
        pull_from_remote_scoped(&store, "origin", &AssetsMode::Head)
            .await
            .unwrap();
        assert_eq!(cached(&store), blob_hashes(&[b"x1", b"x2"]));
        // Refused pull, revisions, then one request per blob of the head.
        assert_eq!(log.lock().unwrap().len(), 4);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn test_batched_pull_with_recent_scope_only_asks_for_blobs_in_scope() {
        let dir = setup_doc("# Title\n");
        let (src, revs) = three_asset_revs(&dir);
        let (_tmp, store, log) = capped_remote(src, vec![revs[2].clone()], 4).await;
        pull_from_remote_scoped(&store, "origin", &AssetsMode::Recent(2))
            .await
            .unwrap();
        assert_eq!(cached(&store), blob_hashes(&[b"v2", b"v3"]));
        // Refused pull, revisions, then one request per blob in scope.
        assert_eq!(log.lock().unwrap().len(), 4);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A pull that fails partway keeps the batches it got, and the next pull
    /// doesn't ask for them again.
    #[tokio::test]
    async fn test_interrupted_batched_pull_resumes() {
        let dir = setup_doc("# Title\n");
        let (src, revs) = three_asset_revs(&dir);
        // Over the cap, but recorded as empty, so it is only refused after
        // the other blobs were sent.
        let big = src
            .read_revision(&mk_asset_rev(&src, &revs[2], "assets/a.png", b"too big"))
            .unwrap();
        let mut assets = big.assets.clone();
        assets[0].size = 0;
        let head = Revision::compute_id(
            &big.parents,
            &big.contributor,
            big.message.as_deref(),
            &big.content_hash,
            &assets,
        );
        src.store_revision(&Revision {
            rev_id: head.clone(),
            assets,
            ..big
        })
        .unwrap();
        let (_tmp, store, log) = capped_remote(src, vec![head], 4).await;

        let got = blob_hashes(&[b"v1", b"v2", b"v3"]);
        assert!(pull_from_remote(&store, "origin").await.is_err());
        assert_eq!(cached(&store), got);
        assert_eq!(store.read_head().unwrap(), None);

        let before = log.lock().unwrap().len();
        assert!(pull_from_remote(&store, "origin").await.is_err());
        let log = log.lock().unwrap();
        for req in &log[before..] {
            let input = &req["variables"]["input"];
            let hashes = |k: &str| -> std::collections::BTreeSet<String> {
                serde_json::from_value(input[k].clone()).unwrap()
            };
            if input["wantAssetHashes"].is_null() {
                assert!(hashes("haveAssetHashes").is_superset(&got), "{input}");
            } else {
                assert!(hashes("wantAssetHashes").is_disjoint(&got), "{input}");
            }
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Batches sized from recorded sizes that are too small get split.
    #[tokio::test]
    async fn test_batched_pull_splits_batches_with_wrong_recorded_sizes() {
        let dir = setup_doc("# Title\n");
        let (src, revs) = three_asset_revs(&dir);
        let head = add_two_asset_head(&src, &revs[2], Some(0));
        let (_tmp, store, _) = capped_remote(src, vec![head], 4).await;
        pull_from_remote(&store, "origin").await.unwrap();
        assert_eq!(
            cached(&store),
            blob_hashes(&[b"v1", b"v2", b"v3", b"x1", b"x2"])
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn test_batched_pull_names_an_asset_over_the_cap() {
        let dir = setup_doc("# Title\n");
        let (src, revs) = three_asset_revs(&dir);
        let (_tmp, store, _) = capped_remote(src, vec![revs[2].clone()], 3).await;
        let Err(err) = pull_from_remote(&store, "origin").await else {
            panic!("expected an error");
        };
        let msg = format!("{err:#}");
        assert!(msg.contains("is larger than the server sends"), "{msg}");
        assert!(msg.contains("Pull is too large"), "{msg}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn test_pull_sends_assets_scope_and_held_hashes() {
        let dir = setup_doc("# Title\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let head = store.read_head().unwrap().unwrap();
        let (held, _) = verso_core::objects::compute_asset_hash(b"held");
        store.store_asset_blob(&held, b"held").unwrap();
        let pull = serde_json::json!({
            "head": head, "objects": [], "comments": [], "suggestions": [],
            "assetBlobs": [], "contributors": [],
        });
        let log = recording_remote(&store, None, pull).await;
        pull_from_remote_scoped(&store, "origin", &AssetsMode::Recent(3))
            .await
            .unwrap();
        pull_from_remote(&store, "origin").await.unwrap();
        let log = log.lock().unwrap();
        let input = |i: usize| log[i]["variables"]["input"].clone();
        assert_eq!(input(0)["assetsScope"], "recent:3");
        assert_eq!(input(1)["assetsScope"], "all");
        assert_eq!(input(0)["haveAssetHashes"], serde_json::json!([held]));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn test_restore_fast_forward_assets_never_touches_files_behind_a_symlink() {
        let dir = setup_doc("# Title\n");
        let outside = tmp_dir();
        fs::write(outside.join("a.png"), b"v1").unwrap();
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let head = store.read_head().unwrap().unwrap();
        let r1 = mk_asset_rev(&store, &head, "assets/a.png", b"v1");
        let r2 = mk_asset_rev(&store, &r1, "assets/a.png", b"v2");
        std::os::unix::fs::symlink(&outside, dir.join("assets")).unwrap();

        assert!(restore_fast_forward_assets(&store, Some(&r1), &r2).is_err());
        assert_eq!(fs::read(outside.join("a.png")).unwrap(), b"v1");
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&outside).unwrap();
    }

    /// The old revision has the same path with a `.` segment.
    #[test]
    fn test_restore_fast_forward_assets_from_an_old_path() {
        let dir = setup_doc("# Title\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let head = store.read_head().unwrap().unwrap();
        let r1 = mk_asset_rev(&store, &head, "assets/./a.png", b"v1");
        let r2 = mk_asset_rev(&store, &r1, "assets/a.png", b"v2");
        let r3 = mk_asset_rev(&store, &r2, "assets\\a.png", b"v3");
        for (old, new, data) in [(&head, &r1, b"v1"), (&r1, &r2, b"v2"), (&r2, &r3, b"v2")] {
            restore_fast_forward_assets(&store, Some(old), new).unwrap();
            assert_eq!(fs::read(dir.join("assets/a.png")).unwrap(), data);
        }
        assert!(!dir.join("assets\\a.png").exists() || cfg!(windows));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_restore_fast_forward_assets_skips_metadata_paths() {
        let dir = setup_doc("# Title\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let head = store.read_head().unwrap().unwrap();
        let before = fs::read(store.verso_dir().join("HEAD")).ok();
        for path in [
            ".verso.document/objects/x",
            ".VERSO.other/y.png",
            "a/.verso/b",
        ] {
            let rev = mk_asset_rev(&store, &head, path, b"zzz");
            restore_fast_forward_assets(&store, None, &rev).unwrap();
            assert!(!dir.join(path).exists(), "{path}");
        }
        assert_eq!(fs::read(store.verso_dir().join("HEAD")).ok(), before);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_restore_fast_forward_assets_keeps_file_when_replacement_is_corrupt() {
        let dir = setup_doc("# Title\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let head = store.read_head().unwrap().unwrap();
        let r1 = mk_asset_rev(&store, &head, "a.png", b"v1");
        let r2 = mk_asset_rev(&store, &r1, "a.png", b"v2");
        restore_fast_forward_assets(&store, None, &r1).unwrap();
        // Corrupt the replacement blob in the cache.
        let (h2, _) = verso_core::objects::compute_asset_hash(b"v2");
        fs::write(store.asset_blob_path(&h2), b"corrupt").unwrap();

        assert!(restore_fast_forward_assets(&store, Some(&r1), &r2).is_err());
        assert_eq!(fs::read(dir.join("a.png")).unwrap(), b"v1");
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains("restore"))
            .collect();
        assert!(leftovers.is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_collect_asset_blobs_empty_without_assets() {
        let dir = setup_doc("# Title\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        assert!(
            collect_asset_blobs(&store, &[asset_rev_object(&[])], true, &Default::default())
                .unwrap()
                .is_empty()
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_collect_asset_blobs_errors_when_blob_missing() {
        let dir = setup_doc("# Title\n");
        let store = Store::open_for_file(&dir.join("document.md")).unwrap();
        let hash = "d".repeat(64);
        let objects = [asset_rev_object(&[("m.png", &hash, 1)])];
        let err = collect_asset_blobs(&store, &objects, true, &Default::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains(&hash), "{err}");
        // A push skips blobs it doesn't hold; the server names any it lacks.
        assert!(
            collect_asset_blobs(&store, &objects, false, &Default::default())
                .unwrap()
                .is_empty()
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_completions_generate_nonempty() {
        use clap_complete::Shell;
        for shell in [Shell::Bash, Shell::Zsh, Shell::Fish] {
            let mut buf = Vec::new();
            clap_complete::generate(shell, &mut Cli::command(), "verso", &mut buf);
            assert!(
                !buf.is_empty(),
                "completion output should be non-empty for {shell:?}"
            );
            let output = String::from_utf8(buf).unwrap();
            assert!(
                output.contains("verso"),
                "completion output should reference the binary name for {shell:?}"
            );
        }
    }

    // ----- validate_pulled_contributor_ids tests -----

    fn known_ids(ids: &[&str]) -> std::collections::HashSet<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn test_validate_pulled_contributor_ids_accepts_registered() {
        let ids = known_ids(&["abc123abc123abc1"]);
        let objects = vec![serde_json::json!({
            "id": "c1",
            "contributor": "abc123abc123abc1",
        })];
        assert!(
            validate_pulled_contributor_ids(&objects, &ids, "comment").is_ok(),
            "registered contributor should be accepted"
        );
    }

    #[test]
    fn test_validate_pulled_contributor_ids_rejects_unknown() {
        let ids = known_ids(&[]);
        let objects = vec![serde_json::json!({
            "id": "c1",
            "contributor": "unknownid0000000",
        })];
        let err = validate_pulled_contributor_ids(&objects, &ids, "comment")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("pull rejected"),
            "should mention pull rejected: {err}"
        );
        assert!(
            err.contains("unknownid0000000"),
            "should include the bad contributor ID: {err}"
        );
        assert!(
            err.contains("comment"),
            "should name the object kind: {err}"
        );
    }

    #[test]
    fn test_validate_pulled_contributor_ids_accepts_reserved() {
        let ids = known_ids(&[]);
        // All reserved identities must pass without any registered contributors.
        let objects = vec![
            serde_json::json!({"id": "c1", "contributor": "verso-merge"}),
            serde_json::json!({"id": "c2", "contributor": "session:abc123"}),
            serde_json::json!({"id": "c3", "contributor": "anonymous"}),
        ];
        assert!(
            validate_pulled_contributor_ids(&objects, &ids, "comment").is_ok(),
            "reserved identities should be accepted"
        );
    }

    #[test]
    fn test_validate_pulled_contributor_ids_rejects_empty_session() {
        let ids = known_ids(&[]);
        let objects = vec![serde_json::json!({
            "id": "c1",
            "contributor": "session:",
        })];
        let result = validate_pulled_contributor_ids(&objects, &ids, "comment");
        assert!(
            result.is_err(),
            "bare 'session:' with empty suffix should be rejected"
        );
    }

    #[test]
    fn test_validate_pulled_contributor_ids_skips_missing_field() {
        // Objects with no contributor field are tolerated for backward compat.
        let ids = known_ids(&[]);
        let objects = vec![serde_json::json!({"id": "c1", "body": "no contributor field"})];
        assert!(
            validate_pulled_contributor_ids(&objects, &ids, "comment").is_ok(),
            "missing contributor field should be tolerated"
        );
    }

    #[test]
    fn test_validate_pulled_contributor_ids_names_suggestion_kind() {
        let ids = known_ids(&[]);
        let objects = vec![serde_json::json!({
            "id": "s1",
            "contributor": "badid00000000000",
        })];
        let err = validate_pulled_contributor_ids(&objects, &ids, "suggestion")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("suggestion"),
            "kind label should be 'suggestion': {err}"
        );
    }

    #[test]
    fn test_resolve_document_single_doc() {
        let dir = tmp_dir();
        init_in_dir(&dir);
        let resolved = resolve_document_in_dir(&dir, DocUsage::new("status")).unwrap();
        assert_eq!(resolved, dir.join("document.md"));
        // The resolved path must be usable with Store::open_for_file regardless
        // of the process CWD (i.e., not a bare relative path).
        Store::open_for_file(&resolved).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_resolve_document_zero_docs() {
        let dir = tmp_dir();
        let err = resolve_document_in_dir(&dir, DocUsage::new("status"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("no verso document"),
            "expected 'no verso document' error, got: {}",
            err
        );
        assert!(
            err.contains("verso new"),
            "error should suggest `verso new`: {}",
            err
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_resolve_document_multiple_docs() {
        let dir = tmp_dir();
        std::env::set_var("VERSO_AUTHOR_NAME", "Test");
        std::env::set_var("VERSO_AUTHOR_EMAIL", "test@test.com");
        cmd_new(&dir.join("notes.md"), true).unwrap();
        cmd_new(&dir.join("draft.md"), true).unwrap();

        let err = resolve_document_in_dir(&dir, DocUsage::new("commit"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("multiple verso documents"),
            "expected 'multiple' error, got: {}",
            err
        );
        assert!(
            err.contains("verso commit notes.md"),
            "should render runnable command: {}",
            err
        );
        assert!(
            err.contains("verso commit draft.md"),
            "should render runnable command: {}",
            err
        );

        // Commands with a trailing required positional should render the
        // placeholder so the suggestion is actually runnable.
        let err = resolve_document_in_dir(&dir, DocUsage::with_suffix("show", " <rev_id>"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("verso show notes.md <rev_id>"),
            "show candidate should include <rev_id>: {}",
            err
        );
        assert!(
            err.contains("verso show draft.md <rev_id>"),
            "show candidate should include <rev_id>: {}",
            err
        );

        let err = resolve_document_in_dir(&dir, DocUsage::with_suffix("comment", " <action>"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("verso comment notes.md <action>"),
            "comment candidate should include <action>: {}",
            err
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_resolve_document_explicit_wins() {
        // Even in an empty directory, an explicit Some(path) is returned as-is
        // without ever scanning the filesystem.
        let explicit = PathBuf::from("/nonexistent/path/doc.md");
        let resolved = resolve_document(Some(explicit.clone()), DocUsage::new("status")).unwrap();
        assert_eq!(resolved, explicit);
    }

    #[test]
    fn test_resolve_document_ignores_orphan_store() {
        // A `.verso.<stem>/` with no sibling `<stem>.md` is skipped.
        let dir = tmp_dir();
        fs::create_dir_all(dir.join(".verso.orphan")).unwrap();
        let err = resolve_document_in_dir(&dir, DocUsage::new("status"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("no verso document"),
            "orphan store should not be inferred, got: {}",
            err
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn test_split_file_and_required_one_arg() {
        let (file, req) =
            split_file_and_required(vec![std::ffi::OsString::from("abc123")], "show").unwrap();
        assert!(file.is_none());
        assert_eq!(req, "abc123");
    }

    #[test]
    fn test_split_file_and_required_two_args() {
        let (file, req) = split_file_and_required(
            vec![
                std::ffi::OsString::from("doc.md"),
                std::ffi::OsString::from("abc123"),
            ],
            "show",
        )
        .unwrap();
        assert_eq!(file, Some(PathBuf::from("doc.md")));
        assert_eq!(req, "abc123");
    }

    #[test]
    fn test_split_file_and_required_one_md_arg_rejected() {
        let err = split_file_and_required(vec![std::ffi::OsString::from("notes.md")], "show")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("missing <rev_id>"),
            "should catch the file-only mistake, got: {}",
            err
        );
        assert!(
            err.contains("verso show"),
            "hint should name the subcommand: {}",
            err
        );
    }

    #[test]
    fn test_split_file_and_required_md_hint_case_insensitive() {
        // The hint should trigger regardless of the `.md` case the user typed.
        for arg in ["Notes.MD", "draft.Md", "DOC.md"] {
            let err = split_file_and_required(vec![std::ffi::OsString::from(arg)], "show")
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("missing <rev_id>"),
                "expected hint for {:?}, got: {}",
                arg,
                err
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn test_split_file_and_required_non_utf8_file_path() {
        // On Unix a PathBuf can be non-UTF-8; the file arg must survive verbatim.
        use std::os::unix::ffi::OsStringExt;
        let bad_file = std::ffi::OsString::from_vec(vec![b'f', 0xff, b'.', b'm', b'd']);
        let (file, rev_id) = split_file_and_required(
            vec![bad_file.clone(), std::ffi::OsString::from("abc123")],
            "show",
        )
        .unwrap();
        assert_eq!(file, Some(PathBuf::from(bad_file)));
        assert_eq!(rev_id, "abc123");
    }

    #[test]
    fn test_resolve_document_ignores_plain_md_files() {
        // A `.md` file with no matching store is not a verso document.
        let dir = tmp_dir();
        fs::write(dir.join("random.md"), "hello").unwrap();
        let err = resolve_document_in_dir(&dir, DocUsage::new("status"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("no verso document"),
            "plain .md should not be inferred, got: {}",
            err
        );
        fs::remove_dir_all(&dir).unwrap();
    }
}
