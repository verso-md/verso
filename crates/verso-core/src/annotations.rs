//! Sync rules for comments and suggestions (protocol spec Section 4): the
//! record-level last-writer-wins merge used by both push and pull, and the
//! digest replicas compare to tell whether their annotations match.
//!
//! `anchor` and `anchor_state` are local to each replica, so neither the merge
//! nor the digest looks at them.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Mutable synced fields of a comment, in canonical order.
const COMMENT_FIELDS: &[&str] = &[
    "status",
    "last_modified",
    "resolved_at",
    "resolved_by",
    "deleted_at",
];

/// Mutable synced fields of a suggestion, in canonical order.
const SUGGESTION_FIELDS: &[&str] = &[
    "status",
    "last_modified",
    "applied_at",
    "applied_in_rev",
    "accepted_by",
    "rejected_by",
    "rejection_reason",
];

/// Keys of a comment in storage order (format spec Section 4.2). The optional
/// display fields go where [`crate::objects::Comment`] writes them.
const COMMENT_KEYS: &[&str] = &[
    "id",
    "type",
    "thread_id",
    "parent_comment_id",
    "contributor",
    "contributor_name",
    "contributor_email",
    "body",
    "created_at",
    "last_modified",
    "anchor",
    "status",
    "resolved_at",
    "resolved_by",
    "deleted_at",
];

/// Keys of a suggestion in storage order (format spec Section 4.3).
const SUGGESTION_KEYS: &[&str] = &[
    "id",
    "type",
    "contributor",
    "contributor_name",
    "contributor_email",
    "created_at",
    "last_modified",
    "anchor",
    "replacement",
    "status",
    "applied_at",
    "applied_in_rev",
    "accepted_by",
    "rejected_by",
    "rejection_reason",
];

const ANCHOR_KEYS: &[&str] = &["rev", "start", "end", "exact", "prefix", "suffix"];

/// Serialize a record for `comments.jsonl`, with its keys in the order the
/// format spec requires. A `serde_json::Value` on its own writes them sorted.
/// Keys the spec doesn't list, such as `anchor_state`, go last.
pub fn to_storage_json(record: &Value) -> String {
    let keys = match str_field(record, "type") {
        Some("suggestion") => SUGGESTION_KEYS,
        _ => COMMENT_KEYS,
    };
    ordered_json(record, keys)
}

fn ordered_json(value: &Value, keys: &[&str]) -> String {
    let Some(object) = value.as_object() else {
        return value.to_string();
    };
    let listed = keys.iter().filter_map(|k| object.get_key_value(*k));
    let others = object.iter().filter(|(k, _)| !keys.contains(&k.as_str()));
    let fields: Vec<String> = listed
        .chain(others)
        .map(|(key, value)| {
            let value = match key.as_str() {
                "anchor" => ordered_json(value, ANCHOR_KEYS),
                _ => value.to_string(),
            };
            format!("{}:{value}", Value::from(key.as_str()))
        })
        .collect();
    format!("{{{}}}", fields.join(","))
}

/// Whether two records have the same `type`. A legacy record without one is a
/// comment.
pub fn same_type(a: &Value, b: &Value) -> bool {
    let declared = |r| Value::get(r, "type").filter(|t| *t != "comment").cloned();
    declared(a) == declared(b)
}

/// The type written in canonical JSON, and the record's mutable synced fields.
/// Anything that isn't a suggestion is written as a comment, matching how push
/// splits the records.
fn kind(record: &Value) -> (&'static str, &'static [&'static str]) {
    if str_field(record, "type") == Some("suggestion") {
        ("suggestion", SUGGESTION_FIELDS)
    } else {
        ("comment", COMMENT_FIELDS)
    }
}

fn str_field<'a>(record: &'a Value, key: &str) -> Option<&'a str> {
    record.get(key).and_then(Value::as_str)
}

/// Compact JSON of the synced fields in a fixed key order. A missing field is
/// written as `null`, so a legacy record that omits one matches a record that
/// spells it out.
fn canonical_synced_json(record: &Value) -> String {
    let (type_name, fields) = kind(record);
    let id = record.get("id").unwrap_or(&Value::Null);
    let mut out = format!(r#"{{"id":{id},"type":"{type_name}""#);
    for field in fields {
        let value = record.get(*field).unwrap_or(&Value::Null);
        out.push_str(&format!(r#","{field}":{value}"#));
    }
    out.push('}');
    out
}

/// Parse an RFC 3339 `date-time` (protocol spec Section 4.2), and nothing
/// looser: a value only some implementations accept would make replicas pick
/// different winners. On its own, `parse_from_rfc3339` also takes a space for
/// the `T` and a Unicode minus sign in the offset.
pub fn parse_instant(s: &str) -> Option<DateTime<Utc>> {
    if !s.is_ascii() || !matches!(s.as_bytes().get(10), Some(b'T' | b't')) {
        return None;
    }
    Some(DateTime::parse_from_rfc3339(s).ok()?.to_utc())
}

/// Order two versions of one record; the greater one wins. This is a total
/// order over the synced fields, so replicas agree whichever way they sync.
/// A `last_modified` that doesn't parse sorts before every one that does.
fn cmp_versions(a: &Value, b: &Value) -> Ordering {
    let modified = |r| str_field(r, "last_modified").unwrap_or("");
    let parsed = |r| parse_instant(modified(r));
    let (time_a, time_b) = (parsed(a), parsed(b));
    time_a
        .cmp(&time_b)
        .then_with(|| match time_a {
            Some(_) => Ordering::Equal,
            None => modified(a).cmp(modified(b)),
        })
        .then_with(|| canonical_synced_json(a).cmp(&canonical_synced_json(b)))
}

/// Merge `incoming` records from another replica into `existing`, and return
/// the ascending indices of the records in `existing` that were added or
/// changed.
///
/// A record with a new `id` is added as is. For a known `id`, a winning
/// incoming record updates only the mutable synced fields, so the existing
/// `anchor` and the state derived from it are kept. A record without an `id`
/// can't be matched and is always added.
pub fn merge_annotations(existing: &mut Vec<Value>, incoming: &[Value]) -> Vec<usize> {
    let mut index_by_id: HashMap<String, usize> = existing
        .iter()
        .enumerate()
        .filter_map(|(i, r)| Some((str_field(r, "id")?.to_string(), i)))
        .collect();
    let mut changed = BTreeSet::new();

    for record in incoming {
        let id = str_field(record, "id");
        let Some(&i) = id.and_then(|id| index_by_id.get(id)) else {
            if let Some(id) = id {
                index_by_id.insert(id.to_string(), existing.len());
            }
            changed.insert(existing.len());
            existing.push(record.clone());
            continue;
        };
        let current = &mut existing[i];
        // An ID commits to its record's type, so a mismatch is malformed data.
        if !same_type(record, current) || cmp_versions(record, current) != Ordering::Greater {
            continue;
        }
        for field in kind(record).1 {
            match record.get(*field) {
                Some(value) => current[*field] = value.clone(),
                None if current.get(*field).is_some() => current[*field] = Value::Null,
                None => {}
            }
        }
        changed.insert(i);
    }
    changed.into_iter().collect()
}

/// Digest of the synced state of a document's comments and suggestions
/// (protocol spec Section 4.4), as lowercase hex SHA-256. Replicas with equal
/// digests have nothing to sync, even when their anchors differ.
///
/// Takes the output of [`crate::store::Store::read_comments`], or a server's
/// stored comments and suggestions once merged with [`merge_annotations`], in
/// any order. Each `id` must appear at most once. Records without an `id` are
/// left out.
pub fn compute_comments_digest<'a>(records: impl IntoIterator<Item = &'a Value>) -> String {
    let by_id: BTreeMap<&str, &Value> = records
        .into_iter()
        .filter_map(|r| Some((str_field(r, "id")?, r)))
        .collect();
    let mut hasher = Sha256::new();
    for record in by_id.values() {
        hasher.update(canonical_synced_json(record));
        hasher.update(b"\n");
    }
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const T1: &str = "2026-01-01T00:00:00.000Z";
    const T2: &str = "2026-01-02T00:00:00.000Z";

    fn comment(id: &str, last_modified: &str, status: &str) -> Value {
        json!({
            "id": id, "type": "comment", "body": "hi", "created_at": T1,
            "last_modified": last_modified, "anchor": {"rev": "local", "start": 1},
            "anchor_state": "attached", "status": status,
            "resolved_at": null, "resolved_by": null, "deleted_at": null,
        })
    }

    fn suggestion(id: &str, last_modified: &str, status: &str) -> Value {
        json!({
            "id": id, "type": "suggestion", "replacement": "new", "created_at": T1,
            "last_modified": last_modified, "anchor": {"rev": "local", "start": 1},
            "status": status, "applied_at": null, "applied_in_rev": null,
        })
    }

    fn sha256_hex(s: &str) -> String {
        hex::encode(Sha256::digest(s.as_bytes()))
    }

    #[test]
    fn later_record_wins_and_earlier_loses() {
        let mut records = vec![comment("a", T1, "active")];
        assert_eq!(
            merge_annotations(&mut records, &[comment("a", T2, "resolved")]),
            [0]
        );
        assert_eq!(records, [comment("a", T2, "resolved")]);

        assert!(merge_annotations(&mut records, &[comment("a", T1, "active")]).is_empty());
        assert_eq!(records, [comment("a", T2, "resolved")]);
    }

    #[test]
    fn timestamps_compare_as_instants() {
        // As strings, "00Z" sorts after "00.500Z".
        let mut records = vec![comment("a", "2026-01-01T12:00:00Z", "active")];
        let later = comment("a", "2026-01-01T12:00:00.500Z", "resolved");
        merge_annotations(&mut records, std::slice::from_ref(&later));
        assert_eq!(records, [later]);
    }

    #[test]
    fn only_rfc3339_timestamps_parse() {
        let base = parse_instant("2026-01-01T00:00:00Z").unwrap();
        for same in [
            "2026-01-01t00:00:00z",
            "2026-01-01T00:00:00.000Z",
            "2026-01-01T02:30:00+02:30",
            // Digits past nanoseconds are ignored.
            "2026-01-01T00:00:00.0000000009Z",
        ] {
            assert_eq!(parse_instant(same), Some(base), "{same}");
        }
        let leap = parse_instant("2016-12-31T23:59:60Z").unwrap();
        assert!(parse_instant("2016-12-31T23:59:59.999Z").unwrap() < leap);
        assert!(leap < parse_instant("2017-01-01T00:00:00Z").unwrap());

        for bad in [
            "",
            "2026-01-01 00:00:00Z",
            "2026-01-01T00:00:00",
            "2026-01-01T00:00:00 Z",
            "2026-01-01T00:00:00UTC",
            "2026-01-01T00:00:00+0000",
            "2026-01-01T00:00:00\u{2212}00:00",
            "2026-1-1T00:00:00Z",
            "2026-01-01T00:00Z",
            "2026-01-01",
            " 2026-01-01T00:00:00Z",
            "2026-01-01T00:00:00Z ",
        ] {
            assert_eq!(parse_instant(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn unparseable_timestamp_loses_to_a_parseable_one() {
        let good = comment("a", T1, "active");
        // Sorts after T1 as a string.
        let bad = comment("a", "yesterday", "resolved");
        let mut records = vec![good.clone()];
        assert!(merge_annotations(&mut records, std::slice::from_ref(&bad)).is_empty());
        let mut records = vec![bad];
        merge_annotations(&mut records, std::slice::from_ref(&good));
        assert_eq!(records, [good]);
    }

    #[test]
    fn new_ids_are_added_unchanged_and_id_less_records_always() {
        let no_id = json!({"type": "comment", "body": "?"});
        let mut records = vec![comment("a", T1, "active"), no_id.clone()];
        let b = suggestion("b", T1, "pending");
        let changed = merge_annotations(&mut records, &[b.clone(), no_id.clone()]);
        assert_eq!(changed, [2, 3]);
        assert_eq!(records[2..], [b, no_id]);
    }

    #[test]
    fn winner_updates_only_synced_mutable_fields() {
        let mut incoming = comment("a", T2, "resolved");
        incoming["resolved_at"] = json!(T2);
        incoming["resolved_by"] = json!("bob");
        incoming["anchor"] = json!({"rev": "remote", "start": 99});
        incoming["anchor_state"] = json!("orphaned");
        incoming["body"] = json!("rewritten");

        let mut records = vec![comment("a", T1, "active")];
        merge_annotations(&mut records, &[incoming]);

        let mut expected = comment("a", T2, "resolved");
        expected["resolved_at"] = json!(T2);
        expected["resolved_by"] = json!("bob");
        assert_eq!(records, [expected]);
    }

    #[test]
    fn suggestion_winner_copies_applied_fields_and_keeps_anchor() {
        let mut incoming = suggestion("s", T2, "accepted");
        incoming["applied_at"] = json!(T2);
        incoming["applied_in_rev"] = json!("rev9");
        incoming["accepted_by"] = json!("bob");
        incoming["anchor"] = json!({"rev": "remote", "start": 99});

        // Reopened: the winner has no rejection, so the old one is cleared.
        let mut existing = suggestion("s", T1, "rejected");
        existing["rejected_by"] = json!("carol");
        existing["rejection_reason"] = json!("no");
        let mut records = vec![existing];
        merge_annotations(&mut records, &[incoming]);
        assert_eq!(records[0]["status"], "accepted");
        assert_eq!(records[0]["applied_at"], T2);
        assert_eq!(records[0]["applied_in_rev"], "rev9");
        assert_eq!(records[0]["accepted_by"], "bob");
        assert_eq!(records[0]["rejected_by"], Value::Null);
        assert_eq!(records[0]["rejection_reason"], Value::Null);
        assert_eq!(records[0]["anchor"]["rev"], "local");
    }

    #[test]
    fn field_missing_from_the_winner_is_cleared() {
        let mut existing = comment("a", T1, "resolved");
        existing["resolved_by"] = json!("bob");
        let incoming =
            json!({"id": "a", "type": "comment", "status": "active", "last_modified": T2});
        let mut records = vec![existing];
        merge_annotations(&mut records, std::slice::from_ref(&incoming));
        assert_eq!(records[0]["resolved_by"], Value::Null);
        assert_eq!(
            compute_comments_digest(&records),
            compute_comments_digest([&incoming])
        );
    }

    #[test]
    fn type_mismatch_never_replaces_a_record() {
        let mut records = vec![comment("a", T1, "active")];
        let mut other = comment("a", T2, "resolved");
        other["type"] = json!("other");
        let incoming = [suggestion("a", T2, "accepted"), other];
        assert!(merge_annotations(&mut records, &incoming).is_empty());
        assert_eq!(records, [comment("a", T1, "active")]);

        // A legacy record without a type is a comment.
        let mut untyped = comment("a", T2, "resolved");
        untyped.as_object_mut().unwrap().remove("type");
        assert_eq!(merge_annotations(&mut records, &[untyped]), [0]);
        assert_eq!(records, [comment("a", T2, "resolved")]);
    }

    #[test]
    fn equal_timestamp_conflicts_converge_after_one_sync_each_way() {
        let resolved_by = |who: &str| {
            let mut c = comment("a", T1, "resolved");
            c["resolved_by"] = json!(who);
            c
        };
        let rejected = |who: &str, why: &str| {
            let mut s = suggestion("a", T1, "rejected");
            s["rejected_by"] = json!(who);
            s["rejection_reason"] = json!(why);
            s
        };
        let pairs = [
            (comment("a", T1, "active"), comment("a", T1, "resolved")),
            (resolved_by("alice"), resolved_by("bob")),
            (resolved_by("alice"), resolved_by("a\"\u{1}é")),
            // The same instant, formatted differently.
            (
                comment("a", "2026-01-01T00:00:00Z", "active"),
                comment("a", T1, "active"),
            ),
            (
                comment("a", "bad", "active"),
                comment("a", "worse", "active"),
            ),
            (
                suggestion("a", T1, "accepted"),
                suggestion("a", T1, "rejected"),
            ),
            (rejected("alice", "no"), rejected("bob", "no")),
            (rejected("alice", "no"), rejected("alice", "off topic")),
        ];
        for (x, y) in pairs {
            for (local, server) in [(&x, &y), (&y, &x)] {
                let mut local = vec![local.clone()];
                let mut server = vec![server.clone()];
                merge_annotations(&mut local, &server); // pull
                merge_annotations(&mut server, &local); // push
                assert_eq!(local, server);
                // Nothing left to exchange.
                assert!(merge_annotations(&mut local, &server).is_empty());
            }
        }
    }

    #[test]
    fn storage_json_has_the_key_order_of_the_typed_records() {
        use crate::objects::{Anchor, Comment, Suggestion};
        let anchor = Anchor {
            rev: "r".into(),
            start: 1,
            end: 2,
            exact: "é\"\n/".into(),
            prefix: "p".into(),
            suffix: "s".into(),
        };
        let comment = Comment {
            id: "c".into(),
            obj_type: "comment".into(),
            thread_id: "c".into(),
            parent_comment_id: None,
            contributor: "u".into(),
            contributor_name: Some("U".into()),
            contributor_email: Some("u@example.com".into()),
            body: "b".into(),
            created_at: T1.into(),
            last_modified: T1.into(),
            anchor: Some(anchor.clone()),
            status: "active".into(),
            resolved_at: None,
            resolved_by: None,
            deleted_at: None,
        };
        let suggestion = Suggestion {
            id: "s".into(),
            obj_type: "suggestion".into(),
            contributor: "u".into(),
            contributor_name: Some("U".into()),
            contributor_email: Some("u@example.com".into()),
            created_at: T1.into(),
            last_modified: T1.into(),
            anchor,
            replacement: "x".into(),
            status: "pending".into(),
            applied_at: None,
            applied_in_rev: None,
            accepted_by: None,
            rejected_by: Some("u".into()),
            rejection_reason: Some("no".into()),
        };
        let mut value = serde_json::to_value(&comment).unwrap();
        let typed = serde_json::to_string(&comment).unwrap();
        assert_eq!(to_storage_json(&value), typed);
        assert_eq!(
            to_storage_json(&serde_json::to_value(&suggestion).unwrap()),
            serde_json::to_string(&suggestion).unwrap()
        );

        value["anchor_state"] = json!("stale");
        let body = typed.strip_suffix('}').unwrap();
        assert_eq!(
            to_storage_json(&value),
            format!(r#"{body},"anchor_state":"stale"}}"#)
        );
    }

    #[test]
    fn digest_matches_the_specified_bytes() {
        let mut c = comment("bb", T2, "resolved");
        c["resolved_at"] = json!(T2);
        c["resolved_by"] = json!("é\"/\n");
        let mut s = suggestion("aa", T1, "accepted");
        s["applied_in_rev"] = json!("r1");
        s["accepted_by"] = json!("u1");
        let expected = concat!(
            r#"{"id":"aa","type":"suggestion","status":"accepted","last_modified":"2026-01-01T00:00:00.000Z","applied_at":null,"applied_in_rev":"r1","accepted_by":"u1","rejected_by":null,"rejection_reason":null}"#,
            "\n",
            r#"{"id":"bb","type":"comment","status":"resolved","last_modified":"2026-01-02T00:00:00.000Z","resolved_at":"2026-01-02T00:00:00.000Z","resolved_by":"é\"/\n","deleted_at":null}"#,
            "\n",
        );
        assert_eq!(compute_comments_digest([&c, &s]), sha256_hex(expected));
        assert_eq!(compute_comments_digest([&s, &c]), sha256_hex(expected));
        assert_eq!(compute_comments_digest([]), sha256_hex(""));
    }

    #[test]
    fn digest_ignores_local_and_display_fields_but_not_state() {
        let base = comment("a", T1, "active");
        let mut other = base.clone();
        other["anchor"] = json!({"rev": "elsewhere", "start": 7});
        other["anchor_state"] = json!("stale");
        other["contributor_name"] = json!("Alice");
        other["contributor_email"] = json!("alice@example.com");
        let digest = compute_comments_digest([&base]);
        assert_eq!(digest, compute_comments_digest([&other]));

        for field in COMMENT_FIELDS {
            let mut edited = base.clone();
            edited[*field] = json!("changed");
            assert_ne!(digest, compute_comments_digest([&edited]), "{field}");
        }

        // The fixture leaves out the fields a legacy record lacks: spelled out
        // as null they digest the same.
        let base = suggestion("a", T1, "rejected");
        let digest = compute_comments_digest([&base]);
        for field in SUGGESTION_FIELDS {
            let mut edited = base.clone();
            if edited.get(*field).is_none() {
                edited[*field] = Value::Null;
                assert_eq!(digest, compute_comments_digest([&edited]), "{field}");
            }
            edited[*field] = json!("changed");
            assert_ne!(digest, compute_comments_digest([&edited]), "{field}");
        }
    }
}
