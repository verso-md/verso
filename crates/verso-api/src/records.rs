//! Comments, suggestions and contributors as they are stored (spec §4.2, §4.3, §5), and
//! as the API has them. Old and damaged records can lack fields that can't be null there.

use async_graphql::ID;
use serde::Deserialize;
use serde_json::Value;
use verso_core::objects::validate_agent_name;

use crate::types::{
    Anchor, AnchorState, Comment, CommentStatus, Contributor, Suggestion, SuggestionStatus,
};

#[derive(Deserialize)]
struct CommentRecord {
    id: String,
    thread_id: Option<String>,
    parent_comment_id: Option<String>,
    contributor: Option<String>,
    contributor_name: Option<String>,
    contributor_email: Option<String>,
    body: String,
    created_at: String,
    last_modified: Option<String>,
    /// Like `anchor_state`, only read if the comment shows it.
    #[serde(default)]
    anchor: Value,
    #[serde(default)]
    anchor_state: Value,
    status: CommentStatus,
    resolved_at: Option<String>,
    resolved_by: Option<String>,
    deleted_at: Option<String>,
}

#[derive(Deserialize)]
struct SuggestionRecord {
    id: String,
    contributor: Option<String>,
    contributor_name: Option<String>,
    contributor_email: Option<String>,
    created_at: String,
    last_modified: Option<String>,
    anchor: Anchor,
    anchor_state: Option<AnchorState>,
    replacement: String,
    status: SuggestionStatus,
    applied_at: Option<String>,
    applied_in_rev: Option<String>,
    accepted_by: Option<String>,
    rejected_by: Option<String>,
    rejection_reason: Option<String>,
}

#[derive(Deserialize)]
struct ContributorRecord {
    id: String,
    name: Option<String>,
    email: Option<String>,
    #[serde(default)]
    agent: Value,
}

/// The comments among `records`. `left_out` is told about each that doesn't fit the
/// schema.
pub(crate) fn comments(
    doc_id: &str,
    records: &[Value],
    left_out: impl FnMut(String),
) -> Vec<Comment> {
    // A record from before there were suggestions has no `type`.
    let is_comment = |r: &Value| {
        let kind = r.get("type").filter(|t| !t.is_null());
        kind.is_none_or(|t| t == "comment")
    };
    convert(records, is_comment, left_out, |record| {
        comment(doc_id, record)
    })
}

/// The suggestions among `records`, as [`comments`].
pub(crate) fn suggestions(
    doc_id: &str,
    records: &[Value],
    left_out: impl FnMut(String),
) -> Vec<Suggestion> {
    let is_suggestion = |r: &Value| r.get("type").is_some_and(|t| t == "suggestion");
    convert(records, is_suggestion, left_out, |record| {
        suggestion(doc_id, record)
    })
}

/// The contributors in `records`, as [`comments`].
pub(crate) fn contributors(
    doc_id: &str,
    records: &[Value],
    left_out: impl FnMut(String),
) -> Vec<Contributor> {
    convert(
        records,
        |_| true,
        left_out,
        |record| {
            let record = ContributorRecord::deserialize(record).map_err(|e| e.to_string())?;
            Ok(Contributor {
                id: ID(record.id),
                doc_id: ID(doc_id.to_string()),
                name: record.name.unwrap_or_default(),
                email: record.email.unwrap_or_default(),
                // A malformed one counts as absent (spec §6.3).
                agent: record
                    .agent
                    .as_str()
                    .filter(|agent| validate_agent_name(agent).is_ok())
                    .map(str::to_string),
            })
        },
    )
}

fn convert<T>(
    records: &[Value],
    is_kind: impl Fn(&Value) -> bool,
    mut left_out: impl FnMut(String),
    read: impl Fn(&Value) -> Result<T, String>,
) -> Vec<T> {
    let of_kind = records.iter().filter(|r| is_kind(r));
    of_kind
        .filter_map(|record| match read(record) {
            Ok(item) => Some(item),
            Err(problem) => {
                let id = record.get("id").and_then(Value::as_str);
                left_out(format!("{:?}: {problem}", id.unwrap_or_default()));
                None
            }
        })
        .collect()
}

fn comment(doc_id: &str, record: &Value) -> Result<Comment, String> {
    let record = CommentRecord::deserialize(record).map_err(|e| e.to_string())?;
    let is_reply = record.parent_comment_id.is_some();
    let thread_id = match record.thread_id {
        Some(thread_id) => thread_id,
        // Only its thread knows, and the parent may be a reply too.
        None if is_reply => return Err("a reply without `thread_id`".into()),
        None => record.id.clone(),
    };
    // A reply has none of its own, whatever is in the record.
    let (anchor, anchor_state) = match is_reply || record.anchor.is_null() {
        true => (None, None),
        false => {
            let anchor = Anchor::deserialize(record.anchor).map_err(|e| e.to_string())?;
            let state = Option::<AnchorState>::deserialize(record.anchor_state)
                .map_err(|e| e.to_string())?;
            (Some(anchor), Some(state.unwrap_or(AnchorState::Attached)))
        }
    };
    Ok(Comment {
        id: ID(record.id),
        doc_id: ID(doc_id.to_string()),
        thread_id: ID(thread_id),
        parent_comment_id: record.parent_comment_id.map(ID),
        contributor_id: record.contributor.map(ID),
        contributor_name: record.contributor_name,
        contributor_email: record.contributor_email,
        body: record.body,
        last_modified: record
            .last_modified
            .unwrap_or_else(|| record.created_at.clone()),
        created_at: record.created_at,
        anchor,
        anchor_state,
        status: record.status,
        resolved_at: record.resolved_at,
        resolved_by_id: record.resolved_by.map(ID),
        deleted_at: record.deleted_at,
    })
}

fn suggestion(doc_id: &str, record: &Value) -> Result<Suggestion, String> {
    let record = SuggestionRecord::deserialize(record).map_err(|e| e.to_string())?;
    Ok(Suggestion {
        id: ID(record.id),
        doc_id: ID(doc_id.to_string()),
        contributor_id: record.contributor.map(ID),
        contributor_name: record.contributor_name,
        contributor_email: record.contributor_email,
        last_modified: record
            .last_modified
            .unwrap_or_else(|| record.created_at.clone()),
        created_at: record.created_at,
        anchor: record.anchor,
        anchor_state: record.anchor_state.unwrap_or(AnchorState::Attached),
        replacement: record.replacement,
        status: record.status,
        applied_at: record.applied_at,
        applied_in_rev: record.applied_in_rev,
        accepted_by_id: record.accepted_by.map(ID),
        rejected_by_id: record.rejected_by.map(ID),
        rejection_reason: record.rejection_reason,
    })
}
