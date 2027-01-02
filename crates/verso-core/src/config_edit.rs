//! Edits single settings in the text of a `config.toml`. Everything else stays
//! as it is, comments and settings that verso doesn't know included, as spec
//! Appendix E requires. [`crate::store::Config`] is for reading only: it has
//! just the settings that verso knows.

use std::fmt;

use anyhow::{bail, Context, Result};
use toml_edit::{Decor, DocumentMut, InlineTable, Item, Table, TableLike, Value};

use crate::store::{AuthorConfig, RemoteConfig};

/// The text of a `config.toml`, for editing. `to_string` gives the new text.
pub struct ConfigEdit {
    doc: DocumentMut,
    /// Whether the text started with a byte order mark, and whether all its
    /// lines ended with CRLF. `toml_edit` keeps neither.
    has_bom: bool,
    is_crlf: bool,
}

impl fmt::Display for ConfigEdit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.has_bom {
            f.write_str("\u{feff}")?;
        }
        if !self.is_crlf {
            return self.doc.fmt(f);
        }
        // Those in multi-line strings are still CRLF.
        let text = self.doc.to_string().replace("\r\n", "\n");
        f.write_str(&text.replace('\n', "\r\n"))
    }
}

impl ConfigEdit {
    pub fn parse(text: &str) -> Result<Self> {
        let doc = text.parse().context("failed to parse config.toml")?;
        let crlf = text.matches("\r\n").count();
        Ok(Self {
            doc,
            has_bom: text.starts_with('\u{feff}'),
            is_crlf: crlf > 0 && crlf == text.matches('\n').count(),
        })
    }

    /// Set the name and email in `[author]`. A `contributor_id` that an older
    /// version saved there is removed, as it can be another author's.
    pub fn set_author(&mut self, author: &AuthorConfig) -> Result<()> {
        let table = self.section_mut("author")?;
        set(table, "name", author.name.as_str());
        set(table, "email", author.email.as_str());
        self.remove("author", "contributor_id")
    }

    /// Remove `[author]` with everything in it, however it is written. Comments
    /// above it stay.
    pub fn remove_author(&mut self) -> Result<()> {
        if !self.doc.contains_key("author") {
            return Ok(());
        }
        let marker = self.unused_marker();
        if let Some(author) = self.doc.get_mut("author") {
            mark(author, &marker);
        }
        self.remove_marked(&marker)
    }

    /// Replace `[author]` with the one in `other`, or remove it if that has none.
    /// Everything in it is kept, such as keys that verso doesn't know, except for
    /// a `contributor_id` that an older version saved.
    pub fn copy_author(&mut self, other: &ConfigEdit) -> Result<()> {
        self.remove_author()?;
        if let Some(author) = other.doc.get("author") {
            let mut author = author.clone();
            forget_position(&mut author);
            self.doc.insert("author", author);
        }
        self.remove("author", "contributor_id")
    }

    /// Replace the assets directories in `[document]` with those in `other`, or
    /// remove them if that has none.
    pub fn copy_assets_dirs(&mut self, other: &ConfigEdit) -> Result<()> {
        for key in ["assets_dirs", "assets_dir"] {
            self.remove("document", key)?;
            if let Some(dirs) = other.section("document")?.and_then(|d| d.get(key)) {
                self.section_mut("document")?.insert(key, dirs.clone());
            }
        }
        Ok(())
    }

    /// Add the remote `name`, or change it to have the URL and document ID of
    /// `remote`. Its `auto_push` is only changed if `remote` has one.
    pub fn set_remote(&mut self, name: &str, remote: &RemoteConfig) -> Result<()> {
        // If the others are `[remotes.<name>]` tables, so is a new one: otherwise it
        // would need a `[remotes]` header, which would go between the first table
        // and the comments above it.
        let remotes = self.doc.get("remotes").and_then(Item::as_table);
        let has_header = !remotes.is_some_and(|t| t.is_implicit() && !t.is_dotted());
        let remotes = self.section_mut("remotes")?;
        let entry = remotes.entry(name).or_insert_with(|| {
            if has_header {
                Item::Value(InlineTable::new().into())
            } else {
                Item::Table(Table::new())
            }
        });
        let entry = entry
            .as_table_like_mut()
            .with_context(|| format!("remote '{name}' is not a table"))?;
        set(entry, "url", remote.url.as_str());
        if !remote.doc_id.is_empty() || entry.contains_key("doc_id") {
            set(entry, "doc_id", remote.doc_id.as_str());
        }
        if let Some(auto_push) = remote.auto_push {
            set(entry, "auto_push", auto_push);
        }
        Ok(())
    }

    /// Remove the remote `name`, if there is one.
    pub fn remove_remote(&mut self, name: &str) -> Result<()> {
        self.remove("remotes", name)
    }

    /// `[sync] excluded`, if it is set.
    pub fn excluded(&self) -> Result<Option<bool>> {
        let sync = self.section("sync")?;
        Ok(sync.and_then(|sync| sync.get("excluded")?.as_bool()))
    }

    /// Set `[sync] excluded`, or remove it.
    pub fn set_excluded(&mut self, excluded: Option<bool>) -> Result<()> {
        match excluded {
            Some(excluded) => set(self.section_mut("sync")?, "excluded", excluded),
            None => self.remove("sync", "excluded")?,
        }
        Ok(())
    }

    /// Replace the deprecated `[document] assets_dir` with `assets_dirs`.
    /// Fails if both are set, as either could be the one that is meant.
    pub fn rename_assets_dir(&mut self) -> Result<()> {
        let Some(document) = self.doc.get_mut("document") else {
            return Ok(());
        };
        let Some(document) = document.as_table_like_mut() else {
            return Ok(());
        };
        let Some((key, value)) = document.get_key_value("assets_dir") else {
            return Ok(());
        };
        if document.contains_key("assets_dirs") {
            bail!("config has both assets_dir and assets_dirs; remove one and retry");
        }
        let Some(Value::String(dir)) = value.as_value() else {
            return Ok(());
        };
        // The comments above the setting and after it.
        let key_decor = key.leaf_decor().clone();
        let value_decor = dir.decor().clone();
        let mut dirs = Value::from_iter([dir.value().as_str()]);
        *dirs.decor_mut() = value_decor;
        document.remove("assets_dir");
        document.insert("assets_dirs", Item::Value(dirs));
        if let Some(mut key) = document.key_mut("assets_dirs") {
            *key.leaf_decor_mut() = key_decor;
        }
        Ok(())
    }

    /// Bring the config of a store from before `.verso.<stem>/` up to date.
    /// `remotes` are the names and texts of its `remotes/<name>.toml` files.
    /// Those that aren't valid TOML, or that the config already has, are
    /// skipped. Their comments are left out, as they become inline tables; the
    /// files stay where they are.
    pub fn migrate_legacy(&mut self, remotes: &[(String, String)]) -> Result<()> {
        if self.doc.get("document").is_some_and(Item::is_table_like) {
            // Added first, so that the section stays where it is.
            let document = self.section_mut("document")?;
            if !document.contains_key("assets_dirs") {
                set(document, "assets_dirs", Value::from_iter(["assets"]));
            }
            self.remove("document", "filename")?;
        }
        for (name, text) in remotes {
            let Ok(remote) = text.parse::<DocumentMut>() else {
                continue;
            };
            let remotes = self.section_mut("remotes")?;
            if !remotes.contains_key(name) {
                let remote = remote.into_table().into_inline_table();
                remotes.insert(name, Item::Value(remote.into()));
            }
        }
        Ok(())
    }

    fn section(&self, name: &str) -> Result<Option<&dyn TableLike>> {
        let Some(section) = self.doc.get(name) else {
            return Ok(None);
        };
        let section = section.as_table_like();
        section
            .with_context(|| format!("[{name}] is not a table"))
            .map(Some)
    }

    /// The section `name`, which is added if there is none.
    fn section_mut(&mut self, name: &str) -> Result<&mut dyn TableLike> {
        self.doc
            .entry(name)
            .or_insert_with(|| Item::Table(Table::new()))
            .as_table_like_mut()
            .with_context(|| format!("[{name}] is not a table"))
    }

    /// Remove `key` from the section `name`, but keep the comments above it:
    /// they can be about more than the one entry. `toml_edit` counts them as
    /// part of the entry, so it is replaced with a marker, and then the lines
    /// that have the marker are removed. Comments inside the entry go with it.
    fn remove(&mut self, name: &str, key: &str) -> Result<()> {
        if !self.section(name)?.is_some_and(|s| s.contains_key(key)) {
            return Ok(());
        }
        let marker = self.unused_marker();
        if let Some(section) = self.doc.get_mut(name).and_then(Item::as_inline_table_mut) {
            // Its entries can share a line.
            remove_inline(section, key);
            return Ok(());
        }
        let section = self.section_mut(name)?;
        if let Some(entry) = section.get_mut(key) {
            mark(entry, &marker);
        }

        self.remove_marked(&marker)?;

        // Nor leave the header of a section that has nothing else.
        if let Some(Item::Table(section)) = self.doc.get_mut(name) {
            let suffix = section.decor().suffix().and_then(|s| s.as_str());
            let has_comment = !suffix.unwrap_or("").trim().is_empty();
            if section.is_empty() && !section.is_implicit() && !has_comment {
                section.decor_mut().set_suffix(format!(" # {marker}"));
                self.remove_marked(&marker)?;
            }
        }
        Ok(())
    }

    /// A text for [`mark`] that isn't in the config yet.
    fn unused_marker(&self) -> String {
        let mut marker = "verso-removed".to_string();
        let text = self.doc.to_string();
        while text.contains(&marker) {
            // Doubled, so that a long run of these in someone else's config
            // doesn't take one search for each.
            marker.push_str(&"-".repeat(marker.len()));
        }
        marker
    }

    /// Remove the lines that contain `marker`.
    fn remove_marked(&mut self, marker: &str) -> Result<()> {
        let marked = self.doc.to_string();
        let mut kept: Vec<&str> = Vec::new();
        let mut lines = marked.split_inclusive('\n').peekable();
        while let Some(line) = lines.next() {
            if !line.contains(marker) {
                kept.push(line);
                continue;
            }
            // Don't leave two blank lines, or one at the end.
            let is_blank = |line: &&str| line.trim().is_empty();
            if kept.last().is_some_and(is_blank) && lines.peek().is_none_or(is_blank) {
                kept.pop();
            }
        }
        self.doc = kept
            .concat()
            .parse()
            .context("failed to remove a setting from config.toml")?;
        Ok(())
    }
}

/// Let the tables in `item` go where they are inserted, not where they were in
/// the file they are from.
fn forget_position(item: &mut Item) {
    if let Item::Table(table) = item {
        table.set_position(None);
        for (_, inner) in table.iter_mut() {
            forget_position(inner);
        }
    }
}

/// Set `key` in `table`, keeping the comment after the value.
fn set(table: &mut dyn TableLike, key: &str, value: impl Into<Value>) {
    let mut value = value.into();
    let Some(Item::Value(old)) = table.get_mut(key) else {
        // In `{ a = 1 }`, the last space belongs to the `1`.
        let last = table.iter_mut().last();
        if let Some(decor) = last.and_then(|(_, last)| Some(last.as_value_mut()?.decor_mut())) {
            let suffix = decor.suffix().and_then(|s| s.as_str()).unwrap_or("");
            if !suffix.is_empty() && suffix.trim().is_empty() {
                *value.decor_mut() = Decor::new(" ", suffix);
                decor.set_suffix("");
            }
        }
        table.insert(key, Item::Value(value));
        return;
    };
    let is_same = match (&*old, &value) {
        (Value::String(old), Value::String(new)) => old.value() == new.value(),
        (Value::Boolean(old), Value::Boolean(new)) => old.value() == new.value(),
        _ => false,
    };
    // Also keeps how it is written, such as with single quotes.
    if !is_same {
        *value.decor_mut() = old.decor().clone();
        *old = value;
    }
}

/// Remove `key` from `table`, which can have several lines and comments since
/// TOML 1.1. The comments above it move to the next entry, or to the end.
fn remove_inline(table: &mut InlineTable, key: &str) {
    let mut above = String::new();
    with_leaf_decor(table, key, &mut |decor| above = prefix_of(decor));
    let keys: Vec<String> = table.iter().map(|(key, _)| key.to_string()).collect();
    let next = keys.iter().skip_while(|k| *k != key).nth(1);
    table.remove(key);
    if !above.contains('#') {
        return;
    }
    // What follows a comment has to start on a new line.
    let joined = |after: &str| match after.contains('\n') {
        true => format!("{}{after}", above.trim_end()),
        false => format!("{above}{}", after.trim_start()),
    };
    match next {
        Some(next) => with_leaf_decor(table, next, &mut |decor| {
            decor.set_prefix(joined(&prefix_of(decor)));
        }),
        None => {
            let trailing = joined(table.trailing().as_str().unwrap_or(""));
            table.set_trailing(trailing);
        }
    }
}

fn prefix_of(decor: &Decor) -> String {
    let prefix = decor.prefix().and_then(|p| p.as_str());
    prefix.unwrap_or("").to_string()
}

/// Call `f` with the decor that has the comments above the entry `key`: its own,
/// or for `key.a = 1`, that of the `a`.
fn with_leaf_decor(table: &mut dyn TableLike, key: &str, f: &mut dyn FnMut(&mut Decor)) {
    if let Some(inner) = table.get_mut(key).and_then(Item::as_table_like_mut) {
        let first = inner.iter().next().map(|(key, _)| key.to_string());
        if let Some(first) = first.filter(|_| inner.is_dotted()) {
            return with_leaf_decor(inner, &first, f);
        }
    }
    if let Some(mut key) = table.key_mut(key) {
        f(key.leaf_decor_mut());
    }
}

/// Reduce `entry` to one line that contains `marker`, with the comments that
/// are above the entry before it.
fn mark(entry: &mut Item, marker: &str) {
    match entry {
        // `key.a = 1` and `key.b = 2`: the comments are above the first one.
        Item::Table(table) if table.is_dotted() => {
            let mut is_first = true;
            table.retain(|_, _| std::mem::take(&mut is_first));
            if let Some((_, first)) = table.iter_mut().next() {
                mark(first, marker);
            }
        }
        Item::Table(table) => {
            table.clear();
            table.set_implicit(false);
            table.decor_mut().set_suffix(format!(" # {marker}"));
        }
        _ => *entry = toml_edit::value(marker),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edited(text: &str, edit: impl FnOnce(&mut ConfigEdit) -> Result<()>) -> String {
        let mut config = ConfigEdit::parse(text).unwrap();
        edit(&mut config).unwrap();
        config.to_string()
    }

    fn remote(url: &str, doc_id: &str) -> RemoteConfig {
        RemoteConfig {
            url: url.into(),
            doc_id: doc_id.into(),
            auto_push: None,
        }
    }

    #[test]
    fn settings_are_added_without_touching_the_rest() {
        let text = "# Ours\nspec_version = '1.0' # quoted\n\n[x-team]\nowner = \"docs\"\n# end\n";
        let author = AuthorConfig {
            name: "Ann".into(),
            email: "ann@example.com".into(),
        };
        let new = edited(text, |c| {
            c.set_author(&author)?;
            c.set_remote("origin", &remote("https://a", "d1"))?;
            c.set_remote("local", &remote("https://b", ""))?;
            c.set_excluded(Some(true))
        });
        assert_eq!(
            new,
            "# Ours\nspec_version = '1.0' # quoted\n\n[x-team]\nowner = \"docs\"\n\n\
             [author]\nname = \"Ann\"\nemail = \"ann@example.com\"\n\n\
             [remotes]\norigin = { url = \"https://a\", doc_id = \"d1\" }\n\
             local = { url = \"https://b\" }\n\n[sync]\nexcluded = true\n# end\n"
        );
    }

    #[test]
    fn a_remote_is_edited_in_place_however_it_is_written() {
        for (old, new) in [
            (
                "[remotes]\n# main\no = { url = \"a\", x = 1 } # why\n",
                "[remotes]\n# main\no = { url = \"b\", x = 1, doc_id = \"d\" } # why\n",
            ),
            (
                "# main\n[remotes.o] # why\nurl = \"a\" # url\n# x\nx = 1\n\n[z]\n",
                "# main\n[remotes.o] # why\nurl = \"b\" # url\n# x\nx = 1\ndoc_id = \"d\"\n\n[z]\n",
            ),
            (
                "# main\nremotes.o.url = \"a\"\nremotes.o.x = 1\n",
                "# main\nremotes.o.url = \"b\"\nremotes.o.x = 1\nremotes.o.doc_id = \"d\"\n",
            ),
            (
                "remotes = { o = { url = \"a\", x = 1 } }\n",
                "remotes = { o = { url = \"b\", x = 1, doc_id = \"d\" } }\n",
            ),
        ] {
            assert_eq!(edited(old, |c| c.set_remote("o", &remote("b", "d"))), new);
            // The same again changes nothing.
            assert_eq!(edited(new, |c| c.set_remote("o", &remote("b", "d"))), new);
        }
    }

    /// What older versions wrote: a table for each remote.
    #[test]
    fn a_remote_is_added_next_to_tables() {
        let text = "# Ours\n\n# main\n[remotes.a]\nurl = \"a\"\n\n# Team\n[x-team]\nk = 1\n";
        let new = edited(text, |c| c.set_remote("b", &remote("b", "d")));
        let added = "[remotes.b]\nurl = \"b\"\ndoc_id = \"d\"\n\n";
        assert_eq!(new, text.replace("# Team", &format!("{added}# Team")));
        assert_eq!(edited(&new, |c| c.remove_remote("b")), text);
    }

    #[test]
    fn removing_a_remote_keeps_the_comments_above_it() {
        for (old, new) in [
            (
                "[remotes]\n# ours\na = { url = \"a\" } # a\n# b\nb = { url = \"b\" }\n",
                "[remotes]\n# ours\n# b\nb = { url = \"b\" }\n",
            ),
            (
                "[remotes]\n# ours\na = { url = \"a\" }\n\n# z\n[z]\n",
                "# ours\n\n# z\n[z]\n",
            ),
            (
                "k = 1\n\n# ours\n[remotes.a] # a\nurl = \"a\"\n[remotes.a.x]\ny = 1\n\n# z\n[z]\n",
                "k = 1\n\n# ours\n\n# z\n[z]\n",
            ),
            (
                "k = 1\n\n[remotes.a]\nurl = \"a\"\n\n[z]\nk = 1\n",
                "k = 1\n\n[z]\nk = 1\n",
            ),
            ("k = 1\n\n[remotes.a]\nurl = \"a\"\n", "k = 1\n"),
            (
                "k = 1\n\n[remotes]\na = { url = \"a\" }\n\n[z]\n",
                "k = 1\n\n[z]\n",
            ),
            (
                "[remotes] # ours\na = { url = \"a\" }\n",
                "[remotes] # ours\n",
            ),
            (
                "# ours\nremotes.a.url = \"a\"\nremotes.a.x = 1\nremotes.b.url = \"b\"\n",
                "# ours\nremotes.b.url = \"b\"\n",
            ),
            (
                "remotes = { a = { url = \"a\" }, b = { url = \"b\" } }\n",
                "remotes = { b = { url = \"b\" } }\n",
            ),
            (
                "# verso-removed\n[remotes]\na = { url = \"a\" }\n",
                "# verso-removed\n",
            ),
        ] {
            assert_eq!(edited(old, |c| c.remove_remote("a")), new);
        }
        let text = "[remotes]\nb = { url = \"b\" }\n";
        assert_eq!(edited(text, |c| c.remove_remote("a")), text);
    }

    #[test]
    fn removing_a_remote_from_a_multiline_inline_table_keeps_the_comments_above_it() {
        for (old, new) in [
            (
                "remotes = {\n  # ours\n  a = { url = \"a\" },\n  # b\n  b = { url = \"b\" },\n}\n",
                "remotes = {\n  # ours\n  # b\n  b = { url = \"b\" },\n}\n",
            ),
            (
                "remotes = {\n  b = { url = \"b\" },\n  # ours\n  a = { url = \"a\" },\n  # end\n}\n",
                "remotes = {\n  b = { url = \"b\" },\n  # ours\n  # end\n}\n",
            ),
            (
                "remotes = {\n  b = { url = \"b\" },\n  # ours\n  a = { url = \"a\" } }\nk = 1\n",
                "remotes = {\n  b = { url = \"b\" }\n  # ours\n  }\nk = 1\n",
            ),
            (
                "remotes = {\n  # ours\n  a = { url = \"a\" }, b = { url = \"b\" } }\n",
                "remotes = {\n  # ours\n  b = { url = \"b\" } }\n",
            ),
            (
                "remotes = {\n  # ours\n  a.url = \"a\",\n  # b\n  b.url = \"b\",\n}\n",
                "remotes = {\n  # ours\n  # b\n  b.url = \"b\",\n}\n",
            ),
            (
                "remotes = {\n  # ours\n  a = { url = \"a\" }\n}\n",
                "remotes = {\n  # ours\n  }\n",
            ),
        ] {
            let edited = edited(old, |c| c.remove_remote("a"));
            assert!(toml::from_str::<toml::Table>(&edited).is_ok(), "{edited}");
            assert_eq!(edited, new);
        }
    }

    #[test]
    fn a_saved_contributor_id_is_removed() {
        let text =
            "[author]\nname = \"Ann\"\nemail = \"a@x\"\n# id\ncontributor_id = \"1\"\nx = 1\n";
        let author = AuthorConfig {
            name: "Bob".into(),
            email: "b@x".into(),
        };
        assert_eq!(
            edited(text, |c| c.set_author(&author)),
            "[author]\nname = \"Bob\"\nemail = \"b@x\"\n# id\nx = 1\n"
        );
        let from = ConfigEdit::parse(text).unwrap();
        assert_eq!(
            edited("", |c| c.copy_author(&from)),
            "[author]\nname = \"Ann\"\nemail = \"a@x\"\n# id\nx = 1\n"
        );
        for (from, copied) in [
            (
                "author = { name = \"Ann\", contributor_id = \"1\", x = 1 }\n",
                "author = { name = \"Ann\", x = 1 }\n",
            ),
            (
                "author.name = \"Ann\"\nauthor.contributor_id = \"1\"\nauthor.x = 1\n",
                "author.name = \"Ann\"\nauthor.x = 1\n",
            ),
        ] {
            let from = ConfigEdit::parse(from).unwrap();
            assert_eq!(edited("", |c| c.copy_author(&from)), copied);
        }
    }

    #[test]
    fn an_author_is_removed_however_it_is_written() {
        let before = "# Ours\nspec_version = \"1.0\"\n";
        let after = "\n# Merges\n[merge]\nauto_resolve = true\n# The end\n";
        let ann = "name = \"Ann\", email = \"a@x\"";
        for author in [
            "\n[author] # who\nname = \"Ann\"\n# work\nemail = \"a@x\"\nx-a = 1\n".to_string(),
            // Only half of one, and more than verso knows.
            "\n[author]\nemail = \"a@x\"\n\n[author.x-more]\na = 1\n".to_string(),
            "\n[author.x-more]\na = 1\n".to_string(),
            "\n[[author]]\nname = \"Ann\"\n".to_string(),
            format!("author = {{ {ann} }} # who\n"),
            "author.name = \"Ann\"\nauthor.email = \"a@x\"\n".to_string(),
            "author = \"Ann\"\n".to_string(),
            String::new(),
        ] {
            let text = format!("{before}{author}{after}");
            let removed = edited(&text, |c| c.remove_author());
            assert_eq!(removed, format!("{before}{after}"), "{author}");
        }
        let last = "spec_version = \"1.0\"\n\n# Who\n[author]\nname = \"verso-removed\"\n";
        assert_eq!(
            edited(last, |c| c.remove_author()),
            "spec_version = \"1.0\"\n\n# Who\n"
        );
    }

    /// With one search for each `-`, this would take hours.
    #[test]
    fn a_text_like_the_marker_does_not_slow_removal_down() {
        let rest = format!("a = \"verso-removed{}\"\n", "-".repeat(5_000_000));
        let text = format!("{rest}\n[author]\nname = \"Ann\"\n");
        assert!(edited(&text, |c| c.remove_author()) == rest);
    }

    #[test]
    fn a_copied_author_keeps_all_that_is_in_it() {
        let to = "spec_version = \"1.0\"\n\n[author]\nname = \"Ann\"\nx-ann = 1\n\n\
                  [merge]\nauto_resolve = true\n\n[remotes]\na = { url = \"a\" }\n";
        let without = to.replace("[author]\nname = \"Ann\"\nx-ann = 1\n\n", "");
        for author in [
            "\n[author] # me\nname = \"Bob\"\n# work\nemail = \"b@x\"\nx-b = 1\n",
            "\n[author]\nname = \"Bob\"\n\n[author.x-more]\na = 1\n",
            "author = { name = \"Bob\", x-b = 1 }\n",
            "author.name = \"Bob\"\nauthor.x-b = 1\n",
        ] {
            let from = format!("spec_version = \"1.0\"\n{author}\n[x-other]\nb = 1\n");
            let from = ConfigEdit::parse(&from).unwrap();
            let copied = edited(to, |c| c.copy_author(&from));
            assert!(copied.contains(author), "{copied}");
            assert!(!copied.contains("x-other"), "{copied}");
            // Nor is it in the middle of another section.
            assert_eq!(edited(&copied, |c| c.remove_author()), without);
        }
        let none = ConfigEdit::parse("spec_version = \"1.0\"\n").unwrap();
        assert_eq!(edited(to, |c| c.copy_author(&none)), without);
    }

    #[test]
    fn the_assets_dir_alias_is_renamed_with_its_comments() {
        for (old, new) in [
            (
                "[document]\n# media\nassets_dir = \"m\" # old\nx = 1\n",
                "[document]\nx = 1\n# media\nassets_dirs = [\"m\"] # old\n",
            ),
            (
                "document = { assets_dir = \"m\" }\n",
                "document = { assets_dirs = [\"m\"] }\n",
            ),
            ("[document]\nx = 1\n", "[document]\nx = 1\n"),
            ("[x]\n", "[x]\n"),
        ] {
            assert_eq!(edited(old, ConfigEdit::rename_assets_dir), new);
        }
        let both = "[document]\nassets_dir = \"a\"\nassets_dirs = [\"a\"]\n";
        let err = ConfigEdit::parse(both).unwrap().rename_assets_dir();
        assert!(err.unwrap_err().to_string().contains("both assets_dir"));
    }

    #[test]
    fn a_legacy_config_is_migrated() {
        let text =
            "# c\n[document]\n# f\nfilename = \"d.md\"\nx = 1\n\n[remotes]\na = { url = \"a\" }\n";
        let files = [
            ("a", "url = \"other\"\n"),
            ("b", "url = \"b\"\n# id\ndoc_id = \"d\"\n"),
            ("c", "not toml"),
        ]
        .map(|(name, text)| (name.to_string(), text.to_string()));
        assert_eq!(
            edited(text, |c| c.migrate_legacy(&files)),
            "# c\n[document]\n# f\nx = 1\nassets_dirs = [\"assets\"]\n\n[remotes]\n\
             a = { url = \"a\" }\nb = { url = \"b\", doc_id = \"d\" }\n"
        );
    }

    #[test]
    fn a_migrated_document_section_stays_in_place() {
        let text = "# Doc\n[document]\nfilename = \"d.md\"\n\n# Merge\n[merge]\n";
        assert_eq!(
            edited(text, |c| c.migrate_legacy(&[])),
            "# Doc\n[document]\nassets_dirs = [\"assets\"]\n\n# Merge\n[merge]\n"
        );
    }

    #[test]
    fn line_ends_and_a_byte_order_mark_are_kept() {
        let text = "\u{feff}# c\r\nk = \"\"\"a\r\nb\"\"\"\r\n[remotes]\r\n\
                    a = { url = \"a\" }\r\nb = { url = \"b\" }\r\n";
        assert_eq!(edited(text, |_| Ok(())), text);
        let new = edited(text, |c| {
            c.remove_remote("a")?;
            c.set_excluded(Some(true))
        });
        assert_eq!(
            new,
            text.replace("a = { url = \"a\" }\r\n", "") + "\r\n[sync]\r\nexcluded = true\r\n"
        );
    }
}
