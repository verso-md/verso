//! Finds the document that a query names by its ID or URL (CLI reference §4).
//!
//! This goes by the document index and not by the search index, where typos and
//! ranking would apply to IDs.

use std::net::IpAddr;
use std::path::{Path, PathBuf};

use percent_encoding::percent_decode_str;

use super::{chunker, manifest, snippet, SearchResult, SectionHit};
use crate::cli::{is_verso_url, parse_verso_url, same_server_url};
use crate::index::{self, IndexEntry};

/// A query that may name a document.
#[derive(Debug, PartialEq, Eq)]
pub struct Address {
    id: String,
    /// `None` for a bare ID. Any other text could be one too.
    pub url: Option<DocumentUrl>,
}

/// A URL with `/d/<id>`.
#[derive(Debug, PartialEq, Eq)]
pub struct DocumentUrl {
    /// Without the query string and fragment.
    pub link: String,
    server: String,
    /// Whether the host is this machine. The ID is then a `local_id`, or a
    /// `doc_id` if a sync server runs here.
    pub is_local: bool,
    /// The anchor ID after `#`, as it is written.
    heading: Option<String>,
}

impl Address {
    /// `None` if `query` can only be text to search for.
    pub fn parse(query: &str) -> Option<Self> {
        let query = query.trim();
        if query.is_empty() || query.contains(char::is_whitespace) {
            return None;
        }
        let url = reqwest::Url::parse(query).ok();
        let Some(mut url) = url.filter(|url| is_verso_url(url.as_str())) else {
            return Some(Self {
                id: query.to_string(),
                url: None,
            });
        };
        let heading = url.fragment().filter(|f| !f.is_empty()).map(|fragment| {
            let decoded = percent_decode_str(fragment).decode_utf8_lossy();
            decoded.into_owned()
        });
        url.set_fragment(None);
        url.set_query(None);
        let (server, id, _slug) = parse_verso_url(url.as_str()).ok()?;
        Some(Self {
            id,
            url: Some(DocumentUrl {
                is_local: url.host_str().is_some_and(is_loopback),
                link: url.into(),
                server,
                heading,
            }),
        })
    }

    /// The paths of the documents with this address that are on disk, also
    /// archived ones. With `scope`, only those in it.
    pub fn find(&self, entries: &[IndexEntry], scope: Option<&[String]>) -> Vec<String> {
        let mut stored: Vec<_> = entries.iter().filter(|e| self.is_of(e)).collect();
        stored.sort_by_key(|entry| entry.local_id != self.id);
        let mut found = paths_on_disk(stored);
        if let Some(scope) = scope {
            found.retain(|path| scope.contains(path));
        }
        if !found.is_empty() || !self.can_be_derived() {
            return found;
        }
        // `verso serve` derives IDs from paths and doesn't store them.
        let mut documents = match scope {
            Some(scope) => scope.to_vec(),
            None => paths_on_disk(entries),
        };
        documents.retain(|path| index::local_id_for_path(Path::new(path), |_| false) == self.id);
        documents
    }

    /// Whether this is a URL that may well not lead to a verso server. Other
    /// sites have `/d/<id>` too, below a path: `docs.google.com/document/d/<id>`.
    /// A server with a base path is one if a document in `entries` is from it.
    pub fn may_be_of_another_site(&self, entries: &[IndexEntry]) -> bool {
        self.url.as_ref().is_some_and(|url| {
            let has_base_path =
                reqwest::Url::parse(&url.server).is_ok_and(|server| server.path() != "/");
            let mut remotes = entries.iter().filter_map(|e| e.remote_url.as_deref());
            has_base_path && !remotes.any(|remote| same_server_url(remote, &url.server))
        })
    }

    fn is_of(&self, entry: &IndexEntry) -> bool {
        let has_doc_id = entry.doc_id.as_ref() == Some(&self.id);
        let has_local_id = entry.local_id == self.id;
        match &self.url {
            None => has_local_id || has_doc_id,
            Some(url) => {
                let remote = entry.remote_url.as_deref();
                (url.is_local && has_local_id)
                    || (has_doc_id && remote.is_some_and(|r| same_server_url(r, &url.server)))
            }
        }
    }

    /// Whether this could be an ID from [`index::local_id_for_path`]. Saves
    /// deriving the ID of every document for most text queries.
    fn can_be_derived(&self) -> bool {
        self.url.as_ref().is_none_or(|url| url.is_local)
            && self.id.len() == index::LOCAL_ID_LEN
            && self.id.bytes().all(|b| b.is_ascii_alphanumeric())
    }

    /// The document at `path` as a result, with the section that the URL links
    /// to, or else the start of the document. If the file can't be read, there
    /// is still its path, and the error.
    pub fn result(&self, path: &str) -> (SearchResult, Option<std::io::Error>) {
        let slug = super::file_stem(path);
        let (content, error) = match manifest::read_text(Path::new(path)) {
            Ok(content) => (content, None),
            Err(e) => (String::new(), Some(e)),
        };
        let doc = chunker::chunk(&content, &slug);
        let heading = self.url.as_ref().and_then(|url| url.heading.as_deref());
        let section = heading.and_then(|heading| linked_section(&doc, &content, heading));
        let result = SearchResult {
            path: path.to_string(),
            slug,
            sections: vec![section.unwrap_or_else(|| start_of(&doc))],
            title: doc.title,
            score: None,
        };
        (result, error)
    }
}

fn paths_on_disk<'a>(entries: impl IntoIterator<Item = &'a IndexEntry>) -> Vec<String> {
    let paths: Vec<_> = entries
        .into_iter()
        .map(|e| PathBuf::from(&e.path))
        .collect();
    manifest::normalize_paths(&paths)
}

fn is_loopback(host: &str) -> bool {
    let address = host.trim_start_matches('[').trim_end_matches(']');
    let address = address.parse::<IpAddr>();
    host == "localhost" || address.is_ok_and(|ip| ip.is_loopback())
}

/// The section of the heading that `fragment` links to in `content`, which is
/// split into `doc`.
fn linked_section(doc: &chunker::ChunkedDoc, content: &str, fragment: &str) -> Option<SectionHit> {
    let anchors = chunker::anchors(content);
    // IDs can differ in only how an accent is encoded, so the exact one first.
    let anchor = anchors.iter().find(|a| a.id == fragment).or_else(|| {
        let fragment = chunker::nfc(fragment);
        anchors.iter().find(|a| chunker::nfc(&a.id) == fragment)
    })?;
    let line = anchor.line_start;
    let hit = |heading: &str, line_end, snippet| SectionHit {
        heading: heading.to_string(),
        heading_slug: Some(anchor.id.clone()),
        line_start: line,
        line_end,
        line,
        snippet,
        highlights: Vec::new(),
    };

    let has_id = |s: &&chunker::Section| s.heading_slug.as_ref() == Some(&anchor.id);
    let first = doc.sections.iter().find(has_id);
    if let Some(first) = first.filter(|section| section.line_start == line) {
        // A long section is in several pieces.
        let last = doc.sections.iter().rfind(has_id)?;
        let snippet = snippet::preview(&first.body);
        return Some(hit(&first.heading, last.line_end, snippet));
    }

    // A heading in raw HTML is text of the section it is in.
    let around = doc.sections.iter().rfind(|s| s.line_start <= line);
    let from_here = doc.sections.iter().find(|s| s.line_end >= line);
    let text = from_here.map_or_else(String::new, |section| {
        let numbered = (section.line_start..).zip(section.body.lines());
        let lines = numbered.filter(|(n, _)| (line..=anchor.line_end).contains(n));
        lines.map(|(_, text)| text).collect::<Vec<_>>().join("\n")
    });
    let heading = around.map_or("", |section| &section.heading);
    Some(hit(heading, anchor.line_end, snippet::preview(&text)))
}

/// The same as for a document whose title matches a text query.
fn start_of(doc: &chunker::ChunkedDoc) -> SectionHit {
    SectionHit {
        heading: String::new(),
        heading_slug: None,
        line_start: 1,
        line_end: doc.line_count,
        line: 1,
        snippet: doc.preview(),
        highlights: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(query: &str) -> Option<(String, DocumentUrl)> {
        let address = Address::parse(query)?;
        Some((address.id, address.url?))
    }

    #[test]
    fn urls_are_split_into_server_id_and_heading() {
        let (id, parsed) = url(" HTTPS://VSO.pub/d/AbC_1/my-plan?x=/d/no#caf%C3%A9 ").unwrap();
        assert_eq!(id, "AbC_1");
        assert_eq!(parsed.server, "https://vso.pub");
        assert_eq!(parsed.link, "https://vso.pub/d/AbC_1/my-plan");
        assert_eq!(parsed.heading.as_deref(), Some("café"));
        assert!(!parsed.is_local);
        assert_eq!(url("http://h/d/a#").unwrap().1.heading, None);
    }

    #[test]
    fn loopback_hosts_are_local() {
        for host in [
            "localhost",
            "LOCALHOST:1",
            "127.0.0.1:3773",
            "127.1.2.3",
            "[::1]:80",
        ] {
            assert!(
                url(&format!("http://{host}/d/a")).unwrap().1.is_local,
                "{host}"
            );
        }
        for host in [
            "localhost.example",
            "10.0.0.1",
            "[::2]",
            "127.0.0.1.example",
        ] {
            assert!(
                !url(&format!("http://{host}/d/a")).unwrap().1.is_local,
                "{host}"
            );
        }
    }

    #[test]
    fn ids_that_verso_serve_derives_are_found_if_none_is_stored() {
        let dir = tempfile::tempdir().unwrap();
        let entry = |name: &str, local_id: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, "# T\n").unwrap();
            IndexEntry {
                path: index::canonicalize_index_path(&path).unwrap(),
                slug: "a".into(),
                last_seen: String::new(),
                local_id: local_id.into(),
                doc_id: None,
                remote_url: None,
                last_opened: None,
                excluded: false,
                pinned: false,
                archived: false,
            }
        };
        let a = entry("a.md", "storedstored");
        let unindexed = entry("b.md", "").path;
        let id_of = |path: &str| index::local_id_for_path(Path::new(path), |_| false);
        let find = |query: &str, entries: &[IndexEntry], scope: Option<&[String]>| {
            Address::parse(query).unwrap().find(entries, scope)
        };

        let id = id_of(&a.path);
        let entries = std::slice::from_ref(&a);
        for query in [id.clone(), format!("http://localhost:5/d/{id}/slug")] {
            assert_eq!(find(&query, entries, None), std::slice::from_ref(&a.path));
            assert_eq!(find(&query, entries, Some(&[])), [""; 0]);
        }
        let share_link = format!("https://vso.pub/d/{id}");
        assert_eq!(find(&share_link, entries, None), [""; 0]);

        let id = id_of(&unindexed);
        assert_eq!(find(&id, entries, None), [""; 0]);
        let scope = [unindexed.clone()];
        assert_eq!(find(&id, entries, Some(&scope)), scope);

        // A stored ID wins.
        let same = entry("c.md", &id);
        let scope = [unindexed, same.path.clone()];
        assert_eq!(
            find(&id, std::slice::from_ref(&same), Some(&scope)),
            [same.path]
        );
    }

    #[test]
    fn other_queries_are_text() {
        for query in [
            "",
            " ",
            "two words",
            "https://vso.pub",
            "https://vso.pub/docs/a",
            "https://vso.pub/d/",
            "https://vso.pub/d/a.b",
            "https://vso.pub/d/a/b/c",
            "https://vso.pub#/d/a",
            "https://vso.pub/x?next=/d/a",
            "https://vso.pub/d/a and more",
        ] {
            assert_eq!(Address::parse(query), None, "{query}");
        }
        for query in ["word", "ftp://vso.pub/d/a", "c:d"] {
            assert_eq!(Address::parse(query).unwrap().url, None, "{query}");
        }
    }
}
