//! `[[author_rules]]` in the user config: which author the documents in a folder
//! get (CLI reference §9).

use std::path::{Path, PathBuf};

use toml::Value;

use crate::cli::UserConfig;
use crate::ops::{AuthorSource, Identity};
use crate::terminal::printable;

/// A rule that can be used.
struct Rule {
    /// As in the config, for messages.
    written: String,
    path: PathBuf,
    name: String,
    email: String,
}

/// The rules that can be used.
pub(crate) struct Rules(Vec<Rule>);

impl Rules {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The author for the document at `file`, or for any document in it if it is a
    /// directory.
    pub(crate) fn find(&self, file: &Path) -> Option<Identity> {
        if self.is_empty() {
            return None;
        }
        let file = canonical(file);
        // All that match are ancestors of one path, so the one with the most
        // components is the longest. Of several for the same path, this is the last.
        let found = self
            .0
            .iter()
            .filter(|rule| file.starts_with(&rule.path))
            .max_by_key(|rule| rule.path.components().count())?;
        let source = AuthorSource::Rule {
            path: found.written.clone(),
        };
        Some((found.name.clone(), found.email.clone(), source))
    }
}

/// The author that the rules in `config` give the document at `file`, or any
/// document in it if it is a directory. Also returns the warnings of [`read`].
pub(crate) fn find(config: &UserConfig, file: &Path) -> (Option<Identity>, Vec<String>) {
    let (rules, warnings) = read(config);
    (rules.find(file), warnings)
}

/// The rules in `config`, and a warning for each one that can't be used, wherever
/// it is for.
pub(crate) fn read(config: &UserConfig) -> (Rules, Vec<String>) {
    let (rules, warnings) = read_list(config);
    (Rules(rules), warnings)
}

fn read_list(config: &UserConfig) -> (Vec<Rule>, Vec<String>) {
    let mut rules = Vec::new();
    let mut warnings = Vec::new();
    let Some(value) = &config.author_rules else {
        return (rules, warnings);
    };
    let file = printable(&crate::home::state_display("config.toml"));
    let Some(list) = value.as_array() else {
        warnings.push(format!(
            "ignoring author_rules in {file}: each rule has to start with [[author_rules]]"
        ));
        return (rules, warnings);
    };
    let author = config.author.as_ref();
    let default_name = author.and_then(|author| author.name.as_deref());
    for (i, value) in list.iter().enumerate() {
        match read_rule(value, default_name) {
            Ok(rule) => rules.push(rule),
            Err(problem) => {
                let path = value.get("path").and_then(Value::as_str);
                let path = path.map_or(String::new(), |path| format!(" ({path:?})"));
                warnings.push(format!(
                    "ignoring rule {}{path} of author_rules in {file}: {problem}",
                    i + 1
                ));
            }
        }
    }
    (rules, warnings)
}

/// The rule in `value`, or what is wrong with it.
fn read_rule(value: &Value, default_name: Option<&str>) -> Result<Rule, &'static str> {
    // A blank text counts as none, as in `[author]`.
    let text = |key: &str, problem: &'static str| match value.get(key) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.trim()).filter(|text| !text.is_empty())),
        Some(_) => Err(problem),
    };
    text("path", "its path is not a string")?.ok_or("it has no path")?;
    // Not trimmed: a folder's name can end with a space.
    let written = value["path"].as_str().unwrap_or_default();
    let path = crate::home::expand_tilde(written);
    if !path.is_absolute() {
        if written.starts_with("~/") {
            return Err("there is no home directory for the ~ in its path");
        }
        return Err("its path is not absolute and doesn't start with ~/");
    }
    let email = text("email", "its email is not a string")?.ok_or("it has no email")?;
    let default_name = default_name.map(str::trim).filter(|name| !name.is_empty());
    let name = text("name", "its name is not a string")?
        .or(default_name)
        .ok_or("it has no name, and neither has [author]")?;
    Ok(Rule {
        written: written.to_string(),
        path: canonical(&path),
        name: name.to_string(),
        email: email.to_string(),
    })
}

/// The path that rules and documents are compared by. A document's is the one in
/// the index, where a symlinked `.md` file is a document of its own. A folder's
/// has every symlink resolved, as those of the documents in it have.
pub(crate) fn canonical(path: &Path) -> PathBuf {
    let folder = path.is_dir().then(|| std::fs::canonicalize(path).ok());
    match folder.flatten() {
        // Like the index, which has only valid Unicode.
        Some(folder) => PathBuf::from(folder.to_string_lossy().into_owned()),
        // Resolves the symlinks before it makes the path text, as the name of one
        // can be invalid Unicode.
        None => crate::index::canonicalize_index_path(path)
            .map_or_else(|_| path.to_path_buf(), PathBuf::from),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The email that `rules` give the document at `file`.
    fn email(rules: &str, file: &Path) -> Option<String> {
        let config: UserConfig = toml::from_str(rules).unwrap();
        let (found, warnings) = find(&config, file);
        assert_eq!(warnings, [""; 0]);
        found.map(|(_, email, _)| email)
    }

    /// A rule for `path`, which gives the email `email`.
    fn rule(path: &Path, email: &str) -> String {
        let path = path.display();
        format!("[[author_rules]]\npath = '{path}'\nname = \"A\"\nemail = \"{email}\"\n")
    }

    fn dir(parent: &Path, name: &str) -> PathBuf {
        let dir = parent.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_longest_rule_for_the_document_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let work = dir(tmp.path(), "work");
        let client = dir(&work, "client");
        let workshop = dir(tmp.path(), "workshop");
        let plan = client.join("plan.md");
        let folders = [rule(&client, "client"), rule(&work.join(""), "work")];
        // In either order.
        for rules in [folders.concat(), folders[1].clone() + &folders[0]] {
            let email = |file: &Path| email(&rules, file);
            assert_eq!(email(&plan).as_deref(), Some("client"));
            assert_eq!(email(&client).as_deref(), Some("client"));
            assert_eq!(email(&work.join("a.md")).as_deref(), Some("work"));
            assert_eq!(email(&workshop.join("a.md")), None);
            assert_eq!(email(&tmp.path().join("work.md")), None);
            let detour = workshop.join("../work/a.md");
            assert_eq!(email(&detour).as_deref(), Some("work"));

            let with_document = rule(&plan, "plan") + &rules;
            let email = |file: &Path| super::tests::email(&with_document, file);
            assert_eq!(email(&plan).as_deref(), Some("plan"));
            assert_eq!(email(&client.join("plan.md.md")).as_deref(), Some("client"));
        }
        let twice = rule(&work, "first") + &rule(&work.join("client/.."), "last");
        assert_eq!(email(&twice, &work.join("a.md")).as_deref(), Some("last"));
        let gone = rule(&tmp.path().join("gone"), "gone");
        assert_eq!(email(&gone, &plan), None);
    }

    #[test]
    fn a_path_can_be_in_the_home_directory() {
        let home = crate::home::user_home_dir().unwrap();
        let file = dir(&home, "rules/work").join("a.md");
        for path in ["~/rules/work", "~/rules/work/", "~/rules/work/a.md", "~/"] {
            let rules = rule(Path::new(path), "work");
            assert_eq!(email(&rules, &file).as_deref(), Some("work"), "{path}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_folders_match_but_a_symlinked_file_is_its_own_document() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let real = dir(tmp.path(), "real");
        let link = tmp.path().join("link");
        symlink(&real, &link).unwrap();
        for (of_rule, of_file) in [(&real, &link), (&link, &real), (&link, &link)] {
            for path in [of_rule.clone(), of_rule.join("a.md")] {
                let rules = rule(&path, "work");
                let file = of_file.join("a.md");
                assert_eq!(email(&rules, &file).as_deref(), Some("work"));
            }
        }
        std::fs::write(real.join("a.md"), "").unwrap();
        let other = tmp.path().join("b.md");
        symlink(real.join("a.md"), &other).unwrap();
        assert_eq!(email(&rule(&real, "work"), &other), None);
        assert_eq!(email(&rule(&other, "b"), &other).as_deref(), Some("b"));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_whose_name_is_invalid_unicode_is_resolved() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = tempfile::tempdir().unwrap();
        let real = dir(tmp.path(), "real");
        let link = tmp.path().join(std::ffi::OsStr::from_bytes(b"li\xffnk"));
        match std::os::unix::fs::symlink(&real, &link) {
            // Its file systems don't allow such a name.
            Err(_) if cfg!(target_os = "macos") => return,
            made => made.unwrap(),
        }
        let file = link.join("a.md");
        assert_eq!(email(&rule(&real, "work"), &file).as_deref(), Some("work"));
    }

    #[test]
    fn rules_that_cant_be_used_are_skipped_with_a_warning() {
        let tmp = tempfile::tempdir().unwrap();
        let path = format!("path = '{}'", tmp.path().display());
        let file = tmp.path().join("a.md");
        let find = |text: &str| {
            let config: UserConfig = toml::from_str(text).unwrap();
            let (found, warnings) = find(&config, &file);
            (found.map(|(name, email, _)| (name, email)), warnings)
        };
        let email = "email = \"a@x.org\"";
        for (bad, problem) in [
            (email.to_string(), "it has no path"),
            (format!("path = \" \"\n{email}"), "it has no path"),
            (format!("path = 1\n{email}"), "path is not a string"),
            (format!("path = \"work\"\n{email}"), "not absolute"),
            (format!("path = \"~work\"\n{email}"), "not absolute"),
            (path.clone(), "it has no email"),
            (format!("{path}\nemail = \" \""), "it has no email"),
            (format!("{path}\nemail = 1"), "email is not a string"),
            (format!("{path}\n{email}"), "it has no name"),
            (format!("{path}\n{email}\nname = \" \""), "it has no name"),
            (format!("{path}\n{email}\nname = 1"), "name is not a string"),
        ] {
            let good = format!("[[author_rules]]\n{path}\nname = \"Good\"\n{email}\n");
            let (found, warnings) = find(&format!("{good}[[author_rules]]\n{bad}\n"));
            assert_eq!(found, Some(("Good".into(), "a@x.org".into())), "{bad}");
            assert_eq!(warnings.len(), 1, "{bad}");
            assert!(warnings[0].contains("rule 2"), "{warnings:?}");
            assert!(warnings[0].contains(problem), "{bad}: {warnings:?}");
        }
        for bad in ["author_rules = 1", "author_rules = [1]", "[author_rules]"] {
            let (found, warnings) = find(bad);
            assert_eq!((found, warnings.len()), (None, 1), "{bad}");
        }
        assert_eq!(find("author_rules = []"), (None, vec![]));

        // The email isn't needed for the name.
        let author = "[author]\nname = \" Al \"\n";
        let (found, _) = find(&format!("{author}[[author_rules]]\n{path}\n{email}\n"));
        assert_eq!(found, Some(("Al".into(), "a@x.org".into())));
    }
}
