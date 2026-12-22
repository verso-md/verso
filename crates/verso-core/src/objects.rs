use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use unicode_normalization::{is_nfc, UnicodeNormalization};

/// A contributor to a verso document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contributor {
    /// Deterministic ID: [`compute_contributor_id`] for a person,
    /// [`compute_agent_contributor_id`] for an agent.
    pub id: String,
    /// Display name of the person.
    pub name: String,
    /// Email address of the person.
    pub email: String,
    /// Name of the agent that acted for the person. `None` when the person
    /// acted directly; the key is then left out of the JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
}

impl Contributor {
    /// Combine two copies of the record with the same ID (spec §5.1.4):
    /// `self` wins, but takes `agent` from `other` if it has none itself.
    /// Older tools drop the field when they rewrite a record. A malformed
    /// `agent` counts as none, so it can't replace a good one.
    pub fn merged_with(mut self, other: &Contributor) -> Contributor {
        let valid = |a: &String| validate_agent_name(a).is_ok();
        self.agent = self
            .agent
            .filter(valid)
            .or_else(|| other.agent.clone().filter(valid));
        self
    }
}

/// [`Contributor::merged_with`] for records held as JSON: `record` wins, but
/// takes `agent` from `other` if it has none itself. Fields this version
/// doesn't know are left as they are in `record`.
pub fn merge_contributor_json(
    mut record: serde_json::Value,
    other: &serde_json::Value,
) -> serde_json::Value {
    let agent = |v: &serde_json::Value| {
        let agent = v.get("agent")?.as_str()?;
        validate_agent_name(agent).ok()?;
        Some(agent.to_string())
    };
    let merged = agent(&record).or_else(|| agent(other));
    if let Some(fields) = record.as_object_mut() {
        match merged {
            Some(agent) => fields.insert("agent".to_string(), agent.into()),
            None => fields.remove("agent"),
        };
    }
    record
}

/// Returns true if `id` is a reserved contributor identity (Section 5.5).
///
/// Reserved identities are accepted without consulting `contributors.jsonl`:
/// - `"verso-merge"` — used for automatic merge revisions
/// - `"session:<session_id>"` — used for live editing session checkpoints
/// - `"anonymous"` — used for unauthenticated web-UI contributors
pub fn is_reserved_contributor(id: &str) -> bool {
    id == "verso-merge"
        || id == "anonymous"
        || (id.starts_with("session:") && id.len() > "session:".len())
}

/// Check that `agent` is a well-formed agent name (spec §5.1.2): non-empty,
/// NFC, no leading or trailing whitespace, no control characters.
pub fn validate_agent_name(agent: &str) -> anyhow::Result<()> {
    if agent.is_empty() {
        anyhow::bail!("agent name must not be empty");
    }
    if agent.chars().any(char::is_control) {
        anyhow::bail!("agent name must not contain control characters: {agent:?}");
    }
    if agent.trim() != agent {
        anyhow::bail!("agent name must not start or end with whitespace: {agent:?}");
    }
    if !is_nfc(agent) {
        anyhow::bail!("agent name must be NFC-normalized: {agent:?}");
    }
    Ok(())
}

/// Trim and NFC-normalize an agent name from user input, then check it with
/// [`validate_agent_name`].
pub fn normalize_agent_name(agent: &str) -> anyhow::Result<String> {
    let agent: String = agent.trim().nfc().collect();
    validate_agent_name(&agent)?;
    Ok(agent)
}

/// Compute the contributor ID of an agent acting for the person with `email`:
/// the first 16 hex characters of
/// SHA256(lowercase(email) + "\n" + lowercase(agent)).
///
/// `agent` must already be well-formed (see [`normalize_agent_name`]).
pub fn compute_agent_contributor_id(email: &str, agent: &str) -> String {
    let preimage = format!("{}\n{}", email.to_lowercase(), agent.to_lowercase());
    hex::encode(Sha256::digest(preimage.as_bytes()))[..16].to_string()
}

/// Compute a person's contributor ID from an email address.
/// Returns the first 16 hex characters of SHA256(lowercase(email)).
pub fn compute_contributor_id(email: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(email.to_lowercase().as_bytes());
    let digest = hex::encode(hasher.finalize());
    digest[..16].to_string()
}

/// A revision in the verso document DAG.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Revision {
    /// Deterministic SHA256 identifier (computed, not stored in the object itself).
    pub rev_id: String,
    /// Zero, one, or two parent revision IDs, sorted lexicographically.
    pub parents: Vec<String>,
    /// Contributor ID referencing contributors.jsonl.
    pub contributor: String,
    /// Commit message. When present, must be a single logical line with embedded
    /// newlines escaped as `\n` and backslashes escaped as `\\`.
    /// `None` when no message was provided; the `message:` line is then omitted
    /// entirely from the storage format and hash preimage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// SHA256 hex of canonicalized Markdown content.
    pub content_hash: String,
    /// Assets referenced at this revision, sorted lexicographically by `path`.
    #[serde(default)]
    pub assets: Vec<AssetEntry>,
    /// ISO 8601 UTC timestamp (excluded from rev_id hash).
    pub created_at: String,
    /// Optional session UUID (for live editing sessions).
    pub session: Option<String>,
}

impl Revision {
    /// Check the parent-list invariants of spec Sections 7.2 and 7.4:
    /// at most 2 parents, no duplicates, sorted byte-wise ascending, and
    /// `rev_id` not among its own parents.
    ///
    /// A self-parent cannot be produced by `compute_id` (it would need a
    /// SHA-256 fixed point), but `rev_id` can be supplied by untrusted input,
    /// so the check is kept for revisions arriving over sync or from a bundle.
    pub fn validate_parents(&self) -> anyhow::Result<()> {
        if self.parents.len() > 2 {
            anyhow::bail!(
                "revision {} has {} parents; at most 2 are allowed (spec 7.4)",
                self.rev_id,
                self.parents.len()
            );
        }
        for p in &self.parents {
            // Byte-wise ordering is only meaningful for canonical (lowercase hex) ids.
            if p.len() != 64 || !p.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                anyhow::bail!(
                    "revision {} has malformed parent id {:?}; expected 64 lowercase hex chars (spec 7.4)",
                    self.rev_id,
                    p
                );
            }
        }
        if self.parents.contains(&self.rev_id) {
            anyhow::bail!(
                "revision {} lists itself as a parent (spec 7.4)",
                self.rev_id
            );
        }
        if self.parents.len() == 2 {
            match self.parents[0].cmp(&self.parents[1]) {
                std::cmp::Ordering::Equal => anyhow::bail!(
                    "revision {} has duplicate parent {} (spec 7.4)",
                    self.rev_id,
                    self.parents[0]
                ),
                std::cmp::Ordering::Greater => anyhow::bail!(
                    "revision {} has parents out of lexicographic order (spec 7.2)",
                    self.rev_id
                ),
                std::cmp::Ordering::Less => {}
            }
        }
        Ok(())
    }

    /// Build the hash preimage per spec Section 4.1.1 and compute the rev_id.
    pub fn compute_id(
        parents: &[String],
        contributor: &str,
        message: Option<&str>,
        content_hash: &str,
        assets: &[AssetEntry],
    ) -> String {
        let preimage = Self::build_preimage(parents, contributor, message, content_hash, assets);
        let mut hasher = Sha256::new();
        hasher.update(preimage.as_bytes());
        hex::encode(hasher.finalize())
    }

    /// Build the hash preimage bytes (also used as the prefix of the storage format).
    pub fn build_preimage(
        parents: &[String],
        contributor: &str,
        message: Option<&str>,
        content_hash: &str,
        assets: &[AssetEntry],
    ) -> String {
        let mut preimage = String::new();
        preimage.push_str("verso-rev-v1\n");
        // Parents must be sorted lexicographically.
        let mut sorted_parents = parents.to_vec();
        sorted_parents.sort();
        for p in &sorted_parents {
            preimage.push_str(&format!("parent:{}\n", p));
        }
        preimage.push_str(&format!("contributor:{}\n", contributor));
        // Message line is omitted entirely when None.
        if let Some(msg) = message {
            // Escape message: newlines -> \n, backslashes -> \\
            let escaped = msg.replace('\\', "\\\\").replace('\n', "\\n");
            preimage.push_str(&format!("message:{}\n", escaped));
        }
        preimage.push_str(&format!("content-hash:{}\n", content_hash));
        // Asset lines are sorted lexicographically by path; a revision with no
        // assets produces no asset: lines, keeping the preimage byte-identical
        // to one written before asset lines existed, so prior rev_ids are stable.
        let mut sorted_assets = assets.to_vec();
        sorted_assets.sort_by(|a, b| a.path.cmp(&b.path));
        for a in &sorted_assets {
            preimage.push_str(&format!("asset:{}:{}:{}\n", a.path, a.hash, a.size));
        }
        preimage
    }

    /// Serialize to the on-disk storage format (Section 4.1.2).
    pub fn to_storage_format(&self) -> String {
        let mut out = Self::build_preimage(
            &self.parents,
            &self.contributor,
            self.message.as_deref(),
            &self.content_hash,
            &self.assets,
        );
        out.push_str(&format!("created-at:{}\n", self.created_at));
        if let Some(ref session) = self.session {
            out.push_str(&format!("session:{}\n", session));
        }
        out
    }

    /// Parse from the on-disk storage format.
    pub fn from_storage_format(data: &str) -> anyhow::Result<Self> {
        let mut parents = Vec::new();
        let mut contributor = None;
        let mut message = None;
        let mut content_hash = None;
        let mut assets = Vec::new();
        let mut created_at = None;
        let mut session = None;
        let mut found_author_field = false;

        let lines: Vec<&str> = data.lines().collect();
        if lines.is_empty() || lines[0].is_empty() {
            anyhow::bail!("revision object is empty (truncated or missing data)");
        }
        if lines[0] != "verso-rev-v1" {
            anyhow::bail!(
                "unrecognized format: expected 'verso-rev-v1' header, found '{}'",
                lines[0]
            );
        }

        for line in &lines[1..] {
            if let Some(val) = line.strip_prefix("parent:") {
                parents.push(val.to_string());
            } else if let Some(val) = line.strip_prefix("contributor:") {
                contributor = Some(val.to_string());
            } else if let Some(val) = line.strip_prefix("message:") {
                let unescaped = unescape_message(val);
                message = Some(unescaped);
            } else if let Some(val) = line.strip_prefix("content-hash:") {
                content_hash = Some(val.to_string());
            } else if let Some(val) = line.strip_prefix("asset:") {
                let entry = parse_asset_line(val)?;
                if let Some(last) = assets.last().map(|a: &AssetEntry| &a.path) {
                    match entry.path.cmp(last) {
                        std::cmp::Ordering::Equal => {
                            anyhow::bail!("malformed asset line: duplicate path '{}'", entry.path)
                        }
                        std::cmp::Ordering::Less => anyhow::bail!(
                            "malformed asset line: '{}' is out of lexicographic order (after '{}')",
                            entry.path,
                            last
                        ),
                        std::cmp::Ordering::Greater => {}
                    }
                }
                assets.push(entry);
            } else if let Some(val) = line.strip_prefix("created-at:") {
                created_at = Some(val.to_string());
            } else if let Some(val) = line.strip_prefix("session:") {
                session = Some(val.to_string());
            } else if line.starts_with("author:") {
                found_author_field = true;
            }
        }

        let contributor = contributor.ok_or_else(|| {
            if found_author_field {
                anyhow::anyhow!(
                    "format mismatch: object has 'author:' field from a pre-v1.1 format; \
                     expected 'contributor:' (this document may need to be migrated)"
                )
            } else {
                anyhow::anyhow!("missing required 'contributor:' field")
            }
        })?;
        // message is optional — None when no message: line is present
        let content_hash = content_hash
            .ok_or_else(|| anyhow::anyhow!("missing required 'content-hash:' field"))?;
        let created_at =
            created_at.ok_or_else(|| anyhow::anyhow!("missing required 'created-at:' field"))?;

        let rev_id = Self::compute_id(
            &parents,
            &contributor,
            message.as_deref(),
            &content_hash,
            &assets,
        );

        Ok(Revision {
            rev_id,
            parents,
            contributor,
            message,
            content_hash,
            assets,
            created_at,
            session,
        })
    }

    /// Like [`Revision::from_storage_format`], but also enforces the parent-list
    /// invariants (spec 7.2, 7.4). Use for revisions being ingested (push, bundle,
    /// `store_object`); the lenient parser stays available for reading data that
    /// is already persisted, so a legacy malformed revision doesn't make a whole
    /// document unreadable.
    pub fn from_storage_format_strict(data: &str) -> anyhow::Result<Self> {
        let rev = Self::from_storage_format(data)?;
        rev.validate_parents()?;
        Ok(rev)
    }
}

/// Parse and validate an `asset:<path>:<hash>:<size>` line body (everything
/// after the `asset:` prefix).
fn parse_asset_line(val: &str) -> anyhow::Result<AssetEntry> {
    let fields: Vec<&str> = val.split(':').collect();
    if fields.len() != 3 {
        anyhow::bail!(
            "malformed asset line: expected 'path:hash:size', found {} field(s) in '{}'",
            fields.len(),
            val
        );
    }
    let (path, hash, size) = (fields[0], fields[1], fields[2]);

    if path.is_empty() || path.starts_with('/') || path.split('/').any(|segment| segment == "..") {
        anyhow::bail!("malformed asset line: invalid path '{}'", path);
    }

    if hash.len() != 64
        || !hash
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
    {
        anyhow::bail!(
            "malformed asset line: hash '{}' is not a lowercase SHA256 hex digest",
            hash
        );
    }

    if size.is_empty() {
        anyhow::bail!("malformed asset line: size is empty");
    }
    if size != "0" && size.starts_with('0') {
        anyhow::bail!("malformed asset line: size '{}' has a leading zero", size);
    }
    let size: u64 = size.parse().map_err(|_| {
        anyhow::anyhow!(
            "malformed asset line: size '{}' is not a valid integer",
            size
        )
    })?;

    Ok(AssetEntry {
        path: path.to_string(),
        hash: hash.to_string(),
        size,
    })
}

/// Anchor for comments and suggestions, pinning them to a text range in a revision.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(dead_code)]
pub struct Anchor {
    /// Revision ID the anchor was created against. Lowercase hex.
    pub rev: String,
    /// Zero-based USV offset of selection start.
    pub start: usize,
    /// Zero-based USV offset of selection end (exclusive).
    pub end: usize,
    /// The exact selected text at creation time.
    pub exact: String,
    /// Up to 64 USVs of context before the selection.
    pub prefix: String,
    /// Up to 64 USVs of context after the selection.
    pub suffix: String,
}

/// A comment anchored to document text (or document-level if anchor is None).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(dead_code)]
pub struct Comment {
    pub id: String,
    #[serde(rename = "type")]
    pub obj_type: String,
    pub thread_id: String,
    pub parent_comment_id: Option<String>,
    pub contributor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contributor_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contributor_email: Option<String>,
    pub body: String,
    pub created_at: String,
    pub last_modified: String,
    pub anchor: Option<Anchor>,
    pub status: String,
    pub resolved_at: Option<String>,
    pub resolved_by: Option<String>,
    pub deleted_at: Option<String>,
}

/// A suggestion proposing a text replacement.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(dead_code)]
pub struct Suggestion {
    pub id: String,
    #[serde(rename = "type")]
    pub obj_type: String,
    pub contributor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contributor_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contributor_email: Option<String>,
    pub created_at: String,
    pub last_modified: String,
    pub anchor: Anchor,
    pub replacement: String,
    pub status: String,
    pub applied_at: Option<String>,
    pub applied_in_rev: Option<String>,
    /// Contributor ID of whoever accepted it. Like the two fields below, absent
    /// from records written before it existed, which reads as `None`.
    pub accepted_by: Option<String>,
    /// Contributor ID of whoever rejected it. The time is `last_modified`.
    pub rejected_by: Option<String>,
    pub rejection_reason: Option<String>,
}

/// A rejection reason as stored in [`Suggestion::rejection_reason`]: trimmed
/// and NFC-normalized, or `None` if nothing is left.
pub fn normalize_rejection_reason(reason: Option<&str>) -> Option<String> {
    let reason = reason?.trim();
    (!reason.is_empty()).then(|| reason.nfc().collect())
}

/// Compute a deterministic comment ID per Section 4.4.
///
/// Returns the first 16 hex characters (8 bytes) of the SHA256 digest.
/// For document-level comments (anchor is None), sentinel values are used.
/// `parent_comment_id` is `None` for top-level comments and uses the
/// literal sentinel `"null"` in the preimage.
#[allow(dead_code)]
pub fn compute_comment_id(
    contributor: &str,
    created_at: &str,
    body: &str,
    parent_comment_id: Option<&str>,
    anchor: Option<&Anchor>,
) -> String {
    let mut preimage = String::new();
    preimage.push_str("verso-comment-v1\n");
    preimage.push_str(contributor);
    preimage.push('\n');
    preimage.push_str(created_at);
    preimage.push('\n');
    preimage.push_str(body);
    preimage.push('\n');
    preimage.push_str(parent_comment_id.unwrap_or("null"));
    preimage.push('\n');

    match anchor {
        Some(a) => {
            preimage.push_str(&a.rev);
            preimage.push('\n');
            preimage.push_str(&a.start.to_string());
            preimage.push('\n');
            preimage.push_str(&a.end.to_string());
            preimage.push('\n');
        }
        None => {
            preimage.push_str("null\n");
            preimage.push_str("0\n");
            preimage.push_str("0\n");
        }
    }

    let mut hasher = Sha256::new();
    hasher.update(preimage.as_bytes());
    let digest = hex::encode(hasher.finalize());
    digest[..16].to_string()
}

/// Compute a deterministic suggestion ID per Section 4.4.
///
/// Returns the first 16 hex characters (8 bytes) of the SHA256 digest.
#[allow(dead_code)]
pub fn compute_suggestion_id(
    contributor: &str,
    created_at: &str,
    replacement: &str,
    anchor: &Anchor,
) -> String {
    let mut preimage = String::new();
    preimage.push_str("verso-suggestion-v1\n");
    preimage.push_str(contributor);
    preimage.push('\n');
    preimage.push_str(created_at);
    preimage.push('\n');
    preimage.push_str(replacement);
    preimage.push('\n');
    preimage.push_str(&anchor.rev);
    preimage.push('\n');
    preimage.push_str(&anchor.start.to_string());
    preimage.push('\n');
    preimage.push_str(&anchor.end.to_string());
    preimage.push('\n');

    let mut hasher = Sha256::new();
    hasher.update(preimage.as_bytes());
    let digest = hex::encode(hasher.finalize());
    digest[..16].to_string()
}

// ---------------------------------------------------------------------------
// Assets
// ---------------------------------------------------------------------------

/// Metadata for a tracked asset file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AssetEntry {
    /// Relative path within the `assets/` directory (e.g. `diagram.png`).
    pub path: String,
    /// SHA256 hex digest of the file contents.
    pub hash: String,
    /// File size in bytes.
    pub size: u64,
}

/// Scan Markdown content for references to files under any of the configured
/// asset directories.
///
/// Recognises, for each `<dir>` in `dirs`, only forms that render the asset
/// inline — never a bare link:
/// - Markdown image syntax: `![...](<dir>/...)` and `![...](./<dir>/...)`
/// - HTML media tags: `<img>`, `<video>`, `<audio>`, `<source>` with
///   `src="<dir>/...">` (single or double quotes)
///
/// Returns a sorted, deduplicated list of relative paths (with the directory prefix).
pub fn scan_asset_references(markdown: &str, dirs: &[String]) -> Vec<String> {
    scan_asset_reference_offsets(markdown, dirs)
        .into_keys()
        .collect()
}

/// Like [`scan_asset_references`], but maps each path to the byte offset in
/// `markdown` where its first reference (the `![` or `<`) begins.
pub fn scan_asset_reference_offsets(
    markdown: &str,
    dirs: &[String],
) -> std::collections::BTreeMap<String, usize> {
    let mut refs = std::collections::BTreeMap::new();

    for dir in dirs {
        let escaped_dir = regex::escape(dir);
        let md_re = Regex::new(&format!(r#"!\[[^\]]*\]\(\.?/?({}/[^)\s]+)\)"#, escaped_dir))
            .expect("valid regex");
        let html_re = Regex::new(&format!(
            r#"(?i:<(?:img|video|audio|source)\s(?:[^>]*\s)?src=)["']\.?/?({}/[^"']+)["']"#,
            escaped_dir
        ))
        .expect("valid regex");

        for cap in md_re
            .captures_iter(markdown)
            .chain(html_re.captures_iter(markdown))
        {
            let start = cap.get(0).expect("group 0 always matches").start();
            refs.entry(cap[1].to_string())
                .and_modify(|first: &mut usize| *first = start.min(*first))
                .or_insert(start);
        }
    }

    refs
}

/// Scan Markdown content for image references (`![...](...)` and
/// `<img ... src="...">`) whose target is a relative local path, independent
/// of any configured `assets_dirs` list.
///
/// Used to find images that `scan_asset_references` cannot see because they
/// fall outside every configured directory. Excludes absolute URLs and data
/// URIs (anything with a URI scheme, e.g. `https:`, `mailto:`, `data:`) and
/// fragment-only references (`#heading`). A leading `./` is stripped so the
/// result is comparable with `scan_asset_references`' output. Every returned
/// path passes `validate_asset_path` — a leading `/` or a `..` segment is
/// filtered out here rather than left for callers to re-check, so the
/// "relative" in the function's name is an actual guarantee, not just a
/// naming convention.
///
/// Returns a sorted, deduplicated list of relative paths.
pub fn scan_relative_image_references(markdown: &str) -> Vec<String> {
    let md_re = Regex::new(r#"!\[[^\]]*\]\(([^)\s]+)\)"#).expect("valid regex");
    let html_re = Regex::new(r#"<img\s[^>]*src=["']([^"']+)["']"#).expect("valid regex");
    let scheme_re = Regex::new(r#"^[a-zA-Z][a-zA-Z0-9+.-]*:"#).expect("valid regex");

    let mut refs = std::collections::BTreeSet::new();
    for cap in md_re
        .captures_iter(markdown)
        .chain(html_re.captures_iter(markdown))
    {
        let raw = &cap[1];
        if raw.is_empty() || raw.starts_with('#') || scheme_re.is_match(raw) {
            continue;
        }
        let normalized = raw.strip_prefix("./").unwrap_or(raw);
        if validate_asset_path(normalized).is_err() {
            continue;
        }
        refs.insert(normalized.to_string());
    }
    refs.into_iter().collect()
}

/// Check whether `path` — a specific, already-known asset path including
/// its directory prefix — is referenced by `markdown` in any of the
/// recognized inline-rendered forms, independent of any configured
/// `assets_dirs` list.
///
/// `scan_asset_references` is scoped to the *currently* configured
/// directories, which is correct for discovering new references but wrong
/// for checking whether an already-recorded HEAD asset is still referenced:
/// per Section 23.1, a revision's recorded path is authoritative once
/// committed, so status must keep recognizing it even if `assets_dirs`
/// later changes to no longer cover its directory.
pub fn is_asset_referenced(markdown: &str, path: &str) -> bool {
    let escaped = regex::escape(path);
    let pattern = format!(
        r#"(?:!\[[^\]]*\]\(\.?/?{esc}\)|(?i:<(?:img|video|audio|source)\s(?:[^>]*\s)?src=)["']\.?/?{esc}["'])"#,
        esc = escaped
    );
    match Regex::new(&pattern) {
        Ok(re) => re.is_match(markdown),
        Err(_) => false,
    }
}

/// Validate that an asset path is safe: relative, no `..` segments, no `:`
/// or `\` character, and no embedded line break (Section 23.9).
pub fn validate_asset_path(path: &str) -> anyhow::Result<()> {
    if path.is_empty() {
        anyhow::bail!("asset path is empty");
    }
    if path.contains(':') {
        anyhow::bail!("asset path must not contain ':': {}", path);
    }
    if path.contains('\n') || path.contains('\r') {
        anyhow::bail!("asset path must not contain a line break: {}", path);
    }
    // `\` is a separator on Windows but an ordinary character in
    // `std::path` on Unix, so `a\..\b` and `\\host\share` would pass the
    // component walk below on a Unix server yet traverse or root on a
    // Windows client. Asset paths use `/` only.
    if path.contains('\\') {
        anyhow::bail!("asset path must not contain a backslash: {}", path);
    }
    for component in std::path::Path::new(path).components() {
        match component {
            std::path::Component::ParentDir => {
                anyhow::bail!("asset path contains '..', which is not allowed: {}", path);
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                anyhow::bail!("asset path must be relative: {}", path);
            }
            _ => {}
        }
    }
    Ok(())
}

/// Compute the SHA256 hash and byte size of asset file contents.
pub fn compute_asset_hash(data: &[u8]) -> (String, u64) {
    let size = data.len() as u64;
    let hash = hex::encode(Sha256::digest(data));
    (hash, size)
}

/// Unescape a message string from storage format.
/// `\n` (two chars: backslash + n) becomes a real newline.
/// `\\` (two chars: backslash + backslash) becomes a single backslash.
fn unescape_message(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => result.push('\n'),
                Some('\\') => result.push('\\'),
                Some(other) => {
                    result.push('\\');
                    result.push(other);
                }
                None => result.push('\\'),
            }
        } else {
            result.push(ch);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggestion_review_fields_round_trip_and_default_to_none() {
        let legacy = serde_json::json!({
            "id": "s", "type": "suggestion", "contributor": "u",
            "created_at": "t", "last_modified": "t",
            "anchor": {"rev": "r", "start": 0, "end": 1, "exact": "a", "prefix": "", "suffix": ""},
            "replacement": "b", "status": "rejected", "applied_at": null, "applied_in_rev": null,
        });
        let mut s: Suggestion = serde_json::from_value(legacy).unwrap();
        assert_eq!(s.accepted_by, None);
        assert_eq!(s.rejected_by, None);
        assert_eq!(s.rejection_reason, None);

        s.accepted_by = Some("a1".into());
        s.rejected_by = Some("b2".into());
        s.rejection_reason = Some("why".into());
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.ends_with(
            r#""applied_in_rev":null,"accepted_by":"a1","rejected_by":"b2","rejection_reason":"why"}"#
        ));
        let back: Suggestion = serde_json::from_str(&json).unwrap();
        assert_eq!(serde_json::to_string(&back).unwrap(), json);
    }

    #[test]
    fn rejection_reason_is_trimmed_and_nfc() {
        assert_eq!(normalize_rejection_reason(None), None);
        assert_eq!(normalize_rejection_reason(Some(" \n")), None);
        assert_eq!(
            normalize_rejection_reason(Some(" cafe\u{301}\n")).as_deref(),
            Some("caf\u{e9}")
        );
    }

    #[test]
    fn validate_asset_path_rejects_backslashes() {
        for bad in [
            "assets\\..\\outside.png",
            "\\\\server\\share\\x.png",
            "a\\b.png",
        ] {
            assert!(validate_asset_path(bad).is_err(), "{bad}");
        }
        assert!(validate_asset_path("assets/a.png").is_ok());
    }

    #[test]
    fn test_is_reserved_contributor() {
        assert!(is_reserved_contributor("verso-merge"));
        assert!(is_reserved_contributor("anonymous"));
        assert!(is_reserved_contributor("session:abc123"));
        assert!(!is_reserved_contributor("session:"));
        assert!(!is_reserved_contributor("alice"));
        assert!(!is_reserved_contributor(""));
    }

    #[test]
    fn test_contributor_id() {
        let id = compute_contributor_id("alice@example.com");
        assert_eq!(id.len(), 16);
        // Deterministic
        assert_eq!(id, compute_contributor_id("alice@example.com"));
        // Case-insensitive
        assert_eq!(id, compute_contributor_id("Alice@Example.COM"));
    }

    /// Test vector from spec §5.1.1.
    #[test]
    fn test_agent_contributor_id() {
        for (email, agent) in [
            ("alice@example.com", "claude"),
            ("alice@example.com", "Claude"),
            ("Alice@Example.COM", "claude"),
        ] {
            assert_eq!(
                compute_agent_contributor_id(email, agent),
                "fa72eac7a672613c"
            );
        }
        // Lowercasing is not ASCII-only.
        for agent in ["\u{c9}lan", "\u{e9}lan"] {
            assert_eq!(
                compute_agent_contributor_id("alice@example.com", agent),
                "7d1c064458712e34"
            );
        }
    }

    #[test]
    fn test_agent_name_rules() {
        for good in ["claude", "Claude Code", "ci", "Jos\u{e9}", "李雷"] {
            assert!(validate_agent_name(good).is_ok(), "{good:?}");
            assert_eq!(normalize_agent_name(good).unwrap(), good);
        }
        for bad in [
            "",
            " ",
            " claude",
            "claude\u{a0}",
            "cla\nude",
            "claude\u{7f}",
            "Jose\u{301}",
        ] {
            assert!(validate_agent_name(bad).is_err(), "{bad:?}");
        }
        assert_eq!(normalize_agent_name(" Jose\u{301}\n").unwrap(), "Jos\u{e9}");
        assert!(normalize_agent_name(" \t").is_err());
        assert!(normalize_agent_name("cla\nude").is_err());
    }

    #[test]
    fn test_contributor_merge_keeps_agent() {
        let old = Contributor {
            id: "fa72eac7a672613c".into(),
            name: "Alice".into(),
            email: "alice@example.com".into(),
            agent: Some("claude".into()),
        };
        let new = Contributor {
            name: "Alice L.".into(),
            agent: None,
            ..old.clone()
        };
        let other_case = Contributor {
            agent: Some("Claude".into()),
            ..old.clone()
        };
        let malformed = Contributor {
            agent: Some(String::new()),
            ..new.clone()
        };
        for (winner, other, name, agent) in [
            (&new, &old, "Alice L.", Some("claude")),
            (&old, &new, "Alice", Some("claude")),
            (&other_case, &old, "Alice", Some("Claude")),
            (&new, &new, "Alice L.", None),
            (&malformed, &old, "Alice L.", Some("claude")),
            (&old, &malformed, "Alice", Some("claude")),
            (&malformed, &new, "Alice L.", None),
            (&new, &malformed, "Alice L.", None),
        ] {
            let merged = winner.clone().merged_with(other);
            assert_eq!(merged.name, name);
            assert_eq!(merged.agent.as_deref(), agent);
            // The JSON form agrees.
            let json = |c: &Contributor| serde_json::to_value(c).unwrap();
            assert_eq!(
                merge_contributor_json(json(winner), &json(other)),
                json(&merged)
            );
        }
        // Unknown fields of the winning record survive.
        let merged = merge_contributor_json(
            serde_json::json!({"id": "x", "future": 1}),
            &serde_json::json!({"id": "x", "agent": "claude"}),
        );
        assert_eq!(
            merged,
            serde_json::json!({"id": "x", "future": 1, "agent": "claude"})
        );
    }

    #[test]
    fn test_revision_round_trip() {
        let contributor_id = compute_contributor_id("alice@example.com");
        let rev = Revision {
            rev_id: String::new(),
            parents: vec![],
            contributor: contributor_id.clone(),
            message: Some("Initial draft".to_string()),
            content_hash: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
                .to_string(),
            assets: vec![],
            created_at: "2026-03-06T14:30:00Z".to_string(),
            session: None,
        };
        let stored = rev.to_storage_format();
        let parsed = Revision::from_storage_format(&stored).unwrap();
        assert_eq!(parsed.contributor, rev.contributor);
        assert_eq!(parsed.message, rev.message);
        assert_eq!(parsed.content_hash, rev.content_hash);
        assert_eq!(parsed.parents, rev.parents);
        assert_eq!(parsed.created_at, rev.created_at);
        assert_eq!(parsed.assets, rev.assets);
    }

    #[test]
    fn test_revision_round_trip_with_assets() {
        let contributor_id = compute_contributor_id("alice@example.com");
        let rev = Revision {
            rev_id: String::new(),
            parents: vec![],
            contributor: contributor_id,
            message: Some("Add diagram".to_string()),
            content_hash: "abc123".to_string(),
            assets: vec![
                AssetEntry {
                    path: "assets/photo.jpg".to_string(),
                    hash: "f6e5d4c3b2a1c3b2a1c3b2a1c3b2a1c3b2a1c3b2a1c3b2a1c3b2a1c3b2a1f6e5"
                        .to_string(),
                    size: 102400,
                },
                AssetEntry {
                    path: "assets/diagram.png".to_string(),
                    hash: "a1b2c3d4e5f6d4e5f6d4e5f6d4e5f6d4e5f6d4e5f6d4e5f6d4e5f6d4e5f6a1b2"
                        .to_string(),
                    size: 24680,
                },
            ],
            created_at: "2026-03-10T14:30:00Z".to_string(),
            session: None,
        };
        let rev_id = Revision::compute_id(
            &rev.parents,
            &rev.contributor,
            rev.message.as_deref(),
            &rev.content_hash,
            &rev.assets,
        );
        let rev = Revision { rev_id, ..rev };
        let stored = rev.to_storage_format();
        // Asset lines must be sorted lexicographically by path regardless of input order.
        let asset_lines: Vec<&str> = stored.lines().filter(|l| l.starts_with("asset:")).collect();
        assert_eq!(
            asset_lines,
            vec![
                "asset:assets/diagram.png:a1b2c3d4e5f6d4e5f6d4e5f6d4e5f6d4e5f6d4e5f6d4e5f6d4e5f6d4e5f6a1b2:24680",
                "asset:assets/photo.jpg:f6e5d4c3b2a1c3b2a1c3b2a1c3b2a1c3b2a1c3b2a1c3b2a1c3b2a1c3b2a1f6e5:102400",
            ]
        );
        let parsed = Revision::from_storage_format(&stored).unwrap();
        assert_eq!(parsed.rev_id, rev.rev_id);
        assert_eq!(
            parsed.assets,
            vec![
                AssetEntry {
                    path: "assets/diagram.png".to_string(),
                    hash: "a1b2c3d4e5f6d4e5f6d4e5f6d4e5f6d4e5f6d4e5f6d4e5f6d4e5f6d4e5f6a1b2"
                        .to_string(),
                    size: 24680,
                },
                AssetEntry {
                    path: "assets/photo.jpg".to_string(),
                    hash: "f6e5d4c3b2a1c3b2a1c3b2a1c3b2a1c3b2a1c3b2a1c3b2a1c3b2a1c3b2a1f6e5"
                        .to_string(),
                    size: 102400,
                },
            ]
        );
    }

    #[test]
    fn test_malformed_asset_lines_rejected() {
        let base = "verso-rev-v1\ncontributor:c7a3f9b2e1d04f6a\ncontent-hash:abc123\n";
        let created = "created-at:2026-01-01T00:00:00Z\n";
        let hash = "a1b2c3d4e5f6d4e5f6d4e5f6d4e5f6d4e5f6d4e5f6d4e5f6d4e5f6d4e5f6a1b2";

        // Wrong field count.
        let data = format!("{base}asset:assets/x.png:{hash}\n{created}");
        assert!(Revision::from_storage_format(&data).is_err());

        // Non-hex hash.
        let data = format!("{base}asset:assets/x.png:not-hex:10\n{created}");
        assert!(Revision::from_storage_format(&data).is_err());

        // Uppercase hex hash (spec requires lowercase).
        let data = format!(
            "{base}asset:assets/x.png:{}:10\n{created}",
            hash.to_uppercase()
        );
        assert!(Revision::from_storage_format(&data).is_err());

        // Wrong-length hash (not a 64-char SHA256 digest).
        let data = format!("{base}asset:assets/x.png:deadbeef:10\n{created}");
        assert!(Revision::from_storage_format(&data).is_err());

        // Unparseable size.
        let data = format!("{base}asset:assets/x.png:{hash}:abc\n{created}");
        assert!(Revision::from_storage_format(&data).is_err());

        // Leading zero in size.
        let data = format!("{base}asset:assets/x.png:{hash}:010\n{created}");
        assert!(Revision::from_storage_format(&data).is_err());

        // Empty size.
        let data = format!("{base}asset:assets/x.png:{hash}:\n{created}");
        assert!(Revision::from_storage_format(&data).is_err());

        // Path traversal.
        let data = format!("{base}asset:assets/../secret:{hash}:10\n{created}");
        assert!(Revision::from_storage_format(&data).is_err());

        // Absolute path.
        let data = format!("{base}asset:/etc/passwd:{hash}:10\n{created}");
        assert!(Revision::from_storage_format(&data).is_err());

        // Duplicate path.
        let data =
            format!("{base}asset:assets/x.png:{hash}:10\nasset:assets/x.png:{hash}:20\n{created}");
        assert!(Revision::from_storage_format(&data).is_err());

        // Out-of-order paths (must be lexicographically ascending).
        let data =
            format!("{base}asset:assets/y.png:{hash}:10\nasset:assets/x.png:{hash}:20\n{created}");
        assert!(Revision::from_storage_format(&data).is_err());
    }

    #[test]
    fn test_message_escaping() {
        let rev = Revision {
            rev_id: String::new(),
            parents: vec![],
            contributor: "c7a3f9b2e1d04f6a".to_string(),
            message: Some("line1\nline2\\end".to_string()),
            content_hash: "abc123".to_string(),
            assets: vec![],
            created_at: "2026-01-01T00:00:00Z".to_string(),
            session: None,
        };
        let stored = rev.to_storage_format();
        assert!(stored.contains("message:line1\\nline2\\\\end\n"));
        let parsed = Revision::from_storage_format(&stored).unwrap();
        assert_eq!(parsed.message, Some("line1\nline2\\end".to_string()));
    }

    #[test]
    fn test_deterministic_rev_id() {
        let contributor_id = compute_contributor_id("alice@example.com");
        let id1 = Revision::compute_id(
            &[],
            &contributor_id,
            Some("Initial draft"),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            &[],
        );
        let id2 = Revision::compute_id(
            &[],
            &contributor_id,
            Some("Initial draft"),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            &[],
        );
        assert_eq!(id1, id2);
        assert_eq!(id1.len(), 64);
    }

    #[test]
    fn test_parents_sorted() {
        let id_ab = Revision::compute_id(
            &["aaaa".into(), "bbbb".into()],
            "c7a3f9b2e1d04f6a",
            Some("merge"),
            "abcd",
            &[],
        );
        let id_ba = Revision::compute_id(
            &["bbbb".into(), "aaaa".into()],
            "c7a3f9b2e1d04f6a",
            Some("merge"),
            "abcd",
            &[],
        );
        assert_eq!(id_ab, id_ba);
    }

    #[test]
    fn test_comment_id_with_anchor() {
        let anchor = Anchor {
            rev: "abc123".into(),
            start: 10,
            end: 20,
            exact: "selected".into(),
            prefix: "before".into(),
            suffix: "after".into(),
        };
        let contributor_id = compute_contributor_id("alice@example.com");
        let id = compute_comment_id(
            &contributor_id,
            "2026-03-06T14:30:00Z",
            "Looks good!",
            None,
            Some(&anchor),
        );
        assert_eq!(id.len(), 16);
        // Deterministic
        let id2 = compute_comment_id(
            &contributor_id,
            "2026-03-06T14:30:00Z",
            "Looks good!",
            None,
            Some(&anchor),
        );
        assert_eq!(id, id2);
    }

    #[test]
    fn test_comment_id_document_level() {
        let contributor_id = compute_contributor_id("alice@example.com");
        let id = compute_comment_id(
            &contributor_id,
            "2026-03-06T14:30:00Z",
            "General feedback",
            None,
            None,
        );
        assert_eq!(id.len(), 16);
    }

    #[test]
    fn test_comment_id_reply_vs_document_level_no_collision() {
        // A null-anchored reply and a document-level comment with the same
        // contributor/created_at/body must not hash to the same ID.
        let contributor_id = compute_contributor_id("alice@example.com");
        let document_level_id = compute_comment_id(
            &contributor_id,
            "2026-03-06T14:30:00Z",
            "General feedback",
            None,
            None,
        );
        let reply_id = compute_comment_id(
            &contributor_id,
            "2026-03-06T14:30:00Z",
            "General feedback",
            Some("c7a3f9b2e1d04f6a"),
            None,
        );
        assert_ne!(document_level_id, reply_id);
    }

    #[test]
    fn test_comment_id_matches_spec_preimage_top_level() {
        // Golden value per spec/verso-spec.md Appendix A.5, Test 1. Pins the
        // exact §4.4 preimage bytes (field order, sentinels, newlines) so a
        // regression is caught even if it happens to preserve uniqueness
        // against test_comment_id_reply_vs_document_level_no_collision.
        let contributor_id = compute_contributor_id("alice@example.com");
        assert_eq!(contributor_id, "ff8d9819fc0e12bf");

        let id = compute_comment_id(
            &contributor_id,
            "2026-03-06T14:30:00Z",
            "General feedback",
            None,
            None,
        );
        assert_eq!(id, "7ce69488f5974d51");
    }

    #[test]
    fn test_comment_id_matches_spec_preimage_reply() {
        // Golden value per spec/verso-spec.md Appendix A.5, Test 2.
        let contributor_id = compute_contributor_id("alice@example.com");
        let id = compute_comment_id(
            &contributor_id,
            "2026-03-06T14:30:00Z",
            "General feedback",
            Some("c7a3f9b2e1d04f6a"),
            None,
        );
        assert_eq!(id, "223c7685c4a30242");
    }

    #[test]
    fn test_suggestion_id() {
        let anchor = Anchor {
            rev: "abc123".into(),
            start: 5,
            end: 15,
            exact: "old text".into(),
            prefix: "before".into(),
            suffix: "after".into(),
        };
        let contributor_id = compute_contributor_id("bob@example.com");
        let id =
            compute_suggestion_id(&contributor_id, "2026-03-06T15:00:00Z", "new text", &anchor);
        assert_eq!(id.len(), 16);
        // Deterministic
        let id2 =
            compute_suggestion_id(&contributor_id, "2026-03-06T15:00:00Z", "new text", &anchor);
        assert_eq!(id, id2);
    }

    #[test]
    fn test_scan_asset_references_markdown_images() {
        let md =
            "# Doc\n\n![diagram](assets/diagram.png)\n\nSome text.\n\n![photo](assets/photo.jpg)\n";
        let refs = scan_asset_references(md, &["assets".to_string()]);
        assert_eq!(refs, vec!["assets/diagram.png", "assets/photo.jpg"]);
    }

    #[test]
    fn test_scan_asset_references_with_dot_slash() {
        let md = "![img](./assets/test.png)\n";
        let refs = scan_asset_references(md, &["assets".to_string()]);
        assert_eq!(refs, vec!["assets/test.png"]);
    }

    #[test]
    fn test_scan_asset_references_ignores_markdown_links() {
        let md = "See [the chart](assets/chart.pdf) for details.\n";
        let refs = scan_asset_references(md, &["assets".to_string()]);
        assert!(refs.is_empty());
    }

    #[test]
    fn test_scan_asset_references_html_video_audio_source() {
        let md = r#"<video src="assets/demo.mp4"></video><audio src='assets/clip.mp3'></audio><source src="assets/track.ogg">"#;
        let refs = scan_asset_references(md, &["assets".to_string()]);
        assert_eq!(
            refs,
            vec!["assets/clip.mp3", "assets/demo.mp4", "assets/track.ogg"]
        );
    }

    #[test]
    fn test_scan_asset_references_html_img() {
        let md = r#"<img src="assets/logo.svg" alt="logo">"#;
        let refs = scan_asset_references(md, &["assets".to_string()]);
        assert_eq!(refs, vec!["assets/logo.svg"]);
    }

    #[test]
    fn test_scan_asset_references_html_img_single_quotes() {
        let md = "<img src='assets/icon.png' alt='icon'>";
        let refs = scan_asset_references(md, &["assets".to_string()]);
        assert_eq!(refs, vec!["assets/icon.png"]);
    }

    #[test]
    fn test_scan_asset_references_ignores_data_src() {
        let md = r#"<img data-src="assets/lazy.png" class="lazy">"#;
        let refs = scan_asset_references(md, &["assets".to_string()]);
        assert!(refs.is_empty());
    }

    #[test]
    fn test_scan_asset_references_ignores_custom_element() {
        let md = r#"<audio-player src="assets/x.mp3"></audio-player>"#;
        let refs = scan_asset_references(md, &["assets".to_string()]);
        assert!(refs.is_empty());
    }

    #[test]
    fn test_scan_asset_references_html_img_uppercase() {
        let md = r#"<IMG SRC="assets/logo.svg">"#;
        let refs = scan_asset_references(md, &["assets".to_string()]);
        assert_eq!(refs, vec!["assets/logo.svg"]);
    }

    #[test]
    fn test_scan_asset_references_dedup() {
        let md = "![a](assets/same.png)\n![b](assets/same.png)\n";
        let refs = scan_asset_references(md, &["assets".to_string()]);
        assert_eq!(refs, vec!["assets/same.png"]);
    }

    #[test]
    fn test_scan_asset_reference_offsets_gives_first_occurrence() {
        // The HTML form comes first in the text but is scanned second.
        let md = "é <img src=\"assets/a.png\">\n![a](assets/a.png)\n![b](./assets/b.png)\n";
        let refs = scan_asset_reference_offsets(md, &["assets".to_string()]);
        assert_eq!(refs.len(), 2);
        assert_eq!(refs["assets/a.png"], md.find("<img").unwrap());
        assert_eq!(refs["assets/b.png"], md.find("![b]").unwrap());
    }

    #[test]
    fn test_scan_asset_references_no_refs() {
        let md = "# Hello\n\nNo images here.\n![external](https://example.com/img.png)\n";
        let refs = scan_asset_references(md, &["assets".to_string()]);
        assert!(refs.is_empty());
    }

    #[test]
    fn test_scan_asset_references_mixed() {
        let md = r#"# Doc

![diagram](assets/arch.png)

See [data](assets/data.csv) and <img src="assets/logo.svg">.

![external](https://example.com/img.png)
"#;
        let refs = scan_asset_references(md, &["assets".to_string()]);
        assert_eq!(refs, vec!["assets/arch.png", "assets/logo.svg"]);
    }

    #[test]
    fn test_is_asset_referenced_matches_image_and_media() {
        assert!(is_asset_referenced(
            "![diagram](assets/arch.png)",
            "assets/arch.png"
        ));
        assert!(is_asset_referenced(
            r#"<video src="assets/demo.mp4"></video>"#,
            "assets/demo.mp4"
        ));
        assert!(is_asset_referenced(
            r#"<IMG SRC="assets/logo.svg">"#,
            "assets/logo.svg"
        ));
    }

    #[test]
    fn test_is_asset_referenced_ignores_link_and_data_src() {
        assert!(!is_asset_referenced(
            "See [the chart](assets/chart.pdf) for details.",
            "assets/chart.pdf"
        ));
        assert!(!is_asset_referenced(
            r#"<img data-src="assets/lazy.png">"#,
            "assets/lazy.png"
        ));
        assert!(!is_asset_referenced(
            r#"<audio-player src="assets/x.mp3"></audio-player>"#,
            "assets/x.mp3"
        ));
    }

    #[test]
    fn test_scan_relative_image_references_basic() {
        let md = "![shot](images/screenshot.png)\n";
        let refs = scan_relative_image_references(md);
        assert_eq!(refs, vec!["images/screenshot.png"]);
    }

    #[test]
    fn test_scan_relative_image_references_dot_slash() {
        let md = "![shot](./images/screenshot.png)\n";
        let refs = scan_relative_image_references(md);
        assert_eq!(refs, vec!["images/screenshot.png"]);
    }

    #[test]
    fn test_scan_relative_image_references_html_img() {
        let md = r#"<img src="images/screenshot.png" alt="shot">"#;
        let refs = scan_relative_image_references(md);
        assert_eq!(refs, vec!["images/screenshot.png"]);
    }

    #[test]
    fn test_scan_relative_image_references_excludes_absolute_url() {
        let md = "![x](https://example.com/x.png)\n";
        assert!(scan_relative_image_references(md).is_empty());
    }

    #[test]
    fn test_scan_relative_image_references_excludes_data_uri() {
        let md = "![x](data:image/png;base64,AAAA)\n";
        assert!(scan_relative_image_references(md).is_empty());
    }

    #[test]
    fn test_scan_relative_image_references_excludes_mailto() {
        let md = "![x](mailto:someone@example.com)\n";
        assert!(scan_relative_image_references(md).is_empty());
    }

    #[test]
    fn test_scan_relative_image_references_excludes_fragment() {
        let md = "![x](#heading)\n";
        assert!(scan_relative_image_references(md).is_empty());
    }

    #[test]
    fn test_scan_relative_image_references_excludes_links() {
        let md = "[see also](notes.md)\n";
        assert!(scan_relative_image_references(md).is_empty());
    }

    #[test]
    fn test_scan_relative_image_references_dedup() {
        let md = "![a](images/x.png)\n![b](images/x.png)\n";
        let refs = scan_relative_image_references(md);
        assert_eq!(refs, vec!["images/x.png"]);
    }

    #[test]
    fn test_scan_relative_image_references_excludes_absolute_path() {
        let md = "![x](/etc/passwd)\n";
        assert!(scan_relative_image_references(md).is_empty());
    }

    #[test]
    fn test_scan_relative_image_references_excludes_parent_dir_traversal() {
        let md = "![x](../../etc/passwd)\n";
        assert!(scan_relative_image_references(md).is_empty());
    }

    #[test]
    fn test_none_message_round_trip() {
        let rev = Revision {
            rev_id: String::new(),
            parents: vec![],
            contributor: "c7a3f9b2e1d04f6a".to_string(),
            message: None,
            content_hash: "abc123".to_string(),
            assets: vec![],
            created_at: "2026-01-01T00:00:00Z".to_string(),
            session: None,
        };
        let stored = rev.to_storage_format();
        assert!(!stored.contains("message:"));
        let parsed = Revision::from_storage_format(&stored).unwrap();
        assert_eq!(parsed.message, None);
        assert_eq!(parsed.content_hash, "abc123");
    }

    #[test]
    fn test_none_vs_empty_message_different_ids() {
        let id_none = Revision::compute_id(&[], "c7a3f9b2e1d04f6a", None, "abc123", &[]);
        let id_empty = Revision::compute_id(&[], "c7a3f9b2e1d04f6a", Some(""), "abc123", &[]);
        assert_ne!(id_none, id_empty);
    }

    #[test]
    fn test_parse_empty_object() {
        let err = Revision::from_storage_format("").unwrap_err();
        assert!(
            err.to_string().contains("empty"),
            "expected 'empty' in error: {}",
            err
        );
    }

    #[test]
    fn test_parse_wrong_header() {
        let err = Revision::from_storage_format("verso-rev-v0\ncontributor:abc\n").unwrap_err();
        assert!(
            err.to_string().contains("verso-rev-v0"),
            "expected header value in error: {}",
            err
        );
    }

    #[test]
    fn test_parse_pre_v1_1_author_field() {
        let data =
            "verso-rev-v1\nauthor:abc\ncontent-hash:abc123\ncreated-at:2026-01-01T00:00:00Z\n";
        let err = Revision::from_storage_format(data).unwrap_err();
        assert!(
            err.to_string().contains("pre-v1.1"),
            "expected migration hint in error: {}",
            err
        );
    }

    #[test]
    fn test_parse_missing_contributor() {
        let data = "verso-rev-v1\ncontent-hash:abc123\ncreated-at:2026-01-01T00:00:00Z\n";
        let err = Revision::from_storage_format(data).unwrap_err();
        assert!(
            err.to_string().contains("contributor"),
            "expected 'contributor' in error: {}",
            err
        );
    }

    #[test]
    fn test_compute_asset_hash() {
        let (hash, size) = compute_asset_hash(b"hello world");
        assert_eq!(size, 11);
        assert_eq!(hash.len(), 64);
        // SHA256 of "hello world"
        assert_eq!(
            hash,
            "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
        );
    }
}
