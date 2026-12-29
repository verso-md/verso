//! The GraphQL operations the CLI sends to a sync server (protocol §3.2).
//!
//! `cli::graphql_post` only takes an [`Operation`], and only this module can
//! make one, so the tests can check them all against `spec/sync.graphql`. In
//! unit tests, `graphql_post` also checks the variables of every request.

/// The text of an operation, one of those listed in `operations!` below.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Operation(&'static str);

impl Operation {
    pub(crate) fn text(self) -> &'static str {
        self.0
    }
}

/// Defines the operations in one list, so that the tests can't miss one.
macro_rules! operations {
    ($($(#[$doc:meta])* $name:ident = $text:literal;)+) => {
        $($(#[$doc])* pub(crate) const $name: Operation = Operation($text);)+

        #[cfg(test)]
        pub(crate) const ALL: &[Operation] = &[$($name),+];
    };
}

operations! {
    CREATE_DOCUMENT = r#"
        mutation CreateDocument($input: CreateDocumentInput!) {
            createDocument(input: $input) {
                id
                head
            }
        }
    "#;

    GET_FEATURES = r#"
        query GetFeatures {
            capabilities { features }
        }
    "#;

    /// Has a secret in its variables, as `DELETE_DOCUMENT` and, with an owner
    /// key, `CREATE_DOCUMENT` do (`owner_keys::in_variables`).
    GET_DOCUMENT_BY_OWNER_KEY = r#"
        query GetDocumentByOwnerKey($ownerKey: String!) {
            documentByOwnerKey(ownerKey: $ownerKey) { id }
        }
    "#;

    DELETE_DOCUMENT = r#"
        mutation DeleteDocument($id: ID!, $ownerKey: String!) {
            deleteDocument(id: $id, ownerKey: $ownerKey) { id }
        }
    "#;

    GET_DOCUMENT = r#"
        query GetDocument($id: ID!) {
            document(id: $id) {
                head
            }
        }
    "#;

    GET_SYNC_STATES = r#"
        query GetSyncStates($ids: [ID!]!) {
            documentSyncStates(ids: $ids) { docId head commentsDigest }
        }
    "#;

    PUSH = r#"
        mutation Push($id: ID!, $input: PushInput!) {
            push(id: $id, input: $input) {
                head
                revisionCount
            }
        }
    "#;

    PULL = r#"
        mutation Pull($id: ID!, $input: PullInput!) {
            pull(id: $id, input: $input) {
                head
                objects {
                    revisionData
                    contentBlob
                }
                comments
                suggestions
                assetBlobs { hash size content }
                contributors
            }
        }
    "#;

    /// For a pull in batches: everything but the asset blobs.
    PULL_WITHOUT_BLOBS = r#"
        mutation Pull($id: ID!, $input: PullInput!) {
            pull(id: $id, input: $input) {
                head
                objects {
                    revisionData
                    contentBlob
                }
                comments
                suggestions
                contributors
            }
        }
    "#;

    /// For a pull in batches: one batch of asset blobs.
    PULL_BLOBS = r#"
        mutation Pull($id: ID!, $input: PullInput!) {
            pull(id: $id, input: $input) {
                assetBlobs { hash size content }
            }
        }
    "#;
}

/// Check requests as a GraphQL server with the schema `spec/sync.graphql` would.
#[cfg(test)]
pub(crate) mod check {
    use apollo_compiler::response::JsonMap;
    use apollo_compiler::validation::Valid;
    use apollo_compiler::{request, ExecutableDocument, Schema};
    use serde_json::Value;
    use std::path::Path;
    use std::sync::LazyLock;

    pub(super) fn read_spec(name: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../spec")
            .join(name);
        let text = std::fs::read_to_string(&path);
        // A checkout on Windows may have CRLF line endings.
        text.unwrap_or_else(|e| panic!("{}: {e}", path.display()))
            .replace("\r\n", "\n")
    }

    static SCHEMA: LazyLock<Valid<Schema>> = LazyLock::new(|| {
        Schema::parse_and_validate(read_spec("sync.graphql"), "sync.graphql")
            .unwrap_or_else(|e| panic!("spec/sync.graphql is not a valid schema:\n{e}"))
    });

    /// Check that `text` is one valid operation.
    pub(super) fn operation(text: &str) -> Result<Valid<ExecutableDocument>, String> {
        let document = ExecutableDocument::parse_and_validate(&SCHEMA, text, "operation.graphql")
            .map_err(|e| e.to_string())?;
        document
            .operations
            .get(None)
            .map_err(|_| "not exactly one operation".to_string())?;
        Ok(document)
    }

    /// Check an operation and the variables sent with it.
    pub(crate) fn request(text: &str, variables: &Value) -> Result<(), String> {
        let document = operation(text)?;
        let operation = document.operations.get(None).unwrap();
        let values: JsonMap =
            serde_json::from_value(variables.clone()).map_err(|e| format!("variables: {e}"))?;
        // Servers ignore a variable that the operation doesn't declare, but
        // the CLI sending one is a mistake.
        for name in values.keys() {
            if !operation.variables.iter().any(|v| v.name == name.as_str()) {
                return Err(format!("undeclared variable ${}", name.as_str()));
            }
        }
        request::coerce_variable_values(&SCHEMA, operation, &values)
            .map(|_| ())
            .map_err(|e| format!("variables: {}", e.message()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use apollo_compiler::ast::{FieldDefinition, OperationType};
    use apollo_compiler::schema::{ComponentOrigin, ExtendedType};
    use apollo_compiler::validation::Valid;
    use apollo_compiler::{ExecutableDocument, Node, Schema};
    use serde_json::{json, Value};

    /// The contents of the `graphql` code blocks in the spec's section 3.2.
    fn spec_blocks() -> Vec<String> {
        let spec = check::read_spec("verso-protocol.md");
        let (_, section) = spec.split_once("\n## 3.2 GraphQL Schema\n").unwrap();
        let (section, _) = section.split_once("\n## 3.3 ").unwrap();
        let blocks = section.split("\n```graphql\n").skip(1);
        blocks
            .map(|b| b.split_once("\n```\n").unwrap().0.to_string() + "\n")
            .collect()
    }

    #[test]
    fn test_spec_has_the_schema_file() {
        assert!(
            spec_blocks()[0] == check::read_spec("sync.graphql"),
            "the schema in spec/verso-protocol.md, section 3.2, differs from spec/sync.graphql; \
             make them identical"
        );
    }

    #[test]
    fn test_operations_in_the_spec_are_valid() {
        let blocks = spec_blocks();
        assert_eq!(blocks.len(), 9, "the schema and one block per operation");
        for block in &blocks[1..] {
            check::operation(block).unwrap_or_else(|e| panic!("{block}\n{e}"));
        }
    }

    /// The draft of the document API extends the sync schema. Its examples have to
    /// be valid too.
    #[test]
    fn test_the_document_api_is_valid() {
        let schema = document_api();
        let readme = check::read_spec("api/README.md");
        let examples: Vec<&str> = readme
            .split("\n```graphql\n")
            .skip(1)
            .map(|b| b.split_once("\n```\n").unwrap().0)
            .collect();
        assert_eq!(examples.len(), 3, "a query, a mutation and a subscription");
        for example in examples {
            ExecutableDocument::parse_and_validate(&schema, example, "example.graphql")
                .unwrap_or_else(|e| panic!("{example}\n{e}"));
        }
    }

    /// `schema.graphql` is the same schema in one file, with the usual names for the root
    /// types, as some code generators need.
    #[test]
    fn test_the_document_api_in_one_file_is_up_to_date() {
        let rename = |name: &str| {
            check::read_spec(name)
                .replace("QueryRoot", "Query")
                .replace("MutationRoot", "Mutation")
                .replace("SubscriptionRoot", "Subscription")
        };
        let mut schema = Schema::builder()
            .parse(rename("sync.graphql"), "sync.graphql")
            .parse(rename("api/verso.graphqls"), "verso.graphqls")
            .build()
            .unwrap();
        // Move what the extensions add into the types.
        let roots = schema.schema_definition.make_mut();
        for root in [
            &mut roots.query,
            &mut roots.mutation,
            &mut roots.subscription,
        ] {
            root.as_mut().unwrap().origin = ComponentOrigin::Definition;
        }
        for ty in schema.types.values_mut() {
            if let ExtendedType::Object(object) = ty {
                for field in object.make_mut().fields.values_mut() {
                    field.origin = ComponentOrigin::Definition;
                }
            }
        }
        let expected = format!(
            "# Generated from ../sync.graphql and verso.graphqls. Don't edit it: see README.md.\n\n{schema}"
        );
        assert!(!expected.contains("\nextend "));
        if std::env::var_os("UPDATE_API_SCHEMA").is_some() {
            let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../spec/api/schema.graphql");
            std::fs::write(path, &expected).unwrap();
        }
        assert!(
            check::read_spec("api/schema.graphql") == expected,
            "spec/api/schema.graphql is out of date; run this test with UPDATE_API_SCHEMA=1"
        );
    }

    /// The table in the document API's README has every API route of `verso serve`,
    /// and what it says to use instead is in the schema.
    #[test]
    fn test_the_document_api_covers_every_route() {
        let source = check::read_spec("../crates/verso-cli/src/serve.rs");
        let (_, routes) = source.split_once("\nfn doc_routes()").unwrap();
        let (routes, _) = routes.split_once("\n}\n").unwrap();
        let mut expected = vec!["GET /api/workspace".to_string()];
        for route in routes.split(".route(").skip(1) {
            let path = route.split('"').nth(1).unwrap();
            for (method, call) in [("GET", "get("), ("POST", "post(")] {
                // Not the names of handlers, such as `get_doc`.
                let is_call = |at: usize| !route[..at].ends_with(|c: char| c.is_alphanumeric());
                if route.match_indices(call).any(|(at, _)| is_call(at)) {
                    expected.push(format!("{method} /api{path}"));
                }
            }
        }
        expected.sort_unstable();
        assert!(expected.contains(&"POST /api/suggestions/{id}/accept".to_string()));

        let readme = check::read_spec("api/README.md");
        let (_, table) = readme
            .split_once("\n| REST | GraphQL |\n|---|---|\n")
            .unwrap();
        let (table, _) = table.split_once("\n\n").unwrap();
        let schema = document_api();
        let mut listed = Vec::new();
        for row in table.lines() {
            let mut names = row.split('`').skip(1).step_by(2);
            listed.push(names.next().unwrap().to_string());
            assert!(
                names.clone().next().is_some(),
                "nothing to use instead: {row}"
            );
            // `document.comments`, or `document` and then its fields.
            let mut parent = "";
            for name in names {
                let (from, field) = name.split_once('.').unwrap_or((parent, name));
                let holder = match from {
                    "document" => "Document",
                    "capabilities" => "ServerCapabilities",
                    "" => ["QueryRoot", "MutationRoot", "SubscriptionRoot"]
                        .into_iter()
                        .find(|root| schema.type_field(root, field).is_ok())
                        .unwrap_or_else(|| panic!("no operation `{field}`: {row}")),
                    _ => panic!("unknown `{from}`: {row}"),
                };
                let is_known = schema.type_field(holder, field).is_ok();
                assert!(is_known, "`{holder}` has no `{field}`: {row}");
                if field == "document" {
                    parent = "document";
                }
            }
        }
        listed.sort_unstable();
        assert_eq!(listed, expected);
    }

    /// The operations that no server here has yet. What only they use is missing too.
    /// When one is added, take it out here.
    const NOT_SERVED: &[&str] = &[
        "acceptSuggestion",
        "addComment",
        "addSuggestion",
        "applyEdits",
        "createDocument",
        "deleteDocument",
        "documentByOwnerKey",
        "documentEvents",
        "documentSyncStates",
        "pull",
        "push",
        "pushToRemote",
        "rejectSuggestion",
        "resolveComment",
        "saveDocument",
    ];

    /// `verso serve` has the document API and nothing else.
    #[test]
    fn test_serve_has_the_document_api() {
        let sdl = crate::serve::document_api::sdl();
        let (missing, added) = compare_with_the_document_api(sdl, &[]);
        assert_eq!(missing, NOT_SERVED);
        assert_eq!(added, [""; 0]);
    }

    /// The daemon has more of its own (README, rule 3), and events in a smaller form.
    #[test]
    fn test_the_daemon_has_the_document_api() {
        let smaller = ["DocumentEvent", "DocumentEventType"];
        let (missing, added) = compare_with_the_document_api(crate::graphql::sdl(), &smaller);
        let not_served = NOT_SERVED.iter().filter(|name| **name != "documentEvents");
        assert_eq!(missing, not_served.copied().collect::<Vec<_>>());
        assert!(added.contains(&"daemonStatus".to_string()));
        assert!(added.contains(&"ServerCapabilities.localDocuments".to_string()));
    }

    /// Check that what a server has of the document API is the same as in
    /// `spec/api/verso.graphqls`, descriptions included. Returns the operations that it
    /// doesn't have, and what it has besides, both sorted. The types `smaller` can lack
    /// fields and values, and have other descriptions.
    fn compare_with_the_document_api(sdl: String, smaller: &[&str]) -> (Vec<String>, Vec<String>) {
        let api = document_api();
        let served = Schema::parse_and_validate(sdl, "served.graphql").unwrap();
        let (mut missing, mut added) = (Vec::new(), Vec::new());

        // The root types have other names, which aren't part of the API.
        let mut roots = Vec::new();
        for kind in [
            OperationType::Query,
            OperationType::Mutation,
            OperationType::Subscription,
        ] {
            let ours = api.root_operation(kind).unwrap();
            let ours = api.get_object(ours).unwrap();
            let Some(theirs) = served.root_operation(kind) else {
                missing.extend(ours.fields.keys().map(|f| f.to_string()));
                continue;
            };
            roots.push(theirs.to_string());
            let theirs = served.get_object(theirs).unwrap();
            for (name, field) in &ours.fields {
                match theirs.fields.get(name) {
                    // In the smaller form, its description can be another one too.
                    Some(theirs) => compare_fields(name, field, theirs, smaller),
                    None => missing.push(name.to_string()),
                }
            }
            let is_new = |f: &&_| !ours.fields.contains_key(*f);
            added.extend(theirs.fields.keys().filter(is_new).map(|f| f.to_string()));
        }

        for (name, theirs) in &served.types {
            if theirs.is_built_in() || roots.contains(&name.to_string()) {
                continue;
            }
            let Some(ours) = api.types.get(name) else {
                added.push(name.to_string());
                continue;
            };
            let is_smaller = smaller.contains(&name.as_str());
            if !is_smaller {
                assert_eq!(
                    text(ours.description()),
                    text(theirs.description()),
                    "{name}"
                );
            }
            match (ours, theirs) {
                (ExtendedType::Object(ours), ExtendedType::Object(theirs)) => {
                    for (field, ours) in &ours.fields {
                        let path = format!("{name}.{field}");
                        match theirs.fields.get(field) {
                            Some(theirs) => compare_fields(&path, ours, theirs, smaller),
                            None => assert!(is_smaller, "{path} is missing"),
                        }
                    }
                    let is_new = |f: &&_| !ours.fields.contains_key(*f);
                    let new = theirs.fields.keys().filter(is_new);
                    added.extend(new.map(|f| format!("{name}.{f}")));
                }
                (ExtendedType::Enum(ours), ExtendedType::Enum(theirs)) => {
                    for (value, ours) in &ours.values {
                        let path = format!("{name}.{value}");
                        match theirs.values.get(value) {
                            _ if is_smaller => {}
                            Some(theirs) => assert_eq!(
                                text(ours.description.as_ref()),
                                text(theirs.description.as_ref()),
                                "{path}"
                            ),
                            None => panic!("{path} is missing"),
                        }
                    }
                    // Clients can't tell that such a value is only this server's.
                    for value in theirs.values.keys() {
                        assert!(ours.values.contains_key(value), "{name}.{value} is new");
                    }
                }
                (ExtendedType::Scalar(_), ExtendedType::Scalar(_)) => {}
                _ => panic!("{name} is a different kind of type, or one to compare here"),
            }
        }
        missing.sort_unstable();
        added.sort_unstable();
        (missing, added)
    }

    /// Lines are broken in other places in the code than in the file.
    fn text(description: Option<&Node<str>>) -> String {
        let words = description
            .map(|d| d.split_whitespace())
            .into_iter()
            .flatten();
        words.collect::<Vec<_>>().join(" ")
    }

    fn compare_fields(
        path: &str,
        ours: &FieldDefinition,
        theirs: &FieldDefinition,
        smaller: &[&str],
    ) {
        assert_eq!(ours.ty, theirs.ty, "{path}");
        let is_smaller = path
            .split('.')
            .chain([ours.ty.inner_named_type().as_str()])
            .any(|name| smaller.contains(&name));
        let is_deprecated = |f: &FieldDefinition| f.directives.has("deprecated");
        assert_eq!(is_deprecated(ours), is_deprecated(theirs), "{path}");
        let describe = |f: &FieldDefinition| match is_smaller {
            true => String::new(),
            false => text(f.description.as_ref()),
        };
        assert_eq!(describe(ours), describe(theirs), "{path}");
        for ours in &ours.arguments {
            let path = format!("{path}({}:)", ours.name);
            let theirs = theirs.argument_by_name(&ours.name);
            let theirs = theirs.unwrap_or_else(|| panic!("{path} is missing"));
            assert_eq!(ours.ty, theirs.ty, "{path}");
            assert_eq!(ours.default_value, theirs.default_value, "{path}");
            assert_eq!(
                text(ours.description.as_ref()),
                text(theirs.description.as_ref()),
                "{path}"
            );
        }
        for theirs in &theirs.arguments {
            let is_known = ours.argument_by_name(&theirs.name).is_some();
            assert!(
                is_known || !theirs.is_required(),
                "{path}({}:)",
                theirs.name
            );
        }
    }

    /// The table of error codes in the document API's README has those in the code.
    #[test]
    fn test_the_document_api_lists_the_error_codes() {
        let readme = check::read_spec("api/README.md");
        let (_, table) = readme.split_once("\n| Code | Meaning |").unwrap();
        let (table, _) = table.split_once("\n\n").unwrap();
        let rows = table.lines().skip(2);
        let listed: Vec<&str> = rows.map(|row| row.split('`').nth(1).unwrap()).collect();
        let known = verso_api::ErrorCode::ALL.iter().map(|code| code.as_str());
        assert_eq!(listed, known.collect::<Vec<_>>());
    }

    fn document_api() -> Valid<Schema> {
        Schema::builder()
            .parse(check::read_spec("sync.graphql"), "sync.graphql")
            .parse(check::read_spec("api/verso.graphqls"), "verso.graphqls")
            .build()
            .unwrap_or_else(|e| {
                panic!("spec/api/verso.graphqls doesn't extend spec/sync.graphql:\n{e}")
            })
            .validate()
            .unwrap_or_else(|e| panic!("spec/api/verso.graphqls is not a valid schema:\n{e}"))
    }

    /// Their variables are checked by `graphql_post` in every test that sends
    /// one; `test_every_operation_sends_valid_input` in cli.rs sends them all.
    #[test]
    fn test_every_operation_is_valid() {
        for operation in ALL {
            let text = operation.text();
            check::operation(text).unwrap_or_else(|e| panic!("{text}\n{e}"));
        }
    }

    #[test]
    fn test_check_finds_mistakes() {
        assert!(check::operation("{ document(id: \"x\") { nope } }").is_err());
        assert!(check::operation("{ document { head } }").is_err());

        let push =
            |input: Value| check::request(PUSH.text(), &json!({ "id": "x", "input": input }));
        let blob = |size: Value| json!([{ "hash": "h", "size": size, "content": "" }]);
        let ok = json!({ "newHead": "h", "objects": [], "comments": [{ "any": [1, null] }] });
        push(ok.clone()).unwrap();
        for (field, value) in [
            ("nope", json!(1)),
            ("newHead", Value::Null),
            ("comments", json!([null])),
            ("objects", json!([{ "revisionData": "r" }])),
            ("assetBlobs", blob(json!("1"))),
            ("assetBlobs", blob(json!(1u64 << 31))),
        ] {
            let mut input = ok.clone();
            input[field] = value;
            assert!(push(input.clone()).is_err(), "{input}");
        }
        assert!(push(json!({ "newHead": "h" })).is_err());
        let extra = json!({ "id": "x", "nope": 1 });
        assert!(check::request(GET_DOCUMENT.text(), &extra).is_err());
    }
}
