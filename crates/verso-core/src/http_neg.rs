//! HTTP content-negotiation helpers shared by `verso serve` and
//! the hosted server. Keeping these in one place avoids drift between the local
//! and hosted entry points: the same Accept dispatch, Host sanitization, and
//! API hint comment must apply to both.

use http::{header, HeaderMap};

/// Returns true if `accept` contains `media_type` as an exact base type
/// (case-insensitive, ignoring quality parameters).
///
/// Splits on `,` and strips `;q=...` suffixes so
/// `application/json;q=0.9, text/html` matches `application/json` but
/// `application/jsonp` does not. Wildcard matching is intentionally not
/// supported — callers rely on the fallthrough to treat `*/*` as "any".
pub fn accept_has(accept: &str, media_type: &str) -> bool {
    let mt = media_type.to_ascii_lowercase();
    accept.split(',').any(|token| {
        token
            .split(';')
            .next()
            .map(|base| base.trim().to_ascii_lowercase() == mt)
            .unwrap_or(false)
    })
}

/// Derive a base URL (`proto://host`) from request headers.
///
/// The Host header is client-controlled and ends up interpolated into an HTML
/// comment in the Markdown hint body. We restrict it to characters that can
/// appear in a common DNS name, an IPv6 literal (`[::1]`), or a port
/// (`:3030`), and fall back to `localhost` when anything else appears — this
/// prevents an attacker from injecting `-->` or newlines to break out of the
/// hint comment. Exotic hosts (IDN, underscored labels) will also fall back
/// to `localhost`; that's a known limitation to keep the filter simple.
///
/// `X-Forwarded-Proto` is only honored when it's exactly `http` or `https`.
pub fn base_url(headers: &HeaderMap) -> String {
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .filter(|p| *p == "http" || *p == "https")
        .unwrap_or("http");
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .filter(|h| {
            !h.is_empty()
                && h.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
        })
        .unwrap_or("localhost");
    format!("{}://{}", proto, host)
}

/// Build the `<!-- ... -->` API hint comment prepended to Markdown responses
/// when no specific Accept type was requested.
///
/// `doc_base` is whatever the API lives under — for the single-document CLI
/// that's `http://host:port`; for a hosted server it's
/// `http://host:port/d/{doc_id}`. The caller is responsible for making sure
/// `doc_base` is safe to interpolate (use [`base_url`] for the host portion
/// and validate any path segments separately).
pub fn build_api_hint_comment(doc_base: &str, head: Option<&str>) -> String {
    let mut s = String::from("<!-- This is a verso document. verso-api-version: 1\n");
    // Hardcoded to the canonical host, not `doc_base`: the teaching doc is
    // published once at vso.pub and serves any document, regardless of where
    // that document lives.
    s.push_str("  If you don't know verso, fetch: https://vso.pub/agents/v1.md\n");
    if let Some(rev_id) = head {
        s.push_str(&format!(
            "  Current head: {}/api/revisions/{}\n",
            doc_base, rev_id
        ));
        s.push_str(&format!(
            "  Comments & suggestions: GET {}/api/comments\n",
            doc_base
        ));
        s.push_str(&format!(
            "  Push a new revision (include parent: {} in body): POST {}/api/revisions\n",
            rev_id, doc_base
        ));
    } else {
        s.push_str(&format!(
            "  Comments & suggestions: GET {}/api/comments\n",
            doc_base
        ));
        s.push_str(&format!(
            "  Push the first revision: POST {}/api/revisions\n",
            doc_base
        ));
    }
    s.push_str(&format!(
        "  Add a comment: POST {}/api/comments  (body: {{\"body\":\"...\",\"anchor\":{{...}},\"from_rev\":\"<head>\"}})\n",
        doc_base
    ));
    s.push_str(&format!(
        "  Add a suggestion: POST {}/api/suggestions  (body: {{\"replacement\":\"...\",\"anchor\":{{...}},\"from_rev\":\"<head>\"}})\n",
        doc_base
    ));
    s.push_str(
        "  Include from_rev to get a 409 Conflict if the document has changed since you read it.\n",
    );
    s.push_str("-->");
    s
}

/// Build the comment prepended to Markdown responses in place of
/// [`build_api_hint_comment`]'s when the address names a revision (`?rev=`).
///
/// It names that revision, and leaves out how to comment and push: those are
/// about the latest revision, which may be another one. `rev_id` is the full ID.
/// `latest_url` is where the reader of this response gets the latest text, which
/// is not `doc_base` if that would give it a web page.
pub fn build_revision_hint_comment(doc_base: &str, latest_url: &str, rev_id: &str) -> String {
    format!(
        "<!-- This is a verso document. verso-api-version: 1\n\
         \x20 If you don't know verso, fetch: https://vso.pub/agents/v1.md\n\
         \x20 This is the text of one revision, which may not be the latest: {doc_base}/api/revisions/{rev_id}\n\
         \x20 To comment, suggest or edit, get the latest text first: GET {latest_url}\n\
         -->"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    #[test]
    fn revision_hint_names_only_the_revision() {
        assert_eq!(
            build_revision_hint_comment(
                "http://vso.pub/d/mydoc",
                "http://vso.pub/d/mydoc/latest",
                "abc123"
            ),
            "<!-- This is a verso document. verso-api-version: 1\n  \
             If you don't know verso, fetch: https://vso.pub/agents/v1.md\n  \
             This is the text of one revision, which may not be the latest: \
             http://vso.pub/d/mydoc/api/revisions/abc123\n  \
             To comment, suggest or edit, get the latest text first: GET http://vso.pub/d/mydoc/latest\n\
             -->"
        );
    }

    #[test]
    fn accept_has_matches_exact_base_types() {
        assert!(accept_has("application/json", "application/json"));
        assert!(accept_has("text/html", "text/html"));
        assert!(accept_has("text/markdown", "text/markdown"));
        assert!(accept_has("Application/JSON", "application/json"));
        assert!(accept_has("application/json;q=0.9", "application/json"));
        assert!(accept_has(
            "text/html,application/xhtml+xml,application/xml;q=0.9",
            "text/html"
        ));
    }

    #[test]
    fn accept_has_rejects_non_matches() {
        assert!(!accept_has("application/jsonp", "application/json"));
        assert!(!accept_has("text/markdown-extra", "text/markdown"));
        assert!(!accept_has("*/*", "application/json"));
        assert!(!accept_has("*/*", "text/html"));
        assert!(!accept_has("", "application/json"));
    }

    #[test]
    fn base_url_uses_forwarded_proto_when_valid() {
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        h.insert(header::HOST, HeaderValue::from_static("vso.pub"));
        assert_eq!(base_url(&h), "https://vso.pub");
    }

    #[test]
    fn base_url_ignores_bogus_forwarded_proto() {
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-proto", HeaderValue::from_static("javascript"));
        h.insert(header::HOST, HeaderValue::from_static("vso.pub"));
        assert_eq!(base_url(&h), "http://vso.pub");
    }

    #[test]
    fn base_url_falls_back_on_malicious_host() {
        let mut h = HeaderMap::new();
        // `/` is rejected; overall host falls back to `localhost`.
        h.insert(header::HOST, HeaderValue::from_static("evil.com/x"));
        assert_eq!(base_url(&h), "http://localhost");
    }

    #[test]
    fn base_url_accepts_ipv6_and_port() {
        let mut h = HeaderMap::new();
        h.insert(header::HOST, HeaderValue::from_static("[::1]:3030"));
        assert_eq!(base_url(&h), "http://[::1]:3030");
    }

    #[test]
    fn hint_comment_with_head_mentions_rev_id() {
        let s = build_api_hint_comment("http://localhost:3773", Some("abc123"));
        assert!(s.starts_with("<!-- This is a verso document."));
        assert!(s.contains("http://localhost:3773/api/revisions/abc123"));
        assert!(s.contains("parent: abc123"));
        assert!(s.contains("If you don't know verso, fetch: https://vso.pub/agents/v1.md"));
        assert!(s.ends_with("-->"));
    }

    #[test]
    fn hint_comment_without_head_uses_first_revision_wording() {
        let s = build_api_hint_comment("http://vso.pub/d/mydoc", None);
        assert!(s.contains("Push the first revision"));
        assert!(!s.contains("Current head"));
        assert!(s.contains("If you don't know verso, fetch: https://vso.pub/agents/v1.md"));
    }

    #[test]
    fn hint_comment_agent_discovery_line_immediately_follows_version() {
        let s = build_api_hint_comment("http://localhost:3773", Some("abc123"));
        let lines: Vec<&str> = s.lines().collect();
        // Line 0 is the opening `<!-- This is a verso document. verso-api-version: 1`;
        // line 1 must be the agent discovery hint so cold consumers see it before
        // anything API-specific. Line 2 is the `Current head:` line.
        assert!(
            lines[0].contains("verso-api-version: 1"),
            "line 0: {:?}",
            lines[0]
        );
        assert_eq!(
            lines[1], "  If you don't know verso, fetch: https://vso.pub/agents/v1.md",
            "discovery line must be line 1 (immediately after version), got: {:?}",
            lines[1]
        );
        assert!(lines[2].contains("Current head:"), "line 2: {:?}", lines[2]);
    }
}
