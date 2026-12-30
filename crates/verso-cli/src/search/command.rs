//! `verso search`: picks the documents to search and prints what is found
//! (CLI reference §4).

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Serialize;

use super::address::{Address, DocumentUrl};
use super::{Freshness, IndexStatus, SearchOptions, SearchResult, SectionHit};
use crate::index::{self, IndexEntry};
use crate::terminal::{is_control, printable};
use crate::{cli, home, serve};

const NO_DOCUMENTS: &str =
    "No indexed verso documents. Open or commit a document first, or pass --dir <path>.";

#[derive(clap::Args)]
pub struct SearchArgs {
    /// Words to search for, or the ID or URL of a document. Put a phrase in
    /// double quotes inside the argument: 'the "token refresh"'
    ///
    /// A document whose ID is the whole query comes first, before text matches.
    /// A URL with /d/<id>, a local one or a share link, finds only its document,
    /// and with #<heading> shows that section. Archived documents are found by
    /// ID or URL too, but not by text.
    #[arg(required_unless_present_any = ["reindex", "status"])]
    query: Option<String>,
    /// Search the documents under this directory instead of the ones used on
    /// this machine
    #[arg(long, value_name = "PATH")]
    dir: Option<PathBuf>,
    /// Maximum number of documents to show
    #[arg(
        long,
        value_name = "N",
        default_value_t = 10,
        value_parser = clap::value_parser!(u32).range(1..)
    )]
    limit: u32,
    /// How to search. Without an embedding provider, which this version doesn't
    /// support, `hybrid` is the same as `lexical` and `semantic` is an error
    #[arg(long, value_enum)]
    mode: Option<Mode>,
    /// How many typos to allow in a word of four or more letters that isn't in
    /// any of the documents
    #[arg(
        long,
        value_name = "0|1|2",
        default_value_t = 1,
        value_parser = clap::value_parser!(u8).range(0..=2)
    )]
    fuzzy: u8,
    /// Print the results as a JSON array
    #[arg(long)]
    json: bool,
    /// Build the search index again, then search if there is a query
    #[arg(long)]
    reindex: bool,
    /// Print statistics of the search index
    #[arg(long, conflicts_with_all = ["query", "reindex", "json"])]
    status: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Mode {
    Hybrid,
    Lexical,
    Semantic,
}

pub async fn run(args: SearchArgs, quiet: bool) -> Result<()> {
    if args.mode == Some(Mode::Semantic) {
        eprintln!(
            "error: --mode semantic needs an embedding provider, \
             which this version of verso doesn't support"
        );
        std::process::exit(2);
    }
    let note = |text: &str| {
        if !quiet {
            eprintln!("{text}");
        }
    };

    let index = read_index();
    let has_index = index.is_some();
    let entries = index.unwrap_or_default();
    let paths = match &args.dir {
        Some(dir) => documents_under(dir)?,
        None => {
            let searched = entries.iter().filter(|e| !e.archived);
            searched.map(|e| PathBuf::from(&e.path)).collect()
        }
    };
    if args.status {
        return cli::write_stdout(&render_status(&super::status(paths).await?));
    }

    let limit = args.limit as usize;
    let scope = super::manifest::normalize_paths(&paths);
    let has_documents = !scope.is_empty();
    let address = args.query.as_deref().and_then(Address::parse);
    let mut results = Vec::new();
    let mut unreadable = HashSet::new();
    let mut is_url = false;
    if let Some(address) = &address {
        let within = args.dir.is_some().then_some(&scope[..]);
        for path in address.find(&entries, within).into_iter().take(limit) {
            let (result, error) = address.result(&path);
            results.push(result);
            if error.is_some() {
                eprintln!("warning: could not read {}", printable(&path));
                unreadable.insert(path);
            }
        }
        // One that isn't found and may be of another site is only text.
        let is_text = results.is_empty() && address.may_be_of_another_site(&entries);
        if let Some(url) = address.url.as_ref().filter(|_| !is_text) {
            is_url = true;
            // Without the document index, there is no telling.
            if results.is_empty() && has_index {
                let elsewhere = address.find(&entries, None).into_iter().next();
                note(&not_found(url, args.dir.as_deref().zip(elsewhere)));
            }
        }
    }
    let found_by_address = results.len();

    if !has_documents && !is_url && results.is_empty() {
        match &args.dir {
            Some(dir) => note(&format!("No verso documents under {}.", dir.display())),
            None => note(NO_DOCUMENTS),
        }
    }
    // Even with nothing to search, documents that are gone leave the index.
    // A URL isn't searched for as text, so it needs no search index.
    let uses_index = !is_url || args.reindex;
    if uses_index && (has_documents || home::search_dir().is_some_and(|dir| dir.exists())) {
        let options = SearchOptions {
            query: args.query.clone().filter(|_| !is_url),
            paths,
            limit,
            fuzzy: args.fuzzy,
            reindex: args.reindex,
        };
        let on_wait = move || {
            if !quiet {
                eprintln!("note: waiting for another process to update the search index");
            }
        };
        let outcome = match super::search(options, on_wait).await {
            // The document that was asked for is found without the search index.
            Err(e) if !results.is_empty() && !args.reindex => {
                eprintln!("warning: could not search the text of documents: {e:#}");
                None
            }
            outcome => Some(outcome?),
        };
        if let Some(outcome) = outcome {
            for path in outcome
                .unreadable
                .iter()
                .filter(|p| !unreadable.contains(*p))
            {
                eprintln!("warning: could not read {}", printable(path));
            }
            if args.query.is_none() && outcome.freshness != Freshness::Synced {
                bail!("another process is updating the search index; retry shortly");
            }
            match outcome.freshness {
                Freshness::Synced if has_documents => match args.query {
                    None => note("Search index rebuilt."),
                    Some(_) if is_url || !results.is_empty() || !outcome.results.is_empty() => {}
                    Some(_) => note("No matches."),
                },
                Freshness::Snapshot if has_documents => {
                    let text = Freshness::Snapshot.note().unwrap_or_default();
                    if args.reindex {
                        // What was asked for didn't happen.
                        eprintln!("{text}");
                    } else {
                        note(text);
                    }
                }
                _ => {}
            }
            for result in outcome.results {
                let by_address = &results[..found_by_address];
                if results.len() < limit && !by_address.iter().any(|r| r.path == result.path) {
                    results.push(result);
                }
            }
        }
    }

    let output = if args.json {
        render_json(&results, &entries)?
    } else {
        let color = use_color(std::io::stdout().is_terminal(), |key| std::env::var_os(key));
        render_text(&results, &PathDisplay::new(), color)
    };
    cli::write_stdout(&output)
}

/// Why nothing is found for `url`. `elsewhere` is the searched directory and the
/// document's path if it isn't in there.
fn not_found(url: &DocumentUrl, elsewhere: Option<(&Path, String)>) -> String {
    if let Some((dir, path)) = elsewhere {
        let dir = dir.to_string_lossy();
        let (dir, path) = (printable(&dir), printable(&path));
        return format!("That document isn't under {dir}. It is at {path}.");
    }
    if url.is_local {
        return format!(
            "No document on this machine is known to have the URL {}.",
            url.link
        );
    }
    let pull = cli::verso_command(&["pull"], &[&url.link], cfg!(windows));
    format!("No document on this machine is known to have that link. To get it, run: {pull}")
}

/// The documents used on this machine, most recent first, also archived ones.
/// `None`, with a warning, if the index can't be read.
fn read_index() -> Option<Vec<IndexEntry>> {
    let entries = index::read_index();
    entries
        .inspect_err(|e| eprintln!("warning: could not read the document index: {e:#}"))
        .ok()
}

/// The working copies of all documents under `dir`, which may not exist.
///
/// Leaves out the same directories as a `verso serve` workspace, but visits
/// each one once, however many symlinks lead there: directories that link to
/// each other could otherwise be walked in any order. Links to a directory that
/// contains `dir` are not followed, as they lead out of it. For a subdirectory
/// that can't be read, returns the documents in it that were indexed before.
fn documents_under(dir: &Path) -> Result<Vec<PathBuf>> {
    let root =
        std::fs::canonicalize(dir).with_context(|| format!("can't search in {}", dir.display()))?;
    let mut documents = Vec::new();
    let mut unreadable = Vec::new();
    let mut visited = HashSet::from([root.clone()]);
    let mut pending = vec![root.clone()];
    while let Some(current) = pending.pop() {
        let entries = match list_dir(&current) {
            Ok(entries) => entries,
            Err(e) if current == root => {
                return Err(e).with_context(|| format!("can't search in {}", dir.display()));
            }
            Err(e) => {
                let path = printable(&current.to_string_lossy());
                eprintln!("warning: could not read {path}: {e}");
                unreadable.push(current);
                continue;
            }
        };
        for entry in entries {
            let path = entry.path();
            if serve::is_skipped_dir(&entry.file_name().to_string_lossy()) || !path.is_dir() {
                continue;
            }
            let Ok(path) = std::fs::canonicalize(path) else {
                continue;
            };
            if !root.starts_with(&path)
                && !leads_to_skipped_dir(&root, &path)
                && visited.insert(path.clone())
            {
                pending.push(path);
            }
        }
        let stores = serve::discover_folder(&current)?;
        documents.extend(stores.values().map(|store| store.working_copy_path()));
    }
    if !unreadable.is_empty() {
        let is_in = |dir: &PathBuf, document: &Path| {
            let parent = document.parent().filter(|parent| parent.starts_with(dir));
            parent.is_some_and(|parent| !leads_to_skipped_dir(dir, parent))
        };
        let indexed = super::indexed_documents()?.into_iter().map(PathBuf::from);
        documents.extend(indexed.filter(|doc| unreadable.iter().any(|dir| is_in(dir, doc))));
    }
    Ok(documents)
}

/// The entries of `dir`. Fails too if they can be listed but not looked at,
/// which takes another permission.
fn list_dir(dir: &Path) -> std::io::Result<Vec<std::fs::DirEntry>> {
    let entries: Vec<_> = std::fs::read_dir(dir)?.flatten().collect();
    if let Some(Err(e)) = entries.first().map(|e| e.path().symlink_metadata()) {
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            return Err(e);
        }
    }
    Ok(entries)
}

/// Whether `dir`, a resolved path, is a directory that a search in `root` leaves
/// out, or is inside one below `root`. A symlink can have any name, so its own
/// doesn't tell.
fn leads_to_skipped_dir(root: &Path, dir: &Path) -> bool {
    let is_skipped = |name: &OsStr| serve::is_skipped_dir(&name.to_string_lossy());
    match dir.strip_prefix(root) {
        Ok(below) => below.iter().any(is_skipped),
        Err(_) => dir.file_name().is_some_and(is_skipped),
    }
}

#[derive(Serialize)]
struct JsonResult<'a> {
    path: &'a str,
    slug: &'a str,
    title: &'a str,
    local_id: Option<&'a str>,
    doc_id: Option<&'a str>,
    score: Option<f32>,
    match_kind: &'static str,
    sections: Vec<JsonSection<'a>>,
}

#[derive(Serialize)]
struct JsonSection<'a> {
    heading: &'a str,
    heading_slug: Option<&'a str>,
    line_start: usize,
    line_end: usize,
    snippet: &'a str,
}

fn render_json<'a>(results: &'a [SearchResult], entries: &[IndexEntry]) -> Result<String> {
    let mut local_ids: HashMap<String, &str> = HashMap::new();
    let mut doc_ids: HashMap<String, &str> = HashMap::new();
    for entry in entries {
        let path = index::canonical_entry_path(&entry.path);
        local_ids.entry(path.clone()).or_insert(&entry.local_id);
        if let Some(id) = &entry.doc_id {
            doc_ids.entry(path).or_insert(id);
        }
    }
    let section = |hit: &'a SectionHit| {
        let SectionHit {
            heading,
            heading_slug,
            line_start,
            line_end,
            snippet,
            ..
        } = hit;
        JsonSection {
            heading,
            heading_slug: heading_slug.as_deref(),
            line_start: *line_start,
            line_end: *line_end,
            snippet,
        }
    };
    let results: Vec<_> = results
        .iter()
        .map(|result| JsonResult {
            path: &result.path,
            slug: &result.slug,
            title: &result.title,
            local_id: local_ids.get(&result.path).copied(),
            doc_id: doc_ids.get(&result.path).copied(),
            score: result.score,
            match_kind: match result.score {
                Some(_) => "lexical",
                None => "address",
            },
            sections: result.sections.iter().map(section).collect(),
        })
        .collect();
    Ok(escape_controls(&serde_json::to_string_pretty(&results)?) + "\n")
}

/// `json` with the characters a terminal would act on as `\u` escapes, which
/// keeps the values the same: outside of strings JSON has none of them but line
/// breaks. The ones below U+0020 are escaped in strings already.
pub(crate) fn escape_controls(json: &str) -> String {
    let mut escaped = String::with_capacity(json.len());
    for c in json.chars() {
        if c >= ' ' && is_control(c) {
            escaped.push_str(&format!("\\u{:04x}", u32::from(c)));
        } else {
            escaped.push(c);
        }
    }
    escaped
}

/// Whether to highlight matches. As usual for `NO_COLOR`, an empty variable
/// counts as unset.
fn use_color(is_terminal: bool, var: impl Fn(&str) -> Option<OsString>) -> bool {
    let is_set = |key: &str| var(key).is_some_and(|value| !value.is_empty());
    is_terminal && !is_set("VERSO_NO_COLOR") && !is_set("NO_COLOR")
}

fn render_text(results: &[SearchResult], paths: &PathDisplay, color: bool) -> String {
    let blocks: Vec<String> = results
        .iter()
        .enumerate()
        .map(|(i, result)| render_result(i + 1, result, paths, color))
        .collect();
    blocks.join("\n")
}

fn render_result(rank: usize, result: &SearchResult, paths: &PathDisplay, color: bool) -> String {
    let title = printable(&result.title);
    let path = printable(&paths.show(&result.path));
    let mut text = format!("{rank}. {title} ({path})\n");
    if let Some(hit) = result.sections.first() {
        text.push_str("   ");
        if !hit.heading.is_empty() {
            text.push_str(&printable(&hit.heading));
            text.push_str("  ");
        }
        text.push_str(&format!("(line {})\n", hit.line));
        if !hit.snippet.is_empty() {
            text.push_str(&format!("   {}\n", render_snippet(hit, color)));
        }
    }
    text
}

fn render_snippet(hit: &SectionHit, color: bool) -> String {
    let (start, end) = if color {
        ("\x1b[1;33m", "\x1b[0m")
    } else {
        ("", "")
    };
    let mut text = String::new();
    let mut at = 0;
    for highlight in &hit.highlights {
        text.push_str(&printable(&hit.snippet[at..highlight.start]));
        text.push_str(start);
        text.push_str(&printable(&hit.snippet[highlight.clone()]));
        text.push_str(end);
        at = highlight.end;
    }
    text.push_str(&printable(&hit.snippet[at..]));
    text
}

/// Shortens paths for people to read.
#[derive(Default)]
struct PathDisplay {
    current_dir: Option<PathBuf>,
    home: Option<PathBuf>,
}

impl PathDisplay {
    fn new() -> Self {
        // Resolved, like the paths of results.
        let resolved = |dir: PathBuf| std::fs::canonicalize(dir).ok();
        Self {
            current_dir: std::env::current_dir().ok().and_then(resolved),
            home: home::user_home_dir().and_then(resolved),
        }
    }

    /// Relative to the current directory or `~` if it is in there.
    fn show(&self, path: &str) -> String {
        let below = |dir: &Option<PathBuf>| {
            let relative = Path::new(path).strip_prefix(dir.as_ref()?).ok()?;
            Some(relative.to_path_buf())
        };
        if let Some(relative) = below(&self.current_dir) {
            return relative.to_string_lossy().into_owned();
        }
        match below(&self.home) {
            Some(relative) => Path::new("~").join(relative).to_string_lossy().into_owned(),
            None => path.to_string(),
        }
    }
}

fn render_status(status: &IndexStatus) -> String {
    format!(
        "Documents:          {}\n\
         Sections:           {}\n\
         Cache size:         {}\n\
         Embedding provider: none\n\
         Stale documents:    {}\n",
        status.documents,
        status.sections,
        format_bytes(status.cache_bytes),
        status.stale
    )
}

fn format_bytes(bytes: u64) -> String {
    match bytes {
        0..1_000 => format!("{bytes} B"),
        1_000..1_000_000 => format!("{:.1} KB", bytes as f64 / 1e3),
        _ => format!("{:.1} MB", bytes as f64 / 1e6),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(path: &str, hit: SectionHit) -> SearchResult {
        SearchResult {
            path: path.into(),
            slug: "a".into(),
            title: "Title".into(),
            score: Some(1.0),
            sections: vec![hit],
        }
    }

    fn hit(heading: &str, snippet: &str) -> SectionHit {
        SectionHit {
            heading: heading.into(),
            heading_slug: None,
            line_start: 3,
            line_end: 9,
            line: 5,
            snippet: snippet.into(),
            highlights: vec![],
        }
    }

    #[test]
    fn color_needs_a_terminal_and_neither_variable() {
        let with = |key: &'static str, value: &'static str| {
            move |k: &str| (k == key).then(|| OsString::from(value))
        };
        assert!(use_color(true, |_| None));
        assert!(!use_color(false, |_| None));
        assert!(!use_color(true, with("NO_COLOR", "1")));
        assert!(!use_color(true, with("VERSO_NO_COLOR", "1")));
        assert!(use_color(true, with("NO_COLOR", "")));
    }

    #[test]
    fn results_are_numbered_with_heading_line_and_highlights() {
        let mut first = hit("Run > it", "...the daemon now");
        first.highlights.push(7..13);
        let results = [
            result("/w/docs/a.md", first),
            result("/h/b.md", hit("", "")),
        ];
        let paths = PathDisplay {
            current_dir: Some("/w".into()),
            home: Some("/h".into()),
        };
        assert_eq!(
            render_text(&results, &paths, false),
            "1. Title (docs/a.md)\n   Run > it  (line 5)\n   ...the daemon now\n\n\
             2. Title (~/b.md)\n   (line 5)\n"
        );
        let colored = render_text(&results[..1], &PathDisplay::default(), true);
        assert!(colored.starts_with("1. Title (/w/docs/a.md)\n"));
        assert!(colored.ends_with("...the \x1b[1;33mdaemon\x1b[0m now\n"));
    }

    #[test]
    fn escape_sequences_in_documents_are_not_printed() {
        let result = result("/a\x07.md", hit("H\x1b[2J", "x\x1b]0;title\x07 y\u{202e}"));
        let text = render_text(&[result], &PathDisplay::default(), false);
        assert!(!text.contains(['\x1b', '\x07', '\u{202e}']), "{text:?}");
    }

    #[test]
    fn json_escapes_controls_and_keeps_the_values() {
        let text = "\x1b\n\x7f\u{80}\u{9b}2J\u{9f}\u{61c}\u{202e}\u{2069} \\ \u{a0}é שלום 😀";
        let result = result("/a\u{85}.md", hit("H\u{200f}", text));
        let json = render_json(&[result], &[]).unwrap();
        assert!(!json.contains(|c| c != '\n' && is_control(c)));
        assert!(json.contains(r"\u007f\u0080\u009b2J\u009f\u061c\u202e\u2069"));
        assert!(json.contains("\u{a0}é שלום 😀"), "others stay as they are");
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed[0]["path"], "/a\u{85}.md");
        assert_eq!(parsed[0]["sections"][0]["heading"], "H\u{200f}");
        assert_eq!(parsed[0]["sections"][0]["snippet"], text);
    }

    #[test]
    fn sizes_have_units() {
        assert_eq!(format_bytes(999), "999 B");
        assert_eq!(format_bytes(1_500), "1.5 KB");
        assert_eq!(format_bytes(12_345_678), "12.3 MB");
    }
}
