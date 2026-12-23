//! Full-document saves made against a base revision that is no longer HEAD.
//!
//! A client (e.g. the web editor) saves the whole document, along with the
//! revision its content was loaded from (`base_rev`). When HEAD has moved
//! since then, committing the content on top of HEAD would silently revert
//! everything committed in between. Instead the save is recorded the way a
//! local commit followed by `verso merge` would record it:
//!
//! 1. The client's content becomes revision **R** with parent `base_rev`.
//! 2. HEAD and R are three-way merged against their merge base (Section 11).
//! 3. Merge revision **M** with parents `[HEAD, R]` (sorted), contributor
//!    `verso-merge` and message `auto-merge` (Section 12.1) becomes HEAD.
//!
//! Merges are always clean (Section 11.1): overlapping hunks resolve
//! last-writer-wins (Section 8.3.5) and the discarded text stays readable in
//! its parent revision. Because M is built exactly as `verso merge` builds
//! it, its revision ID matches what `verso merge` produces from the same
//! inputs.

use crate::canon;
use crate::merge::{self, AutoResolveStats};
use crate::objects::{AssetEntry, Revision};

/// A revision together with its canonical content.
#[derive(Clone, Copy)]
pub struct RevisionContent<'a> {
    pub rev: &'a Revision,
    pub content: &'a str,
}

/// The client's side of a stale save.
pub struct ClientSave<'a> {
    /// Revision the client's content was loaded from; R's parent.
    pub base_rev: &'a str,
    /// Canonicalized client content.
    pub canonical: &'a str,
    pub content_hash: &'a str,
    /// Contributor ID of the client (R's contributor).
    pub contributor: &'a str,
    pub message: &'a str,
    /// R's `created_at`: the server's clock at save time.
    pub created_at: &'a str,
}

/// The two revisions a stale save produces.
pub struct SaveMerge {
    /// R: the client's content, parented on `base_rev`.
    pub client_rev: Revision,
    /// M: the merge of HEAD and R. The new HEAD.
    pub merge_rev: Revision,
    /// M's canonical content.
    pub merged_content: String,
    pub stats: AutoResolveStats,
}

/// What a save response reports about the merge, so the client can warn
/// when last-writer-wins discarded text (Section 8.3.5).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct MergeSummary {
    pub merged: bool,
    /// R's revision ID.
    pub client_rev: String,
    /// Number of overlapping hunks resolved last-writer-wins.
    pub lww: usize,
    /// Revision whose text LWW discarded, if any.
    pub lww_loser: Option<String>,
    /// Too many lines changed to combine the two sides, so LWW kept one
    /// side's whole document (Section 8.2.1). `lww` is then 1.
    pub whole_document: bool,
}

impl SaveMerge {
    pub fn summary(&self) -> MergeSummary {
        MergeSummary {
            merged: true,
            client_rev: self.client_rev.rev_id.clone(),
            lww: self.stats.lww,
            lww_loser: self.stats.lww_loser.clone(),
            whole_document: self.stats.whole_document,
        }
    }
}

/// Build R and M for a save whose `base_rev` is not HEAD.
///
/// `merge_base` is the merge base of HEAD and `client.base_rev` (see
/// [`crate::graph::merge_base_with`]); when `base_rev` is an ancestor of HEAD
/// that is `base_rev` itself. `auto_resolve` and `assets_dirs` must match what
/// `verso merge` would use for the document (`merge.auto_resolve` and the
/// configured `assets_dirs`) for M's ID to match.
///
/// R carries the assets of `base_rev` (`base_assets`) that its text still
/// references; the servers can't receive new asset blobs with a text save.
/// Pure: nothing is stored; the caller persists both revisions and their
/// content.
pub fn merge_save(
    merge_base: RevisionContent<'_>,
    head: RevisionContent<'_>,
    client: &ClientSave<'_>,
    base_assets: &[AssetEntry],
    auto_resolve: bool,
    assets_dirs: &[String],
) -> SaveMerge {
    let client_parents = vec![client.base_rev.to_string()];
    let client_assets = referenced_assets(client.canonical, base_assets, assets_dirs);
    let client_rev = Revision {
        rev_id: Revision::compute_id(
            &client_parents,
            client.contributor,
            Some(client.message),
            client.content_hash,
            &client_assets,
        ),
        parents: client_parents,
        contributor: client.contributor.to_string(),
        message: Some(client.message.to_string()),
        content_hash: client.content_hash.to_string(),
        assets: client_assets,
        created_at: client.created_at.to_string(),
        session: None,
    };

    let (merged, stats) = merge::three_way_merge_with_auto_resolve(
        merge_base.content,
        head.content,
        client.canonical,
        &head.rev.rev_id,
        &client_rev.rev_id,
        &head.rev.created_at,
        &client_rev.created_at,
        auto_resolve,
    );
    let merged_content = canon::canonicalize(&merged);
    let content_hash = canon::content_hash(&merged_content);

    let mut parents = vec![head.rev.rev_id.clone(), client_rev.rev_id.clone()];
    parents.sort();

    let (assets, _) = merge::merge_revision_assets(
        &merged_content,
        &merge_base.rev.assets,
        &head.rev.assets,
        &client_rev.assets,
        &head.rev.rev_id,
        &client_rev.rev_id,
        &head.rev.created_at,
        &client_rev.created_at,
        assets_dirs,
    );

    // Per spec Section 12.1: contributor and message are fixed for determinism.
    let merge_rev = Revision {
        rev_id: Revision::compute_id(
            &parents,
            "verso-merge",
            Some("auto-merge"),
            &content_hash,
            &assets,
        ),
        parents,
        contributor: "verso-merge".to_string(),
        message: Some("auto-merge".to_string()),
        content_hash,
        assets,
        created_at: merge::merge_timestamp(&[&head.rev.created_at, &client_rev.created_at]),
        session: None,
    };

    SaveMerge {
        client_rev,
        merge_rev,
        merged_content,
        stats,
    }
}

/// The entries of `assets` whose paths `canonical` references (Section 23.3).
fn referenced_assets(
    canonical: &str,
    assets: &[AssetEntry],
    assets_dirs: &[String],
) -> Vec<AssetEntry> {
    let refs = merge::referenced_asset_paths(canonical, assets, assets_dirs);
    assets
        .iter()
        .filter(|a| refs.contains(&a.path))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rev(parents: &[&str], contributor: &str, content: &str, created_at: &str) -> Revision {
        let parents: Vec<String> = parents.iter().map(|p| p.to_string()).collect();
        let hash = canon::content_hash(content);
        Revision {
            rev_id: Revision::compute_id(&parents, contributor, Some("edit"), &hash, &[]),
            parents,
            contributor: contributor.to_string(),
            message: Some("edit".to_string()),
            content_hash: hash,
            assets: vec![],
            created_at: created_at.to_string(),
            session: None,
        }
    }

    fn client<'a>(base: &'a str, canonical: &'a str, hash: &'a str) -> ClientSave<'a> {
        ClientSave {
            base_rev: base,
            canonical,
            content_hash: hash,
            contributor: "client",
            message: "edit",
            created_at: "2026-01-03T00:00:00.000Z",
        }
    }

    #[test]
    fn disjoint_edits_both_land() {
        let base_c = canon::canonicalize("# T\n\nalpha\n\nbeta\n\ngamma\n");
        let base = rev(&[], "a", &base_c, "2026-01-01T00:00:00.000Z");
        let head_c = canon::canonicalize("# T\n\nALPHA\n\nbeta\n\ngamma\n");
        let head = rev(&[&base.rev_id], "a", &head_c, "2026-01-02T00:00:00.000Z");
        let client_c = canon::canonicalize("# T\n\nalpha\n\nbeta\n\nGAMMA\n");
        let client_hash = canon::content_hash(&client_c);

        let out = merge_save(
            RevisionContent {
                rev: &base,
                content: &base_c,
            },
            RevisionContent {
                rev: &head,
                content: &head_c,
            },
            &client(&base.rev_id, &client_c, &client_hash),
            &[],
            true,
            &[],
        );

        assert_eq!(out.merged_content, "# T\n\nALPHA\n\nbeta\n\nGAMMA\n");
        assert_eq!(out.stats.lww, 0);
        assert_eq!(out.stats.lww_loser, None);
        assert_eq!(out.client_rev.parents, vec![base.rev_id.clone()]);
        assert_eq!(out.client_rev.contributor, "client");
        let mut parents = vec![head.rev_id.clone(), out.client_rev.rev_id.clone()];
        parents.sort();
        assert_eq!(out.merge_rev.parents, parents);
        assert_eq!(out.merge_rev.contributor, "verso-merge");
        assert_eq!(out.merge_rev.message.as_deref(), Some("auto-merge"));
        assert_eq!(out.merge_rev.created_at, "2026-01-03T00:00:00.001Z");
        assert_eq!(
            out.merge_rev.content_hash,
            canon::content_hash(&out.merged_content)
        );
        assert_eq!(
            out.merge_rev.rev_id,
            Revision::compute_id(
                &out.merge_rev.parents,
                "verso-merge",
                Some("auto-merge"),
                &out.merge_rev.content_hash,
                &[],
            )
        );
    }

    #[test]
    fn overlapping_edit_resolves_lww_to_later_client() {
        let base_c = canon::canonicalize("one\n\ntwo\n\nthree\n");
        let base = rev(&[], "a", &base_c, "2026-01-01T00:00:00.000Z");
        let head_c = canon::canonicalize("one\n\nhead version\n\nthree\n");
        let head = rev(&[&base.rev_id], "a", &head_c, "2026-01-02T00:00:00.000Z");
        let client_c = canon::canonicalize("one\n\nclient version\n\nthree\n");
        let client_hash = canon::content_hash(&client_c);

        let out = merge_save(
            RevisionContent {
                rev: &base,
                content: &base_c,
            },
            RevisionContent {
                rev: &head,
                content: &head_c,
            },
            &client(&base.rev_id, &client_c, &client_hash),
            &[],
            true,
            &[],
        );

        assert_eq!(out.merged_content, client_c);
        assert_eq!(out.stats.lww, 1);
        assert_eq!(out.stats.lww_loser.as_deref(), Some(head.rev_id.as_str()));
    }

    #[test]
    fn save_over_the_edit_distance_cap_reports_the_whole_document() {
        let base_c = canon::canonicalize("one\n\ntwo\n");
        let base = rev(&[], "a", &base_c, "2026-01-01T00:00:00.000Z");
        let head_c = canon::canonicalize("ONE\n\ntwo\n");
        let head = rev(&[&base.rev_id], "a", &head_c, "2026-01-02T00:00:00.000Z");
        let added: String = (0..=merge::MAX_LINE_EDIT_DISTANCE)
            .map(|i| format!("- item {i}\n"))
            .collect();
        let client_c = canon::canonicalize(&format!("one\n\ntwo\n\n{added}"));
        let client_hash = canon::content_hash(&client_c);

        let out = merge_save(
            RevisionContent {
                rev: &base,
                content: &base_c,
            },
            RevisionContent {
                rev: &head,
                content: &head_c,
            },
            &client(&base.rev_id, &client_c, &client_hash),
            &[],
            true,
            &[],
        );

        assert!(out.merged_content == client_c);
        let summary = out.summary();
        assert!(summary.whole_document);
        assert_eq!(summary.lww, 1);
        assert_eq!(summary.lww_loser.as_deref(), Some(head.rev_id.as_str()));
    }

    #[test]
    fn overlapping_edit_head_wins_when_its_clock_is_later() {
        let base_c = canon::canonicalize("one\n\ntwo\n\nthree\n");
        let base = rev(&[], "a", &base_c, "2026-01-01T00:00:00.000Z");
        let head_c = canon::canonicalize("one\n\nhead version\n\nthree\n");
        // HEAD's created_at is after the client's (e.g. a skewed pusher clock).
        let head = rev(&[&base.rev_id], "a", &head_c, "2026-02-01T00:00:00.000Z");
        let client_c = canon::canonicalize("one\n\nclient version\n\nthree\n");
        let client_hash = canon::content_hash(&client_c);

        let out = merge_save(
            RevisionContent {
                rev: &base,
                content: &base_c,
            },
            RevisionContent {
                rev: &head,
                content: &head_c,
            },
            &client(&base.rev_id, &client_c, &client_hash),
            &[],
            true,
            &[],
        );

        assert_eq!(out.merged_content, head_c);
        assert_eq!(out.stats.lww, 1);
        assert_eq!(
            out.stats.lww_loser.as_deref(),
            Some(out.client_rev.rev_id.as_str())
        );
        assert_eq!(out.merge_rev.created_at, "2026-02-01T00:00:00.001Z");
    }

    #[test]
    fn client_rev_keeps_referenced_base_assets() {
        let asset = |path: &str| AssetEntry {
            path: path.to_string(),
            hash: "a".repeat(64),
            size: 3,
        };
        let base_c = canon::canonicalize("![a](assets/a.png)\n\n![b](assets/b.png)\n");
        let mut base = rev(&[], "a", &base_c, "2026-01-01T00:00:00.000Z");
        base.assets = vec![asset("assets/a.png"), asset("assets/b.png")];
        let head_c = canon::canonicalize("![a](assets/a.png)\n\n![b](assets/b.png)\n\nmore\n");
        let mut head = rev(&[&base.rev_id], "a", &head_c, "2026-01-02T00:00:00.000Z");
        head.assets = base.assets.clone();
        // The client removed the reference to b.png.
        let client_c = canon::canonicalize("![a](assets/a.png)\n");
        let client_hash = canon::content_hash(&client_c);

        let out = merge_save(
            RevisionContent {
                rev: &base,
                content: &base_c,
            },
            RevisionContent {
                rev: &head,
                content: &head_c,
            },
            &client(&base.rev_id, &client_c, &client_hash),
            &base.assets,
            true,
            &[],
        );

        assert_eq!(out.client_rev.assets, vec![asset("assets/a.png")]);
        assert_eq!(out.merged_content, "![a](assets/a.png)\n\nmore\n");
        assert_eq!(out.merge_rev.assets, vec![asset("assets/a.png")]);
    }
}
