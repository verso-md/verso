//! `verso config authors`: switches documents that already have a saved author to
//! the one that `[[author_rules]]` give them.

use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, ensure, Context, Result};

use crate::author_rules::{self, Rules};
use crate::terminal::{printable, printable_path};
use crate::{cli, home, index, ops};
use verso_core::objects::compute_contributor_id;
use verso_core::store::{AuthorConfig, Config, Store};

/// A document whose saved author isn't the one that the rules give.
struct Candidate {
    path: PathBuf,
    saved: AuthorConfig,
    new: AuthorConfig,
}

/// What the rules mean for a document.
enum Found {
    Differs(Candidate),
    /// Nothing to switch, and why.
    Unchanged(&'static str),
}

/// Who decides whether to switch the documents listed.
enum Consent<'a> {
    /// `--yes`
    Given,
    Ask(&'a mut dyn BufRead),
    /// Nobody can be asked.
    Missing,
}

/// `verso config authors`, for the documents `files`, or without any for those in
/// the index that are in the folder `under`, or for all.
pub(crate) fn run(files: Vec<PathBuf>, under: Option<&Path>, yes: bool, quiet: bool) -> Result<()> {
    let (rules, problems) = author_rules::read(&cli::load_user_config()?);
    for problem in problems {
        eprintln!("warning: {problem}");
    }
    let is_named = !files.is_empty();
    let paths = match is_named {
        true => files,
        false => indexed(under)?,
    };
    let mut stdin = std::io::stdin().lock();
    // The list goes to stdout and the question to stderr: the user has to see both.
    let can_ask =
        stdin.is_terminal() && std::io::stdout().is_terminal() && std::io::stderr().is_terminal();
    let consent = match (yes, can_ask) {
        (true, _) => Consent::Given,
        (false, true) => Consent::Ask(&mut stdin),
        (false, false) => Consent::Missing,
    };
    switch_all(&paths, is_named, &rules, consent, quiet)
}

/// The documents in the index that are in the folder `under`, or all.
fn indexed(under: Option<&Path>) -> Result<Vec<PathBuf>> {
    let under = under.map(|dir| {
        // A shell leaves the `~` of `--under=~/work` as it is.
        let dir = dir.to_str().map_or(dir.to_path_buf(), home::expand_tilde);
        ensure!(dir.is_dir(), "not a folder: {}", printable_path(&dir));
        std::fs::canonicalize(&dir).with_context(|| format!("can't open {}", printable_path(&dir)))
    });
    let under = under.transpose()?;
    let entries = index::read_index().context("failed to read the document index")?;
    let paths = entries
        .iter()
        // A folder may have become a symlink since.
        .map(|entry| canonical(Path::new(&entry.path)))
        .filter(|path| under.as_ref().is_none_or(|dir| path.starts_with(dir)));
    Ok(paths.collect())
}

/// List the documents at `paths` whose saved author isn't the one that `rules`
/// give, and with `consent` switch them. `is_named` is whether the user named
/// them: then this says why one isn't listed, and fails if one can't be switched.
fn switch_all(
    paths: &[PathBuf],
    is_named: bool,
    rules: &Rules,
    consent: Consent,
    quiet: bool,
) -> Result<()> {
    if rules.is_empty() {
        let config = printable(&home::state_display(home::CONFIG_FILE));
        let message = format!("there are no usable [[author_rules]] in {config}");
        ensure!(!is_named, message);
        if !quiet {
            eprintln!("note: {message}");
        }
        return Ok(());
    }
    let mut candidates = Vec::new();
    let mut failed = 0;
    let mut has_skipped = false;
    let mut texts = BTreeSet::new();
    for path in paths {
        let path = canonical(path);
        match path.to_str() {
            Some(text) => {
                texts.insert(text.to_string());
            }
            // Rules and the index have paths as text. With the bytes replaced, this
            // one could be another document's.
            None => {
                report_skipped(&path, &anyhow!("its path isn't valid Unicode"));
                has_skipped = true;
                failed += usize::from(is_named);
            }
        }
    }
    for path in &distinct(texts) {
        match examine(path, rules) {
            Ok(Found::Differs(candidate)) => candidates.push(candidate),
            Ok(Found::Unchanged(why)) if is_named && !quiet => {
                eprintln!("note: {} {why}", shown(path));
            }
            Ok(Found::Unchanged(_)) => {}
            Err(e) => {
                report_skipped(path, &e);
                has_skipped = true;
                // A document that is gone can stay in the index forever.
                failed += usize::from(is_named);
            }
        }
    }

    if candidates.is_empty() {
        if !is_named && !has_skipped && !quiet {
            eprintln!("note: no document here has another saved author than author_rules give it");
        }
    } else if confirm(&candidates, consent, quiet)? {
        let mut switched = 0;
        for candidate in &candidates {
            match switch(candidate) {
                Ok(()) => switched += 1,
                Err(e) => {
                    report_skipped(&candidate.path, &e);
                    failed += 1;
                }
            }
        }
        if !quiet && switched > 0 {
            cli::write_stdout(&format!("Switched {}\n", documents(switched)))?;
        }
    }
    if failed > 0 {
        bail!("could not switch {}", documents(failed));
    }
    Ok(())
}

/// `paths`, which are canonical, sorted and with each document once: on a disk that
/// ignores case, two paths can be for the same one.
fn distinct(paths: BTreeSet<String>) -> Vec<PathBuf> {
    let mut seen: HashMap<String, Vec<String>> = HashMap::new();
    let mut distinct = Vec::new();
    for path in paths {
        let alike = seen.entry(path.to_lowercase()).or_default();
        if !alike.iter().any(|a| index::is_same_document(a, &path)) {
            distinct.push(PathBuf::from(&path));
            alike.push(path);
        }
    }
    distinct
}

/// The path of the file itself, which can have invalid Unicode.
fn canonical(path: &Path) -> PathBuf {
    index::canonicalize_path(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Compare the saved author of the document at `path` with that of the rules.
fn examine(path: &Path, rules: &Rules) -> Result<Found> {
    let Some((name, email, _)) = rules.find(path) else {
        return Ok(Found::Unchanged("isn't in the path of any of author_rules"));
    };
    let new = AuthorConfig { name, email };
    let Some(saved) = read_author(&open(path)?, path)? else {
        return Ok(Found::Unchanged("has no saved author to switch"));
    };
    if is_same(&saved, &new) {
        return Ok(Found::Unchanged("already has the author of author_rules"));
    }
    ops::check_author_to_save(&new.name, &new.email).context("the rule can't be used")?;
    Ok(Found::Differs(Candidate {
        path: path.to_path_buf(),
        saved,
        new,
    }))
}

fn open(path: &Path) -> Result<Store> {
    let store = Store::open_for_file(path)?;
    index::ensure_working_copy(&store)?;
    Ok(store)
}

/// The author saved in the config of `store`. Doesn't wait for the store's lock,
/// as this is read for many documents, and the file is replaced as a whole.
fn read_author(store: &Store, path: &Path) -> Result<Option<AuthorConfig>> {
    let text = std::fs::read_to_string(store.verso_dir().join("config.toml"))
        .context("failed to read config.toml")?;
    let config = toml::from_str::<Config>(&text).map_err(|_| {
        let table = toml::from_str(&text).unwrap_or_default();
        // Without the cause: it has the line it is about, which can be a URL
        // with a password.
        let problem = super::incomplete_author(&table, path);
        anyhow::Error::msg(problem.unwrap_or("failed to parse config.toml".into()))
    })?;
    Ok(config.author)
}

/// Whether both give the same contributor with the same name.
fn is_same(a: &AuthorConfig, b: &AuthorConfig) -> bool {
    a.name.trim() == b.name.trim() && is_same_email(a, b)
}

/// As contributor IDs do, this ignores case.
fn is_same_email(a: &AuthorConfig, b: &AuthorConfig) -> bool {
    compute_contributor_id(&a.email) == compute_contributor_id(&b.email)
}

/// List `candidates`, and find out whether to switch them.
fn confirm(candidates: &[Candidate], consent: Consent, quiet: bool) -> Result<bool> {
    let is_given = matches!(consent, Consent::Given);
    if !(quiet && is_given) {
        cli::write_stdout(&list(candidates))?;
    }
    // The names of contributors are looked up by email.
    let is_renamed = |c: &Candidate| c.saved.name.trim() != c.new.name.trim();
    if !quiet && candidates.iter().any(is_renamed) {
        eprintln!(
            "note: where the name changes, past revisions by the new email will show the new name"
        );
    }
    let input = match consent {
        Consent::Given => return Ok(true),
        Consent::Missing => {
            if !quiet {
                eprintln!("Nothing was changed. To switch without being asked, use --yes");
            }
            return Ok(false);
        }
        Consent::Ask(input) => input,
    };
    let what = match candidates.len() {
        1 => "this document".to_string(),
        n => format!("these {n} documents"),
    };
    eprint!("Switch {what}? Past revisions keep their author. [y/N] ");
    std::io::stderr().flush().ok();
    let mut answer = String::new();
    if input.read_line(&mut answer)? == 0 {
        // The end of the input, as with Ctrl-D, leaves the cursor after the question.
        eprintln!();
    }
    let is_yes = matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes");
    if !is_yes && !quiet {
        eprintln!("Nothing was changed");
    }
    Ok(is_yes)
}

/// A line per document: its path, the saved author and the new one.
fn list(candidates: &[Candidate]) -> String {
    let paths: Vec<_> = candidates.iter().map(|c| shown(&c.path)).collect();
    let width = paths.iter().map(|path| path.chars().count()).max();
    let width = width.unwrap_or(0);
    let lines = candidates.iter().zip(&paths).map(|(candidate, path)| {
        let Candidate { saved, new, .. } = candidate;
        // With another name, the saved author can be another person, as in a copy
        // of someone else's document.
        let is_email_enough = saved.name.trim() == new.name.trim();
        let author = |author: &AuthorConfig| match is_email_enough {
            true => printable(&author.email),
            false => printable(&format!("{} <{}>", author.name, author.email)),
        };
        format!("{path:width$}    {} -> {}\n", author(saved), author(new))
    });
    lines.collect()
}

/// Save the new author, if the document still has the one that was listed.
fn switch(candidate: &Candidate) -> Result<()> {
    let store = open(&candidate.path)?;
    let _guard = store.lock()?;
    let saved = read_author(&store, &candidate.path)?;
    let has = |author: &AuthorConfig| saved.as_ref().is_some_and(|saved| is_same(saved, author));
    // Such as by `verso config set author` in the meantime. It counts as switched
    // all the same, as it has the author that the user said yes to.
    if has(&candidate.new) {
        return Ok(());
    }
    ensure!(
        has(&candidate.saved),
        "its saved author has changed since it was listed"
    );
    store.set_author(&candidate.new)
}

fn report_skipped(path: &Path, e: &anyhow::Error) {
    let problem = printable(&format!("{e:#}").replace('\n', " "));
    eprintln!("warning: skipped {}: {problem}", shown(path));
}

/// `path`, which is canonical, so that it can be named in a command: relative to
/// the current directory if it is in there.
fn shown(path: &Path) -> String {
    let cwd = std::env::current_dir().and_then(std::fs::canonicalize);
    match cwd.ok().and_then(|cwd| path.strip_prefix(cwd).ok()) {
        Some(path) => printable_path(path),
        None => printable(&home::display_path(&path.to_string_lossy())),
    }
}

fn documents(count: usize) -> String {
    match count {
        1 => "1 document".to_string(),
        n => format!("{n} documents"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn author(name: &str, email: &str) -> AuthorConfig {
        let (name, email) = (name.to_string(), email.to_string());
        AuthorConfig { name, email }
    }

    /// `a.md` and `b.md` by Al's old email, and rules that give the new one.
    fn setup(dir: &Path) -> (Vec<PathBuf>, Rules) {
        let paths = ["a", "b"].map(|stem| {
            let store = Store::init(dir, stem).unwrap();
            store.set_author(&author("Al", "old@x.org")).unwrap();
            store.working_copy_path()
        });
        let config = format!(
            "[[author_rules]]\npath = '{}'\nname = \"Al\"\nemail = \"new@x.org\"\n",
            dir.display()
        );
        let (rules, problems) = author_rules::read(&toml::from_str(&config).unwrap());
        assert_eq!(problems, [""; 0]);
        (paths.to_vec(), rules)
    }

    fn email(path: &Path) -> String {
        let config = Store::open_for_file(path).unwrap().read_config().unwrap();
        config.author.unwrap().email
    }

    #[test]
    fn only_a_yes_switches() {
        for (answer, expected) in [
            ("", "old@x.org"),
            ("\n", "old@x.org"),
            ("n\n", "old@x.org"),
            ("yep\n", "old@x.org"),
            ("y\n", "new@x.org"),
            (" YES \n", "new@x.org"),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let (paths, rules) = setup(tmp.path());
            let mut input = answer.as_bytes();
            let consent = Consent::Ask(&mut input);
            switch_all(&paths, false, &rules, consent, false).unwrap();
            for path in &paths {
                assert_eq!(email(path), expected, "{answer:?}");
            }
        }
    }

    #[test]
    fn an_author_that_changes_before_the_answer_is_kept() {
        /// Sets another author for `store` when the answer is read.
        struct Late(Store);
        impl std::io::Read for Late {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.0.set_author(&author("Al", "third@x.org")).unwrap();
                (&b"y\n"[..]).read(buf)
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let (paths, rules) = setup(tmp.path());
        let late = Late(Store::open_for_file(&paths[0]).unwrap());
        let mut input = std::io::BufReader::new(late);
        let consent = Consent::Ask(&mut input);
        let e = switch_all(&paths, false, &rules, consent, false).unwrap_err();
        assert_eq!(e.to_string(), "could not switch 1 document");
        assert_eq!(email(&paths[0]), "third@x.org");
        assert_eq!(email(&paths[1]), "new@x.org");
    }
}
