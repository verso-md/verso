//! Who may talk to the local HTTP servers, `verso serve` and the daemon.
//!
//! Both listen on loopback only, but any web page the user visits can make
//! their browser send requests there. So both check where a request comes
//! from ([`check_source`]): `Host` must be this server (a rebound DNS name
//! isn't), and `Origin`, when there is one, must be too. Browsers count every
//! `localhost` port as one site for cookies, so the port has to match exactly.
//!
//! The daemon, and `verso serve --auth`, also need each request to carry the
//! server's token or a browser session ([`require_session`]). A browser gets
//! its session by opening `/auth?nonce=...`, which works once and sets a
//! cookie, so the token itself never appears in a URL.

use anyhow::{anyhow, Result};
use axum::{
    extract::{Query, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Json, Redirect, Response},
    routing::get,
    Router,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tower_http::cors::{AllowHeaders, AllowMethods, CorsLayer};
use verso_core::http_neg::accept_has;

/// How long a link from `verso open` stays valid. A browser follows it at
/// once; `--no-open` leaves the user to copy it.
pub(crate) const NONCE_LIFETIME: Duration = Duration::from_secs(5 * 60);

/// 256 random bits, in hex.
pub(crate) fn random_secret() -> Result<String> {
    let mut secret = [0u8; 32];
    rustls::crypto::ring::default_provider()
        .secure_random
        .fill(&mut secret)
        .map_err(|_| anyhow!("failed to generate a random secret"))?;
    Ok(hex::encode(secret))
}

/// Parse an `--allow-origin` value into the form browsers send in `Origin`.
pub(crate) fn parse_origin(value: &str) -> Result<String, String> {
    let url = reqwest::Url::parse(value)
        .map_err(|e| format!("{e}; expected e.g. http://localhost:5174"))?;
    let is_bare = url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none()
        && url.username().is_empty()
        && url.password().is_none();
    if !matches!(url.scheme(), "http" | "https") || !is_bare {
        return Err("expected a scheme, host and port only, e.g. http://localhost:5174".into());
    }
    Ok(url.origin().ascii_serialization())
}

/// Credentials for one server: its token, and the browser sessions made from it.
pub(crate) struct Sessions {
    token_digest: [u8; 32],
    cookie_name: String,
    cookie_value: String,
    /// Unused nonces, by digest, with when each expires (`None`: never).
    nonces: Mutex<HashMap<[u8; 32], Option<Instant>>>,
}

impl Sessions {
    pub(crate) fn new(token: &str, port: u16) -> Self {
        Sessions {
            token_digest: Sha256::digest(token).into(),
            // Browsers send a host's cookies to all its ports, so servers on
            // different ports need different names.
            cookie_name: format!("verso_session_{port}"),
            // Derived from the token, so sessions last as long as it does, and
            // hashed, because other servers on this host are sent the cookie:
            // it must not let them work out the token. They could still use the
            // cookie itself on the document routes; no cookie attribute
            // limits it to a port.
            cookie_value: hex::encode(Sha256::digest(format!("verso-session:{port}:{token}"))),
            nonces: Mutex::default(),
        }
    }

    /// A new single-use nonce for `/auth`.
    pub(crate) fn mint_nonce(&self, lifetime: Option<Duration>) -> Result<String> {
        let nonce = random_secret()?;
        let now = Instant::now();
        let mut nonces = self.nonces.lock().unwrap();
        nonces.retain(|_, expires| expires.is_none_or(|at| at > now));
        nonces.insert(Sha256::digest(&nonce).into(), lifetime.map(|l| now + l));
        Ok(nonce)
    }

    /// Use up `nonce`. Whether it was valid.
    fn redeem_nonce(&self, nonce: &str) -> bool {
        let digest: [u8; 32] = Sha256::digest(nonce).into();
        match self.nonces.lock().unwrap().remove(&digest) {
            Some(expires) => expires.is_none_or(|at| at > Instant::now()),
            None => false,
        }
    }

    /// Whether the request carries the token.
    pub(crate) fn has_token(&self, headers: &HeaderMap) -> bool {
        headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            // Comparing digests keeps the timing from revealing a matching prefix.
            .is_some_and(|given| <[u8; 32]>::from(Sha256::digest(given)) == self.token_digest)
    }

    /// Whether the request carries a browser session's cookie.
    fn has_cookie(&self, headers: &HeaderMap) -> bool {
        headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(';'))
            .filter_map(|pair| pair.trim().split_once('='))
            .any(|(name, value)| {
                name == self.cookie_name
                    && Sha256::digest(value) == Sha256::digest(&self.cookie_value)
            })
    }

    fn set_cookie(&self) -> String {
        format!(
            "{}={}; Path=/; HttpOnly; SameSite=Strict",
            self.cookie_name, self.cookie_value
        )
    }
}

/// Which server this is, for what it tells the user to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ServerKind {
    Serve,
    Daemon,
}

impl ServerKind {
    /// `kind` in `/health` and in 401 responses.
    pub(crate) fn name(self) -> &'static str {
        match self {
            ServerKind::Serve => "serve",
            ServerKind::Daemon => "daemon",
        }
    }

    /// How a browser gets a session, with commands in backquotes.
    fn sign_in_hint(self) -> &'static str {
        match self {
            ServerKind::Serve => {
                "Restart `verso serve --auth` in a terminal and open the link it prints."
            }
            ServerKind::Daemon => "Run `verso open` in a terminal to connect.",
        }
    }
}

/// The access rules of one server.
pub(crate) struct Guard {
    pub(crate) kind: ServerKind,
    /// The port the server is bound to.
    pub(crate) port: u16,
    /// Other origins allowed to make requests, from [`parse_origin`].
    pub(crate) allow_origins: Vec<String>,
    /// `None` lets requests in without credentials.
    pub(crate) sessions: Option<Arc<Sessions>>,
}

impl Guard {
    /// Whether `host` (`name[:port]`) is this server.
    fn is_own_host(&self, host: &str) -> bool {
        let (name, port) = split_host(host);
        (name.eq_ignore_ascii_case("localhost") || name == "127.0.0.1")
            && port == self.port.to_string()
    }

    /// Whether pages of `origin` may make requests to `hosts`, the names the
    /// request was made to. This server's `localhost` pages may not use
    /// `127.0.0.1`, or the other way around: `localhost` can also mean `::1`,
    /// where another program may be listening on the same port.
    fn is_allowed_origin(&self, origin: &str, hosts: &[&str]) -> bool {
        let is_same_origin = origin.strip_prefix("http://").is_some_and(|own| {
            self.is_own_host(own)
                && hosts
                    .iter()
                    .all(|h| split_host(h).0.eq_ignore_ascii_case(split_host(own).0))
        });
        is_same_origin || self.is_extra_origin(origin)
    }

    /// Whether `--allow-origin` names `origin`.
    fn is_extra_origin(&self, origin: &str) -> bool {
        self.allow_origins.iter().any(|o| o == origin)
    }

    /// Why to turn away a request made to another host name, or by another
    /// origin's pages. `None` if it may go on.
    fn foreign_source(&self, request: &Request) -> Option<&'static str> {
        let headers = request.headers();

        // A request line can name a host as well as the header; neither may be
        // another one.
        let hosts: Vec<&str> = headers
            .get_all(header::HOST)
            .iter()
            .map(|v| v.to_str().unwrap_or_default())
            .chain(request.uri().authority().map(|a| a.as_str()))
            .collect();
        if hosts.is_empty() || !hosts.iter().all(|h| self.is_own_host(h)) {
            return Some(
                "this server only answers requests to localhost or 127.0.0.1 on its own port; \
                 a proxy in front of it must set Host to match",
            );
        }

        let mut from_extra_origin = false;
        for origin in headers.get_all(header::ORIGIN) {
            let origin = origin.to_str().unwrap_or_default();
            if !self.is_allowed_origin(origin, &hosts) {
                return Some(
                    "requests from this origin are not allowed; \
                     for a development server, pass --allow-origin <origin>",
                );
            }
            from_extra_origin |= self.is_extra_origin(origin);
        }

        // Browsers send `Origin` with these requests anyway. This also covers
        // one that left it out.
        let changes_state = !matches!(
            *request.method(),
            Method::GET | Method::HEAD | Method::OPTIONS
        );
        if changes_state && is_cross_site(headers) && !from_extra_origin {
            return Some("cross-site requests can't make changes");
        }
        None
    }

    /// Lets pages of the `--allow-origin` origins read responses.
    fn cors_layer(&self) -> Option<CorsLayer> {
        let origins: Vec<HeaderValue> = self
            .allow_origins
            .iter()
            .filter_map(|o| o.parse().ok())
            .collect();
        (!origins.is_empty()).then(|| {
            CorsLayer::new()
                .allow_origin(origins)
                .allow_methods(AllowMethods::mirror_request())
                .allow_headers(AllowHeaders::mirror_request())
                .expose_headers([crate::serve::REVISION_HEADER])
        })
    }

    /// Another way for a browser opening a page without a cookie to try, if it
    /// may have one it didn't send. Neither can loop: the new request is no
    /// longer to `localhost`, or no longer cross-site.
    fn retry_navigation(&self, request: &Request) -> Option<Response> {
        let headers = request.headers();
        let path = request.uri().path_and_query()?.as_str();
        let is_navigation = request.method() == Method::GET
            && headers
                .get("sec-fetch-mode")
                .is_some_and(|v| v == "navigate");
        if !is_navigation || !is_local_path(path) {
            return None;
        }
        // Cookies belong to one host name, and `verso open` uses 127.0.0.1.
        let on_localhost = headers
            .get(header::HOST)
            .is_some_and(|v| v.as_bytes().to_ascii_lowercase().starts_with(b"localhost"));
        if self.kind == ServerKind::Daemon && on_localhost {
            let url = format!("http://127.0.0.1:{}{path}", self.port);
            let no_store = [(header::CACHE_CONTROL, "no-store")];
            return Some((no_store, Redirect::temporary(&url)).into_response());
        }
        // After a click on another site, browsers hold a `Strict` cookie back.
        if is_cross_site(headers) {
            let mut response = (StatusCode::UNAUTHORIZED, Html(RETRY_PAGE)).into_response();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            return Some(response);
        }
        None
    }

    fn unauthorized(&self, headers: &HeaderMap, problem: &str) -> Response {
        let hint = self.kind.sign_in_hint();
        let wants_html = headers
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|accept| accept_has(accept, "text/html"));
        let mut response = if wants_html {
            Html(sign_in_page(problem, hint)).into_response()
        } else {
            let scripts = match self.kind {
                ServerKind::Serve => {
                    "Scripts send the token it prints as `Authorization: Bearer <token>`."
                }
                ServerKind::Daemon => "Scripts send `Authorization: Bearer $(verso daemon token)`.",
            };
            Json(serde_json::json!({
                "error": format!("{problem} {hint} {scripts}"),
                "code": "UNAUTHORIZED",
                "kind": self.kind.name(),
            }))
            .into_response()
        };
        *response.status_mut() = StatusCode::UNAUTHORIZED;
        let headers = response.headers_mut();
        headers.insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        headers.insert(header::VARY, HeaderValue::from_static("Accept"));
        response
    }
}

/// Opens the page again from this origin, which sends the cookie. By way of
/// `/auth`, as only a script sees the `#fragment`, and going straight to the
/// current URL with one would not load anything.
const RETRY_PAGE: &str = r#"<!doctype html>
<html lang="en">
<meta charset="utf-8">
<title>verso</title>
<script>
  location.replace('/auth?next=' + encodeURIComponent(location.pathname + location.search + location.hash));
</script>
<noscript>verso needs JavaScript.</noscript>
</html>
"#;

/// What a browser without a session sees. Both arguments are fixed text.
fn sign_in_page(problem: &str, hint: &str) -> String {
    let hint: String = hint
        .split('`')
        .enumerate()
        .map(|(i, part)| match i % 2 {
            0 => part.to_string(),
            _ => format!("<code>{part}</code>"),
        })
        .collect();
    format!(
        r#"<!doctype html>
<html lang="en">
<meta charset="utf-8">
<meta name="viewport" content="width=device-width">
<title>verso</title>
<style>
  :root {{ color-scheme: light dark; }}
  body {{ font: 17px/1.6 Georgia, serif; max-width: 34em; margin: 20vh auto 0; padding: 0 24px;
         color: light-dark(#2c2825, #e4dfd6); background: light-dark(#f6f4f0, #1e1c1a); }}
  h1 {{ font-size: 1em; margin: 0; }}
  p {{ margin: .5em 0 0; }}
  code {{ font: .85em ui-monospace, monospace; }}
</style>
<h1>{problem}</h1>
<p>{hint}</p>
</html>
"#
    )
}

/// Put `guard` in front of every route of `router`, and add `/auth`.
pub(crate) fn protect(router: Router, guard: Guard) -> Router {
    let guard = Arc::new(guard);
    let auth = Router::new()
        .route("/auth", get(get_auth))
        .with_state(guard.clone());
    // The last layer added runs first.
    let mut router = router.merge(auth).layer(middleware::from_fn_with_state(
        guard.clone(),
        require_session,
    ));
    // Outside `require_session`, as a CORS preflight carries no credentials.
    if let Some(cors) = guard.cors_layer() {
        router = router.layer(cors);
    }
    router.layer(middleware::from_fn_with_state(guard, check_source))
}

/// `name[:port]` as name and port, which is 80 when left out.
fn split_host(host: &str) -> (&str, &str) {
    host.rsplit_once(':').unwrap_or((host, "80"))
}

/// Whether a browser says another site caused the request.
fn is_cross_site(headers: &HeaderMap) -> bool {
    headers
        .get("sec-fetch-site")
        .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"cross-site"))
}

fn forbidden(message: &str) -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(serde_json::json!({ "error": message, "code": "FORBIDDEN" })),
    )
        .into_response()
}

/// Reject requests made to another host name, or by another origin's pages, and
/// keep other sites from framing the responses.
async fn check_source(State(guard): State<Arc<Guard>>, request: Request, next: Next) -> Response {
    let mut response = match guard.foreign_source(&request) {
        Some(problem) => forbidden(problem),
        None => next.run(request).await,
    };
    // Another site could show a page in an invisible frame and have the user
    // click its buttons, whose requests come from this origin.
    let headers = response.headers_mut();
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    // Add to a policy the response already has, such as the sandbox on a
    // document's own files, rather than replace it.
    const FRAME_POLICY: &str = "frame-ancestors 'none'";
    let policy = headers
        .get(header::CONTENT_SECURITY_POLICY)
        .and_then(|own| own.to_str().ok())
        .and_then(|own| HeaderValue::from_str(&format!("{own}; {FRAME_POLICY}")).ok())
        .unwrap_or(HeaderValue::from_static(FRAME_POLICY));
    headers.insert(header::CONTENT_SECURITY_POLICY, policy);
    response
}

const NOT_CONNECTED: &str = "This browser isn't connected to verso.";

/// Require the token or a session, except on `GET /auth` and `GET /health`.
async fn require_session(
    State(guard): State<Arc<Guard>>,
    request: Request,
    next: Next,
) -> Response {
    let Some(sessions) = &guard.sessions else {
        return next.run(request).await;
    };
    let is_open =
        request.method() == Method::GET && matches!(request.uri().path(), "/auth" | "/health");
    let headers = request.headers();
    if is_open || sessions.has_token(headers) {
        return next.run(request).await;
    }
    if !sessions.has_cookie(headers) {
        return guard
            .retry_navigation(&request)
            .unwrap_or_else(|| guard.unauthorized(headers, NOT_CONNECTED));
    }
    // Browsers always send `Origin` when opening a WebSocket, and nothing
    // else has a reason to use a browser's cookie.
    let is_websocket = headers
        .get(header::UPGRADE)
        .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"websocket"));
    if is_websocket && !headers.contains_key(header::ORIGIN) {
        return forbidden("a WebSocket opened with a session cookie needs an Origin");
    }
    next.run(request).await
}

#[derive(Deserialize)]
struct AuthQuery {
    nonce: Option<String>,
    next: Option<String>,
}

/// Whether `next` is a path on this server. `//host` and `/\host` name another
/// one, and browsers drop control characters, which could hide either.
fn is_local_path(next: &str) -> bool {
    next.starts_with('/')
        && !next.starts_with("//")
        && !next.contains('\\')
        && next.bytes().all(|b| b.is_ascii_graphic())
}

/// `GET /auth?nonce=<nonce>&next=<path>`: exchange a nonce for a session
/// cookie and go to `next`. With a session already, no nonce is needed.
async fn get_auth(
    State(guard): State<Arc<Guard>>,
    Query(query): Query<AuthQuery>,
    headers: HeaderMap,
) -> Response {
    let next = query.next.as_deref().unwrap_or("/");
    // Checked first, so a mangled link doesn't use up its nonce.
    if !is_local_path(next) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "next must be a path on this server"})),
        )
            .into_response();
    }
    let mut response = (
        StatusCode::FOUND,
        [
            (header::LOCATION, next),
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
    )
        .into_response();
    if let Some(sessions) = &guard.sessions {
        let has_nonce = query.nonce.is_some();
        if query.nonce.is_some_and(|n| sessions.redeem_nonce(&n)) {
            let cookie = HeaderValue::from_str(&sessions.set_cookie()).expect("cookie is ASCII");
            response.headers_mut().insert(header::SET_COOKIE, cookie);
        } else if !sessions.has_cookie(&headers) {
            // With a session, opening a used link again just goes to the page.
            let problem = match has_nonce {
                true => "This link has expired or was already used.",
                false => NOT_CONNECTED,
            };
            return guard.unauthorized(&headers, problem);
        }
    }
    // After a click on another site, the browser would hold a `Strict` cookie
    // back from a redirect too. Going on from a page of this origin sends it.
    if is_cross_site(&headers) {
        *response.status_mut() = StatusCode::OK;
        let headers = response.headers_mut();
        headers.remove(header::LOCATION);
        let refresh = HeaderValue::from_str(&format!("0; url={next}")).expect("path is ASCII");
        headers.insert(header::REFRESH, refresh);
    }
    response
}

/// `router` behind the guard, as a server on `localhost:4900` without a token.
#[cfg(test)]
pub(crate) fn protect_for_test(router: Router) -> Router {
    protect(router, tests::guard(None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::routing::post;
    use tower::ServiceExt;

    const PORT: u16 = 4900;
    const TOKEN: &str = "secret";

    pub(super) fn guard(sessions: Option<Arc<Sessions>>) -> Guard {
        Guard {
            kind: ServerKind::Daemon,
            port: PORT,
            allow_origins: vec!["http://localhost:5174".into()],
            sessions,
        }
    }

    fn app(sessions: Option<Arc<Sessions>>) -> Router {
        let routes = Router::new()
            .route("/health", get(|| async { "ok" }))
            .route("/read", get(|| async { "ok" }))
            .route("/write", post(|| async { "ok" }))
            .fallback(|| async { "fallback" });
        protect(routes, guard(sessions))
    }

    /// Send a request with `Host: localhost:4900` unless `headers` has another.
    async fn send(app: &Router, method: &str, uri: &str, headers: &[(&str, &str)]) -> Response {
        let mut request = axum::http::Request::builder().method(method).uri(uri);
        if !headers.iter().any(|(k, _)| *k == "host") {
            request = request.header("host", "localhost:4900");
        }
        for (k, v) in headers {
            request = request.header(*k, *v);
        }
        let request = request.body(Body::empty()).unwrap();
        app.clone().oneshot(request).await.unwrap()
    }

    async fn status(app: &Router, method: &str, uri: &str, headers: &[(&str, &str)]) -> u16 {
        send(app, method, uri, headers).await.status().as_u16()
    }

    fn sessions() -> Arc<Sessions> {
        Arc::new(Sessions::new(TOKEN, PORT))
    }

    #[tokio::test]
    async fn test_host_must_be_this_server() {
        let app = app(None);
        for host in ["localhost:4900", "LOCALHOST:4900", "127.0.0.1:4900"] {
            assert_eq!(
                status(&app, "GET", "/read", &[("host", host)]).await,
                200,
                "{host}"
            );
        }
        for host in [
            "evil.example:4900",
            "localhost.evil.example:4900",
            "localhost:4901",
            "localhost",
            "localhost:04900",
            "",
        ] {
            for uri in ["/read", "/health", "/auth", "/elsewhere"] {
                let got = status(&app, "GET", uri, &[("host", host)]).await;
                assert_eq!(got, 403, "{host:?} {uri}");
            }
        }
        // No host at all, two of them, and one in the request line.
        let bare = axum::http::Request::get("/read")
            .body(Body::empty())
            .unwrap();
        assert_eq!(app.clone().oneshot(bare).await.unwrap().status(), 403);
        let two = [("host", "localhost:4900"), ("host", "evil.example")];
        assert_eq!(status(&app, "GET", "/read", &two).await, 403);
        assert_eq!(
            status(&app, "GET", "http://evil.example/read", &[]).await,
            403
        );
    }

    #[test]
    fn test_port_80_is_left_out_of_host() {
        let guard = Guard {
            port: 80,
            ..guard(None)
        };
        assert!(guard.is_own_host("localhost"));
        assert!(guard.is_allowed_origin("http://127.0.0.1", &["127.0.0.1:80"]));
    }

    #[tokio::test]
    async fn test_origin_must_match_exactly_when_present() {
        let app = app(None);
        let (name, ip) = ("localhost:4900", "127.0.0.1:4900");
        for (host, origin, expected) in [
            (name, "http://localhost:4900", 200),
            (ip, "http://127.0.0.1:4900", 200),
            ("LocalHost:4900", "http://localhost:4900", 200),
            // `localhost` may be another program's page, served from `::1`.
            (ip, "http://localhost:4900", 403),
            (name, "http://127.0.0.1:4900", 403),
            // From --allow-origin.
            (name, "http://localhost:5174", 200),
            (ip, "http://localhost:5174", 200),
        ] {
            for extra in [&[][..], &[("upgrade", "websocket")]] {
                let headers = [&[("host", host), ("origin", origin)], extra].concat();
                let got = status(&app, "GET", "/read", &headers).await;
                assert_eq!(got, expected, "{headers:?}");
            }
        }
        for origin in [
            "https://evil.example",
            "http://localhost:4901",
            "https://localhost:4900",
            "http://localhost",
            "null",
            "",
        ] {
            for (method, uri) in [("POST", "/write"), ("GET", "/read"), ("OPTIONS", "/write")] {
                let got = status(&app, method, uri, &[("origin", origin)]).await;
                assert_eq!(got, 403, "{origin:?} {method}");
            }
        }
        assert_eq!(
            status(&app, "POST", "/write", &[]).await,
            200,
            "curl sends none"
        );
    }

    #[tokio::test]
    async fn test_cross_site_requests_cannot_change_state() {
        let app = app(None);
        let cross = ("sec-fetch-site", "cross-site");
        assert_eq!(status(&app, "POST", "/write", &[cross]).await, 403);
        // Following a link here from another site is fine.
        assert_eq!(status(&app, "GET", "/read", &[cross]).await, 200);
        let same = ("sec-fetch-site", "same-origin");
        assert_eq!(status(&app, "POST", "/write", &[same]).await, 200);
        let extra = ("origin", "http://localhost:5174");
        assert_eq!(status(&app, "POST", "/write", &[cross, extra]).await, 200);
    }

    #[tokio::test]
    async fn test_only_extra_origins_get_cors_headers() {
        let app = app(Some(sessions()));
        let own = [("origin", "http://localhost:4900")];
        let response = send(&app, "GET", "/health", &own).await;
        assert!(!response
            .headers()
            .contains_key("access-control-allow-origin"));

        // A preflight carries no credentials.
        let extra = "http://localhost:5174";
        let preflight = [
            ("origin", extra),
            ("access-control-request-method", "POST"),
            ("access-control-request-headers", "authorization"),
        ];
        let response = send(&app, "OPTIONS", "/write", &preflight).await;
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["access-control-allow-origin"], extra);
        assert_eq!(
            response.headers()["access-control-allow-headers"],
            "authorization"
        );
        let request = [("origin", extra), ("authorization", "Bearer nope")];
        let response = send(&app, "GET", "/health", &request).await;
        assert_eq!(
            response.headers()["access-control-expose-headers"],
            "x-verso-revision"
        );
    }

    #[tokio::test]
    async fn test_everything_but_auth_and_health_needs_credentials() {
        let sessions = sessions();
        let app = app(Some(sessions.clone()));
        let cookie = format!("a=b; {}={}", sessions.cookie_name, sessions.cookie_value);
        for (method, uri) in [("GET", "/read"), ("POST", "/write"), ("GET", "/elsewhere")] {
            for bad in [
                &[][..],
                &[("authorization", "Bearer wrong")],
                &[("authorization", TOKEN)],
                &[("cookie", "verso_session_4900=wrong")],
                &[("cookie", "verso_session_4900=secret")],
            ] {
                assert_eq!(status(&app, method, uri, bad).await, 401, "{uri} {bad:?}");
            }
            for good in [("authorization", "Bearer secret"), ("cookie", &*cookie)] {
                assert_eq!(
                    status(&app, method, uri, &[good]).await,
                    200,
                    "{uri} {good:?}"
                );
            }
        }
        assert_eq!(status(&app, "GET", "/health", &[]).await, 200);
        assert_eq!(status(&app, "POST", "/health", &[]).await, 401);
        assert_eq!(status(&app, "GET", "/health/", &[]).await, 401);
        assert_eq!(status(&app, "GET", "/auth", &[]).await, 401, "no nonce");
    }

    #[tokio::test]
    async fn test_unauthorized_response_says_what_to_do() {
        let app = app(Some(sessions()));
        let body = |response: Response| async {
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 16).await;
            String::from_utf8(bytes.unwrap().to_vec()).unwrap()
        };
        let json = body(send(&app, "GET", "/read", &[]).await).await;
        let json: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            (&json["code"], &json["kind"]),
            (&"UNAUTHORIZED".into(), &"daemon".into())
        );
        let html = body(send(&app, "GET", "/read", &[("accept", "text/html")]).await).await;
        assert!(html.contains("<code>verso open</code>"), "{html}");
    }

    #[tokio::test]
    async fn test_cookie_websocket_needs_an_origin() {
        let sessions = sessions();
        let app = app(Some(sessions.clone()));
        let cookie = format!("{}={}", sessions.cookie_name, sessions.cookie_value);
        let upgrade = ("upgrade", "WebSocket");
        let cookie = ("cookie", &*cookie);
        let own = ("origin", "http://localhost:4900");
        assert_eq!(status(&app, "GET", "/read", &[upgrade, cookie]).await, 403);
        assert_eq!(
            status(&app, "GET", "/read", &[upgrade, cookie, own]).await,
            200
        );
        let token = ("authorization", "Bearer secret");
        assert_eq!(status(&app, "GET", "/read", &[upgrade, token]).await, 200);
        let evil = ("origin", "https://evil.example");
        assert_eq!(
            status(&app, "GET", "/read", &[upgrade, token, evil]).await,
            403
        );
    }

    #[tokio::test]
    async fn test_nonce_works_once_and_sets_the_cookie() {
        let sessions = sessions();
        let app = app(Some(sessions.clone()));
        let nonce = sessions.mint_nonce(Some(NONCE_LIFETIME)).unwrap();
        let uri = format!("/auth?nonce={nonce}&next=/d/abc?x=1");

        // Neither of these uses it up.
        assert_eq!(status(&app, "HEAD", &uri, &[]).await, 401);
        let away = format!("/auth?nonce={nonce}&next=//evil.example");
        assert_eq!(status(&app, "GET", &away, &[]).await, 400);

        let response = send(&app, "GET", &uri, &[]).await;
        assert_eq!(response.status(), 302);
        assert_eq!(response.headers()["location"], "/d/abc?x=1");
        let cookie = response.headers()["set-cookie"].to_str().unwrap();
        let (pair, attributes) = cookie.split_once("; ").unwrap();
        assert!(pair.starts_with("verso_session_4900="), "{cookie}");
        assert_eq!(attributes, "Path=/; HttpOnly; SameSite=Strict");
        assert!(!cookie.contains(TOKEN));

        assert_eq!(status(&app, "GET", &uri, &[]).await, 401, "already used");
        assert_eq!(status(&app, "GET", &uri, &[("cookie", pair)]).await, 302);
        assert_eq!(status(&app, "GET", "/read", &[("cookie", pair)]).await, 200);
    }

    #[tokio::test]
    async fn test_link_clicked_on_another_site_goes_on_from_this_one() {
        let sessions = sessions();
        let app = app(Some(sessions.clone()));
        let nonce = sessions.mint_nonce(None).unwrap();
        let uri = format!("/auth?nonce={nonce}&next=/home");
        let response = send(&app, "GET", &uri, &[("sec-fetch-site", "cross-site")]).await;
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["refresh"], "0; url=/home");
        assert!(response.headers().contains_key("set-cookie"));
        assert!(!response.headers().contains_key("location"));
    }

    #[tokio::test]
    async fn test_page_opened_from_another_site_is_opened_again_from_this_one() {
        let sessions = sessions();
        let app = app(Some(sessions.clone()));
        let host = ("host", "127.0.0.1:4900");
        let html = ("accept", "text/html");
        let navigate = ("sec-fetch-mode", "navigate");
        let cross = ("sec-fetch-site", "cross-site");
        let body = |response: Response| async {
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 16).await;
            String::from_utf8(bytes.unwrap().to_vec()).unwrap()
        };
        let response = send(&app, "GET", "/read", &[host, html, navigate, cross]).await;
        assert_eq!(response.status(), 401);
        assert!(body(response)
            .await
            .contains("location.replace('/auth?next='"));

        // Where that goes: the page with a session, the usual 401 without.
        let same = ("sec-fetch-site", "same-origin");
        let retry = "/auth?next=%2Fread%23comment-1";
        let cookie = format!("{}={}", sessions.cookie_name, sessions.cookie_value);
        let response = send(&app, "GET", retry, &[host, same, ("cookie", &cookie)]).await;
        assert_eq!(response.status(), 302);
        assert_eq!(response.headers()["location"], "/read#comment-1");
        let response = send(&app, "GET", retry, &[host, html, navigate, same]).await;
        assert_eq!(response.status(), 401);
        assert!(body(response).await.contains(NOT_CONNECTED));

        // Only for opening a page.
        let fetch = ("sec-fetch-mode", "no-cors");
        for (method, headers) in [
            ("GET", [host, html, fetch, cross]),
            ("GET", [host, html, navigate, same]),
            ("HEAD", [host, html, navigate, cross]),
        ] {
            let response = send(&app, method, "/read", &headers).await;
            assert_eq!(response.status(), 401);
            assert!(!body(response).await.contains("<script>"), "{headers:?}");
        }
    }

    #[tokio::test]
    async fn test_daemon_pages_on_localhost_move_to_the_host_with_the_cookie() {
        let sessions = sessions();
        let app = app(Some(sessions.clone()));
        let navigate = ("sec-fetch-mode", "navigate");
        let response = send(&app, "GET", "/d/abc?x=1", &[navigate]).await;
        assert_eq!(response.status(), 307);
        let url = "http://127.0.0.1:4900/d/abc?x=1";
        assert_eq!(response.headers()["location"], url);
        // Not API calls, and not a browser with a session on localhost.
        assert_eq!(status(&app, "GET", "/read", &[]).await, 401);
        let cookie = format!("{}={}", sessions.cookie_name, sessions.cookie_value);
        let signed_in = [navigate, ("cookie", &*cookie)];
        assert_eq!(status(&app, "GET", "/read", &signed_in).await, 200);

        // `verso serve --auth` signs browsers in on localhost.
        let serve = Guard {
            kind: ServerKind::Serve,
            ..guard(Some(sessions))
        };
        let app = protect(Router::new(), serve);
        assert_eq!(status(&app, "GET", "/", &[navigate]).await, 401);
    }

    #[tokio::test]
    async fn test_no_response_can_be_framed() {
        for app in [app(None), app(Some(sessions()))] {
            for (uri, host) in [
                ("/read", "localhost:4900"),
                ("/auth", "localhost:4900"),
                ("/elsewhere", "localhost:4900"),
                ("/read", "evil.example"),
            ] {
                let response = send(&app, "GET", uri, &[("host", host)]).await;
                let headers = response.headers();
                assert_eq!(headers["x-frame-options"], "DENY", "{uri}");
                assert_eq!(headers["content-security-policy"], "frame-ancestors 'none'");
            }
        }
    }

    #[test]
    fn test_nonces_expire() {
        let sessions = sessions();
        let expired = sessions.mint_nonce(Some(Duration::ZERO)).unwrap();
        assert!(!sessions.redeem_nonce(&expired));
        sessions.mint_nonce(Some(Duration::ZERO)).unwrap();
        let kept = sessions.mint_nonce(None).unwrap();
        assert_eq!(
            sessions.nonces.lock().unwrap().len(),
            1,
            "expired ones are dropped"
        );
        assert!(sessions.redeem_nonce(&kept));
    }

    #[test]
    fn test_next_stays_on_this_server() {
        for ok in ["/", "/home", "/d/abc?x=1#y"] {
            assert!(is_local_path(ok), "{ok}");
        }
        for bad in [
            "",
            "home",
            "//evil",
            "/\\evil",
            "/\t/evil",
            "https://evil",
            "/a b",
            "/é",
        ] {
            assert!(!is_local_path(bad), "{bad:?}");
        }
    }

    #[test]
    fn test_parse_origin() {
        assert_eq!(
            parse_origin("HTTP://LocalHost:5174/").unwrap(),
            "http://localhost:5174"
        );
        assert_eq!(
            parse_origin("https://a.example:443").unwrap(),
            "https://a.example"
        );
        for bad in [
            "*",
            "null",
            "localhost:5174",
            "file:///x",
            "http://a/path",
            "http://u@a",
        ] {
            assert!(parse_origin(bad).is_err(), "{bad}");
        }
    }
}
