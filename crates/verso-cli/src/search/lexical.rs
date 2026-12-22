//! The full-text index, stored with Tantivy.
//!
//! A document has one `doc` record with its title, slug and path, and one
//! `section` record per section with its heading and text. The title isn't
//! repeated on the sections: a title match on a long document would then fill
//! the hit list with that document's sections.

use std::collections::HashSet;
use std::path::Path;

use tantivy::collector::TopDocs;
use tantivy::directory::error::OpenReadError;
use tantivy::error::DataCorruption;
use tantivy::query::{
    AllQuery, Bm25StatisticsProvider, BooleanQuery, BoostQuery, ConstScoreQuery, FuzzyTermQuery,
    Occur, PhraseQuery, Query, TermQuery, TermSetQuery,
};
use tantivy::schema::{
    Field, IndexRecordOption, Schema, TextFieldIndexing, TextOptions, Value, STORED, STRING,
};
use tantivy::tokenizer::{LowerCaser, SimpleTokenizer, TextAnalyzer};
use tantivy::{
    DocAddress, Index, IndexWriter, ReloadPolicy, Searcher, TantivyDocument, TantivyError, Term,
};

use super::chunker::{nfc, ChunkedDoc, Section};
use super::snippet::{self, can_be_fuzzy, ParsedQuery};
use super::{SearchResult, SectionHit};

const KIND_DOC: &str = "doc";
const KIND_SECTION: &str = "section";

/// Memory for documents not yet written to disk. One indexing thread is
/// enough: hundreds of documents take well under a second.
const WRITER_MEMORY_BYTES: usize = 50_000_000;

/// Documents to rank even when fewer were asked for.
const MIN_CANDIDATES: usize = 50;

/// Records to ask Tantivy for at first. Doubles from page to page.
const FIRST_PAGE: usize = 256;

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
        path_exact: s.add_text_field("path_exact", STRING | STORED),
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
    pub fn snapshot(&self) -> tantivy::Result<Snapshot<'_>> {
        let reader = self
            .index
            .reader_builder()
            // The other policy starts a thread to watch for commits.
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;
        Ok(Snapshot {
            fields: &self.fields,
            searcher: reader.searcher(),
        })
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

pub struct Snapshot<'a> {
    fields: &'a Fields,
    searcher: Searcher,
}

/// A document in ranked order.
struct Candidate {
    path: String,
    score: f32,
    /// Found only by allowing for typos.
    fuzzy: bool,
}

impl Snapshot<'_> {
    pub fn is_empty(&self) -> bool {
        self.searcher.num_docs() == 0
    }

    /// The `limit` best documents among the paths in `scope`. `fuzzy` is the
    /// edit distance (0 to 2) allowed for unquoted words of four or more
    /// characters.
    pub fn search(
        &self,
        query: &str,
        scope: &[String],
        limit: usize,
        fuzzy: u8,
    ) -> tantivy::Result<Vec<SearchResult>> {
        let mut analyzer = analyzer();
        let query = ParsedQuery::parse(query, &mut analyzer);
        if query.is_empty() || scope.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        self.rank(&query, scope, limit.max(MIN_CANDIDATES), fuzzy)?
            .into_iter()
            .take(limit)
            .map(|candidate| self.result(candidate, &query, fuzzy, &mut analyzer))
            .collect()
    }

    /// The best `count` documents. Those that match exactly come first,
    /// ranked by BM25. Fuzzy matches are a separate query because Tantivy
    /// scores them by field alone: together, a typo's match in a title would
    /// outrank an exact match in the text.
    fn rank(
        &self,
        query: &ParsedQuery,
        scope: &[String],
        count: usize,
        fuzzy: u8,
    ) -> tantivy::Result<Vec<Candidate>> {
        let mut found = Vec::new();
        let mut seen = HashSet::new();
        self.collect(query, 0, scope, count, &mut seen, &mut found)?;
        if fuzzy > 0 && query.has_fuzzy_terms() {
            self.collect(query, fuzzy, scope, count, &mut seen, &mut found)?;
        }
        Ok(found)
    }

    /// Add documents that match to `found`, best first, until it has `count`.
    /// Many records can belong to one document, so this may take more than
    /// one page of them.
    fn collect(
        &self,
        query: &ParsedQuery,
        fuzzy: u8,
        scope: &[String],
        count: usize,
        seen: &mut HashSet<String>,
        found: &mut Vec<Candidate>,
    ) -> tantivy::Result<()> {
        let paths = scope
            .iter()
            .map(|path| Term::from_field_text(self.fields.path_exact, path));
        let query = self.filtered(query, fuzzy, vec![Box::new(TermSetQuery::new(paths))]);
        let (mut offset, mut page) = (0, FIRST_PAGE);
        while found.len() < count {
            let top = TopDocs::with_limit(page).and_offset(offset);
            let hits = self.top(&query, top)?;
            for &(score, address) in &hits {
                let record: TantivyDocument = self.searcher.doc(address)?;
                let path = text(&record, self.fields.path_exact);
                if found.len() < count && seen.insert(path.clone()) {
                    found.push(Candidate {
                        path,
                        score,
                        fuzzy: fuzzy > 0,
                    });
                }
            }
            if hits.len() < page {
                break;
            }
            offset += page;
            page *= 2;
        }
        Ok(())
    }

    /// Records that match `query` and every filter. Only the query scores.
    ///
    /// The query's clauses stay in a query of their own. Next to a filter
    /// they would become optional, and every document in scope would match.
    fn filtered(
        &self,
        query: &ParsedQuery,
        fuzzy: u8,
        filters: Vec<Box<dyn Query>>,
    ) -> BooleanQuery {
        let mut clauses: Vec<(Occur, Box<dyn Query>)> =
            vec![(Occur::Must, Box::new(self.text_query(query, fuzzy)))];
        for filter in filters {
            clauses.push((Occur::Must, Box::new(ConstScoreQuery::new(filter, 0.0))));
        }
        BooleanQuery::new(clauses)
    }

    /// Records with at least one of the query's words or phrases in any field.
    fn text_query(&self, query: &ParsedQuery, fuzzy: u8) -> BooleanQuery {
        let f = self.fields;
        let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        for (field, boost) in [
            (f.title, 3.0),
            (f.slug, 2.5),
            (f.heading, 2.0),
            (f.body, 1.0),
            (f.path_text, 1.0),
        ] {
            let mut add = |query: Box<dyn Query>| {
                clauses.push((Occur::Should, Box::new(BoostQuery::new(query, boost))));
            };
            for word in &query.terms {
                let term = Term::from_field_text(field, word);
                if fuzzy > 0 && can_be_fuzzy(word) {
                    add(Box::new(FuzzyTermQuery::new(term, fuzzy, true)));
                } else {
                    add(term_query(term));
                }
            }
            for phrase in &query.phrases {
                let mut terms: Vec<Term> = phrase
                    .iter()
                    .map(|word| Term::from_field_text(field, word))
                    .collect();
                if terms.len() == 1 {
                    add(term_query(terms.remove(0)));
                } else {
                    add(Box::new(PhraseQuery::new(terms)));
                }
            }
        }
        BooleanQuery::new(clauses)
    }

    fn result(
        &self,
        candidate: Candidate,
        query: &ParsedQuery,
        fuzzy: u8,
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
        let ranked_by = if candidate.fuzzy { fuzzy } else { 0 };
        let matching = self.filtered(query, ranked_by, of_document(KIND_SECTION));
        let mut sections: Vec<SectionHit> = Vec::new();
        let (mut offset, mut page) = (0, SECTIONS_PER_DOC);
        while sections.len() < SECTIONS_PER_DOC {
            let records = self.records(&matching, page, offset)?;
            for record in &records {
                let hit = self.section_hit(record, query, ranked_by, analyzer);
                // A match in the heading of a section that was split up is a
                // match in each piece.
                let repeats = |other: &SectionHit| {
                    (&other.heading, &other.heading_slug) == (&hit.heading, &hit.heading_slug)
                };
                if !hit.highlights.is_empty() || !sections.iter().any(repeats) {
                    sections.push(hit);
                }
            }
            if records.len() < page {
                break;
            }
            offset += page;
            page *= 2;
        }
        sections.truncate(SECTIONS_PER_DOC);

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
            fuzzy: candidate.fuzzy,
            sections,
        })
    }

    fn section_hit(
        &self,
        record: &TantivyDocument,
        query: &ParsedQuery,
        fuzzy: u8,
        analyzer: &mut TextAnalyzer,
    ) -> SectionHit {
        let f = self.fields;
        let body = text(record, f.body);
        let line_start = number(record, f.line_start);
        let (line, snippet, highlights) = match snippet::extract(&body, query, fuzzy, analyzer) {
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
impl Bm25StatisticsProvider for Snapshot<'_> {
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
