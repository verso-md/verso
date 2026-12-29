//! Behavior tests that take any server of the document API.
//!
//! A server implements [`TestServer`], and has all of the tests with
//! [`behavior_tests!`](crate::behavior_tests):
//!
//! ```ignore
//! verso_api::behavior_tests!(MyServer::start().await);
//! ```
//!
//! They only use the API itself, so the server can also be another process.

use async_trait::async_trait;
use serde_json::{json, Value};
use verso_core::canon::{canonicalize, content_hash};
use verso_core::objects::{compute_contributor_id, Contributor, Revision};

/// A server to test. It can have other documents than the ones that are added.
#[async_trait]
pub trait TestServer: Send + Sync {
    /// Add a document, and return its ID. All that is in it is stored as it is: some
    /// tests have records that a push would refuse.
    ///
    /// `None` if this server can't have such a document, because it has no revision.
    /// The test then does without it.
    async fn add(&self, document: TestDocument) -> Option<String>;

    /// Send a query, and return the response: `data`, and `errors` if there are any.
    async fn execute(&self, query: &str, variables: Value) -> Value;
}

/// A document for [`TestServer::add`].
#[derive(Debug, Clone, Default)]
pub struct TestDocument {
    /// Parents first, each with its text. The last one is the current revision.
    pub revisions: Vec<(Revision, String)>,
    /// Comments and suggestions, as they are stored.
    pub annotations: Vec<Value>,
    /// As they are stored.
    pub contributors: Vec<Value>,
}

impl TestDocument {
    /// A document with one revision.
    pub fn new(text: &str) -> Self {
        let mut document = TestDocument {
            contributors: vec![json!(alice())],
            ..TestDocument::default()
        };
        document.commit(&[], "first", text);
        document
    }

    /// Add a revision, and make it the current one. Returns its ID.
    pub fn commit(&mut self, parents: &[&str], message: &str, text: &str) -> String {
        let text = canonicalize(text);
        let mut parents: Vec<String> = parents.iter().map(|p| p.to_string()).collect();
        parents.sort();
        let contributor = alice().id;
        let hash = content_hash(&text);
        let rev_id = Revision::compute_id(&parents, &contributor, Some(message), &hash, &[]);
        let revision = Revision {
            rev_id: rev_id.clone(),
            parents,
            contributor,
            message: Some(message.to_string()),
            content_hash: hash,
            assets: Vec::new(),
            created_at: CREATED_AT.to_string(),
            session: None,
        };
        self.revisions.push((revision, text));
        rev_id
    }

    /// The ID of the current revision.
    pub fn head(&self) -> &str {
        &self.revisions.last().expect("a revision").0.rev_id
    }
}

const CREATED_AT: &str = "2026-01-31T12:00:00.000Z";

fn alice() -> Contributor {
    Contributor {
        id: compute_contributor_id("alice@example.com"),
        name: "Alice".to_string(),
        email: "alice@example.com".to_string(),
        agent: None,
    }
}

/// Make a test of each behavior test. `$server` is an expression for a new
/// [`TestServer`], which can use `.await`. Needs tokio with `macros` and `rt`.
#[macro_export]
macro_rules! behavior_tests {
    ($server:expr) => {
        $crate::behavior_tests!(@each $server;
            capabilities_and_what_depends_on_them_agree
            a_document_has_its_fields
            an_unknown_document_is_null
            a_document_without_a_revision_has_an_empty_head
            the_workspace_lists_documents
            revisions_are_listed_breadth_first
            a_long_history_is_read_in_parts
            wrong_arguments_for_revisions_are_errors
            a_revision_is_found_by_a_prefix
            texts_are_found_through_fragments_and_aliases
            fields_that_are_selected_twice_are_merged
            comments_and_suggestions_are_separate
            incomplete_records_are_filled_in
            damaged_records_are_left_out
            incomplete_contributors_are_filled_in
        );
    };
    (@each $server:expr; $($name:ident)+) => {
        $(
            #[tokio::test]
            async fn $name() {
                $crate::testing::$name(&$server).await;
            }
        )+
    };
}

/// Send a query that must succeed, and return its data.
async fn data(server: &dyn TestServer, query: &str, variables: Value) -> Value {
    let mut response = server.execute(query, variables).await;
    let has_errors = response.get("errors").is_some_and(|e| !e.is_null());
    assert!(!has_errors, "{query}\n{response}");
    response["data"].take()
}

/// Send a query for `field` of a document that must fail, with that field as null and
/// the rest of the document as usual. Returns the error's code.
async fn field_error(server: &dyn TestServer, id: &str, field: &str) -> Value {
    let query = format!("query($id: ID!) {{ document(id: $id) {{ id field: {field} }} }}");
    let response = server.execute(&query, json!({ "id": id })).await;
    // Not `Value::is_null` of an index, which is true for a field that isn't there.
    let expected = json!({ "document": { "id": id, "field": null } });
    assert_eq!(response["data"], expected, "{query}\n{response}");
    let errors = response["errors"].as_array().expect("errors");
    assert_eq!(errors.len(), 1, "{query}\n{response}");
    assert_eq!(errors[0]["path"], json!(["document", "field"]));
    let message = errors[0]["message"].as_str().unwrap();
    assert!(!message.is_empty(), "{response}");
    errors[0]["extensions"]["code"].clone()
}

async fn add(server: &dyn TestServer, document: &TestDocument) -> String {
    let id = server.add(document.clone()).await;
    id.expect("every server has documents with a revision")
}

/// The IDs in the list `document.revisions`, with these arguments.
async fn revision_ids(server: &dyn TestServer, id: &str, arguments: Value) -> Vec<String> {
    let query = "query($id: ID!, $first: Int, $since: String, $from: [String!]) {
        document(id: $id) { revisions(first: $first, since: $since, from: $from) { id } }
    }";
    let mut variables = arguments;
    variables["id"] = id.into();
    let found = data(server, query, variables).await;
    let revisions = found["document"]["revisions"].as_array().expect("a list");
    let ids = revisions.iter().map(|r| r["id"].as_str().unwrap());
    ids.map(str::to_string).collect()
}

pub async fn capabilities_and_what_depends_on_them_agree(server: &dyn TestServer) {
    let id = add(server, &TestDocument::new("# Title\n")).await;
    let query = "query($id: ID!) {
        capabilities { features sync workspace remotes assetsByRevision }
        document(id: $id) { share { shared command } syncStatus { enabled state } }
        workspaceDocuments { id }
    }";
    let found = data(server, query, json!({ "id": id })).await;
    let capabilities = &found["capabilities"];
    let features = capabilities["features"].as_array().unwrap();
    let mut names: Vec<_> = features.iter().map(|f| f.as_str().unwrap()).collect();
    names.sort();
    names.dedup();
    assert_eq!(names.len(), features.len(), "a feature twice: {features:?}");
    for name in ["sync", "workspace", "remotes", "assetsByRevision"] {
        let is_listed = features.contains(&name.into());
        assert_eq!(capabilities[name], is_listed, "{name}: {capabilities}");
    }
    if capabilities["remotes"] == true {
        let share = &found["document"]["share"];
        let is_shared = share["shared"].as_bool().expect("whether it is shared");
        assert_eq!(share["command"].is_null(), is_shared, "{share}");
        assert!(found["document"]["syncStatus"]["state"].is_string());
    } else {
        let expected = json!({ "share": null, "syncStatus": null });
        assert_eq!(found["document"], expected);
    }
    if capabilities["workspace"] == false {
        assert_eq!(found["workspaceDocuments"], json!([]));
    }
}

pub async fn a_document_has_its_fields(server: &dyn TestServer) {
    let mut document = TestDocument::new("Intro\n");
    let first = document.head().to_string();
    let head = document.commit(&[&first], "second", "Intro\n\n# Title\n\nCafé 👋\n");
    let id = add(server, &document).await;
    let query = "query($id: ID!) { document(id: $id) {
        id head revisionCount content title filename readOnly
        contributors { id docId name email agent }
        revision(rev: \"REV\") {
            id parentIds contributorId message createdAt contentHash content
        }
    } }";
    let query = query.replace("REV", &head);
    let found = data(server, &query, json!({ "id": id })).await;
    let found = &found["document"];
    assert_eq!(found["id"], *id);
    assert_eq!(found["head"], *head);
    assert_eq!(found["revisionCount"], 2);
    let (revision, text) = document.revisions.last().unwrap();
    assert_eq!(found["content"], **text);
    assert_eq!(found["title"], "Title");
    assert!(found["filename"].is_string());
    assert!(found["readOnly"].is_boolean());
    let alice = alice();
    let listed = found["contributors"].as_array().unwrap();
    assert!(
        listed.contains(&json!({
            "id": alice.id, "docId": id, "name": "Alice", "email": "alice@example.com",
            "agent": null,
        })),
        "{listed:?}"
    );
    let expected = json!({
        "id": head, "parentIds": [first], "contributorId": alice.id, "message": "second",
        "createdAt": CREATED_AT, "contentHash": revision.content_hash, "content": text,
    });
    assert_eq!(found["revision"], expected);
}

pub async fn an_unknown_document_is_null(server: &dyn TestServer) {
    for id in ["nope", "", "../nope"] {
        let query = "query($id: ID!) { document(id: $id) { id content } }";
        let found = data(server, query, json!({ "id": id })).await;
        assert_eq!(found, json!({ "document": null }), "{id:?}");
    }
}

pub async fn a_document_without_a_revision_has_an_empty_head(server: &dyn TestServer) {
    let Some(id) = server.add(TestDocument::default()).await else {
        return;
    };
    let query = "query($id: ID!) { document(id: $id) {
        head revisionCount revisions { id } comments { id } suggestions { id }
    } }";
    let found = data(server, query, json!({ "id": id })).await;
    let expected = json!({
        "head": "", "revisionCount": 0, "revisions": [], "comments": [], "suggestions": [],
    });
    assert_eq!(found["document"], expected);
}

pub async fn the_workspace_lists_documents(server: &dyn TestServer) {
    let query = "{ capabilities { workspace } }";
    let found = data(server, query, json!({})).await;
    if found["capabilities"]["workspace"] == false {
        return;
    }
    let mut added = Vec::new();
    for title in ["One", "Two"] {
        let document = TestDocument::new(&format!("# {title}\n"));
        let id = add(server, &document).await;
        added.push(json!({
            "id": id, "head": document.head(), "title": title, "revisionCount": 1,
        }));
    }
    let query = "{ workspaceDocuments { id head title revisionCount } }";
    let found = data(server, query, json!({})).await;
    let listed = found["workspaceDocuments"].as_array().unwrap();
    for document in added {
        assert!(listed.contains(&document), "{document} in {listed:?}");
    }
}

/// `root`, then two branches of different length, and their merge:
///
/// ```text
/// root ── a1 ── a2 ──┐
///   └──── b1 ────────┴── merge
/// ```
struct Branches {
    document: TestDocument,
    root: String,
    a1: String,
    a2: String,
    b1: String,
    merge: String,
}

fn branches() -> Branches {
    let mut document = TestDocument::new("root\n");
    let root = document.head().to_string();
    let a1 = document.commit(&[&root], "a1", "a1\n");
    let a2 = document.commit(&[&a1], "a2", "a2\n");
    let b1 = document.commit(&[&root], "b1", "b1\n");
    let merge = document.commit(&[&a2, &b1], "merge", "merge\n");
    Branches {
        document,
        root,
        a1,
        a2,
        b1,
        merge,
    }
}

pub async fn revisions_are_listed_breadth_first(server: &dyn TestServer) {
    let Branches {
        document,
        root,
        a1,
        a2,
        b1,
        merge,
    } = branches();
    let id = add(server, &document).await;

    // The parents of a merge in the order of `parentIds`. After them, `a1` and `root`
    // are two steps away, in the order of the branches they are on.
    let all = match a2 < b1 {
        true => [&merge, &a2, &b1, &a1, &root],
        false => [&merge, &b1, &a2, &root, &a1],
    };
    let list = |arguments: Value| revision_ids(server, &id, arguments);
    assert_eq!(list(json!({})).await, all.map(String::as_str));
    for count in [1, 3, 5, 100] {
        let listed = list(json!({ "first": count })).await;
        let expected: Vec<&String> = all.into_iter().take(count).collect();
        assert_eq!(listed.iter().collect::<Vec<_>>(), expected);
    }

    // `since` leaves out all of its ancestors, also those on another way.
    let since_a1 = list(json!({ "since": a1 })).await;
    let expected: Vec<_> = all
        .into_iter()
        .filter(|r| **r != a1 && **r != root)
        .collect();
    assert_eq!(since_a1.iter().collect::<Vec<_>>(), expected);
    assert_eq!(list(json!({ "since": a1, "first": 1 })).await, [&*merge]);
    assert!(list(json!({ "since": merge })).await.is_empty());

    assert_eq!(list(json!({ "from": [a1] })).await, [&*a1, &*root]);
    // From several, the ones given come first, and none comes twice.
    let from_two = list(json!({ "from": [b1, a2, b1] })).await;
    assert_eq!(from_two, [&*b1, &*a2, &*root, &*a1]);
    let from_since = list(json!({ "from": [b1, a2], "since": b1 })).await;
    assert_eq!(from_since, [&*a2, &*a1]);
    assert!(list(json!({ "from": [] })).await.is_empty());
}

/// As the description of `from` says to.
pub async fn a_long_history_is_read_in_parts(server: &dyn TestServer) {
    let document = branches().document;
    let id = add(server, &document).await;
    let query = "query($id: ID!, $from: [String!]) {
        document(id: $id) { revisions(first: 2, from: $from) { id parentIds } }
    }";
    let mut found: Vec<Value> = Vec::new();
    let mut from = Value::Null;
    loop {
        let variables = json!({ "id": id, "from": from });
        let part = data(server, query, variables).await;
        let part = part["document"]["revisions"].as_array().unwrap().clone();
        assert!(part.len() <= 2);
        for revision in &part {
            if !found.contains(revision) {
                found.push(revision.clone());
            }
        }
        let parents = found
            .iter()
            .flat_map(|r| r["parentIds"].as_array().unwrap());
        let is_new = |id: &&Value| !found.iter().any(|r| r["id"] == **id);
        let next: Vec<_> = parents.filter(is_new).cloned().collect();
        if part.is_empty() || next.is_empty() {
            break;
        }
        assert!(found.len() < 100);
        from = next.into();
    }
    assert_eq!(found.len(), document.revisions.len());
}

pub async fn wrong_arguments_for_revisions_are_errors(server: &dyn TestServer) {
    let document = TestDocument::new("text\n");
    let id = add(server, &document).await;
    let head = document.head();
    // An ID of something, but not of a revision.
    let text = &document.revisions[0].0.content_hash;
    let unknown = "0".repeat(64);
    for arguments in [
        "first: 0".to_string(),
        "first: -1".to_string(),
        format!("since: \"{unknown}\""),
        format!("since: \"{text}\""),
        format!("since: \"{}\"", &head[..12]),
        "since: \"\"".to_string(),
        "since: \"../HEAD\"".to_string(),
        format!("from: [\"{head}\", \"{unknown}\"]"),
        // Also if the list would end before it.
        format!("from: [\"{head}\", \"{unknown}\"], first: 1"),
        "from: [\"../HEAD\"]".to_string(),
        format!("from: [], since: \"{unknown}\""),
    ] {
        let field = format!("revisions({arguments}) {{ id }}");
        assert_eq!(
            field_error(server, &id, &field).await,
            "INVALID_INPUT",
            "{field}"
        );
    }
}

/// Messages of two first revisions with the text `text` by Alice whose IDs start with the
/// same 8 characters.
const ALIKE: [&str; 2] = ["alike 28829", "alike 113405"];

pub async fn a_revision_is_found_by_a_prefix(server: &dyn TestServer) {
    let mut document = TestDocument {
        contributors: vec![json!(alice())],
        ..TestDocument::default()
    };
    let one = document.commit(&[], ALIKE[0], "text\n");
    let two = document.commit(&[], ALIKE[1], "text\n");
    assert_eq!(one[..8], two[..8], "the same prefix");
    let merge = document.commit(&[&one, &two], "merge", "merged\n");
    let id = add(server, &document).await;

    let same = one.bytes().zip(two.bytes());
    let same = same.take_while(|(a, b)| a == b).count();
    for (prefix, expected) in [
        (&merge[..8], &merge),
        (&merge[..], &merge),
        (&one[..=same], &one),
        (&two[..], &two),
    ] {
        let query = "query($id: ID!, $rev: String!) {
            document(id: $id) { revision(rev: $rev) { id } }
        }";
        let found = data(server, query, json!({ "id": id, "rev": prefix })).await;
        assert_eq!(found["document"]["revision"]["id"], **expected, "{prefix}");
    }
    // The ID of a text isn't one of a revision.
    let text = &document.revisions[2].0.content_hash;
    for unknown in ["00000000", &"0".repeat(64), text, &text[..8]] {
        let query = format!(
            "query($id: ID!) {{ document(id: $id) {{ revision(rev: \"{unknown}\") {{ id }} }} }}"
        );
        let found = data(server, &query, json!({ "id": id })).await;
        assert_eq!(found["document"], json!({ "revision": null }), "{unknown}");
    }
    let upper = merge.to_uppercase();
    let long = format!("{merge}0");
    for (rev, code) in [
        (&one[..8], "AMBIGUOUS_REVISION"),
        (&merge[..7], "INVALID_INPUT"),
        ("", "INVALID_INPUT"),
        ("../../HEAD", "INVALID_INPUT"),
        // 8 bytes, but no ID.
        ("éééé", "INVALID_INPUT"),
        (&upper, "INVALID_INPUT"),
        (&long, "INVALID_INPUT"),
    ] {
        let field = format!("revision(rev: \"{rev}\") {{ id content }}");
        assert_eq!(field_error(server, &id, &field).await, code, "{rev}");
    }
}

pub async fn texts_are_found_through_fragments_and_aliases(server: &dyn TestServer) {
    let mut document = TestDocument::new("# One\n");
    let first = document.head().to_string();
    document.commit(&[&first], "second", "# Two\n");
    let id = add(server, &document).await;
    let query = "query($id: ID!, $first: String!, $yes: Boolean!, $no: Boolean!) {
        page: document(id: $id) {
            ...Text
            old: revision(rev: $first) { ... on Revision { text: content } }
            new: revisions(first: 1) { ...Of }
            ids: revisions { id @include(if: $yes) content @include(if: $no) }
        }
    }
    fragment Text on Document { heading: title ... { text: content @skip(if: $no) } }
    fragment Of on Revision { content }";
    let variables = json!({ "id": id, "first": first, "yes": true, "no": false });
    let found = data(server, query, variables).await;
    let expected = json!({
        "heading": "Two",
        "text": "# Two\n",
        "old": { "text": "# One\n" },
        "new": [{ "content": "# Two\n" }],
        "ids": [{ "id": document.head() }, { "id": first }],
    });
    assert_eq!(found["page"], expected);
}

pub async fn fields_that_are_selected_twice_are_merged(server: &dyn TestServer) {
    let document = TestDocument::new("# One\n");
    let head = document.head();
    let id = add(server, &document).await;
    // Each of the fields that are only read if they are needed is only in one place.
    let query = "query($id: ID!, $rev: String!) {
        document(id: $id) { head revision(rev: $rev) { id } revisions { id } }
        document(id: $id) { title ...Rest }
        ... { document(id: $id) { content revisionCount } }
        document(id: $id) { revision(rev: $rev) { content } }
    }
    fragment Rest on Document { revisions { content } contributors { name } comments { id } }";
    let found = data(server, query, json!({ "id": id, "rev": head })).await;
    let revision = json!({ "id": head, "content": "# One\n" });
    let expected = json!({
        "head": head, "revision": revision, "revisions": [revision], "title": "One",
        "contributors": [{ "name": "Alice" }], "comments": [], "content": "# One\n",
        "revisionCount": 1,
    });
    assert_eq!(found, json!({ "document": expected }));

    let once = "{ workspaceDocuments { id title content revisionCount } }";
    let twice = "{
        workspaceDocuments { id content }
        ... { workspaceDocuments { title } }
        workspaceDocuments { revisionCount }
    }";
    let once = data(server, once, json!({})).await;
    assert_eq!(data(server, twice, json!({})).await, once);
}

fn anchor(rev: &str) -> Value {
    json!({ "rev": rev, "start": 0, "end": 4, "exact": "Some", "prefix": "", "suffix": " text" })
}

/// A comment as it is stored, with `change` over its fields. One that is null there is
/// left out.
fn comment(id: &str, change: Value) -> Value {
    let record = json!({
        "id": id, "type": "comment", "thread_id": id, "parent_comment_id": null,
        "contributor": alice().id, "body": "Why?", "created_at": CREATED_AT,
        "last_modified": CREATED_AT, "anchor": null, "status": "active", "resolved_at": null,
        "resolved_by": null, "deleted_at": null,
    });
    changed(record, change)
}

/// A suggestion as it is stored, as [`comment`].
fn suggestion(id: &str, rev: &str, change: Value) -> Value {
    let record = json!({
        "id": id, "type": "suggestion", "contributor": alice().id, "created_at": CREATED_AT,
        "last_modified": CREATED_AT, "anchor": anchor(rev), "replacement": "Any",
        "status": "pending", "applied_at": null, "applied_in_rev": null, "accepted_by": null,
        "rejected_by": null, "rejection_reason": null,
    });
    changed(record, change)
}

fn changed(mut record: Value, change: Value) -> Value {
    let fields = record.as_object_mut().unwrap();
    for (name, value) in change.as_object().unwrap() {
        match value {
            Value::Null => fields.remove(name),
            _ => fields.insert(name.clone(), value.clone()),
        };
    }
    record
}

/// The items of the document's list `list`, by ID.
async fn items(server: &dyn TestServer, id: &str, list: &str, fields: &str) -> Value {
    let query =
        format!("query($id: ID!) {{ document(id: $id) {{ {list} {{ id docId {fields} }} }} }}");
    let found = data(server, &query, json!({ "id": id })).await;
    let items = found["document"][list].as_array().expect("a list");
    let mut by_id = serde_json::Map::new();
    for item in items {
        let mut item = item.clone();
        let fields = item.as_object_mut().unwrap();
        assert_eq!(fields.remove("docId").unwrap(), id);
        let item_id = fields.remove("id").unwrap();
        let earlier = by_id.insert(item_id.as_str().unwrap().to_string(), item);
        assert!(earlier.is_none(), "{item_id} twice");
    }
    by_id.into()
}

pub async fn comments_and_suggestions_are_separate(server: &dyn TestServer) {
    let mut document = TestDocument::new("Some text\n");
    let head = document.head().to_string();
    let alice = alice().id;
    let later = "2026-02-01T12:00:00.000Z";
    document.annotations = vec![
        comment(
            "c-stale",
            json!({ "anchor": anchor(&head), "anchor_state": "stale" }),
        ),
        comment(
            "c-reply",
            json!({ "thread_id": "c-stale", "parent_comment_id": "c-stale", "body": "Because" }),
        ),
        comment(
            "c-resolved",
            json!({ "status": "resolved", "last_modified": later, "resolved_at": later,
                    "resolved_by": alice }),
        ),
        comment(
            "c-deleted",
            json!({ "status": "deleted", "deleted_at": later }),
        ),
        suggestion("s-pending", &head, json!({ "anchor_state": "orphaned" })),
        suggestion(
            "s-accepted",
            &head,
            json!({ "status": "accepted", "applied_at": later, "applied_in_rev": head,
                    "accepted_by": alice }),
        ),
        suggestion(
            "s-rejected",
            &head,
            json!({ "status": "rejected", "rejected_by": alice, "rejection_reason": "No" }),
        ),
        suggestion("s-other", &head, json!({ "status": "not_applicable" })),
    ];
    let id = add(server, &document).await;

    let fields = "threadId parentCommentId body anchorState anchor { exact } status
        lastModified resolvedAt resolvedById deletedAt";
    let expected = json!({
        "c-stale": {
            "threadId": "c-stale", "parentCommentId": null, "body": "Why?",
            "anchorState": "STALE", "anchor": { "exact": "Some" }, "status": "ACTIVE",
            "lastModified": CREATED_AT, "resolvedAt": null, "resolvedById": null,
            "deletedAt": null,
        },
        "c-reply": {
            "threadId": "c-stale", "parentCommentId": "c-stale", "body": "Because",
            "anchorState": null, "anchor": null, "status": "ACTIVE",
            "lastModified": CREATED_AT, "resolvedAt": null, "resolvedById": null,
            "deletedAt": null,
        },
        "c-resolved": {
            "threadId": "c-resolved", "parentCommentId": null, "body": "Why?",
            "anchorState": null, "anchor": null, "status": "RESOLVED",
            "lastModified": later, "resolvedAt": later, "resolvedById": alice,
            "deletedAt": null,
        },
        "c-deleted": {
            "threadId": "c-deleted", "parentCommentId": null, "body": "Why?",
            "anchorState": null, "anchor": null, "status": "DELETED",
            "lastModified": CREATED_AT, "resolvedAt": null, "resolvedById": null,
            "deletedAt": later,
        },
    });
    assert_eq!(items(server, &id, "comments", fields).await, expected);

    let fields = "contributorId createdAt anchor { rev start end exact prefix suffix }
        replacement";
    let found = items(server, &id, "suggestions", fields).await;
    let expected = json!({
        "contributorId": alice, "createdAt": CREATED_AT, "anchor": anchor(&head),
        "replacement": "Any",
    });
    assert_eq!(found["s-pending"], expected);
    let fields = "status anchorState appliedAt appliedInRev acceptedById rejectedById
        rejectionReason";
    let found = items(server, &id, "suggestions", fields).await;
    let expect = |status: &str, change: Value| {
        let base = json!({
            "status": status, "anchorState": "ATTACHED", "appliedAt": null, "appliedInRev": null,
            "acceptedById": null, "rejectedById": null, "rejectionReason": null,
        });
        changed(base, change)
    };
    let expected = json!({
        "s-pending": expect("PENDING", json!({ "anchorState": "ORPHANED" })),
        "s-accepted": expect("ACCEPTED", json!({
            "appliedAt": later, "appliedInRev": head, "acceptedById": alice,
        })),
        "s-rejected": expect("REJECTED", json!({
            "rejectedById": alice, "rejectionReason": "No",
        })),
        "s-other": expect("NOT_APPLICABLE", json!({})),
    });
    assert_eq!(found, expected);
}

pub async fn incomplete_records_are_filled_in(server: &dyn TestServer) {
    let mut document = TestDocument::new("Some text\n");
    let head = document.head().to_string();
    let mut null_type = comment("null-type", json!({}));
    null_type["type"] = Value::Null;
    document.annotations = vec![
        comment(
            "old",
            json!({ "type": null, "thread_id": null, "last_modified": null, "contributor": null,
                    "anchor": anchor(&head) }),
        ),
        comment(
            "reply",
            json!({ "thread_id": "old", "parent_comment_id": "old", "anchor": anchor(&head),
                    "anchor_state": "stale" }),
        ),
        // So nothing that is wrong with it matters.
        comment(
            "reply-with-broken-anchor",
            json!({ "thread_id": "old", "parent_comment_id": "old", "anchor": { "start": 0 },
                    "anchor_state": "lost" }),
        ),
        // Without an anchor, its state isn't shown either.
        comment("whole-document", json!({ "anchor_state": "lost" })),
        null_type,
        suggestion(
            "suggestion",
            &head,
            json!({ "last_modified": null, "contributor": null, "accepted_by": null,
                    "rejected_by": null, "rejection_reason": null }),
        ),
    ];
    let id = add(server, &document).await;
    let fields = "threadId contributorId lastModified anchorState anchor { exact }";
    let expected = json!({
        "old": {
            "threadId": "old", "contributorId": null, "lastModified": CREATED_AT,
            "anchorState": "ATTACHED", "anchor": { "exact": "Some" },
        },
        // A reply has none of its own, whatever is in the record.
        "reply": {
            "threadId": "old", "contributorId": alice().id, "lastModified": CREATED_AT,
            "anchorState": null, "anchor": null,
        },
        "reply-with-broken-anchor": {
            "threadId": "old", "contributorId": alice().id, "lastModified": CREATED_AT,
            "anchorState": null, "anchor": null,
        },
        "whole-document": {
            "threadId": "whole-document", "contributorId": alice().id,
            "lastModified": CREATED_AT, "anchorState": null, "anchor": null,
        },
        "null-type": {
            "threadId": "null-type", "contributorId": alice().id,
            "lastModified": CREATED_AT, "anchorState": null, "anchor": null,
        },
    });
    assert_eq!(items(server, &id, "comments", fields).await, expected);
    let fields = "contributorId lastModified anchorState acceptedById";
    let expected = json!({
        "suggestion": {
            "contributorId": null, "lastModified": CREATED_AT, "anchorState": "ATTACHED",
            "acceptedById": null,
        },
    });
    assert_eq!(items(server, &id, "suggestions", fields).await, expected);
}

pub async fn damaged_records_are_left_out(server: &dyn TestServer) {
    let mut document = TestDocument::new("Some text\n");
    let head = document.head().to_string();
    let broken = json!({ "rev": head, "start": 0 });
    document.annotations = vec![
        comment("c", json!({})),
        comment("no-status", json!({ "status": null })),
        comment("other-status", json!({ "status": "pending" })),
        comment("no-body", json!({ "body": null })),
        comment("no-time", json!({ "created_at": null })),
        comment("broken-anchor", json!({ "anchor": broken })),
        comment(
            "lost-reply",
            json!({ "thread_id": null, "parent_comment_id": "c" }),
        ),
        // Something that a later version adds.
        comment("other-type", json!({ "type": "reaction" })),
        suggestion("s", &head, json!({})),
        suggestion("no-anchor", &head, json!({ "anchor": null })),
        suggestion("no-text", &head, json!({ "replacement": null })),
        suggestion("active", &head, json!({ "status": "active" })),
        suggestion("other-state", &head, json!({ "anchor_state": "lost" })),
    ];
    let id = add(server, &document).await;
    let comments = items(server, &id, "comments", "body").await;
    assert_eq!(comments, json!({ "c": { "body": "Why?" } }));
    let suggestions = items(server, &id, "suggestions", "replacement").await;
    assert_eq!(suggestions, json!({ "s": { "replacement": "Any" } }));
}

pub async fn incomplete_contributors_are_filled_in(server: &dyn TestServer) {
    let mut document = TestDocument::new("text\n");
    document.contributors.extend([
        json!({ "id": "0000000000000001", "name": "No Email" }),
        json!({ "id": "0000000000000002", "name": null, "email": "x@example.com" }),
        json!({ "name": "No ID", "email": "y@example.com" }),
        // A malformed agent counts as none (spec §6.3).
        json!({ "id": "0000000000000003", "name": "N", "email": "n@example.com", "agent": 1 }),
        json!({ "id": "0000000000000004", "name": "S", "email": "s@example.com", "agent": " x" }),
    ]);
    let id = add(server, &document).await;
    let found = items(server, &id, "contributors", "name email agent").await;
    let expected = json!({
        alice().id: { "name": "Alice", "email": "alice@example.com", "agent": null },
        "0000000000000001": { "name": "No Email", "email": "", "agent": null },
        "0000000000000002": { "name": "", "email": "x@example.com", "agent": null },
        "0000000000000003": { "name": "N", "email": "n@example.com", "agent": null },
        "0000000000000004": { "name": "S", "email": "s@example.com", "agent": null },
    });
    assert_eq!(found, expected);
}
