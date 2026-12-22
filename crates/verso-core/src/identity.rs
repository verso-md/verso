use crate::objects::{
    compute_agent_contributor_id, compute_contributor_id, normalize_agent_name, Contributor,
};
use anyhow::Context;
use http::{header::CONTENT_TYPE, HeaderMap};
use serde::{de::DeserializeOwned, Deserialize};

/// Identity fields of a REST write's JSON body. The web UI sends identity here
/// rather than in headers, because `fetch` can't send a header value outside
/// Latin-1 (e.g. the name `李雷`).
#[derive(Debug, Default, PartialEq, Eq, Deserialize)]
pub struct BodyIdentity {
    pub author_email: Option<String>,
    pub author_name: Option<String>,
    /// Name of the agent acting for that person, if any.
    pub author_agent: Option<String>,
}

impl BodyIdentity {
    /// Parse the optional body of a write that takes nothing but an identity
    /// (accepting a suggestion, resolving a comment). See [`optional_json`].
    pub fn from_optional_json(headers: &HeaderMap, body: &[u8]) -> Result<Self, serde_json::Error> {
        optional_json(headers, body)
    }
}

/// The optional JSON body of a request to reject a suggestion.
#[derive(Debug, Default, PartialEq, Eq, Deserialize)]
pub struct RejectBody {
    #[serde(flatten)]
    pub identity: BodyIdentity,
    pub reason: Option<String>,
}

impl RejectBody {
    /// Parse the body. See [`optional_json`].
    pub fn from_optional_json(headers: &HeaderMap, body: &[u8]) -> Result<Self, serde_json::Error> {
        optional_json(headers, body)
    }
}

/// Parse the body of a write that needs none.
///
/// These routes used to ignore their body, so an empty one, or one not
/// declared as JSON, still counts as absent. Malformed JSON is an error, so a
/// write isn't silently recorded as anonymous.
fn optional_json<T: DeserializeOwned + Default>(
    headers: &HeaderMap,
    body: &[u8],
) -> Result<T, serde_json::Error> {
    let is_json = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"));
    if !is_json || body.trim_ascii().is_empty() {
        return Ok(T::default());
    }
    Ok(serde_json::from_slice::<Option<T>>(body)?.unwrap_or_default())
}

/// The identity a REST write was sent with. Absent fields are `None`, never
/// blank, and `agent` is well-formed (spec §5.1.2).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RequestIdentity {
    pub email: Option<String>,
    pub name: Option<String>,
    pub agent: Option<String>,
}

/// Read the identity of a REST write: each field from its `X-Contributor-*`
/// header, else from the request body. Values are trimmed, and blank ones
/// count as absent. A malformed agent name is an error, rather than recording
/// the agent's work as the person's. So is an email with control characters: an
/// agent's ID hashes `email + "\n" + agent`, so an email holding a newline could
/// get the ID of someone's agent.
pub fn request_identity(
    headers: &HeaderMap,
    body: &BodyIdentity,
) -> anyhow::Result<RequestIdentity> {
    let get = |header, body: &Option<String>| {
        headers
            .get(header)
            .and_then(|v| non_blank(&decode_header(v.as_bytes())))
            .or_else(|| body.as_deref().and_then(non_blank))
    };
    let email = get("x-contributor-email", &body.author_email);
    if let Some(email) = email.as_ref().filter(|e| e.chars().any(char::is_control)) {
        anyhow::bail!("invalid email: it must not contain control characters: {email:?}");
    }
    Ok(RequestIdentity {
        email,
        name: get("x-contributor-name", &body.author_name),
        agent: get("x-contributor-agent", &body.author_agent)
            .map(|agent| normalize_agent_name(&agent))
            .transpose()
            .context("invalid agent name")?,
    })
}

/// Decode a header value as UTF-8 (what `curl` and most HTTP libraries send),
/// else as Latin-1 (what a browser's `fetch` sends).
fn decode_header(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => bytes.iter().map(|&b| char::from(b)).collect(),
    }
}

/// `s` trimmed, or `None` if nothing is left.
fn non_blank(s: &str) -> Option<String> {
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_string())
}

/// The contributor for the identity a request was sent with. Used by both the
/// CLI local server and the hosted server.
///
/// Display name precedence (highest to lowest): `display_name_override` >
/// `name` > email-as-fallback (when email present) or `"Anonymous"`.
///
/// Without an email the ID is the fixed `"anonymous"`, and the agent is
/// dropped: there is no person to tie it to.
pub fn resolve_contributor(
    identity: &RequestIdentity,
    display_name_override: Option<String>,
) -> Contributor {
    let name = display_name_override.or_else(|| identity.name.clone());
    match &identity.email {
        Some(email) => contributor_for(
            name.unwrap_or_else(|| email.clone()),
            email.clone(),
            identity.agent.clone(),
        ),
        None => Contributor {
            id: "anonymous".to_string(),
            name: name.unwrap_or_else(|| "Anonymous".to_string()),
            email: String::new(),
            agent: None,
        },
    }
}

/// The contributor for the person with `email`, or for `agent` acting for
/// them. `agent` must be well-formed (see [`normalize_agent_name`]).
pub fn contributor_for(name: String, email: String, agent: Option<String>) -> Contributor {
    let id = match &agent {
        Some(agent) => compute_agent_contributor_id(&email, agent),
        None => compute_contributor_id(&email),
    };
    Contributor {
        id,
        name,
        email,
        agent,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    fn headers(pairs: &[(&'static str, &[u8])]) -> HeaderMap {
        pairs
            .iter()
            .map(|(k, v)| {
                (
                    http::HeaderName::from_static(k),
                    HeaderValue::from_bytes(v).unwrap(),
                )
            })
            .collect()
    }

    #[test]
    fn header_names_decode_as_utf8_or_latin1() {
        for (bytes, expected) in [
            ("Alice".as_bytes(), "Alice"),
            ("José".as_bytes(), "José"),
            (b"Jos\xe9", "José"),
            ("李雷".as_bytes(), "李雷"),
        ] {
            let h = headers(&[("x-contributor-name", bytes)]);
            let identity = request_identity(&h, &BodyIdentity::default()).unwrap();
            assert_eq!(identity.name.as_deref(), Some(expected));
        }
    }

    fn body(email: Option<&str>, name: Option<&str>, agent: Option<&str>) -> BodyIdentity {
        BodyIdentity {
            author_email: email.map(str::to_string),
            author_name: name.map(str::to_string),
            author_agent: agent.map(str::to_string),
        }
    }

    #[test]
    fn headers_win_over_body_per_field() {
        let h = headers(&[
            ("x-contributor-email", b"h@x"),
            ("x-contributor-name", b" "),
            ("x-contributor-agent", b"claude"),
        ]);
        assert_eq!(
            // The malformed agent in the body is never used.
            request_identity(&h, &body(Some("b@x"), Some("李雷"), Some("a\nb"))).unwrap(),
            RequestIdentity {
                email: Some("h@x".into()),
                name: Some("李雷".into()),
                agent: Some("claude".into()),
            }
        );
    }

    #[test]
    fn body_identity_is_trimmed_and_blank_is_absent() {
        assert_eq!(
            request_identity(
                &HeaderMap::new(),
                &body(Some(" a@x "), Some("  "), Some(" \t"))
            )
            .unwrap(),
            RequestIdentity {
                email: Some("a@x".into()),
                ..Default::default()
            }
        );
    }

    #[test]
    fn agent_is_normalized_and_a_malformed_one_is_an_error() {
        let from_body = |agent| request_identity(&HeaderMap::new(), &body(None, None, Some(agent)));
        let from_header = |agent| {
            request_identity(
                &headers(&[("x-contributor-agent", agent)]),
                &body(None, None, Some("ok")),
            )
        };
        let jose = Some("Jos\u{e9}");
        assert_eq!(from_body(" Jose\u{301} ").unwrap().agent.as_deref(), jose);
        assert_eq!(from_header(b"Jos\xe9").unwrap().agent.as_deref(), jose);
        assert_eq!(from_header(b" ").unwrap().agent.as_deref(), Some("ok"));
        assert!(from_body("cla\nude").is_err());
        assert!(from_header(b"cla\tude").is_err());
    }

    #[test]
    fn email_with_control_characters_is_an_error() {
        // Otherwise this is the ID of Alice's agent claude.
        let email = "alice@example.com\nclaude";
        assert_eq!(
            compute_contributor_id(email),
            compute_agent_contributor_id("alice@example.com", "claude")
        );
        let bad = body(Some(email), None, None);
        assert!(request_identity(&HeaderMap::new(), &bad).is_err());
        // An email the header overrides is never used.
        let h = headers(&[("x-contributor-email", b"alice@example.com")]);
        assert!(request_identity(&h, &bad).is_ok());
        let h = headers(&[("x-contributor-email", b"a\tb@example.com")]);
        assert!(request_identity(&h, &BodyIdentity::default()).is_err());
    }

    #[test]
    fn optional_json_body() {
        let json = headers(&[("content-type", b"Application/JSON; charset=utf-8")]);
        let form = headers(&[("content-type", b"application/x-www-form-urlencoded")]);
        let body = r#"{"author_name":"李雷","author_email":"li@x"}"#.as_bytes();
        let parsed = BodyIdentity::from_optional_json(&json, body).unwrap();
        assert_eq!(parsed.author_name.as_deref(), Some("李雷"));
        assert_eq!(parsed.author_email.as_deref(), Some("li@x"));

        // What clients sent before these routes read a body.
        for (h, b) in [
            (&json, &b""[..]),
            (&json, &b"{}"[..]),
            (&json, &b"null"[..]),
            (&form, &b"junk"[..]),
            (&HeaderMap::new(), &b"junk"[..]),
        ] {
            assert_eq!(
                BodyIdentity::from_optional_json(h, b).unwrap(),
                BodyIdentity::default()
            );
        }
        assert!(BodyIdentity::from_optional_json(&json, b"{").is_err());

        let body = r#"{"author_name":"李雷","reason":"no"}"#.as_bytes();
        let parsed = RejectBody::from_optional_json(&json, body).unwrap();
        assert_eq!(parsed.identity.author_name.as_deref(), Some("李雷"));
        assert_eq!(parsed.identity.author_email, None);
        assert_eq!(parsed.reason.as_deref(), Some("no"));
        for b in [&b""[..], &b"{}"[..], &b"null"[..]] {
            assert_eq!(
                RejectBody::from_optional_json(&json, b).unwrap(),
                RejectBody::default()
            );
        }
        for b in [&b"{"[..], &br#"{"reason":5}"#[..]] {
            assert!(RejectBody::from_optional_json(&json, b).is_err());
        }
    }

    /// `resolve_contributor` as `(id, name, email, agent)`.
    fn resolve(
        email: Option<&str>,
        name: Option<&str>,
        agent: Option<&str>,
        display_name: Option<&str>,
    ) -> (String, String, String, Option<String>) {
        let identity = RequestIdentity {
            email: email.map(str::to_string),
            name: name.map(str::to_string),
            agent: agent.map(str::to_string),
        };
        let c = resolve_contributor(&identity, display_name.map(str::to_string));
        (c.id, c.name, c.email, c.agent)
    }

    #[test]
    fn email_determines_the_id() {
        let email = "alice@example.com";
        let id = compute_contributor_id(email);
        for (name, display_name, expected) in [
            (Some("Alice"), None, "Alice"),
            (None, None, email),
            (Some("Alice"), Some("Override"), "Override"),
        ] {
            assert_eq!(
                resolve(Some(email), name, None, display_name),
                (id.clone(), expected.into(), email.into(), None)
            );
        }
    }

    #[test]
    fn agent_has_its_own_id() {
        assert_eq!(
            resolve(
                Some("Alice@example.com"),
                Some("Alice"),
                Some("Claude"),
                None
            ),
            (
                "fa72eac7a672613c".into(),
                "Alice".into(),
                "Alice@example.com".into(),
                Some("Claude".into())
            )
        );
    }

    #[test]
    fn no_email_is_anonymous() {
        for (name, agent, display_name, expected) in [
            (None, None, None, "Anonymous"),
            (Some("Alice"), None, None, "Alice"),
            (None, None, Some("Custom"), "Custom"),
            (Some("Alice"), None, Some("Custom"), "Custom"),
            (Some("Alice"), Some("claude"), None, "Alice"),
        ] {
            assert_eq!(
                resolve(None, name, agent, display_name),
                ("anonymous".into(), expected.into(), String::new(), None)
            );
        }
    }
}
