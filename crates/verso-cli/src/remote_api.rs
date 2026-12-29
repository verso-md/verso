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
    use apollo_compiler::ast::OperationType;
    use apollo_compiler::schema::{ComponentOrigin, ExtendedType};
    use apollo_compiler::validation::Valid;
    use apollo_compiler::{ExecutableDocument, Schema};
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
        assert_eq!(blocks.len(), 6, "the schema and one block per operation");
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

    /// What the daemon's own schema and the document API both have must be the
    /// same, so that the daemon can have both.
    #[test]
    fn test_the_document_api_fits_the_daemon() {
        let api = document_api();
        let sdl = crate::graphql::sdl();
        let daemon = Schema::parse_and_validate(sdl, "daemon.graphql").unwrap();
        let mut shared = Vec::new();
        for (name, ours) in &api.types {
            let Some(theirs) = daemon.types.get(name) else {
                continue;
            };
            match (ours, theirs) {
                (ExtendedType::Object(ours), ExtendedType::Object(theirs)) => {
                    for (field, theirs) in &theirs.fields {
                        if let Some(ours) = ours.fields.get(field) {
                            assert_eq!(ours.ty, theirs.ty, "{name}.{field}");
                        }
                    }
                }
                (ExtendedType::Enum(ours), ExtendedType::Enum(theirs)) => {
                    for value in theirs.values.keys() {
                        assert!(ours.values.contains_key(value), "{name}.{value}");
                    }
                }
                (ExtendedType::Scalar(_), ExtendedType::Scalar(_)) => continue,
                _ => panic!("{name} is a different kind of type in the daemon"),
            }
            if !name.starts_with("__") {
                shared.push(name.as_str());
            }
        }
        shared.sort_unstable();
        assert_eq!(
            shared,
            ["DocumentEvent", "DocumentEventType", "ServerCapabilities"]
        );
        // The root types have different names, which aren't part of the API.
        let mut shared = Vec::new();
        for kind in [
            OperationType::Query,
            OperationType::Mutation,
            OperationType::Subscription,
        ] {
            let root = |schema: &Valid<Schema>| {
                let name = schema.root_operation(kind).unwrap().clone();
                schema.get_object(&name).unwrap().fields.clone()
            };
            let ours = root(&api);
            for (field, theirs) in root(&daemon) {
                if let Some(ours) = ours.get(&field) {
                    shared.push(field.to_string());
                    assert_eq!(ours.ty, theirs.ty, "{kind} {field}");
                    let args = |f: &apollo_compiler::schema::FieldDefinition| -> Vec<String> {
                        let args = f.arguments.iter();
                        args.map(|a| format!("{}: {}", a.name, a.ty)).collect()
                    };
                    assert_eq!(args(ours), args(&theirs), "{kind} {field}");
                }
            }
        }
        assert_eq!(shared, ["capabilities", "documentEvents"]);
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
