//! Records (comments, suggestions, contributors) that `serde_json` accepts but
//! can't read back once they are stored, taking the rest of their file with
//! them. They are refused where they arrive. There are two kinds:
//!
//! - Records with [`RESERVED_KEY`]. With its `raw_value` feature on, which any
//!   crate in the build can enable, `serde_json` reads an object whose *first*
//!   key is this one as a `RawValue`. Anywhere else the key is ordinary, but
//!   writing a [`Value`] sorts its keys and `$` sorts before letters.
//! - Records nested too deeply. When the key does come first, `serde_json`
//!   replaces the object with the JSON inside its string, which has a nesting
//!   limit of its own. The result can be deeper than it will read back.

use std::fmt;

use serde::de::{Deserialize, Deserializer, Error, MapAccess, SeqAccess, Visitor};
use serde_json::Value;

/// `serde_json::value::RawValue`'s private marker.
pub const RESERVED_KEY: &str = "$serde_json::private::RawValue";

/// Deepest nesting allowed in a record, counting the record itself.
/// `serde_json` reads 127 levels, and a server stores records a few levels
/// down in its document, so this leaves room for what is wrapped around them.
pub const MAX_RECORD_DEPTH: usize = 100;

/// Whether `json` has an object with [`RESERVED_KEY`], at any depth, even if
/// the key keeps it from parsing as a [`Value`]. False if `json` is malformed
/// in itself.
pub fn json_has_reserved_key(json: &str) -> bool {
    serde_json::from_str::<Scan>(json).is_ok_and(|scan| scan.0)
}

/// Check that `record` can be read back once it is stored. `kind` says what
/// the record is, such as "comment", for the error message.
pub fn check_record_json(kind: &str, record: &Value) -> Result<(), RecordJsonError> {
    check_value(record, MAX_RECORD_DEPTH).map_err(|problem| RecordJsonError {
        what: match record.get("id").and_then(Value::as_str) {
            Some(id) => format!("{kind} {id:?}"),
            None => kind.to_string(),
        },
        problem,
    })
}

fn check_value(value: &Value, depth_left: usize) -> Result<(), Problem> {
    if !(value.is_array() || value.is_object()) {
        return Ok(());
    }
    let Some(depth_left) = depth_left.checked_sub(1) else {
        return Err(Problem::TooDeep);
    };
    match value {
        Value::Array(items) => items.iter().try_for_each(|v| check_value(v, depth_left)),
        Value::Object(map) if map.contains_key(RESERVED_KEY) => Err(Problem::ReservedKey),
        Value::Object(map) => map.values().try_for_each(|v| check_value(v, depth_left)),
        _ => Ok(()),
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{what} {problem}")]
pub struct RecordJsonError {
    what: String,
    problem: Problem,
}

#[derive(Debug, thiserror::Error)]
enum Problem {
    #[error("contains the reserved JSON key {RESERVED_KEY:?}")]
    ReservedKey,
    #[error("is nested more than {MAX_RECORD_DEPTH} levels deep")]
    TooDeep,
}

/// Reads any JSON, keeping only whether it has [`RESERVED_KEY`]. Unlike
/// `Value`, it gives the key no special meaning.
struct Scan(bool);

impl<'de> Deserialize<'de> for Scan {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(ScanVisitor)
    }
}

struct ScanVisitor;

impl<'de> Visitor<'de> for ScanVisitor {
    type Value = Scan;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("any JSON value")
    }

    fn visit_bool<E: Error>(self, _: bool) -> Result<Scan, E> {
        Ok(Scan(false))
    }

    fn visit_i64<E: Error>(self, _: i64) -> Result<Scan, E> {
        Ok(Scan(false))
    }

    fn visit_u64<E: Error>(self, _: u64) -> Result<Scan, E> {
        Ok(Scan(false))
    }

    fn visit_f64<E: Error>(self, _: f64) -> Result<Scan, E> {
        Ok(Scan(false))
    }

    fn visit_str<E: Error>(self, _: &str) -> Result<Scan, E> {
        Ok(Scan(false))
    }

    fn visit_unit<E: Error>(self) -> Result<Scan, E> {
        Ok(Scan(false))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Scan, A::Error> {
        let mut found = false;
        while let Some(item) = seq.next_element::<Scan>()? {
            found |= item.0;
        }
        Ok(Scan(found))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Scan, A::Error> {
        let mut found = false;
        while let Some((key, value)) = map.next_entry::<String, Scan>()? {
            found |= key == RESERVED_KEY || value.0;
        }
        Ok(Scan(found))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn finds_the_key_at_any_depth() {
        let hidden = json!({ RESERVED_KEY: "nope" });
        for value in [
            hidden.clone(),
            json!({"id": "c1", "anchor": hidden.clone()}),
            json!({"x": [1, [hidden]]}),
        ] {
            assert!(check_record_json("comment", &value).is_err(), "{value}");
            assert!(json_has_reserved_key(&value.to_string()), "{value}");
        }
    }

    #[test]
    fn limits_nesting() {
        let nested = |levels| (0..levels).fold(json!(1), |v, _| json!([v]));
        assert!(check_record_json("comment", &nested(MAX_RECORD_DEPTH)).is_ok());
        let err = check_record_json("comment", &nested(MAX_RECORD_DEPTH + 1)).unwrap_err();
        assert_eq!(
            err.to_string(),
            "comment is nested more than 100 levels deep"
        );
    }

    #[test]
    fn finds_the_key_in_text_wherever_and_however_it_is_written() {
        for json in [
            r#"{"id":"c1","$serde_json::private::RawValue":"nope"}"#,
            r#"{"$serde_json::private::RawValue":"nope","id":"c1"}"#,
            r#"{"$serde_json::private::RawValue":1}"#,
            r#"{"\u0024serde_json::private::RawValue":"nope"}"#,
        ] {
            assert!(json_has_reserved_key(json), "{json}");
        }
    }

    #[test]
    fn allows_everything_else() {
        let value = json!({
            "id": "c1",
            "body": RESERVED_KEY,
            "n": [null, true, -1, 1, 1.5, u64::MAX],
            "$serde_json::private": {},
        });
        assert!(!json_has_reserved_key(&value.to_string()));
        assert!(!json_has_reserved_key("not json"));
        assert!(check_record_json("comment", &value).is_ok());
    }

    #[test]
    fn error_names_the_record() {
        let record = json!({"id": "c1", RESERVED_KEY: "nope"});
        assert_eq!(
            check_record_json("comment", &record)
                .unwrap_err()
                .to_string(),
            r#"comment "c1" contains the reserved JSON key "$serde_json::private::RawValue""#
        );
    }
}
