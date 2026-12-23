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
