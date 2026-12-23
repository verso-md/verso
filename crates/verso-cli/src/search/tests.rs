//! Tests of indexing and searching together, on files in a temporary directory.

use super::*;
use std::fs;
use std::time::{Duration, SystemTime};

struct Library {
    dir: tempfile::TempDir,
    /// The documents searched by default.
    paths: Vec<PathBuf>,
}

impl Library {
    fn new(docs: &[(&str, &str)]) -> Self {
        let mut library = Self {
            dir: tempfile::tempdir().unwrap(),
            paths: Vec::new(),
        };
        for (name, content) in docs {
            library.write(name, content);
        }
        library
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.path().join("docs").join(name)
    }

    fn write(&mut self, name: &str, content: &str) {
        let path = self.file(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        if !self.paths.contains(&path) {
            self.paths.push(path);
        }
    }

    fn root(&self) -> PathBuf {
        self.dir.path().join("home/search")
    }

    fn data(&self) -> PathBuf {
        self.root().join(format!("v{SCHEMA_VERSION}"))
    }

    fn options(&self, query: &str) -> SearchOptions {
        SearchOptions {
            query: Some(query.to_string()),
            paths: self.paths.clone(),
            limit: 10,
            fuzzy: 1,
            reindex: false,
        }
    }

    fn run(&self, options: &SearchOptions) -> SearchOutcome {
        search_in(&self.root(), options, FIRST_INDEX_WAIT, &|| ()).unwrap()
    }

    fn search(&self, query: &str) -> Vec<SearchResult> {
        let outcome = self.run(&self.options(query));
        assert_eq!(outcome.freshness, Freshness::Synced);
        assert_eq!(outcome.unreadable, Vec::<String>::new());
        outcome.results
    }

    /// The slugs of the documents found, best first.
    fn slugs(&self, query: &str) -> Vec<String> {
        slugs(&self.search(query))
    }

    fn manifest(&self) -> Manifest {
        Manifest::load(&self.data()).unwrap().unwrap()
    }

    fn key(&self, name: &str) -> String {
        manifest::normalize_paths(&[self.file(name)]).remove(0)
    }
}

fn slugs(results: &[SearchResult]) -> Vec<String> {
    results.iter().map(|r| r.slug.clone()).collect()
}

fn highlighted(hit: &SectionHit) -> Vec<&str> {
    hit.highlights
        .iter()
        .map(|h| &hit.snippet[h.clone()])
        .collect()
}

#[test]
fn no_match_finds_nothing_even_with_documents_in_scope() {
    let library = Library::new(&[("a.md", "# Alpha\n\ntext\n"), ("b.md", "# Beta\n\nmore\n")]);
    assert!(library.search("zzyzxqq").is_empty());
    assert!(library.search("\"zzyzxqq blorp\"").is_empty());
    for blank in ["", "  ", "?!", "\"\""] {
        assert!(library.search(blank).is_empty(), "{blank:?}");
    }
}

#[test]
fn a_typo_finds_the_word_with_its_line() {
    let library = Library::new(&[(
        "local.md",
        "---\nx: y\n---\n\n# Local\n\n## Run > it\n\nSee [the\ndocs](x.md).\n\n```\nstart the daemon\n```\n",
    )]);
    let results = library.search("daemn");
    assert_eq!(slugs(&results), ["local"]);
    let hit = &results[0].sections[0];
    assert_eq!(highlighted(hit), ["daemon"]);
    assert_eq!(hit.snippet, "See the docs. start the daemon");
    assert_eq!((hit.line, hit.line_start, hit.line_end), (13, 7, 14));
    assert_eq!(hit.heading, "Run > it");
    assert_eq!(hit.heading_slug.as_deref(), Some("run--it"));

    let mut exact_only = library.options("daemn");
    exact_only.fuzzy = 0;
    assert!(library.run(&exact_only).results.is_empty());
}

#[test]
fn title_and_path_matches_show_the_start_of_the_document() {
    let library = Library::new(&[(
        "projects/roadmap.md",
        "---\na: b\n---\n\n# Quarterly goals\n\nFirst paragraph.\n\n## Later\n\nrest\n",
    )]);
    for query in ["quarterly", "roadmap", "projects", "quartrely"] {
        let results = library.search(query);
        assert_eq!(results.len(), 1, "{query}");
        assert_eq!(results[0].title, "Quarterly goals");
        assert_eq!(
            results[0].sections,
            [SectionHit {
                heading: String::new(),
                heading_slug: None,
                line_start: 1,
                line_end: 11,
                line: 1,
                snippet: "First paragraph.".into(),
                highlights: vec![],
            }],
            "{query}"
        );
    }
}

#[test]
fn a_heading_match_shows_the_start_of_its_section() {
    let library = Library::new(&[("a.md", "# T\n\nintro\n\n## Rollback\n\nUndo it.\n")]);
    let hit = library.search("rollback").remove(0).sections.remove(0);
    assert_eq!((hit.line, hit.snippet.as_str()), (5, "Undo it."));
    assert!(hit.highlights.is_empty());
}

#[test]
fn title_outranks_heading_outranks_text() {
    let library = Library::new(&[
        ("a.md", "# One\n\n## Part\n\ntokens here\n"),
        ("b.md", "# Two\n\n## Tokens\n\nwords here\n"),
        ("c.md", "# Tokens\n\n## Part\n\nwords here\n"),
    ]);
    assert_eq!(library.slugs("tokens"), ["c", "b", "a"]);
}

#[test]
fn title_outranks_text_among_many_sections() {
    // Records without a title must not make titles count as long.
    let sections: String = (0..100).map(|i| format!("\n## S{i}\n\nwords\n")).collect();
    let library = Library::new(&[
        ("a.md", &format!("# Other plan\n\nroadmap\n{sections}")),
        ("b.md", &format!("# Verso roadmap\n\nintro\n{sections}")),
    ]);
    assert_eq!(library.slugs("roadmap"), ["b", "a"]);
}

#[test]
fn a_word_that_occurs_somewhere_is_matched_exactly() {
    let mut library = Library::new(&[
        ("fuzzy.md", "# Daemons\n\nnothing\n"),
        (
            "exact.md",
            &format!("# Other\n\n{} daemon\n", "word ".repeat(300)),
        ),
    ]);
    // Common enough that BM25 gives the exact match a low score.
    for i in 0..20 {
        library.write(&format!("n{i}.md"), "# N\n\ndaemon daemon\n");
    }
    let mut options = library.options("daemon");
    options.limit = 100;
    let results = library.run(&options).results;
    assert_eq!(results.len(), 21);
    assert!(results.iter().all(|r| r.slug != "fuzzy"));

    // Somewhere in scope, that is.
    options.paths = vec![library.file("fuzzy.md")];
    assert_eq!(slugs(&library.run(&options).results), ["fuzzy"]);
}

#[test]
fn an_exact_match_in_text_outranks_a_fuzzy_one_in_a_title() {
    let library = Library::new(&[
        ("typo.md", "# Daemon\n\n## Daemon\n\ndaemon\n"),
        (
            "exact.md",
            &format!("# Other\n\n{} zebra\n", "word ".repeat(300)),
        ),
        ("both.md", "# Both\n\nzebra crossing\n\n## D\n\ndaemon\n"),
        ("none.md", "# None\n\nnothing\n"),
    ]);
    // A misspelled word next to a correct rare one.
    for query in ["zebra daemn", "daemn zebra"] {
        assert_eq!(library.slugs(query), ["both", "exact", "typo"], "{query}");
    }
    let mut exact_only = library.options("zebra daemn");
    exact_only.fuzzy = 0;
    let mut found = slugs(&library.run(&exact_only).results);
    found.sort();
    assert_eq!(found, ["both", "exact"]);
}

#[test]
fn a_typo_counts_more_than_a_common_word() {
    let mut library = Library::new(&[
        ("both.md", "# Both\n\nstart the daemon\n"),
        ("only.md", "# Only\n\ndaemon mode\n"),
    ]);
    for i in 0..60 {
        // Some with a title that has it, which weighs more than text.
        library.write(&format!("n{i}.md"), "# The\n\n## The\n\nthe the the\n");
    }
    let mut options = library.options("the daemn");
    options.limit = 100;
    let results = library.run(&options).results;
    assert_eq!(results.len(), 62);
    assert_eq!(slugs(&results[..2]), ["both", "only"]);
    assert_eq!(highlighted(&results[0].sections[0]), ["the", "daemon"]);
    assert_eq!(highlighted(&results[1].sections[0]), ["daemon"]);

    // The document doesn't show another section for the common word.
    library.write("both.md", "# Both\n\nthe the the\n\n## Run\n\ndaemon\n");
    let best = &library.search("the daemn")[0];
    assert_eq!((best.slug.as_str(), best.sections[0].line), ("both", 7));

    options.fuzzy = 0;
    let results = library.run(&options).results;
    assert!(results.iter().all(|r| r.slug != "only"));
}

#[test]
fn with_a_typo_the_section_with_the_exact_match_comes_first() {
    let filler = "word ".repeat(300);
    let library = Library::new(&[
        (
            "a.md",
            &format!("# A\n\n## Daemon\n\nnothing\n\n## B\n\n{filler} zebra\n"),
        ),
        ("b.md", "# B\n\nother\n"),
        ("c.md", "# C\n\nother\n"),
    ]);
    let sections = library.search("zebra daemn").remove(0).sections;
    let headings: Vec<_> = sections.iter().map(|s| s.heading.as_str()).collect();
    assert_eq!(headings, ["B", "Daemon"]);
}

#[test]
fn a_typo_search_returns_each_document_once_by_its_best_section() {
    let many: String = (0..300)
        .map(|i| format!("## S{i}\n\nthe daemon\n\n"))
        .collect();
    let mut library = Library::new(&[("text.md", &many)]);
    // In a later commit, and so in another segment.
    library.search("daemon");
    library.write("heading.md", "# H\n\nthe\n\n## Daemon\n\nthe daemon\n");
    library.write("tie.md", "the daemon\n");
    let mut options = library.options("the daemn");
    let all = slugs(&library.run(&options).results);
    assert_eq!(all.len(), 3);
    assert_eq!(all[0], "heading");
    options.limit = 1;
    assert_eq!(slugs(&library.run(&options).results), all[..1]);
}

#[test]
fn a_word_common_in_the_document_does_not_hide_the_section_with_the_typo() {
    // In every document, so "the" isn't more common than "daemon" there.
    let text = "# D\n\n## Intro\n\nthe words\n\n## Two\n\nthe the\n\n\
                ## Three\n\nthe\n\n## Run\n\nstart daemon\n";
    let library = Library::new(&[("a.md", text), ("b.md", text)]);
    for result in library.search("the daemn") {
        assert_eq!(result.sections[0].heading, "Run");
        assert_eq!(highlighted(&result.sections[0]), ["daemon"]);
    }
}

#[test]
fn a_word_common_in_the_document_hardly_counts_between_its_sections() {
    // Both of the first two sections have "the" and "daemon".
    let text = "# D\n\n## The\n\nstart daemon\n\n## Daemon\n\nthe words\n\n\
                ## Three\n\nthe\n\n## Four\n\nthe\n";
    let library = Library::new(&[("a.md", text), ("b.md", text)]);
    for result in library.search("the daemn") {
        let headings: Vec<_> = result.sections.iter().map(|s| s.heading.as_str()).collect();
        assert_eq!(headings[..2], ["Daemon", "The"]);
    }
}

#[test]
fn a_phrase_does_not_span_a_heading_and_its_text() {
    let library = Library::new(&[(
        "a.md",
        "# D\n\n## Token\n\nrefresh daemon\n\n## Real\n\nthe token refresh daemon\n",
    )]);
    let sections = library.search("\"token refresh\" daemn").remove(0).sections;
    assert_eq!(sections[0].heading, "Real");
}

#[test]
fn more_matching_words_rank_higher_even_when_misspelled() {
    let library = Library::new(&[
        ("one.md", "# Zebra\n\nzebra zebra\n"),
        ("two.md", "# T\n\ndaemon\n\n## U\n\nconfig\n"),
        ("phrase.md", "# P\n\ntoken refresh by the daemon\n"),
    ]);
    assert_eq!(library.slugs("zebra daemn confg"), ["two", "one", "phrase"]);
    assert_eq!(library.slugs("\"token refresh\" confg"), ["phrase", "two"]);
}

#[test]
fn without_a_typo_the_ranking_is_the_same_as_without_tolerance() {
    let library = Library::new(&[
        ("a.md", "# The daemon\n\nthe text\n"),
        ("b.md", "# B\n\nthe the daemon daemon\n"),
        ("c.md", "# C\n\n## The\n\nthe\n"),
        ("d.md", "# D\n\ndaemons\n"),
    ]);
    // The last word resembles nothing, so it isn't a typo to rank by.
    for query in ["the daemon", "the daemon qqqqqq", "the zzzzzz"] {
        let mut exact_only = library.options(query);
        exact_only.fuzzy = 0;
        let expected = library.run(&exact_only).results;
        assert!(!expected.is_empty());
        assert_eq!(library.search(query), expected, "{query}");
    }
}

#[test]
fn status_counts_what_the_next_search_would_update() {
    let mut library = Library::new(&[("a.md", "# A\n\nx\n\n## B\n\ny\n"), ("b.md", "b\n")]);
    let status = |library: &Library| status_in(&library.root(), &library.paths).unwrap();
    assert_eq!(
        status(&library),
        IndexStatus {
            documents: 0,
            sections: 0,
            cache_bytes: 0,
            stale: 2
        }
    );
    assert!(!library.root().exists(), "asking creates nothing");

    library.search("x");
    let now = status(&library);
    assert_eq!((now.documents, now.sections, now.stale), (2, 3, 0));
    assert!(now.cache_bytes > 0);

    library.write("a.md", "# A\n\nedited\n");
    fs::remove_file(library.file("b.md")).unwrap();
    library.write("c.md", "new\n");
    let now = status(&library);
    assert_eq!((now.documents, now.stale), (2, 3));
    library.search("x");
    assert_eq!(status(&library).stale, 0);

    garble_segments(&library.data());
    fs::write(library.data().join("lexical/meta.json"), "{oops").unwrap();
    assert_eq!(status(&library).stale, 2);
}

#[test]
fn a_long_document_does_not_crowd_out_the_others() {
    let mut long = String::from("# Protocol\n");
    for i in 0..175 {
        long.push_str(&format!("\n## Part {i}\n\nprotocol protocol protocol\n"));
    }
    let mut library = Library::new(&[("long.md", &long)]);
    for i in 0..60 {
        let filler = "word ".repeat(100);
        library.write(&format!("d{i}.md"), &format!("# D\n\n{filler} protocol\n"));
    }
    let results = library.search("protocol");
    assert_eq!(results.len(), 10);
    assert_eq!(results[0].slug, "long");
    assert_eq!(results[0].sections.len(), 3);
    assert_eq!(results[0].sections[0].snippet, "protocol protocol protocol");

    // More than the default depth, past the long document's records.
    let mut options = library.options("protocol");
    options.limit = 1000;
    assert_eq!(library.run(&options).results.len(), 61);
}

#[test]
fn paging_goes_on_until_every_document_is_found() {
    // Every record of the long document outranks the short documents.
    let long: String = (0..700).map(|i| format!("## S{i}\n\nzebra\n\n")).collect();
    let library = Library::new(&[
        ("long.md", &long),
        ("x.md", &format!("zebra {}", "word ".repeat(500))),
        ("y.md", &format!("zebra {}", "word ".repeat(500))),
    ]);
    let mut found = library.slugs("zebra");
    assert_eq!(found[0], "long");
    found.sort();
    assert_eq!(found, ["long", "x", "y"]);
}

#[test]
fn only_words_of_four_characters_match_fuzzily() {
    let library = Library::new(&[("a.md", "# A\n\nthe cat went home\n")]);
    assert!(library.search("cta").is_empty());
    assert!(library.search("teh").is_empty());
    assert_eq!(library.slugs("cat"), ["a"]);
    assert_eq!(library.slugs("hmoe"), ["a"]);
    // A short word stays exact when another one is fuzzy.
    assert_eq!(library.slugs("teh hmoe"), ["a"]);
}

#[test]
fn phrases_match_in_order_and_exactly() {
    let library = Library::new(&[
        ("yes.md", "# Y\n\nafter a token\nrefresh happens\n"),
        ("no.md", "# N\n\nrefresh the token\n"),
    ]);
    let results = library.search("\"token refresh\"");
    assert_eq!(slugs(&results), ["yes"]);
    assert_eq!(highlighted(&results[0].sections[0]), ["token refresh"]);
    assert_eq!(results[0].sections[0].line, 3);
    assert!(library.search("\"tokn refresh\"").is_empty());
    assert_eq!(library.slugs("\"the token\""), ["no"]);
    assert_eq!(library.slugs("\"happens\""), ["yes"]);
}

#[test]
fn documents_out_of_scope_are_neither_returned_nor_removed() {
    let library = Library::new(&[
        ("in/a.md", "# A\n\nshared words\n"),
        ("out/b.md", "# Shared\n\nshared shared\n"),
    ]);
    assert_eq!(library.slugs("shared").len(), 2);
    for reindex in [false, true] {
        let mut scoped = library.options("shared");
        scoped.paths = vec![library.file("in/a.md")];
        scoped.reindex = reindex;
        assert_eq!(slugs(&library.run(&scoped).results), ["a"]);
        assert_eq!(library.manifest().documents.len(), 2);

        // Still indexed: found without the lock, so without a sync.
        let _lock = try_lock(&library.root()).unwrap().unwrap();
        let outcome = library.run(&library.options("shared"));
        assert_eq!(outcome.results.len(), 2, "reindex: {reindex}");
    }
    let mut nothing = library.options("shared");
    nothing.paths.clear();
    assert!(library.run(&nothing).results.is_empty());
}

#[test]
fn edits_and_deletions_are_picked_up() {
    let mut library = Library::new(&[("a.md", "# A\n\nfirst\n"), ("b.md", "# B\n\nfirst\n")]);
    assert_eq!(library.slugs("first").len(), 2);
    library.write("a.md", "# A\n\nsecond version\n");
    assert_eq!(library.slugs("first"), ["b"]);
    assert_eq!(library.slugs("second"), ["a"]);

    fs::remove_file(library.file("b.md")).unwrap();
    assert!(library.search("first").is_empty());
    assert_eq!(library.manifest().documents.len(), 1);
}

#[test]
fn many_edits_leave_one_copy_of_each_document() {
    let mut library = Library::new(&[("a.md", ""), ("b.md", "# B\n\nsteady\n")]);
    // Enough commits for Tantivy to merge their segments.
    for i in 0..9 {
        library.write("a.md", &format!("# A\n\nedit number{i}x\n"));
        assert_eq!(library.slugs(&format!("\"number{i}x\"")), ["a"]);
    }
    assert_eq!(library.slugs("edit"), ["a"]);
    assert_eq!(library.search("edit")[0].sections.len(), 1);
    assert_eq!(library.slugs("steady"), ["b"]);
}

#[test]
fn unchanged_documents_are_not_indexed_again() {
    let library = Library::new(&[("a.md", "# A\n\ntext\n")]);
    library.search("text");
    let commit = || fs::read(library.data().join("lexical/meta.json")).unwrap();
    let before = (commit(), library.manifest());
    library.search("text");
    assert_eq!((commit(), library.manifest()), before);

    // A new time alone updates the manifest, not the index.
    let file = File::options()
        .write(true)
        .open(library.file("a.md"))
        .unwrap();
    file.set_modified(SystemTime::now() + Duration::from_secs(60))
        .unwrap();
    library.search("text");
    assert_eq!(commit(), before.0);
    let key = library.key("a.md");
    let (old, new) = (
        &before.1.documents[&key],
        &library.manifest().documents[&key],
    );
    assert_ne!(old.stat, new.stat);
    assert_eq!(old.content_hash, new.content_hash);
}

#[test]
fn the_manifest_is_saved_after_the_index() {
    let mut library = Library::new(&[("a.md", "# A\n\nfirst\n")]);
    library.search("first");
    let old = fs::read(library.data().join("manifest.json")).unwrap();
    library.write("a.md", "# A\n\nsecond version\n");
    library.write("b.md", "# B\n\nsecond\n");
    library.search("second");

    // As after a crash between the two: the documents are indexed again,
    // without leaving duplicates.
    fs::write(library.data().join("manifest.json"), old).unwrap();
    let results = library.search("second");
    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|r| r.sections.len() == 1));
}

#[cfg(unix)]
#[test]
fn the_index_is_committed_when_the_manifest_cannot_be_written() {
    use std::os::unix::fs::PermissionsExt;
    let mut library = Library::new(&[("a.md", "# A\n\nfirst\n")]);
    library.search("first");
    let before = library.manifest();
    library.write("a.md", "# A\n\nsecond version\n");
    let set_mode =
        |mode| fs::set_permissions(library.data(), fs::Permissions::from_mode(mode)).unwrap();
    set_mode(0o500);
    let result = search_in(
        &library.root(),
        &library.options("second"),
        Duration::ZERO,
        &|| (),
    );
    set_mode(0o700);
    assert!(result.is_err());
    assert_eq!(library.manifest(), before);

    let lock = try_lock(&library.root()).unwrap().unwrap();
    let outcome = library.run(&library.options("second"));
    assert_eq!(outcome.freshness, Freshness::Snapshot);
    assert_eq!(slugs(&outcome.results), ["a"]);
    drop(lock);
    assert_eq!(library.slugs("second"), ["a"]);
    assert_ne!(library.manifest(), before);
}

#[test]
fn a_locked_index_is_searched_as_last_committed() {
    let mut library = Library::new(&[("a.md", "# A\n\nfirst\n")]);
    library.search("first");
    library.write("b.md", "# B\n\nfirst\n");

    // Another process, halfway through rebuilding.
    let lock = try_lock(&library.root()).unwrap().unwrap();
    let index = LexicalIndex::open(&lexical_dir(&library.data()))
        .unwrap()
        .unwrap();
    let writer = index.writer().unwrap();
    writer.remove_all().unwrap();
    writer
        .put("/elsewhere.md", &chunker::chunk("# E\n\nfirst\n", "e"))
        .unwrap();

    let outcome = library.run(&library.options("first"));
    assert_eq!(outcome.freshness, Freshness::Snapshot);
    assert!(outcome.freshness.note().is_some());
    assert_eq!(slugs(&outcome.results), ["a"]);

    drop(writer);
    drop(lock);
    assert_eq!(library.slugs("first").len(), 2);
}

#[test]
fn a_first_build_elsewhere_is_waited_for() {
    let library = Library::new(&[("a.md", "# A\n\ntext\n")]);
    create_private_dir(&library.root()).unwrap();
    let lock = try_lock(&library.root()).unwrap().unwrap();
    assert_still_building(&library);

    // The index exists by now, but nothing is committed to it.
    fs::create_dir_all(lexical_dir(&library.data())).unwrap();
    LexicalIndex::create(&lexical_dir(&library.data())).unwrap();
    assert_still_building(&library);

    // With no documents to search, there is nothing to wait for.
    let mut nothing = library.options("text");
    nothing.paths.clear();
    let outcome = search_in(&library.root(), &nothing, Duration::ZERO, &|| ()).unwrap();
    assert_eq!(outcome.freshness, Freshness::Snapshot);

    std::thread::scope(|scope| {
        let search = scope.spawn(|| library.slugs("text"));
        std::thread::sleep(Duration::from_millis(100));
        assert!(!search.is_finished());
        drop(lock);
        assert_eq!(search.join().unwrap(), ["a"]);
    });
}

#[test]
fn documents_not_indexed_yet_are_waited_for() {
    let mut library = Library::new(&[("a.md", "# A\n\ntext\n")]);
    library.search("text");
    library.write("b.md", "# B\n\ntext\n");
    let lock = try_lock(&library.root()).unwrap().unwrap();
    // One of the two is better than nothing.
    let outcome = library.run(&library.options("text"));
    assert_eq!(outcome.freshness, Freshness::Snapshot);
    assert_eq!(slugs(&outcome.results), ["a"]);
    library.paths = vec![library.file("b.md")];
    assert_still_building(&library);
    drop(lock);
    assert_eq!(library.slugs("text"), ["b"]);
}

#[test]
fn a_checked_index_stays_searchable_when_another_process_resets_it() {
    let library = Library::new(&[("a.md", "# A\n\ntext\n")]);
    library.search("text");
    let scope = [library.key("a.md")];
    let (snapshot, _) = check_unchanged(&library.data(), &scope).unwrap().unwrap();
    remove_index(&library.data());
    fs::create_dir_all(lexical_dir(&library.data())).unwrap();
    LexicalIndex::create(&lexical_dir(&library.data())).unwrap();
    assert_eq!(snapshot.search("text", &scope, 10, 1).unwrap().len(), 1);
    // The empty index isn't what the manifest describes.
    assert!(check_unchanged(&library.data(), &scope).unwrap().is_none());
}

#[test]
fn a_long_wait_is_announced_once() {
    let library = Library::new(&[("a.md", "# A\n\ntext\n")]);
    create_private_dir(&library.root()).unwrap();
    let _lock = try_lock(&library.root()).unwrap().unwrap();
    let announced = |wait| {
        let calls = std::cell::Cell::new(0);
        let on_wait = || calls.set(calls.get() + 1);
        search_in(&library.root(), &library.options("text"), wait, &on_wait).unwrap_err();
        calls.get()
    };
    assert_eq!(announced(Duration::ZERO), 0);
    assert_eq!(announced(SILENT_WAIT + Duration::from_millis(100)), 1);
}

#[cfg(unix)]
#[test]
fn unreadable_documents_are_reported_with_the_last_commit_too() {
    let mut library = Library::new(&[("a.md", "# A\n\ntext\n"), ("b.md", "# B\n\ntext\n")]);
    library.search("text");
    library.write("a.md", "# A\n\nedited text\n");
    set_mode(&library.file("b.md"), 0o000);
    let _lock = try_lock(&library.root()).unwrap().unwrap();
    let outcome = library.run(&library.options("text"));
    assert_eq!(outcome.freshness, Freshness::Snapshot);
    assert_eq!(outcome.unreadable, [library.key("b.md")]);
    assert_eq!(outcome.results.len(), 2);
}

#[test]
fn an_index_repaired_by_another_process_is_not_deleted() {
    let library = Library::new(&[("a.md", "# A\n\ntext\n")]);
    library.search("text");
    garble_segments(&library.data());
    let damaged = commit_file(&library.data());
    library.search("text");
    let repaired = commit_file(&library.data());
    assert_ne!(repaired, damaged);

    let (options, scope) = (library.options("text"), [library.key("a.md")]);
    let reset = |commit: &[u8]| {
        attempt(&library.root(), &options, &scope, Some(commit), &mut None).unwrap()
    };
    assert!(reset(&damaged).is_none());
    assert_eq!(commit_file(&library.data()), repaired);
    assert_eq!(reset(&repaired).unwrap().results.len(), 1);
    assert_ne!(commit_file(&library.data()), repaired);
}

#[test]
fn a_lock_held_from_waiting_is_used_for_the_update() {
    let mut library = Library::new(&[("a.md", "# A\n\ntext\n")]);
    library.search("text");
    library.write("b.md", "# B\n\ntext\n");
    let (options, scope) = (library.options("text"), [library.key("b.md")]);
    // Taking it again would fail, as for another process.
    let mut lock = try_lock(&library.root()).unwrap();
    assert!(lock.is_some() && try_lock(&library.root()).unwrap().is_none());
    let outcome = attempt(&library.root(), &options, &scope, None, &mut lock);
    let outcome = outcome.unwrap().unwrap();
    assert_eq!(outcome.freshness, Freshness::Synced);
    assert_eq!(slugs(&outcome.results), ["b"]);
    assert!(lock.is_none(), "released after the update");
}

#[cfg(unix)]
#[test]
fn a_document_without_records_since_a_rebuild_is_waited_for() {
    let mut library = Library::new(&[("a.md", "# A\n\ntext\n"), ("b.md", "# B\n\ntext\n")]);
    library.search("text");
    garble_segments(&library.data());
    set_mode(&library.file("a.md"), 0o000);
    assert_eq!(slugs(&library.run(&library.options("text")).results), ["b"]);
    set_mode(&library.file("a.md"), 0o600);
    assert!(library
        .manifest()
        .documents
        .contains_key(&library.key("a.md")));

    library.paths = vec![library.file("a.md")];
    let lock = try_lock(&library.root()).unwrap().unwrap();
    assert_still_building(&library);
    drop(lock);
    assert_eq!(library.slugs("text"), ["a"]);
}

/// Check that a search that can't wait fails, as opposed to finding nothing.
fn assert_still_building(library: &Library) {
    let error = search_in(
        &library.root(),
        &library.options("text"),
        Duration::ZERO,
        &|| (),
    )
    .unwrap_err();
    assert!(error.to_string().contains("retry shortly"), "{error:#}");
}

#[test]
fn the_lock_is_only_taken_if_something_changed() {
    let mut library = Library::new(&[("a.md", "# A\n\ntext\n"), ("b.md", "# B\n\ntext\n")]);
    fs::create_dir_all(library.file("dir.md")).unwrap();
    library.paths.push(library.file("dir.md"));
    let options = library.options("text");
    library.run(&options);
    let freshness = |library: &Library| {
        let _lock = try_lock(&library.root()).unwrap().unwrap();
        let outcome = library.run(&options);
        assert!(!outcome.results.is_empty());
        (outcome.freshness, outcome.unreadable)
    };
    // One that can't be read is reported, but is no change.
    let unreadable = vec![library.key("dir.md")];
    assert_eq!(freshness(&library), (Freshness::Synced, unreadable));

    library.write("a.md", "# A\n\nedited text\n");
    assert_eq!(freshness(&library).0, Freshness::Snapshot);
    library.run(&options);
    assert_eq!(freshness(&library).0, Freshness::Synced);
    fs::remove_file(library.file("b.md")).unwrap();
    assert_eq!(freshness(&library).0, Freshness::Snapshot);
}

#[cfg(unix)]
#[test]
fn an_unchanged_document_that_became_unreadable_is_reported() {
    let library = Library::new(&[("a.md", "# A\n\ntext\n")]);
    library.search("text");
    set_mode(&library.file("a.md"), 0o000);
    let outcome = library.run(&library.options("text"));
    assert_eq!(outcome.unreadable, [library.key("a.md")]);
    assert_eq!(slugs(&outcome.results), ["a"]);
}

#[cfg(unix)]
#[test]
fn index_files_that_cannot_be_opened_are_an_error_with_a_hint() {
    let library = Library::new(&[("a.md", "# A\n\ntext\n")]);
    library.search("text");
    let hint = format!("you can delete {}", library.root().display());
    for file in ["manifest.json", "lexical/meta.json"] {
        let file = library.data().join(file);
        set_mode(&file, 0o000);
        let error = search_in(
            &library.root(),
            &library.options("text"),
            Duration::ZERO,
            &|| (),
        );
        set_mode(&file, 0o600);
        let error = format!("{:#}", error.unwrap_err());
        assert!(error.contains(&hint), "{error}");
    }
    fs::remove_dir_all(library.root()).unwrap();
    assert_eq!(library.slugs("text"), ["a"]);
}

#[test]
fn old_versions_are_removed_but_never_the_lock() {
    let library = Library::new(&[("a.md", "# A\n\ntext\n")]);
    let root = library.root();
    let newer = format!("v{}", SCHEMA_VERSION + 1);
    for dir in ["v0", &newer, "vault"] {
        fs::create_dir_all(root.join(dir).join("lexical")).unwrap();
    }
    let lock = root.join("search.lock");
    fs::write(&lock, "same file").unwrap();
    library.search("text");
    assert!(!root.join("v0").exists());
    assert!(root.join(&newer).exists() && root.join("vault").exists());
    assert!(library.data().join("manifest.json").exists());
    assert_eq!(fs::read_to_string(&lock).unwrap(), "same file");
}

/// Damage an index, and check that the next search repairs it.
fn assert_repaired(damage: impl Fn(&Path)) {
    let library = Library::new(&[("a.md", "# A\n\ntext\n")]);
    library.search("text");
    let lock = library.root().join("search.lock");
    fs::write(&lock, "same file").unwrap();
    damage(&library.data());
    assert_eq!(library.slugs("text"), ["a"]);
    assert_eq!(library.slugs("text"), ["a"], "second search");
    assert_eq!(fs::read_to_string(&lock).unwrap(), "same file");
}

#[test]
fn a_garbled_index_is_built_again() {
    assert_repaired(|d| fs::write(d.join("lexical/meta.json"), "{oops").unwrap());
}

#[test]
fn a_missing_index_is_built_again() {
    assert_repaired(|d| fs::remove_dir_all(d.join("lexical")).unwrap());
}

#[test]
fn a_garbled_manifest_is_built_again() {
    assert_repaired(|d| fs::write(d.join("manifest.json"), "{oops").unwrap());
}

#[test]
fn an_index_with_truncated_segments_is_built_again() {
    assert_repaired(|d| {
        for file in segment_files(d) {
            fs::write(file, "x").unwrap();
        }
    });
}

#[test]
fn an_index_with_missing_segments_is_built_again() {
    assert_repaired(|d| {
        for file in segment_files(d) {
            fs::remove_file(file).unwrap();
        }
    });
}

/// Overwrite the segments' data but not their footers, which Tantivy checks.
/// It panics on data like this.
fn garble_segments(data: &Path) {
    for file in segment_files(data) {
        // The footer's length is in the 4 bytes before the last 4.
        let mut bytes = fs::read(&file).unwrap();
        let len = bytes.len();
        let footer = u32::from_le_bytes(bytes[len - 8..len - 4].try_into().unwrap());
        bytes[..len - 8 - footer as usize].fill(0xff);
        fs::write(file, bytes).unwrap();
    }
}

#[test]
fn an_index_that_makes_tantivy_panic_is_built_again() {
    assert_repaired(garble_segments);
}

// Updating a damaged index would panic on a thread of Tantivy's that aborts
// the process, so these have to notice the damage first.

#[test]
fn a_damaged_index_is_built_again_after_an_edit() {
    let mut library = Library::new(&[("a.md", "# A\n\ntext\n"), ("b.md", "# B\n\ntext\n")]);
    library.search("text");
    garble_segments(&library.data());
    library.write("a.md", "# A\n\nedited words\n");
    assert_eq!(library.slugs("edited"), ["a"]);
    assert_eq!(library.slugs("text"), ["b"]);
}

#[test]
fn a_damaged_index_is_built_again_after_a_deletion() {
    let library = Library::new(&[("a.md", "# A\n\ntext\n"), ("b.md", "# B\n\ntext\n")]);
    library.search("text");
    garble_segments(&library.data());
    fs::remove_file(library.file("a.md")).unwrap();
    assert_eq!(library.slugs("text"), ["b"]);
}

#[test]
fn a_damaged_index_is_built_again_by_reindexing() {
    let mut library = Library::new(&[("a.md", "# A\n\ntext\n")]);
    library.search("text");
    garble_segments(&library.data());
    library.write("a.md", "# A\n\nedited words\n");
    let mut options = library.options("edited");
    options.reindex = true;
    assert_eq!(slugs(&library.run(&options).results), ["a"]);
}

#[test]
fn an_index_that_was_never_filled_is_not_trusted() {
    // A crash right after creating the index, with the old manifest around.
    assert_repaired(|d| {
        fs::remove_dir_all(lexical_dir(d)).unwrap();
        fs::create_dir(lexical_dir(d)).unwrap();
        LexicalIndex::create(&lexical_dir(d)).unwrap();
    });
}

#[test]
fn an_edit_undone_after_a_crash_is_indexed_again() {
    let mut library = Library::new(&[("a.md", "# A\n\nfirst\n")]);
    library.search("first");
    let manifest = library.data().join("manifest.json");
    let old = fs::read(&manifest).unwrap();
    library.write("a.md", "# A\n\nsecond version\n");
    library.search("second");
    // The crash: the index is committed, the manifest isn't saved.
    fs::write(&manifest, old).unwrap();
    library.write("a.md", "# A\n\nfirst\n");
    assert_eq!(library.slugs("first"), ["a"]);
    assert!(library.search("second").is_empty());
}

#[test]
fn a_heading_match_on_a_split_section_is_one_hit() {
    let long = "filler text here\n\n".repeat(1000);
    let source = format!("# T\n\n## Rollback\n\n{long}\n## Other\n\nafter a rollback\n");
    let library = Library::new(&[("a.md", &source)]);
    let sections = library.search("rollback").remove(0).sections;
    let mut headings: Vec<_> = sections.iter().map(|s| s.heading.as_str()).collect();
    headings.sort_unstable();
    assert_eq!(headings, ["Other", "Rollback"]);
}

#[test]
fn long_words_are_searchable() {
    let id = "0123456789abcdef".repeat(4);
    let library = Library::new(&[("a.md", &format!("# A\n\nrevision {id}\n"))]);
    let results = library.search(&id);
    assert_eq!(highlighted(&results[0].sections[0]), [id]);
}

#[test]
fn the_home_directory_and_extension_are_not_searched() {
    let home = home::user_home_dir().unwrap();
    let dir = home.join("designs");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("plan.md"), "# A\n\ntext\n").unwrap();
    let mut library = Library::new(&[]);
    library.paths = vec![dir.join("plan.md")];
    assert_eq!(library.slugs("designs"), ["plan"]);
    assert_eq!(library.slugs("plan"), ["plan"]);
    let folder = home.file_name().unwrap().to_str().unwrap();
    assert!(library.search(&format!("\"{folder}\"")).is_empty());
    assert!(library.search("md").is_empty());
}

#[test]
fn a_rebuild_keeps_documents_out_of_scope() {
    type Damage = fn(&Library);
    let damages: [Damage; 2] = [
        // A crash before the manifest was saved: it describes another commit.
        |library| {
            let mut manifest = library.manifest();
            let entry = manifest.documents.get_mut(&library.key("a.md")).unwrap();
            entry.content_hash = "earlier".into();
            manifest.save(&library.data()).unwrap();
        },
        |library| garble_segments(&library.data()),
    ];
    for damage in damages {
        let library = Library::new(&[("a.md", "# A\n\ntext\n"), ("b.md", "# B\n\ntext\n")]);
        library.search("text");
        damage(&library);
        let mut scoped = library.options("text");
        scoped.paths = vec![library.file("a.md")];
        assert_eq!(slugs(&library.run(&scoped).results), ["a"]);

        // Without the lock nothing is indexed now.
        let _lock = try_lock(&library.root()).unwrap().unwrap();
        assert_eq!(library.run(&library.options("text")).results.len(), 2);
    }
}

#[test]
fn a_damaged_index_is_not_searched_while_another_process_has_the_lock() {
    let library = Library::new(&[("a.md", "# A\n\ntext\n")]);
    library.search("text");
    garble_segments(&library.data());
    let lock = try_lock(&library.root()).unwrap().unwrap();
    assert_still_building(&library);
    drop(lock);
    assert_eq!(library.slugs("text"), ["a"]);
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(unix)]
#[test]
fn reindexing_keeps_the_records_of_an_unreadable_document() {
    let mut library = Library::new(&[("a.md", "# A\n\ntext\n"), ("b.md", "# B\n\ntext\n")]);
    library.search("text");
    let file = library.file("b.md");
    set_mode(&file, 0o000);
    assert_eq!(status_in(&library.root(), &library.paths).unwrap().stale, 0);
    // Whether or not it is in scope.
    let mut scoped = library.options("text");
    scoped.paths = vec![library.file("a.md")];
    scoped.reindex = true;
    library.run(&scoped);
    let mut all = library.options("text");
    all.reindex = true;
    let outcome = library.run(&all);
    assert_eq!(outcome.unreadable, [library.key("b.md")]);
    assert_eq!(outcome.results.len(), 2);
    assert!(outcome.results.iter().all(|r| r.sections.len() == 1));
    // Its records are from before the rebuild, and a new one has none.
    assert_eq!(status_in(&library.root(), &library.paths).unwrap().stale, 1);
    library.write("c.md", "# C\n\nnew\n");
    set_mode(&library.file("c.md"), 0o000);
    assert_eq!(status_in(&library.root(), &library.paths).unwrap().stale, 2);
    fs::remove_file(library.file("c.md")).unwrap();

    set_mode(&file, 0o600);
    library.write("b.md", "# B\n\nchanged\n");
    assert_eq!(library.slugs("text"), ["a"]);
    assert_eq!(library.slugs("changed"), ["b"]);
}

#[cfg(unix)]
#[test]
fn documents_in_an_inaccessible_directory_are_kept_and_reported() {
    let library = Library::new(&[("a.md", "# A\n\ntext\n"), ("sub/b.md", "# B\n\ntext\n")]);
    library.search("text");
    let key = library.key("sub/b.md");
    set_mode(&library.file("sub"), 0o000);
    let outcome = library.run(&library.options("text"));
    set_mode(&library.file("sub"), 0o700);
    assert_eq!(outcome.unreadable, [key]);
    assert_eq!(outcome.results.len(), 2);
    assert_eq!(library.manifest().documents.len(), 2);
}

#[cfg(unix)]
#[test]
fn an_existing_search_directory_is_made_private() {
    use std::os::unix::fs::PermissionsExt;
    let library = Library::new(&[("a.md", "text\n")]);
    fs::create_dir_all(library.root()).unwrap();
    set_mode(&library.root(), 0o755);
    library.search("text");
    let mode = fs::metadata(library.root()).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
}

#[test]
fn a_typo_in_the_text_is_not_shown_for_an_exact_heading_match() {
    let library = Library::new(&[("a.md", "# T\n\n## Daemon\n\nstart\nthe daemn\n")]);
    let hit = library.search("daemon").remove(0).sections.remove(0);
    assert_eq!((hit.line, hit.snippet.as_str()), (3, "start the daemn"));
    assert!(hit.highlights.is_empty());
}

#[test]
fn a_section_in_many_pieces_does_not_hide_other_headings() {
    // Both other headings are longer, so every piece ranks above them.
    let long = "filler text here\n\n".repeat(8000);
    let source = format!(
        "# T\n\n## Rollback\n\n{long}\n## Rollback of the first kind\n\nx\n\n\
         ## Rollback of the second kind\n\ny\n"
    );
    let library = Library::new(&[("a.md", &source)]);
    let sections = library.search("rollback").remove(0).sections;
    assert_eq!(sections.len(), 3);
    assert_eq!(sections[0].heading, "Rollback");
}

fn segment_files(data: &Path) -> Vec<PathBuf> {
    let files: Vec<PathBuf> = fs::read_dir(data.join("lexical"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_str().unwrap();
            !name.starts_with('.') && name != "meta.json"
        })
        .collect();
    assert!(!files.is_empty());
    files
}

#[test]
fn unreadable_documents_are_reported() {
    let mut library = Library::new(&[("a.md", "# A\n\ntext\n")]);
    let directory = library.file("dir.md");
    fs::create_dir_all(&directory).unwrap();
    library.paths.push(directory);
    for reindex in [false, true] {
        let mut options = library.options("text");
        options.reindex = reindex;
        let outcome = library.run(&options);
        assert_eq!(slugs(&outcome.results), ["a"]);
        assert_eq!(outcome.unreadable, [library.key("dir.md")]);
    }
}

#[test]
fn spellings_of_a_path_are_one_document() {
    let mut library = Library::new(&[("sub/a.md", "# A\n\ntext\n")]);
    library.paths.push(library.file("sub/../sub/a.md"));
    assert_eq!(library.slugs("text"), ["a"]);
    assert_eq!(library.manifest().documents.len(), 1);
}

#[cfg(unix)]
#[test]
fn a_symlinked_document_is_indexed_under_its_own_name() {
    let mut library = Library::new(&[("source.md", "# S\n\ntext\n")]);
    std::os::unix::fs::symlink("source.md", library.file("demo.md")).unwrap();
    library.paths = vec![library.file("demo.md")];
    assert_eq!(library.slugs("text"), ["demo"]);
}

#[cfg(unix)]
#[test]
fn only_the_user_can_read_the_index() {
    use std::os::unix::fs::PermissionsExt;
    let library = Library::new(&[("a.md", "text\n")]);
    library.search("text");
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&library.root()), 0o700);
    assert_ne!(mode(library.root().parent().unwrap()), 0o700);
}

#[test]
fn accents_match_however_they_are_written() {
    let library = Library::new(&[("a.md", "# A\n\nRe\u{301}sume\u{301} notes\n")]);
    assert_eq!(library.slugs("résumé"), ["a"]);
    assert_eq!(library.slugs("re\u{301}sume\u{301}"), ["a"]);
}

#[tokio::test]
async fn searches_run_from_async_code_in_the_state_directory() {
    let library = Library::new(&[("a.md", "# A\n\nasynchronous\n")]);
    let outcome = search(library.options("asynchronous"), || ())
        .await
        .unwrap();
    assert_eq!(slugs(&outcome.results), ["a"]);
    let root = home::search_dir().unwrap();
    assert!(root.join("search.lock").exists());

    // Without a query the index is only brought up to date.
    let mut options = library.options("");
    options.query = None;
    assert!(search(options, || ()).await.unwrap().results.is_empty());
}
