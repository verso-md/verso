//! The full-text index, stored with Tantivy.
//!
//! A document has one `doc` record with its title, slug and path, and one
//! `section` record per section with its heading and text. The title isn't
//! repeated on the sections: a title match on a long document would then fill
//! the hit list with that document's sections.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use tantivy::collector::{Collector, Count, SegmentCollector, TopDocs};
use tantivy::columnar::StrColumn;
use tantivy::directory::error::OpenReadError;
use tantivy::error::DataCorruption;
use tantivy::query::{
    AllQuery, Bm25StatisticsProvider, BooleanQuery, BoostQuery, ConstScoreQuery, FuzzyTermQuery,
    Occur, PhraseQuery, Query, TermQuery, TermSetQuery,
};
use tantivy::schema::{
    Field, IndexRecordOption, Schema, TextFieldIndexing, TextOptions, Value, FAST, STORED, STRING,
};
use tantivy::tokenizer::{LowerCaser, SimpleTokenizer, TextAnalyzer};
use tantivy::{
    DocAddress, DocId, Index, IndexMeta, IndexWriter, ReloadPolicy, Score, Searcher,
    SegmentOrdinal, SegmentReader, TantivyDocument, TantivyError, Term,
};

use super::chunker::{nfc, ChunkedDoc, Section};
use super::snippet::{self, can_be_fuzzy, coverage, ParsedQuery, TermKind};
use super::{SearchResult, SectionHit};

const KIND_DOC: &str = "doc";
const KIND_SECTION: &str = "section";

const PATH_EXACT: &str = "path_exact";

/// Memory for documents not yet written to disk. One indexing thread is
/// enough: hundreds of documents take well under a second.
const WRITER_MEMORY_BYTES: usize = 50_000_000;

/// Documents to rank even when fewer were asked for.
const MIN_CANDIDATES: usize = 50;

/// Records to ask Tantivy for at first. Doubles from page to page.
const FIRST_PAGE: usize = 256;

/// Weight of a common word in a search with a typo. A typo's match has the same
/// score wherever it is, which a common word alone could otherwise exceed.
const COMMON_WORD_BOOST: f32 = 0.01;

/// Sections to return per document: the best one and two more.
const SECTIONS_PER_DOC: usize = 3;

const TOKENIZER: &str = "verso";

/// Lowercased runs of letters and digits. Unlike Tantivy's default tokenizer
/// this keeps words over 40 bytes, such as revision IDs.
pub(super) fn analyzer() -> TextAnalyzer {
    TextAnalyzer::builder(SimpleTokenizer::default())
        .filter(LowerCaser)
        .build()
}

#[derive(Clone, Copy)]
struct Fields {
    record_kind: Field,
    path_exact: Field,
    path_text: Field,
    slug: Field,
    title: Field,
    heading: Field,
    body: Field,
    /// The beginning of the document's text, on `doc` records. Not in `body`,
    /// where it would be searched too and count matches there twice.
    preview: Field,
    line_start: Field,
    line_end: Field,
    heading_slug: Field,
}

fn schema() -> (Schema, Fields) {
    let indexing = TextFieldIndexing::default()
        .set_tokenizer(TOKENIZER)
        .set_index_option(IndexRecordOption::WithFreqsAndPositions);
    let words = TextOptions::default().set_indexing_options(indexing);
    let mut s = Schema::builder();
    let fields = Fields {
        record_kind: s.add_text_field("record_kind", STRING | STORED),
        path_exact: s.add_text_field(PATH_EXACT, STRING | STORED | FAST),
        path_text: s.add_text_field("path_text", words.clone()),
        slug: s.add_text_field("slug", words.clone() | STORED),
        title: s.add_text_field("title", words.clone() | STORED),
        heading: s.add_text_field("heading", words.clone() | STORED),
        body: s.add_text_field("body", words | STORED),
        preview: s.add_text_field("preview", STORED),
        line_start: s.add_u64_field("line_start", STORED),
        line_end: s.add_u64_field("line_end", STORED),
        heading_slug: s.add_text_field("heading_slug", STRING | STORED),
    };
    (s.build(), fields)
}

pub struct LexicalIndex {
    index: Index,
    fields: Fields,
}

impl LexicalIndex {
    /// Open the index in `dir`, or `None` if there is none.
    pub fn open(dir: &Path) -> tantivy::Result<Option<Self>> {
        if !dir.join("meta.json").exists() {
            return Ok(None);
        }
        let index = Index::open_in_dir(dir)?;
        let (schema, fields) = schema();
        if index.schema() != schema {
            return Err(TantivyError::SchemaError(
                "the search index has other fields than expected".into(),
            ));
        }
        Ok(Some(Self::new(index, fields)))
    }

    /// Create an empty index in `dir`, an existing directory without one.
    pub fn create(dir: &Path) -> tantivy::Result<Self> {
        let (schema, fields) = schema();
        Ok(Self::new(Index::create_in_dir(dir, schema)?, fields))
    }

    fn new(index: Index, fields: Fields) -> Self {
        index.tokenizers().register(TOKENIZER, analyzer());
        Self { index, fields }
    }

    /// The manifest fingerprint given to [`Writer::commit`] for the last
    /// commit. `None` before the first one.
    pub fn fingerprint(&self) -> tantivy::Result<Option<String>> {
        Ok(self.index.load_metas()?.payload)
    }

    /// A writer for replacing some of the records, after checking the files
    /// that hold the others. This reads the whole index.
    ///
    /// Tantivy applies deletions and merges on its own threads. If damaged
    /// data makes it panic there, the process is aborted, which the caller
    /// can't prevent.
    pub fn update_writer(&self) -> tantivy::Result<Writer<'_>> {
        if let Some(path) = self.index.validate_checksum()?.into_iter().next() {
            let error = DataCorruption::new(path, "the checksum doesn't match".into());
            return Err(TantivyError::DataCorruption(error));
        }
        self.writer()
    }

    /// A writer for filling the index from nothing: on one that has records,
    /// call [`Writer::remove_all`] first.
    pub fn writer(&self) -> tantivy::Result<Writer<'_>> {
        Ok(Writer {
            fields: &self.fields,
            writer: self.index.writer_with_num_threads(1, WRITER_MEMORY_BYTES)?,
        })
    }

    /// A view of the last commit, which later ones don't affect.
    pub fn snapshot(&self) -> tantivy::Result<Snapshot> {
        let reader = self
            .index
            .reader_builder()
            // The other policy starts a thread to watch for commits.
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;
        Ok(Snapshot {
            fields: self.fields,
            searcher: reader.searcher(),
        })
    }

    /// A view of the last commit if it is the one with this fingerprint.
    pub fn snapshot_of(&self, fingerprint: &str) -> tantivy::Result<Option<Snapshot>> {
        let commit = self.index.load_metas()?;
        if commit.payload.as_deref() != Some(fingerprint) {
            return Ok(None);
        }
        let snapshot = self.snapshot()?;
        // Another process may have replaced it since, perhaps with an empty
        // index that it is about to fill.
        Ok(snapshot.is_of(&commit).then_some(snapshot))
    }
}

/// Whether the error means the index is damaged or not one this version
/// reads, so that it has to be built again.
pub fn is_corrupt(error: &TantivyError) -> bool {
    use std::io::ErrorKind::{InvalidData, UnexpectedEof};
    match error {
        TantivyError::DataCorruption(_)
        | TantivyError::IncompatibleIndex(_)
        | TantivyError::DeserializeError(_)
        | TantivyError::SchemaError(_)
        | TantivyError::OpenReadError(
            OpenReadError::FileDoesNotExist(_) | OpenReadError::IncompatibleIndex(_),
        ) => true,
        TantivyError::OpenReadError(OpenReadError::IoError { io_error, .. })
        | TantivyError::IoError(io_error) => {
            matches!(io_error.kind(), InvalidData | UnexpectedEof)
        }
        _ => false,
    }
}

/// Changes to the index, invisible to searches until [`Writer::commit`].
pub struct Writer<'a> {
    fields: &'a Fields,
    writer: IndexWriter,
}

impl Writer<'_> {
    pub fn remove_all(&self) -> tantivy::Result<()> {
        self.writer.delete_all_documents()?;
        Ok(())
    }

    /// Remove the records of all documents but those in `paths`.
    pub fn remove_all_except(&self, paths: &[String]) -> tantivy::Result<()> {
        let kept = paths
            .iter()
            .map(|path| Term::from_field_text(self.fields.path_exact, path));
        self.writer.delete_query(Box::new(BooleanQuery::new(vec![
            (Occur::Must, Box::new(AllQuery)),
            (Occur::MustNot, Box::new(TermSetQuery::new(kept))),
        ])))?;
        Ok(())
    }

    pub fn remove(&self, path: &str) {
        self.writer
            .delete_term(Term::from_field_text(self.fields.path_exact, path));
    }

    /// Add a document, replacing the records it had.
    pub fn put(&self, path: &str, doc: &ChunkedDoc) -> tantivy::Result<()> {
        self.remove(path);
        let f = self.fields;
        let mut record = TantivyDocument::default();
        record.add_text(f.record_kind, KIND_DOC);
        record.add_text(f.path_exact, path);
        record.add_text(f.path_text, nfc(&super::searchable_path(path)));
        record.add_text(f.slug, nfc(&super::file_stem(path)));
        record.add_text(f.title, &doc.title);
        // A title directly followed by another heading has no text of its own.
        let first_text = doc.sections.iter().find(|s| !s.body.trim().is_empty());
        if let Some(section) = first_text {
            record.add_text(f.preview, snippet::preview(&section.body));
        }
        record.add_u64(f.line_start, 1);
        record.add_u64(f.line_end, doc.line_count as u64);
        self.writer.add_document(record)?;
        for section in &doc.sections {
            self.writer
                .add_document(self.section_record(path, section))?;
        }
        Ok(())
    }

    fn section_record(&self, path: &str, section: &Section) -> TantivyDocument {
        let f = self.fields;
        let mut record = TantivyDocument::default();
        record.add_text(f.record_kind, KIND_SECTION);
        record.add_text(f.path_exact, path);
        record.add_text(f.heading, &section.heading);
        record.add_text(f.body, &section.body);
        record.add_u64(f.line_start, section.line_start as u64);
        record.add_u64(f.line_end, section.line_end as u64);
        if let Some(slug) = &section.heading_slug {
            record.add_text(f.heading_slug, slug);
        }
        record
    }

    /// Make the changes visible and durable.
    pub fn commit(mut self, fingerprint: &str) -> tantivy::Result<()> {
        let mut commit = self.writer.prepare_commit()?;
        commit.set_payload(fingerprint);
        commit.commit()?;
        // Merges would otherwise be abandoned when the process exits, and
        // each search after an edit would leave one more segment.
        self.writer.wait_merging_threads()
    }
}

pub struct Snapshot {
    fields: Fields,
    searcher: Searcher,
}

/// A document in ranked order.
struct Candidate {
    path: String,
    score: f32,
}

/// Documents by path, each with a score.
type ScoredPaths = HashMap<String, Score>;

/// Collects the best score of each document's records, so that the memory it
/// takes depends on the number of documents, not of records. For each segment,
/// returns the scores by the path's number in the column of paths.
struct BestPerDocument {
    scoring: bool,
}

struct SegmentBest {
    column: Option<StrColumn>,
    scores: HashMap<u64, Score>,
}

impl Collector for BestPerDocument {
    type Fruit = Vec<(StrColumn, HashMap<u64, Score>)>;
    type Child = SegmentBest;

    fn for_segment(
        &self,
        _: SegmentOrdinal,
        segment: &SegmentReader,
    ) -> tantivy::Result<SegmentBest> {
        Ok(SegmentBest {
            column: segment.fast_fields().str(PATH_EXACT)?,
            scores: HashMap::new(),
        })
    }

    fn requires_scoring(&self) -> bool {
        self.scoring
    }

    fn merge_fruits(
        &self,
        segments: Vec<Option<(StrColumn, HashMap<u64, Score>)>>,
    ) -> tantivy::Result<Self::Fruit> {
        Ok(segments.into_iter().flatten().collect())
    }
}

impl SegmentCollector for SegmentBest {
    type Fruit = Option<(StrColumn, HashMap<u64, Score>)>;

    fn collect(&mut self, doc: DocId, score: Score) {
        let ords = self.column.iter().flat_map(|column| column.term_ords(doc));
        for ord in ords {
            let best = self.scores.entry(ord).or_insert(score);
            *best = best.max(score);
        }
    }

    fn harvest(self) -> Self::Fruit {
        Some((self.column?, self.scores))
    }
}

impl Snapshot {
    /// Whether this is a view of `commit`. A commit that only removes records
    /// keeps the segments' IDs.
    fn is_of(&self, commit: &IndexMeta) -> bool {
        let segments = commit.segments.iter();
        let committed: HashSet<_> = segments.map(|s| (s.id(), s.delete_opstamp())).collect();
        let segments = self.searcher.segment_readers().iter();
        let opened: HashSet<_> = segments
            .map(|s| (s.segment_id(), s.delete_opstamp()))
            .collect();
        committed == opened
    }

    /// Whether there are records of any document in `scope`.
    pub fn has_any(&self, scope: &[String]) -> tantivy::Result<bool> {
        Ok(self.searcher.search(&self.in_scope(scope), &Count)? > 0)
    }

    /// The `limit` best documents among the paths in `scope`. `fuzzy` is the
    /// edit distance (0 to 2) allowed for unquoted words of four or more
    /// characters that none of these documents contain.
    pub fn search(
        &self,
        query: &str,
        scope: &[String],
        limit: usize,
        fuzzy: u8,
    ) -> tantivy::Result<Vec<SearchResult>> {
        let mut analyzer = analyzer();
        let mut query = ParsedQuery::parse(query, &mut analyzer);
        if query.is_empty() || scope.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let count = limit.max(MIN_CANDIDATES);
        let candidates = match self.allow_typos(&mut query, scope, fuzzy)? {
            None => self.rank(&query, scope, count)?,
            Some(matches) => self.rank_with_typos(&query, scope, &matches)?,
        };
        candidates
            .into_iter()
            .take(limit)
            .map(|candidate| self.result(candidate, &query, &mut analyzer))
            .collect()
    }

    /// Set the kind of each term by what the documents in `scope` contain. If
    /// there are typos, returns the documents that each of the query's units
    /// matches.
    fn allow_typos(
        &self,
        query: &mut ParsedQuery,
        scope: &[String],
        fuzzy: u8,
    ) -> tantivy::Result<Option<Vec<ScoredPaths>>> {
        if fuzzy == 0 {
            return Ok(None);
        }
        query.typo_distance = fuzzy;
        let units = query.units();
        for (term, unit) in query.terms.iter_mut().zip(&units) {
            if can_be_fuzzy(&term.text) {
                let exact = self.filtered(unit, vec![self.in_scope(scope)]);
                if self.searcher.search(&exact, &Count)? == 0 {
                    term.kind = TermKind::Typo;
                }
            }
        }
        if !query.has_typos() {
            return Ok(None);
        }

        let units = query.units();
        let matches = units
            .iter()
            .map(|unit| self.documents(&self.filtered(unit, vec![self.in_scope(scope)]), false))
            .collect::<tantivy::Result<Vec<ScoredPaths>>>()?;
        let counts: Vec<usize> = matches.iter().map(ScoredPaths::len).collect();
        let is_match = |(kind, &count)| kind == TermKind::Typo && count > 0;
        if !query.unit_kinds().zip(&counts).any(is_match) {
            // Words nothing resembles don't change how the others rank.
            query
                .terms
                .iter_mut()
                .for_each(|t| t.kind = TermKind::Exact);
            return Ok(None);
        }
        query.mark_common(&counts, scope.len());
        Ok(Some(matches))
    }

    /// The documents with a record that matches, each with the score of its best
    /// one, or 0 without `scoring`.
    fn documents(&self, query: &dyn Query, scoring: bool) -> tantivy::Result<ScoredPaths> {
        let collector = BestPerDocument { scoring };
        let segments = self
            .searcher
            .search_with_statistics_provider(query, &collector, self)?;
        let mut documents = ScoredPaths::new();
        for (column, scores) in segments {
            for (ord, score) in scores {
                let mut path = String::new();
                column.ord_to_str(ord, &mut path)?;
                // Its records can be in several segments.
                let best = documents.entry(path).or_insert(score);
                *best = best.max(score);
            }
        }
        Ok(documents)
    }

    fn in_scope(&self, scope: &[String]) -> Box<dyn Query> {
        let paths = scope
            .iter()
            .map(|path| Term::from_field_text(self.fields.path_exact, path));
        Box::new(TermSetQuery::new(paths))
    }

    /// All documents that match, best first: by how much of the query they
    /// match (see [`coverage`]), then by score, then by path. Tantivy scores a fuzzy match by
    /// field alone, so by score only, a typo's match in a title would outrank
    /// an exact match in the text.
    fn rank_with_typos(
        &self,
        query: &ParsedQuery,
        scope: &[String],
        matches: &[ScoredPaths],
    ) -> tantivy::Result<Vec<Candidate>> {
        let query_in_scope = self.filtered(query, vec![self.in_scope(scope)]);
        let documents = self.documents(&query_in_scope, true)?;
        let mut found: Vec<_> = documents
            .into_iter()
            .map(|(path, score)| {
                let units = query.unit_kinds().zip(matches);
                let matched = units.filter(|(_, paths)| paths.contains_key(&path));
                let covered = coverage(matched.map(|(kind, _)| kind));
                (covered, Candidate { path, score })
            })
            .collect();
        found.sort_unstable_by(|(covered_a, a), (covered_b, b)| {
            let by_score = || b.score.total_cmp(&a.score);
            let by_coverage = covered_b.cmp(covered_a).then_with(by_score);
            by_coverage.then_with(|| a.path.cmp(&b.path))
        });
        Ok(found.into_iter().map(|(_, candidate)| candidate).collect())
    }

    /// The best `count` documents by score. Many records can belong to one
    /// document, so this may take more than one page of them.
    fn rank(
        &self,
        query: &ParsedQuery,
        scope: &[String],
        count: usize,
    ) -> tantivy::Result<Vec<Candidate>> {
        let query = self.filtered(query, vec![self.in_scope(scope)]);
        let mut found = Vec::new();
        let mut seen = HashSet::new();
        let (mut offset, mut page) = (0, FIRST_PAGE);
        while found.len() < count {
            let top = TopDocs::with_limit(page).and_offset(offset);
            let hits = self.top(&query, top)?;
            for &(score, address) in &hits {
                let record: TantivyDocument = self.searcher.doc(address)?;
                let path = text(&record, self.fields.path_exact);
                if found.len() < count && seen.insert(path.clone()) {
                    found.push(Candidate { path, score });
                }
            }
            if hits.len() < page {
                break;
            }
            offset += page;
            page *= 2;
        }
        Ok(found)
    }

    /// Records that match `query` and every filter. Only the query scores.
    ///
    /// The query's clauses stay in a query of their own. Next to a filter
    /// they would become optional, and every document in scope would match.
    fn filtered(&self, query: &ParsedQuery, filters: Vec<Box<dyn Query>>) -> BooleanQuery {
        let mut clauses: Vec<(Occur, Box<dyn Query>)> =
            vec![(Occur::Must, Box::new(self.text_query(query)))];
        for filter in filters {
            clauses.push((Occur::Must, Box::new(ConstScoreQuery::new(filter, 0.0))));
        }
        BooleanQuery::new(clauses)
    }

    /// Records with at least one of the query's words or phrases in any field.
    fn text_query(&self, query: &ParsedQuery) -> BooleanQuery {
        let f = self.fields;
        let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        for (field, boost) in [
            (f.title, 3.0),
            (f.slug, 2.5),
            (f.heading, 2.0),
            (f.body, 1.0),
            (f.path_text, 1.0),
        ] {
            let mut add = |query: Box<dyn Query>, weight: f32| {
                let boost = boost * weight;
                clauses.push((Occur::Should, Box::new(BoostQuery::new(query, boost))));
            };
            for word in &query.terms {
                let term = Term::from_field_text(field, &word.text);
                match word.kind {
                    TermKind::Exact => add(term_query(term), 1.0),
                    TermKind::Common => add(term_query(term), COMMON_WORD_BOOST),
                    TermKind::Typo => {
                        let query = FuzzyTermQuery::new(term, query.typo_distance, true);
                        add(Box::new(query), 1.0);
                    }
                }
            }
            for phrase in &query.phrases {
                let mut terms: Vec<Term> = phrase
                    .iter()
                    .map(|word| Term::from_field_text(field, word))
                    .collect();
                if terms.len() == 1 {
                    add(term_query(terms.remove(0)), 1.0);
                } else {
                    add(Box::new(PhraseQuery::new(terms)), 1.0);
                }
            }
        }
        BooleanQuery::new(clauses)
    }

    fn result(
        &self,
        candidate: Candidate,
        query: &ParsedQuery,
        analyzer: &mut TextAnalyzer,
    ) -> tantivy::Result<SearchResult> {
        let f = self.fields;
        let of_document = |kind: &str| -> Vec<Box<dyn Query>> {
            vec![
                term_query(Term::from_field_text(f.path_exact, &candidate.path)),
                term_query(Term::from_field_text(f.record_kind, kind)),
            ]
        };

        // Asked for per document rather than kept while ranking: ranking
        // stops once it has enough documents, before their other sections.
        let mut matching = self.filtered(query, of_document(KIND_SECTION));
        let mut sections: Vec<SectionHit> = Vec::new();
        let (mut offset, mut page) = (0, SECTIONS_PER_DOC);
        let mut query = query.clone();
        if query.has_typos() {
            // All of them, to be sorted below.
            page = self.searcher.search(&matching, &Count)?.max(1);
        }
        while sections.len() < SECTIONS_PER_DOC {
            let mut records = self.records(&matching, page, offset)?;
            if query.has_typos() {
                let all = BooleanQuery::intersection(of_document(KIND_SECTION));
                let total = self.searcher.search(&all, &Count)?;
                let kinds: Vec<_> = query.unit_kinds().collect();
                records = self.sort_sections(records, total, &mut query, analyzer);
                if !query.unit_kinds().eq(kinds) {
                    // Their scores still have a word at full weight that is
                    // common here.
                    matching = self.filtered(&query, of_document(KIND_SECTION));
                    records = self.records(&matching, page, offset)?;
                    records = self.sort_sections(records, total, &mut query, analyzer);
                }
            }
            for record in &records {
                let hit = self.section_hit(record, &query, analyzer);
                // A match in the heading of a section that was split up is a
                // match in each piece.
                let repeats = |other: &SectionHit| {
                    (&other.heading, &other.heading_slug) == (&hit.heading, &hit.heading_slug)
                };
                if !hit.highlights.is_empty() || !sections.iter().any(repeats) {
                    sections.push(hit);
                }
                if sections.len() == SECTIONS_PER_DOC {
                    break;
                }
            }
            if records.len() < page {
                break;
            }
            offset += page;
            page *= 2;
        }

        let filters = of_document(KIND_DOC).into_iter().map(|q| (Occur::Must, q));
        let doc = self
            .records(&BooleanQuery::new(filters.collect()), 1, 0)?
            .pop()
            .unwrap_or_default();
        if sections.is_empty() {
            // Only the title, slug or path matched.
            let line_start = number(&doc, f.line_start);
            sections.push(SectionHit {
                heading: String::new(),
                heading_slug: None,
                line_start,
                line_end: number(&doc, f.line_end),
                line: line_start,
                snippet: text(&doc, f.preview),
                highlights: Vec::new(),
            });
        }
        Ok(SearchResult {
            slug: super::file_stem(&candidate.path),
            title: text(&doc, f.title),
            path: candidate.path,
            score: candidate.score,
            sections,
        })
    }

    /// Sort the sections of one document that match a query with a typo like
    /// documents: by how much of the query they match, then as they were.
    ///
    /// A word can also be common in just this document, which has `total`
    /// sections. `query` then says so, for finding the snippets.
    fn sort_sections(
        &self,
        records: Vec<TantivyDocument>,
        total: usize,
        query: &mut ParsedQuery,
        analyzer: &mut TextAnalyzer,
    ) -> Vec<TantivyDocument> {
        let f = self.fields;
        let mut sections: Vec<_> = records
            .into_iter()
            .map(|record| {
                // Apart, as the index has them: a phrase can't span both.
                let texts = [text(&record, f.heading), text(&record, f.body)];
                (snippet::matched_units(&texts, query, analyzer), record)
            })
            .collect();
        let mut counts = vec![0; query.unit_kinds().count()];
        for unit in sections.iter().flat_map(|(units, _)| units) {
            counts[*unit] += 1;
        }
        query.mark_common(&counts, total);
        let kinds: Vec<TermKind> = query.unit_kinds().collect();
        sections.sort_by_key(|(units, _)| Reverse(coverage(units.iter().map(|&u| kinds[u]))));
        sections.into_iter().map(|(_, record)| record).collect()
    }

    fn section_hit(
        &self,
        record: &TantivyDocument,
        query: &ParsedQuery,
        analyzer: &mut TextAnalyzer,
    ) -> SectionHit {
        let f = self.fields;
        let body = text(record, f.body);
        let line_start = number(record, f.line_start);
        let (line, snippet, highlights) = match snippet::extract(&body, query, analyzer) {
            Some(s) => (line_start + s.lines_before, s.text, s.highlights),
            // Only the heading matched.
            None => (line_start, snippet::preview(&body), Vec::new()),
        };
        SectionHit {
            heading: text(record, f.heading),
            heading_slug: record
                .get_first(f.heading_slug)
                .and_then(|v| v.as_str())
                .map(str::to_string),
            line_start,
            line_end: number(record, f.line_end),
            line,
            snippet,
            highlights,
        }
    }

    fn records(
        &self,
        query: &dyn Query,
        limit: usize,
        offset: usize,
    ) -> tantivy::Result<Vec<TantivyDocument>> {
        self.top(query, TopDocs::with_limit(limit).and_offset(offset))?
            .into_iter()
            .map(|(_, address)| self.searcher.doc(address))
            .collect()
    }

    fn top(&self, query: &dyn Query, top: TopDocs) -> tantivy::Result<Vec<(f32, DocAddress)>> {
        let collector = top.order_by_score();
        self.searcher
            .search_with_statistics_provider(query, &collector, self)
    }
}

/// Statistics that average a field's length over the records that have it.
///
/// BM25 lowers the score of a field that is longer than average, and Tantivy
/// averages over all records. Only one record per document has a title, so
/// every title would seem far too long, more so the more sections there are,
/// and a title match would end up below a mention in the text.
impl Bm25StatisticsProvider for Snapshot {
    fn total_num_tokens(&self, field: Field) -> tantivy::Result<u64> {
        let f = self.fields;
        let tokens = Bm25StatisticsProvider::total_num_tokens(&self.searcher, field)?;
        let kind = if [f.title, f.slug, f.path_text].contains(&field) {
            KIND_DOC
        } else {
            KIND_SECTION
        };
        let kind = Term::from_field_text(f.record_kind, kind);
        let having_field = self.searcher.doc_freq(&kind)?.max(1);
        // Tantivy divides this by the number of all records.
        Ok(tokens * self.total_num_docs()? / having_field)
    }

    fn total_num_docs(&self) -> tantivy::Result<u64> {
        Bm25StatisticsProvider::total_num_docs(&self.searcher)
    }

    fn doc_freq(&self, term: &Term) -> tantivy::Result<u64> {
        self.searcher.doc_freq(term)
    }
}

fn term_query(term: Term) -> Box<dyn Query> {
    Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs))
}

fn text(record: &TantivyDocument, field: Field) -> String {
    let value = record.get_first(field).and_then(|v| v.as_str());
    value.unwrap_or_default().to_string()
}

fn number(record: &TantivyDocument, field: Field) -> usize {
    let value = record.get_first(field).and_then(|v| v.as_u64());
    value.unwrap_or_default() as usize
}

#[cfg(test)]
mod tests {
    use super::super::chunker::chunk;
    use super::*;

    #[test]
    fn a_commit_that_only_removes_records_is_another_commit() {
        let dir = tempfile::tempdir().unwrap();
        let index = LexicalIndex::create(dir.path()).unwrap();
        let writer = index.writer().unwrap();
        for path in ["/a.md", "/b.md"] {
            writer.put(path, &chunk("# T\n\ntext\n", "t")).unwrap();
        }
        writer.commit("both").unwrap();
        let before = index.index.load_metas().unwrap();
        assert!(index.snapshot().unwrap().is_of(&before));

        let writer = index.update_writer().unwrap();
        writer.remove("/a.md");
        writer.commit("one").unwrap();
        let after = index.index.load_metas().unwrap();
        assert_eq!(before.segments[0].id(), after.segments[0].id());
        let snapshot = index.snapshot().unwrap();
        assert!(!snapshot.is_of(&before));
        assert!(snapshot.is_of(&after));
        assert!(index.snapshot_of("both").unwrap().is_none());
        assert!(index.snapshot_of("one").unwrap().is_some());
    }
}
