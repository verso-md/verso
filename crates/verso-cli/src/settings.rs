//! `verso config`: which settings are in effect and where they come from, and
//! changing a document's author.

pub(crate) mod authors;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::{json, Value};

use crate::cli::{self, UserConfig};
use crate::ops::{self, AuthorSource};
use crate::terminal::printable;
use verso_core::objects::compute_contributor_id;
use verso_core::store::{Config, Store};

/// Where a value comes from. An author's are named as in the JSON of a document.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Source {
    /// The document's `config.toml`.
    Document,
    Environment,
    /// A rule of `[[author_rules]]` in `~/.verso/config.toml`.
    AuthorRule,
    /// `~/.verso/config.toml`.
    UserConfig,
    /// git's config.
    Git,
    /// The document index, `state.db`.
    Index,
    Default,
}

impl From<&AuthorSource> for Source {
    fn from(source: &AuthorSource) -> Self {
        match source {
            AuthorSource::Config => Source::Document,
            AuthorSource::Env => Source::Environment,
            AuthorSource::Rule { .. } => Source::AuthorRule,
            AuthorSource::UserConfig => Source::UserConfig,
            AuthorSource::Git => Source::Git,
        }
    }
}

/// A value that some source gives a setting.
#[derive(Debug, Clone, Serialize)]
struct Given {
    value: Value,
    source: Source,
    /// The source for people to read, such as the path of the file.
    source_name: String,
}

impl Given {
    fn new(value: impl Into<Value>, source: Source, source_name: impl Into<String>) -> Self {
        Given {
            value: value.into(),
            source,
            source_name: source_name.into(),
        }
    }

    fn default(value: impl Into<Value>) -> Self {
        Given::new(value, Source::Default, "default")
    }
}

#[derive(Debug, Serialize)]
struct Setting {
    key: String,
    #[serde(flatten)]
    in_effect: Given,
    overrides: Vec<Given>,
}

/// The user config, and how its path is shown.
struct User {
    config: UserConfig,
    path: String,
}

#[derive(Default)]
struct Settings {
    list: Vec<Setting>,
    /// For stderr, once there is a list: if there isn't, only the error matters.
    notes: Vec<String>,
}

impl Settings {
    /// Add the setting `key`, given its values from the one that wins to the one
    /// used last. Without any, it isn't set.
    fn add(&mut self, key: impl Into<String>, given: impl IntoIterator<Item = Given>) {
        let mut given = given.into_iter();
        if let Some(in_effect) = given.next() {
            self.list.push(Setting {
                key: key.into(),
                in_effect,
                overrides: given.collect(),
            });
        }
    }

    /// Like [`Settings::add`], with a default for when there is no other value.
    fn add_or(
        &mut self,
        key: impl Into<String>,
        given: impl IntoIterator<Item = Given>,
        default: impl Into<Value>,
    ) {
        let mut given = given.into_iter().peekable();
        match given.peek() {
            Some(_) => self.add(key, given),
            None => self.add(key, [Given::default(default)]),
        }
    }

    /// `author.name` and `author.email`, for the document at `file` in `dir` with
    /// the author `saved`, or without `file` for any there. A source counts only
    /// if it has both, so both have the same one.
    fn add_author(
        &mut self,
        dir: &Path,
        file: Option<&Path>,
        saved: Option<ops::Identity>,
        path: &str,
        user: &User,
    ) {
        let git = ops::git_identity(dir).unwrap_or_else(|e| {
            // A write without a saved author ignores git's then, too.
            let note = format!("warning: git's author isn't listed: {e:#}");
            self.notes.push(note);
            None
        });
        let (rule, problems) = crate::author_rules::find(&user.config, file.unwrap_or(dir));
        let problems = problems.into_iter().map(|p| format!("warning: {p}"));
        self.notes.extend(problems);
        let found = [
            saved,
            ops::env_identity(),
            rule,
            ops::user_identity(user.config.author.clone()),
            git,
        ];
        let mut names = Vec::new();
        let mut emails = Vec::new();
        for (name, email, source) in found.into_iter().flatten() {
            let (name_from, email_from) = match source {
                AuthorSource::Env => ("VERSO_AUTHOR_NAME".into(), "VERSO_AUTHOR_EMAIL".into()),
                _ => {
                    let from = source.display(path, &user.path);
                    (from.clone(), from)
                }
            };
            names.push(Given::new(name, (&source).into(), name_from));
            emails.push(Given::new(email, (&source).into(), email_from));
        }
        if names.is_empty() {
            self.notes.push(format!(
                "note: no author is configured, so you can't commit yet (set VERSO_AUTHOR_NAME \
                 and VERSO_AUTHOR_EMAIL, [author] in {}, or git's user.name and user.email)",
                printable(&user.path)
            ));
        }
        self.add("author.name", names);
        self.add("author.email", emails);
    }

    /// The settings that a document's config can have, except the author. `path`
    /// is that of the file, as shown.
    fn add_document(&mut self, store: &Store, config: &Config, path: &str) -> Result<()> {
        let here = |value: Value| Given::new(value, Source::Document, path);
        // For a value that has another key in the file.
        let from_key = |value: Value, key: &str| {
            Given::new(value, Source::Document, format!("{key} in {path}"))
        };

        let document = &config.document;
        let dirs = json!(document.resolve_assets_dirs()?);
        let given = match (&document.assets_dirs, &document.assets_dir) {
            (Some(_), _) => here(dirs),
            (None, Some(_)) => from_key(dirs, "document.assets_dir"),
            (None, None) => Given::default(dirs),
        };
        self.add("document.assets_dirs", [given]);

        // `Config` has the default if the file has none.
        let auto_resolve = config.merge.auto_resolve;
        let merge = read_table(store)?.remove("merge");
        let is_set = merge.is_some_and(|merge| merge.get("auto_resolve").is_some());
        let given = is_set.then(|| here(json!(auto_resolve)));
        self.add_or("merge.auto_resolve", given, auto_resolve);

        let auto_push = config.sync.auto_push.map(Value::from);
        self.add_or("sync.auto_push", auto_push.clone().map(here), true);

        let excluded = match config.sync.excluded {
            Some(excluded) => Some(here(json!(excluded))),
            // An older verso set it only in the index.
            None => {
                let excluded = crate::index::is_excluded(store, Some(config));
                let excluded = excluded.unwrap_or_else(|e| {
                    let note = format!("warning: sync.excluded can be wrong: {e:#}");
                    self.notes.push(note);
                    false
                });
                let index = crate::home::state_display("state.db");
                excluded.then(|| Given::new(true, Source::Index, index))
            }
        };
        self.add_or("sync.excluded", excluded, false);

        let mut remotes: Vec<_> = config.remotes.iter().collect();
        remotes.sort_by_key(|(name, _)| *name);
        for (name, remote) in remotes {
            let name = key_part(name);
            let key = |key: &str| format!("remotes.{name}.{key}");
            self.add(key("url"), [here(json!(redacted(&remote.url)))]);
            if !remote.doc_id.is_empty() {
                self.add(key("doc_id"), [here(json!(remote.doc_id))]);
            }
            let own = remote.auto_push.map(|own| here(json!(own)));
            let general = auto_push.clone().map(|v| from_key(v, "sync.auto_push"));
            self.add_or(key("auto_push"), own.into_iter().chain(general), true);
        }
        Ok(())
    }

    /// The user's settings, except the author.
    fn add_user(&mut self, user: &User) {
        let config = &user.config;
        let here = |value: Value| Given::new(value, Source::UserConfig, &user.path);

        // Blank ones are skipped, as `verso share` does.
        let given = |server: String| Some(redacted(&server)).filter(|s| !s.is_empty());
        let env = std::env::var("VERSO_SERVER").ok().and_then(given);
        let env = env.map(|v| Given::new(v, Source::Environment, "VERSO_SERVER"));
        let own = config.default_server.clone().and_then(given);
        let own = own.map(|v| here(json!(v)));
        let servers = env.into_iter().chain(own);
        self.add_or("default_server", servers, cli::DEFAULT_SERVER_URL);
        for (name, url) in &config.servers {
            self.add(
                format!("servers.{}", key_part(name)),
                [here(json!(redacted(url)))],
            );
        }

        // Without a home directory there is no default.
        if let Ok(home) = cli::verso_home_in(config) {
            let home = json!(home.to_string_lossy());
            let is_set = config.defaults.home.is_some();
            let given = is_set.then(|| here(home.clone()));
            self.add_or("defaults.home", given, home);
        }

        let daemon = &config.daemon;
        let max = daemon.max_active_sync.map(|max| here(json!(max)));
        self.add_or("daemon.max_active_sync", max, crate::catalog::MAX_ACTIVE);
        let pinned = daemon.pinned.as_ref().map(|pinned| here(json!(pinned)));
        self.add_or("daemon.pinned", pinned, json!([]));
    }

    /// A line per value, in columns: the key, the value and the source.
    fn to_text(&self) -> String {
        let mut rows = Vec::new();
        for setting in &self.list {
            let given = &setting.in_effect;
            let source = printable(&given.source_name);
            rows.push([printable(&setting.key), shown(&given.value), source]);
            for given in &setting.overrides {
                let source = format!("{} (overridden)", printable(&given.source_name));
                rows.push([String::new(), shown(&given.value), source]);
            }
        }
        let width = |column: usize| {
            let widths = rows.iter().map(|row| row[column].chars().count());
            widths.max().unwrap_or(0)
        };
        let (keys, values) = (width(0), width(1));
        let lines = rows
            .iter()
            .map(|[key, value, source]| format!("{key:keys$}   {value:values$}   {source}\n"));
        lines.collect()
    }
}

/// `file` relative to the current directory if it is in there, as an inferred one
/// has its full path.
fn relative(file: &Path) -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_default();
    // An empty prefix changes nothing.
    file.strip_prefix(cwd).unwrap_or(file).to_path_buf()
}

/// A name in a key, quoted as in TOML if it has to be, such as one with a dot.
fn key_part(name: &str) -> String {
    let is_bare = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
    match !name.is_empty() && name.chars().all(is_bare) {
        true => name.to_string(),
        // Written the same in JSON.
        false => json!(name).to_string(),
    }
}

/// A server as shown. A URL can have a password, or a token in its query or
/// fragment. Those aren't allowed there, so `…` shows that there is one.
pub(crate) fn redacted(server: &str) -> String {
    let server = crate::serve::redact_url_userinfo(server.trim());
    match server.find(['?', '#']) {
        Some(at) if server.contains("://") => format!("{}…", &server[..=at]),
        _ => server,
    }
}

/// A value as shown to people: a string is without quotes, unless it is blank.
fn shown(value: &Value) -> String {
    match value {
        Value::String(text) if !text.trim().is_empty() => printable(text),
        value => printable(&value.to_string()),
    }
}

/// The document's config as the file has it, without defaults.
fn read_table(store: &Store) -> Result<toml::Table> {
    let _guard = store.read_lock()?;
    let path = store.verso_dir().join("config.toml");
    let text = std::fs::read_to_string(path).context("failed to read config.toml")?;
    toml::from_str(&text).context("failed to parse config.toml")
}

/// The document's config. If it can't be used because `[author]` is incomplete,
/// the error says how to fix that.
fn read_config(store: &Store, file: &Path) -> Result<Config> {
    store.read_config().map_err(|e| {
        let table = read_table(store).unwrap_or_default();
        match incomplete_author(&table, file) {
            Some(problem) => e.context(problem),
            None => e,
        }
    })
}

/// If `[author]` in `table`, the config of the document at `file`, lacks a name or
/// an email: that, and how to set both.
fn incomplete_author(table: &toml::Table, file: &Path) -> Option<String> {
    let author = table.get("author")?.as_table()?;
    let mut keys = ["name", "email"].iter();
    if keys.all(|key| author.contains_key(*key)) {
        return None;
    }
    Some(format!(
        "[author] in {} needs a name and an email; to set both, {}",
        cli::config_display(file),
        ops::set_author_template(&relative(file))
    ))
}

/// `verso config list`, for the document at `file` or, without one, for the
/// user. Changes nothing.
pub(crate) fn list(file: Option<&Path>, json: bool) -> Result<()> {
    let user = User {
        config: cli::load_user_config()?,
        path: crate::home::state_display("config.toml"),
    };
    let mut settings = Settings::default();
    let mut document = None;
    if let Some(file) = file {
        let store = Store::open_for_file(file)?;
        let config = read_config(&store, file)?;
        let path = cli::config_display(file);
        let saved = config.author.clone();
        let saved = saved.map(|a| (a.name, a.email, AuthorSource::Config));
        let working_copy = store.working_copy_path();
        settings.add_author(&store.root, Some(&working_copy), saved, &path, &user);
        settings.add_document(&store, &config, &path)?;
        document = Some(working_copy);
    } else {
        let cwd = std::env::current_dir().context("failed to get current directory")?;
        settings.add_author(&cwd, None, None, "", &user);
    }
    settings.add_user(&user);
    for note in &settings.notes {
        eprintln!("{note}");
    }

    if !json {
        return cli::write_stdout(&settings.to_text());
    }
    let output = json!({
        "document": document.map(|path| path.to_string_lossy().into_owned()),
        "settings": settings.list,
    });
    let output = serde_json::to_string_pretty(&output)?;
    cli::write_stdout(&(crate::search::command::escape_controls(&output) + "\n"))
}

/// `verso config set author`: `author` is `Name <email>`.
pub(crate) fn set_author(file: &Path, author: &str, quiet: bool) -> Result<()> {
    let (name, email) = ops::parse_author_string(author)?;
    ops::check_author_to_save(&name, &email)?;
    let store = Store::open_for_file(file)?;
    store.set_author(&verso_core::store::AuthorConfig {
        name: name.clone(),
        email: email.clone(),
    })?;
    if quiet {
        return Ok(());
    }
    println!(
        "The next changes to {} will be by {}",
        crate::terminal::printable_path(&relative(file)),
        printable(&format!("{name} <{email}>"))
    );
    // The next change updates the name in the contributor's record, which past
    // revisions are shown with. An agent has a record of its own, with the
    // person's name and email, so compare the person's ID.
    let id = compute_contributor_id(&email);
    let known = store.read_contributors().unwrap_or_default();
    if known
        .iter()
        .any(|c| compute_contributor_id(&c.email) == id && c.name != name)
    {
        println!(
            "Past revisions keep their author, but those by this email will show the new name"
        );
    } else {
        println!("Past revisions keep their author");
    }
    Ok(())
}
