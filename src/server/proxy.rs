//! The reverse proxy. It picks the deployment to send a request to from the
//! request's Host header.

use super::AppState;
use axum::{
    body::Body,
    extract::{ConnectInfo, Request, State},
    http::{header, HeaderMap, HeaderName, StatusCode},
    response::{Html, IntoResponse, Response},
    Router,
};
use std::{future::Future, net::SocketAddr, sync::Arc, time::Instant};

/// Headers that describe one connection and must not be passed along.
const HOP_BY_HOP: [&str; 9] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

fn is_hop(name: &HeaderName) -> bool {
    HOP_BY_HOP.contains(&name.as_str())
}

/// The protocol a request asks to switch to, if it asks: it must say so in
/// both the Connection and the Upgrade header.
fn wants_upgrade(headers: &HeaderMap) -> Option<axum::http::HeaderValue> {
    let asked = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|token| token.trim().eq_ignore_ascii_case("upgrade"));
    headers.get(header::UPGRADE).filter(|_| asked).cloned()
}

pub type Upstream =
    hyper_util::client::legacy::Client<hyper_util::client::legacy::connect::HttpConnector, Body>;

/// The client used to reach apps: plain HTTP/1.1 on loopback, with kept-alive
/// connections. Never goes through a proxy from the environment.
pub fn upstream_client() -> Upstream {
    let mut connector = hyper_util::client::legacy::connect::HttpConnector::new();
    connector.set_connect_timeout(Some(std::time::Duration::from_secs(5)));
    connector.set_nodelay(true);
    hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
        .pool_idle_timeout(std::time::Duration::from_secs(90))
        .build(connector)
}

/// Marks an answer made up here because no connection to the app could be
/// opened: nothing was sent, so the request can safely go elsewhere.
#[derive(Clone)]
struct NotReached;

/// Marks an answer made up here because the connection broke before the app
/// answered, as when it is killed. It may have acted on the request already,
/// so only one that changes nothing can go elsewhere.
#[derive(Clone)]
struct Lost;

/// Send an ordinary request to the app and pass its answer back.
async fn forward(
    st: &AppState,
    method: axum::http::Method,
    url: &str,
    headers: HeaderMap,
    length: Option<axum::http::HeaderValue>,
    body: Body,
    busy: super::sleep::Busy,
) -> Response {
    let bad_gateway = || {
        page(
            StatusCode::BAD_GATEWAY,
            "The app did not respond",
            "The service on this address is deployed but did not answer the request.",
        )
    };
    let Ok(mut request) = hyper::Request::builder().method(method).uri(url).body(body) else {
        return bad_gateway();
    };
    *request.headers_mut() = headers;
    // A known length is kept, so the app sees the same framing the client sent.
    if let Some(length) = length {
        request.headers_mut().insert(header::CONTENT_LENGTH, length);
    }
    // An app that never answers does not hold the request for ever.
    let idle = super::UPSTREAM_IDLE;
    match tokio::time::timeout(idle, st.upstream.request(request)).await {
        Ok(Ok(answer)) => {
            let (mut parts, body) = answer.into_parts();
            for name in HOP_BY_HOP {
                parts.headers.remove(name);
            }
            let mut body = IdleLimit::new(body, idle);
            // The service is not idle until the whole answer has been sent.
            body.held = Some(busy);
            Response::from_parts(parts, Body::new(body))
        }
        Ok(Err(e)) if e.is_connect() => {
            let mut answer = bad_gateway();
            answer.extensions_mut().insert(NotReached);
            answer
        }
        Ok(Err(_)) => {
            let mut answer = bad_gateway();
            answer.extensions_mut().insert(Lost);
            answer
        }
        // It is still working on it, as far as anyone knows.
        Err(_) => bad_gateway(),
    }
}

/// A response body that fails if the app sends nothing for `idle`. An app
/// that goes silent in the middle of a response would otherwise keep the
/// client's connection, and one of the proxy's connection slots, for ever.
struct IdleLimit<B> {
    inner: B,
    idle: std::time::Duration,
    deadline: std::pin::Pin<Box<tokio::time::Sleep>>,
    held: Option<super::sleep::Busy>,
}

impl<B> IdleLimit<B> {
    fn new(inner: B, idle: std::time::Duration) -> Self {
        IdleLimit {
            inner,
            idle,
            deadline: Box::pin(tokio::time::sleep(idle)),
            held: None,
        }
    }
}

impl<B> http_body::Body for IdleLimit<B>
where
    B: http_body::Body<Data = axum::body::Bytes> + Unpin,
    B::Error: Into<axum::BoxError>,
{
    type Data = axum::body::Bytes;
    type Error = axum::BoxError;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        use std::task::Poll;
        let this = &mut *self;
        match std::pin::Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(frame) => {
                // Something arrived: the wait starts again.
                let next = tokio::time::Instant::now() + this.idle;
                this.deadline.as_mut().reset(next);
                Poll::Ready(frame.map(|f| f.map_err(Into::into)))
            }
            Poll::Pending => match this.deadline.as_mut().poll(cx) {
                Poll::Ready(()) => {
                    Poll::Ready(Some(Err("the app stopped sending its response".into())))
                }
                Poll::Pending => Poll::Pending,
            },
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

fn page(status: StatusCode, title: &str, detail: &str) -> Response {
    let html = format!(
        "<!doctype html><meta charset=utf-8><title>{title}</title>\
         <body style=\"font:16px system-ui;margin:15vh auto;max-width:32rem;padding:0 1rem;color:#222\">\
         <h1 style=\"font-size:1.4rem\">{title}</h1><p>{detail}</p>\
         <p style=\"color:#777;font-size:.85rem\">freeway</p>"
    );
    (status, Html(html)).into_response()
}

/// The hostname from a Host header: lowercase, without a port.
pub fn host_only(raw: &str) -> String {
    let host = match raw.rfind(':') {
        Some(i) if !raw.ends_with(']') && raw[i + 1..].bytes().all(|b| b.is_ascii_digit()) => {
            &raw[..i]
        }
        _ => raw,
    };
    host.trim_end_matches('.').to_ascii_lowercase()
}

async fn handle(
    State((st, api)): State<(Arc<AppState>, Router)>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    req: Request,
) -> Response {
    let raw_host = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .or_else(|| req.uri().host())
        .unwrap_or("")
        .to_string();
    let host = host_only(&raw_host);
    // A certificate authority checking that this server answers for a name.
    if let Some(token) = req
        .uri()
        .path()
        .strip_prefix("/.well-known/acme-challenge/")
    {
        let answer = st.challenges.lock().unwrap().get(token).cloned();
        if let Some(answer) = answer {
            return (StatusCode::OK, answer).into_response();
        }
    }
    if st.cfg.api_domain.as_deref() == Some(host.as_str()) {
        return api_door(&st, api, peer, req, &host).await;
    }
    // A name that has a certificate is served over HTTPS only: a request that
    // came in the clear is sent there, before anything is forwarded.
    if !st.cfg.keep_http && !over_https(&st, peer, &req) {
        if let Some(secure) = st.secure_url(&host) {
            return to_https(&secure, &req);
        }
    }
    // Everything from here on is a request made of a service, and is counted.
    let started = Instant::now();
    // Found before answering as well as after: a service that could not be
    // woken has no address left by the time its 503 has been made.
    let before = st.tallies.read().unwrap().of_host(&host);
    let response = answer(&st, peer, req, &host, &raw_host).await;
    let took = started.elapsed();
    // Noted under the lock, so that storing the counts cannot split one.
    let tallies = st.tallies.read().unwrap();
    if let Some(tally) = tallies.of_host(&host).or(before) {
        tally.note(response.status(), took);
    }
    response
}

/// The answer to a request for `host`, from the app that serves it or made up
/// here when there is none to be had.
async fn answer(
    st: &Arc<AppState>,
    peer: SocketAddr,
    req: Request,
    host: &str,
    raw_host: &str,
) -> Response {
    let mut port = st.routes.read().unwrap().get(host).copied();
    if port.is_none() {
        // Asleep behind this address: start it, and send the request on once
        // it answers.
        let asleep = st.sleeping.read().unwrap().get(host).cloned();
        if let Some(dep_id) = asleep {
            let woken = super::sleep::wake(st, &dep_id).await;
            // Looked up again either way: a deployment that finished in the
            // meantime has replaced the sleeping one.
            port = st.routes.read().unwrap().get(host).copied();
            if let (None, Err(e)) = (port, woken) {
                return page(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "The app did not wake",
                    &format!("This service was asleep and could not be started again: {e}."),
                );
            }
        }
    }
    let Some(port) = port else {
        return page(
            StatusCode::NOT_FOUND,
            "Nothing is deployed here",
            "No running service answers on this address. If you just deployed, check that the deployment succeeded.",
        );
    };

    // Counted against sleeping when idle, for as long as it is being answered.
    let busy = st.activity.begin(port);
    // A service running as several copies: each takes a turn, and a copy
    // that is not accepting connections is passed over.
    let pool = st.pools.read().unwrap().get(&port).cloned();
    let port = match &pool {
        Some(pool) => first_open(pool).await,
        None => port,
    };

    let path = req
        .uri()
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or("/")
        .to_string();
    let url = format!("http://127.0.0.1:{port}{path}");
    let (mut parts, body) = req.into_parts();
    // A request to switch protocols (WebSocket is the usual one). The header
    // is hop-by-hop, so it is passed on here deliberately, and only then.
    let upgrade = wants_upgrade(&parts.headers);
    let client_side = upgrade
        .as_ref()
        .and_then(|_| parts.extensions.remove::<hyper::upgrade::OnUpgrade>());

    let mut headers = HeaderMap::new();
    for (name, value) in &parts.headers {
        if !is_hop(name) && name != header::CONTENT_LENGTH {
            headers.append(name.clone(), value.clone());
        }
    }
    // What a client says about where it came from is believed only when the
    // connection is from a proxy the operator listed. Anyone else could claim
    // any address, and apps use this header for rate limits and audit logs.
    let trusted = st.cfg.trusted_proxies.contains(&peer.ip());
    let claimed = |name: &str| {
        parts
            .headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .filter(|_| trusted)
    };
    let forwarded_for = match claimed("x-forwarded-for") {
        Some(prev) => format!("{prev}, {}", peer.ip()),
        None => peer.ip().to_string(),
    };
    let secure = parts.extensions.get::<super::listen::Secure>().is_some();
    let proto = match claimed("x-forwarded-proto") {
        _ if secure => "https",
        Some(p) if p.eq_ignore_ascii_case("https") => "https",
        _ => "http",
    };
    for (name, value) in [
        ("x-forwarded-for", forwarded_for.as_str()),
        ("x-forwarded-host", raw_host),
        ("x-forwarded-proto", proto),
    ] {
        if let Ok(v) = value.parse() {
            headers.insert(name, v);
        }
    }

    let length = parts.headers.get(header::CONTENT_LENGTH).cloned();
    let has_body = match length
        .as_ref()
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
    {
        Some(n) => n > 0,
        None => parts.headers.contains_key(header::TRANSFER_ENCODING),
    };
    if upgrade.is_none() {
        // A request without a body can be sent again to another copy, once, if
        // the one chosen turns out to be gone; or if it goes while answering,
        // where the request only reads.
        let reads = parts.method.is_safe();
        let again = (pool.is_some() && !has_body)
            .then(|| (parts.method.clone(), headers.clone(), length.clone()));
        let answer = forward(
            st,
            parts.method,
            &url,
            headers,
            length,
            if has_body { body } else { Body::empty() },
            st.activity.begin(port),
        )
        .await;
        let Some(pool) = &pool else {
            return answer;
        };
        let lost = answer.extensions().get::<Lost>().is_some();
        if !lost && answer.extensions().get::<NotReached>().is_none() {
            return answer;
        }
        // It is asked whether it is there before its next turn.
        pool.note(port, false);
        if lost && !reads {
            return answer;
        }
        let Some((method, headers, length)) = again else {
            return answer;
        };
        let other = first_open(pool).await;
        if other == port {
            return answer;
        }
        let url = format!("http://127.0.0.1:{other}{path}");
        let busy = st.activity.begin(other);
        return forward(st, method, &url, headers, length, Body::empty(), busy).await;
    }
    let mut out = st.http.request(parts.method, url).headers(headers);
    if let Some(protocol) = &upgrade {
        out = out
            .header(header::CONNECTION, "upgrade")
            .header(header::UPGRADE, protocol);
    }
    if has_body {
        // The body is passed along as it arrives, never held in memory. A
        // known length is kept, so the app sees the same framing the client sent.
        if let Some(length) = length {
            out = out.header(header::CONTENT_LENGTH, length);
        }
        out = out.body(reqwest::Body::wrap_stream(body.into_data_stream()));
    }

    match out.send().await {
        Ok(upstream) if upstream.status() == StatusCode::SWITCHING_PROTOCOLS => {
            // The app agreed. Answer the client the same way, then carry bytes
            // in both directions until either side closes.
            let (Some(client_side), Some(protocol)) = (
                client_side,
                upstream.headers().get(header::UPGRADE).cloned(),
            ) else {
                return page(
                    StatusCode::BAD_GATEWAY,
                    "The app did not respond",
                    "The service tried to switch protocols on a request that did not ask for it.",
                );
            };
            let mut response = Response::builder()
                .status(StatusCode::SWITCHING_PROTOCOLS)
                .header(header::CONNECTION, "upgrade")
                .header(header::UPGRADE, protocol);
            for (name, value) in upstream.headers() {
                if !is_hop(name) {
                    response = response.header(name, value);
                }
            }
            tokio::spawn(async move {
                // An open connection keeps the service awake.
                let _busy = busy;
                if let (Ok(client), Ok(mut app)) = (client_side.await, upstream.upgrade().await) {
                    let mut client = hyper_util::rt::TokioIo::new(client);
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut app).await;
                }
            });
            response
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
        }
        Ok(upstream) => {
            let mut response = Response::builder().status(upstream.status());
            for (name, value) in upstream.headers() {
                if !is_hop(name) {
                    response = response.header(name, value);
                }
            }
            response
                .body(Body::from_stream(upstream.bytes_stream()))
                .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
        }
        Err(_) => page(
            StatusCode::BAD_GATEWAY,
            "The app did not respond",
            "The service on this address is deployed but did not answer the request.",
        ),
    }
}

/// `api` answers for the name the API is served at, if there is one.
pub fn router(st: Arc<AppState>, api: Router) -> Router {
    Router::new().fallback(handle).with_state((st, api))
}

/// The API and dashboard, asked for at their public name. Tokens are sent
/// with every request, so nothing is answered here in the clear.
async fn api_door(
    st: &AppState,
    api: Router,
    peer: SocketAddr,
    mut req: Request,
    host: &str,
) -> Response {
    let trusted = |ip: &std::net::IpAddr| st.cfg.trusted_proxies.contains(ip);
    if !over_https(st, peer, &req) {
        let opening = req.method() == axum::http::Method::GET
            && !req.headers().contains_key(header::AUTHORIZATION);
        return match st.secure_url(host).filter(|_| opening) {
            Some(secure) => to_https(&secure, &req),
            None => (
                StatusCode::FORBIDDEN,
                axum::Json(serde_json::json!({
                    "error": "this address is served over HTTPS only; if a token was sent here without it, replace that token"
                })),
            )
                .into_response(),
        };
    }
    // Failed logins are counted by address. Behind a proxy that is the last
    // address it did not add itself, or one client could lock out everyone.
    if trusted(&peer.ip()) {
        let client = req
            .headers()
            .get_all("x-forwarded-for")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .filter_map(|v| v.trim().parse::<std::net::IpAddr>().ok())
            .rfind(|ip| !trusted(ip));
        if let Some(ip) = client {
            req.extensions_mut()
                .insert(ConnectInfo(SocketAddr::new(ip, peer.port())));
        }
    }
    let mut answer = match tower::ServiceExt::oneshot(api, req).await {
        Ok(answer) => answer,
        Err(never) => match never {},
    };
    answer.headers_mut().insert(
        header::STRICT_TRANSPORT_SECURITY,
        axum::http::HeaderValue::from_static("max-age=31536000"),
    );
    answer
}

/// Whether the client's side of this request was encrypted, here or by a
/// proxy the operator listed.
fn over_https(st: &AppState, peer: SocketAddr, req: &Request) -> bool {
    req.extensions().get::<super::listen::Secure>().is_some()
        || st.cfg.trusted_proxies.contains(&peer.ip())
            && req
                .headers()
                .get("x-forwarded-proto")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|p| p.eq_ignore_ascii_case("https"))
}

fn to_https(secure: &str, req: &Request) -> Response {
    let path = req
        .uri()
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or("/");
    (
        StatusCode::PERMANENT_REDIRECT,
        [(header::LOCATION, format!("{secure}{path}"))],
    )
        .into_response()
}

/// The copy whose turn it is, or the next one that accepts a connection if
/// that one does not; the first of all when none does (the request then
/// fails as it would have). A copy that accepted one within the last
/// second is not asked again.
async fn first_open(pool: &crate::server::Pool) -> u16 {
    let ports = pool.in_turn();
    for &port in &ports {
        if pool.trusted(port) {
            return port;
        }
        let open = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            tokio::net::TcpStream::connect(("127.0.0.1", port)),
        )
        .await;
        let up = matches!(open, Ok(Ok(_)));
        pool.note(port, up);
        if up {
            return port;
        }
    }
    ports[0]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_api_is_answered_at_its_own_name_and_only_over_https() {
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::server::testing::config(dir.path());
        cfg.api_domain = Some("panel.example.com".into());
        cfg.trusted_proxies = vec!["10.0.0.1".parse().unwrap()];
        cfg.keep_http = true;
        let st = crate::server::testing::state_from(cfg);
        let token = crate::server::new_token();
        st.db
            .insert_token("t", &crate::server::hash_token(&token))
            .unwrap();
        let app = router(st.clone(), crate::server::api::router(st.clone()));
        let ask = |host: &str, peer: &str, secure: bool, headers: &[(&str, &str)]| {
            let mut req = Request::builder()
                .uri("/api/v1/projects")
                .header("host", host);
            for (name, value) in headers {
                req = req.header(*name, *value);
            }
            let mut req = req.body(Body::empty()).unwrap();
            let peer: SocketAddr = format!("{peer}:5000").parse().unwrap();
            req.extensions_mut().insert(ConnectInfo(peer));
            if secure {
                req.extensions_mut().insert(crate::server::listen::Secure);
            }
            let app = app.clone();
            async move { app.oneshot(req).await.unwrap() }
        };
        let bearer = format!("Bearer {token}");
        let auth = ("authorization", bearer.as_str());
        let panel = "panel.example.com";

        let good = ask("PANEL.example.com:443", "9.9.9.9", true, &[auth]).await;
        assert_eq!(good.status(), 200);
        assert!(good.headers().contains_key("strict-transport-security"));
        assert_eq!(ask(panel, "9.9.9.9", true, &[]).await.status(), 401);
        // In the clear a good token gets the same answer as none, also when
        // the client only says that it used HTTPS.
        for headers in [&[auth][..], &[], &[auth, ("x-forwarded-proto", "https")]] {
            assert_eq!(ask(panel, "9.9.9.9", false, headers).await.status(), 403);
        }
        // Any other name is an app's.
        assert_eq!(
            ask("example.com", "9.9.9.9", true, &[auth]).await.status(),
            404
        );

        // Behind a listed proxy, one client that keeps guessing is locked out
        // and the others are not. It cannot pass for another by saying so.
        let https = ("x-forwarded-proto", "https");
        for n in 0..25 {
            let claim = format!("7.7.7.{n}, 8.8.8.8");
            let wrong = [https, ("x-forwarded-for", claim.as_str())];
            ask(panel, "10.0.0.1", false, &wrong).await;
        }
        let from = |ip: &'static str| [https, auth, ("x-forwarded-for", ip)];
        let status = |ip: &'static str| {
            let headers = from(ip);
            let asked = ask(panel, "10.0.0.1", false, &headers);
            async move { asked.await.status() }
        };
        assert_eq!(status("8.8.8.8").await, 429);
        assert_eq!(status("6.6.6.6").await, 200);
    }
    use axum::{body::Bytes, http::Request, routing::any, Json};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    /// An app that reports what it received.
    async fn upstream() -> u16 {
        async fn echo(req: Request<Body>) -> Response {
            let (parts, body) = req.into_parts();
            let headers: serde_json::Map<String, Value> = parts
                .headers
                .iter()
                .map(|(k, v)| (k.to_string(), json!(v.to_str().unwrap_or(""))))
                .collect();
            let body: Bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
            let status = if parts.uri.path() == "/teapot" {
                StatusCode::IM_A_TEAPOT
            } else {
                StatusCode::OK
            };
            (
                status,
                [
                    ("x-app", "yes"),
                    ("keep-alive", "timeout=5"),
                    ("proxy-authenticate", "Basic"),
                ],
                Json(json!({
                    "method": parts.method.as_str(),
                    "uri": parts.uri.to_string(),
                    "headers": headers,
                    "body": String::from_utf8_lossy(&body),
                })),
            )
                .into_response()
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, Router::new().fallback(any(echo))).await });
        port
    }

    /// Send one request through the proxy as the client at 203.0.113.9.
    async fn through(st: &Arc<AppState>, req: Request<Body>) -> (StatusCode, HeaderMap, String) {
        let mut req = req;
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 9], 5555))));
        let res = router(st.clone(), Router::new())
            .oneshot(req)
            .await
            .unwrap();
        let (parts, body) = res.into_parts();
        let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        (
            parts.status,
            parts.headers,
            String::from_utf8_lossy(&body).into_owned(),
        )
    }

    async fn proxy_to_echo() -> (tempfile::TempDir, Arc<AppState>) {
        let dir = tempfile::tempdir().unwrap();
        let st = crate::server::testing::state(dir.path());
        let port = upstream().await;
        st.routes.write().unwrap().insert("app.test".into(), port);
        (dir, st)
    }

    /// An upstream that answers with its own name.
    async fn named(name: &'static str) -> (u16, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = Router::new().fallback(any(move || async move { name }));
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (port, task)
    }

    /// A measurement, not a check: what sharing requests between copies
    /// costs each request. Run with
    /// `cargo test --release --lib what_taking_turns_costs -- --ignored --nocapture`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore]
    async fn what_taking_turns_costs() {
        let dir = tempfile::tempdir().unwrap();
        let st = crate::server::testing::state(dir.path());
        let (a, _a) = named("a").await;
        let (b, _b) = named("b").await;
        st.routes.write().unwrap().insert("one.test".into(), a);
        st.routes.write().unwrap().insert("many.test".into(), b);
        st.pools
            .write()
            .unwrap()
            .insert(b, Arc::new(crate::server::Pool::new(vec![b, a])));
        let run = |host: &'static str, n: usize| {
            let st = st.clone();
            async move {
                let started = std::time::Instant::now();
                for _ in 0..n {
                    let req = Request::builder()
                        .uri("/")
                        .header("host", host)
                        .body(Body::empty())
                        .unwrap();
                    assert_eq!(through(&st, req).await.0, StatusCode::OK);
                }
                started.elapsed().as_secs_f64() * 1e6 / n as f64
            }
        };
        run("one.test", 500).await;
        run("many.test", 500).await;
        for round in 1..=3 {
            let one = run("one.test", 4000).await;
            let many = run("many.test", 4000).await;
            println!("round {round}: one copy {one:.0} us/request, two copies {many:.0} us/request, extra {:.0} us", many - one);
        }
    }

    #[tokio::test]
    async fn copies_of_a_service_take_turns_and_a_dead_one_is_passed_over() {
        let dir = tempfile::tempdir().unwrap();
        let st = crate::server::testing::state(dir.path());
        let (a, _a) = named("a").await;
        let (b, b_task) = named("b").await;
        st.routes.write().unwrap().insert("many.test".into(), a);
        st.pools
            .write()
            .unwrap()
            .insert(a, Arc::new(crate::server::Pool::new(vec![a, b])));
        let ask = || {
            let st = st.clone();
            async move {
                let req = Request::builder()
                    .uri("/")
                    .header("host", "many.test")
                    .body(Body::empty())
                    .unwrap();
                through(&st, req).await
            }
        };
        let mut seen = Vec::new();
        for _ in 0..6 {
            let (status, _, body) = ask().await;
            assert_eq!(status, StatusCode::OK);
            seen.push(body);
        }
        assert_eq!(seen, ["a", "b", "a", "b", "a", "b"]);

        // One copy goes away: every request is answered by the other.
        b_task.abort();
        let _ = b_task.await;
        for _ in 0..4 {
            let (status, _, body) = ask().await;
            assert_eq!((status, body.as_str()), (StatusCode::OK, "a"));
        }
        // A request with a body cannot be sent twice: the first one that meets
        // the dead copy fails, and that is what takes it out of the turns.
        let post = || {
            let st = st.clone();
            async move {
                let req = Request::builder()
                    .method("POST")
                    .uri("/")
                    .header("host", "many.test")
                    .header("content-length", "2")
                    .body(Body::from("hi"))
                    .unwrap();
                through(&st, req).await.0
            }
        };
        let pool = st.pools.read().unwrap()[&a].clone();
        pool.note(b, true);
        let mut failed = 0;
        for _ in 0..6 {
            if post().await != StatusCode::OK {
                failed += 1;
            }
        }
        assert!(failed <= 1, "{failed} requests with a body failed");
        assert!(!pool.trusted(b) && pool.trusted(a));
        // With none open the first is tried, and the request fails as usual.
        assert_eq!(first_open(&crate::server::Pool::new(vec![b])).await, b);
    }

    #[tokio::test]
    async fn a_copy_that_goes_while_answering_costs_no_request_that_only_reads() {
        let dir = tempfile::tempdir().unwrap();
        let st = crate::server::testing::state(dir.path());
        let (a, _a) = named("a").await;
        // Takes a request and is gone without a word, as one that is killed.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dying = listener.local_addr().unwrap().port();
        let got = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = got.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut head = [0; 1024];
                let n = tokio::io::AsyncReadExt::read(&mut stream, &mut head).await;
                if n.is_ok_and(|n| n > 0) {
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            }
        });
        st.routes.write().unwrap().insert("many.test".into(), a);
        let pool = |ports: Vec<u16>| {
            let pool = Arc::new(crate::server::Pool::new(ports));
            st.pools.write().unwrap().insert(a, pool.clone());
            pool
        };
        let ask = |method: &'static str| {
            let st = st.clone();
            async move {
                let req = Request::builder()
                    .method(method)
                    .uri("/")
                    .header("host", "many.test")
                    .body(Body::empty())
                    .unwrap();
                let (status, _, body) = through(&st, req).await;
                (status, body)
            }
        };
        let met = || got.load(std::sync::atomic::Ordering::SeqCst);

        let both = pool(vec![dying, a]);
        assert_eq!(ask("GET").await, (StatusCode::OK, "a".to_string()));
        assert_eq!(met(), 1, "the other copy was asked first");
        assert!(!both.trusted(dying), "it is looked at before its next turn");

        // One that may have changed something is not sent twice.
        pool(vec![dying, a]);
        assert_eq!(ask("POST").await.0, StatusCode::BAD_GATEWAY);
        assert_eq!(met(), 2);

        // With no other copy it fails, and is not tried over and over.
        pool(vec![dying]);
        assert_eq!(ask("GET").await.0, StatusCode::BAD_GATEWAY);
        assert_eq!(met(), 3);
    }

    #[tokio::test]
    async fn a_certificate_check_in_progress_is_answered_and_nothing_else_is() {
        let (_dir, st) = proxy_to_echo().await;
        st.challenges
            .lock()
            .unwrap()
            .insert("tok123".into(), "tok123.thumbprint".into());
        let ask = |host: &'static str, path: &'static str| {
            let st = st.clone();
            async move {
                through(
                    &st,
                    Request::get(path)
                        .header("host", host)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
            }
        };
        // Answered for any host name: the name being checked may not be routed yet.
        for host in ["app.test", "not-routed.example.com"] {
            let (status, _, body) = ask(host, "/.well-known/acme-challenge/tok123").await;
            assert_eq!(
                (status, body.as_str()),
                (StatusCode::OK, "tok123.thumbprint")
            );
        }
        // An unknown token goes to the app as any other request would.
        let (status, _, body) = ask("app.test", "/.well-known/acme-challenge/other").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("/.well-known/acme-challenge/other"), "{body}");
        let (status, _, _) = ask(
            "not-routed.example.com",
            "/.well-known/acme-challenge/other",
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _, _) = ask("not-routed.example.com", "/.well-known/acme-challenge/").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn plain_http_is_sent_to_https_for_a_name_with_a_certificate() {
        let (dir, st) = proxy_to_echo().await;
        st.routes.write().unwrap().insert("plain.test".into(), 1);
        let certs = dir.path().join("certs");
        std::fs::create_dir_all(&certs).unwrap();
        let made = rcgen::generate_simple_self_signed(vec!["app.test".to_string()]).unwrap();
        std::fs::write(certs.join("app.test.crt"), made.cert.pem()).unwrap();
        std::fs::write(certs.join("app.test.key"), made.signing_key.serialize_pem()).unwrap();
        let store = Arc::new(crate::server::tls::CertStore::new(&certs));
        st.tls.set((store, 8443)).unwrap();
        assert_eq!(st.public_url("app.test"), "https://app.test:8443");
        assert!(st.public_url("plain.test").starts_with("http://plain.test"));

        let get = |host: &'static str, path: &'static str| {
            Request::get(path)
                .header("host", host)
                .body(Body::empty())
                .unwrap()
        };
        // In the clear: sent on, path and query kept, and the app is not reached.
        let (status, headers, body) = through(&st, get("App.Test:8080", "/a/b?c=d")).await;
        assert_eq!(status, StatusCode::PERMANENT_REDIRECT);
        assert_eq!(headers["location"], "https://app.test:8443/a/b?c=d");
        assert!(body.is_empty());
        // A name without a certificate is served as before.
        let (status, _, _) = through(&st, get("other.test", "/")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // Over HTTPS: forwarded, and the app is told so.
        let mut secure = get("app.test", "/");
        secure
            .extensions_mut()
            .insert(crate::server::listen::Secure);
        let (status, _, body) = through(&st, secure).await;
        assert_eq!(status, StatusCode::OK);
        let seen: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(seen["headers"]["x-forwarded-proto"], "https");
        // The authority's check is still answered in the clear.
        st.challenges
            .lock()
            .unwrap()
            .insert("tok".into(), "tok.answer".into());
        let (status, _, body) =
            through(&st, get("app.test", "/.well-known/acme-challenge/tok")).await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "tok.answer"));
        // A proxy in front that already did the HTTPS is not sent in a loop;
        // anyone else claiming so is not believed.
        let mut claimed = get("app.test", "/");
        claimed
            .headers_mut()
            .insert("x-forwarded-proto", "https".parse().unwrap());
        assert_eq!(
            through(&st, claimed).await.0,
            StatusCode::PERMANENT_REDIRECT
        );
    }

    #[tokio::test]
    async fn a_trusted_proxy_or_the_keep_http_setting_stops_the_redirect() {
        let dir = tempfile::tempdir().unwrap();
        let certs = dir.path().join("certs");
        std::fs::create_dir_all(&certs).unwrap();
        let made = rcgen::generate_simple_self_signed(vec!["app.test".to_string()]).unwrap();
        std::fs::write(certs.join("app.test.crt"), made.cert.pem()).unwrap();
        std::fs::write(certs.join("app.test.key"), made.signing_key.serialize_pem()).unwrap();
        let port = upstream().await;
        for (trusted, keep, claims_https, want) in [
            (true, false, true, StatusCode::OK),
            (true, false, false, StatusCode::PERMANENT_REDIRECT),
            (false, true, false, StatusCode::OK),
        ] {
            let mut cfg = crate::server::testing::config(dir.path());
            cfg.keep_http = keep;
            if trusted {
                cfg.trusted_proxies = vec!["203.0.113.9".parse().unwrap()];
            }
            let st = crate::server::testing::state_from(cfg);
            st.routes.write().unwrap().insert("app.test".into(), port);
            let store = Arc::new(crate::server::tls::CertStore::new(&certs));
            st.tls.set((store, 443)).unwrap();
            assert_eq!(st.public_url("app.test"), "https://app.test");
            let mut req = Request::get("/")
                .header("host", "app.test")
                .body(Body::empty())
                .unwrap();
            if claims_https {
                req.headers_mut()
                    .insert("x-forwarded-proto", "https".parse().unwrap());
            }
            assert_eq!(
                through(&st, req).await.0,
                want,
                "{trusted} {keep} {claims_https}"
            );
        }
    }

    #[tokio::test]
    async fn unknown_hosts_get_a_404_page_and_go_nowhere() {
        let (_dir, st) = proxy_to_echo().await;
        for host in ["other.test", "", "127.0.0.1"] {
            let (status, _, body) = through(
                &st,
                Request::get("/")
                    .header("host", host)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{host}");
            assert!(body.contains("Nothing is deployed here"));
        }
        // No Host header at all.
        let (status, _, _) = through(&st, Request::get("/").body(Body::empty()).unwrap()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn forwards_the_request_and_describes_the_client() {
        let (_dir, st) = proxy_to_echo().await;
        let req = Request::get("/a/b?x=1&y=two")
            .header("host", "App.Test:8080")
            .header("accept", "text/plain")
            .header("x-forwarded-for", "198.51.100.7")
            .header("x-forwarded-proto", "https")
            .header("connection", "keep-alive")
            .header("upgrade", "websocket")
            .header("proxy-authorization", "Basic c2VjcmV0")
            .header("te", "trailers")
            .body(Body::empty())
            .unwrap();
        let (status, headers, body) = through(&st, req).await;
        assert_eq!(status, StatusCode::OK);
        let seen: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(seen["method"], "GET");
        assert_eq!(seen["uri"], "/a/b?x=1&y=two");
        let h = &seen["headers"];
        assert_eq!(
            h["host"], "App.Test:8080",
            "the app must see the host the client asked for"
        );
        assert_eq!(h["accept"], "text/plain");
        assert_eq!(
            h["x-forwarded-for"], "203.0.113.9",
            "a client cannot claim to be another address"
        );
        assert_eq!(h["x-forwarded-host"], "App.Test:8080");
        assert_eq!(
            h["x-forwarded-proto"], "http",
            "a client cannot claim the request came over https"
        );
        for hop in [
            "connection",
            "upgrade",
            "proxy-authorization",
            "te",
            "content-length",
            "transfer-encoding",
        ] {
            assert!(h.get(hop).is_none(), "{hop} must not be passed to the app");
        }
        // The response comes back, minus per-connection headers.
        assert_eq!(headers["x-app"], "yes");
        assert!(headers.get("keep-alive").is_none() && headers.get("proxy-authenticate").is_none());
    }

    #[tokio::test]
    async fn a_listed_proxy_is_believed_about_the_client() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::server::testing::config(dir.path());
        cfg.trusted_proxies = vec!["203.0.113.9".parse().unwrap()];
        let st = crate::server::testing::state_from(cfg);
        let port = upstream().await;
        st.routes.write().unwrap().insert("app.test".into(), port);
        let send = |proto: &'static str| {
            let st = st.clone();
            async move {
                let req = Request::get("/")
                    .header("host", "app.test")
                    .header("x-forwarded-for", "198.51.100.7")
                    .header("x-forwarded-proto", proto)
                    .body(Body::empty())
                    .unwrap();
                let seen: Value = serde_json::from_str(&through(&st, req).await.2).unwrap();
                seen["headers"].clone()
            }
        };
        let h = send("HTTPS").await;
        assert_eq!(h["x-forwarded-for"], "198.51.100.7, 203.0.113.9");
        assert_eq!(h["x-forwarded-proto"], "https");
        // Only the two real schemes are passed on.
        assert_eq!(send("gopher").await["x-forwarded-proto"], "http");
    }

    #[tokio::test]
    async fn a_response_that_goes_silent_is_cut_off() {
        use futures_util::StreamExt;
        let idle = std::time::Duration::from_millis(150);
        // Sends one piece, then nothing, and never ends.
        let silent =
            futures_util::stream::once(async { Ok::<_, std::io::Error>(Bytes::from("first")) })
                .chain(futures_util::stream::pending());
        let body = Body::new(IdleLimit::new(Body::from_stream(silent), idle));
        let started = std::time::Instant::now();
        let mut pieces = body.into_data_stream();
        assert_eq!(pieces.next().await.unwrap().unwrap(), "first");
        let end = tokio::time::timeout(std::time::Duration::from_secs(5), pieces.next())
            .await
            .expect("a silent response was held open");
        assert!(
            end.unwrap().is_err(),
            "the cut-off must be an error, not a clean end"
        );
        assert!(started.elapsed() >= idle);

        // A response that keeps sending, slower than the limit in total, is left alone.
        let steady = futures_util::stream::iter(0..4).then(|i| async move {
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            Ok::<_, std::io::Error>(Bytes::from(i.to_string()))
        });
        let whole = axum::body::to_bytes(
            Body::new(IdleLimit::new(Body::from_stream(Box::pin(steady)), idle)),
            64,
        )
        .await
        .unwrap();
        assert_eq!(whole, "0123");
    }

    #[test]
    fn an_upgrade_must_be_asked_for_in_both_headers() {
        let h = |pairs: &[(&'static str, &'static str)]| {
            let mut m = HeaderMap::new();
            for (k, v) in pairs {
                m.append(*k, v.parse().unwrap());
            }
            m
        };
        assert_eq!(
            wants_upgrade(&h(&[
                ("connection", "keep-alive, Upgrade"),
                ("upgrade", "websocket")
            ]))
            .unwrap(),
            "websocket"
        );
        assert!(wants_upgrade(&h(&[
            ("connection", "keep-alive"),
            ("upgrade", "websocket")
        ]))
        .is_none());
        assert!(wants_upgrade(&h(&[("connection", "upgrade")])).is_none());
        assert!(wants_upgrade(&h(&[("upgrade", "websocket")])).is_none());
        assert!(wants_upgrade(&h(&[])).is_none());
    }

    /// An app that accepts a protocol switch, reports the request head it
    /// saw, then sends back whatever it receives in upper case.
    async fn upgrading_app() -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut b = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        if s.read(&mut b).await.unwrap_or(0) == 0 {
                            return;
                        }
                        head.push(b[0]);
                    }
                    let _ = s
                        .write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: shout\r\nX-App: yes\r\n\r\n")
                        .await;
                    let _ = s.write_all(&head).await;
                    let mut buf = [0u8; 256];
                    while let Ok(n) = s.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let _ = s.write_all(&buf[..n].to_ascii_uppercase()).await;
                    }
                });
            }
        });
        port
    }

    /// Read from a socket until `marker` has been seen.
    async fn read_until(s: &mut tokio::net::TcpStream, marker: &str) -> String {
        use tokio::io::AsyncReadExt;
        let mut got = Vec::new();
        let mut buf = [0u8; 1024];
        while !String::from_utf8_lossy(&got).contains(marker) {
            let n = tokio::time::timeout(std::time::Duration::from_secs(5), s.read(&mut buf))
                .await
                .unwrap_or_else(|_| panic!("timed out; got {:?}", String::from_utf8_lossy(&got)))
                .unwrap();
            assert!(
                n > 0,
                "closed early; got {:?}",
                String::from_utf8_lossy(&got)
            );
            got.extend_from_slice(&buf[..n]);
        }
        String::from_utf8_lossy(&got).into_owned()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_protocol_switch_is_carried_in_both_directions() {
        use tokio::io::AsyncWriteExt;
        let dir = tempfile::tempdir().unwrap();
        let st = crate::server::testing::state(dir.path());
        let (app, plain) = (upgrading_app().await, upstream().await);
        st.routes.write().unwrap().insert("ws.test".into(), app);
        st.routes
            .write()
            .unwrap()
            .insert("plain.test".into(), plain);
        // Upgrades need a real connection, so the proxy listens for this test.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let limits = crate::server::listen::Limits {
            header_read: std::time::Duration::from_secs(5),
            max_connections: 16,
        };
        tokio::spawn(crate::server::listen::serve(
            listener,
            router(st, Router::new()),
            limits,
        ));

        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        s.write_all(b"GET /socket?room=1 HTTP/1.1\r\nHost: ws.test\r\nConnection: Upgrade\r\nUpgrade: shout\r\nSec-WebSocket-Key: abc\r\nX-Forwarded-For: 198.51.100.7\r\n\r\n")
            .await
            .unwrap();
        // The client gets the app's agreement, then what the app saw.
        let mut text = read_until(&mut s, "\r\n\r\nGET").await;
        while text.matches("\r\n\r\n").count() < 2 {
            text += &read_until(&mut s, "\n").await;
        }
        let (reply, seen) = text.split_once("\r\n\r\n").unwrap();
        let reply = reply.to_ascii_lowercase();
        assert!(reply.starts_with("http/1.1 101"), "{reply}");
        assert!(
            reply.contains("upgrade: shout") && reply.contains("connection: upgrade"),
            "{reply}"
        );
        assert!(reply.contains("x-app: yes"), "{reply}");
        let seen = seen.to_ascii_lowercase();
        assert!(seen.starts_with("get /socket?room=1 http/1.1"), "{seen}");
        assert!(
            seen.contains("upgrade: shout") && seen.contains("connection: upgrade"),
            "{seen}"
        );
        assert!(seen.contains("sec-websocket-key: abc"), "{seen}");
        assert!(seen.contains("x-forwarded-for: 127.0.0.1"), "{seen}");
        assert!(!seen.contains("198.51.100.7"), "{seen}");

        // Bytes flow both ways, more than once.
        s.write_all(b"hello").await.unwrap();
        assert!(read_until(&mut s, "HELLO").await.ends_with("HELLO"));
        s.write_all(b"again").await.unwrap();
        assert!(read_until(&mut s, "AGAIN").await.ends_with("AGAIN"));

        // An app that does not switch answers as usual.
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        s.write_all(b"GET /x HTTP/1.1\r\nHost: plain.test\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n")
            .await
            .unwrap();
        let text = read_until(&mut s, "\"uri\"").await;
        assert!(text.starts_with("HTTP/1.1 200"), "{text}");
    }

    #[tokio::test]
    async fn bodies_keep_their_framing_and_content() {
        let (_dir, st) = proxy_to_echo().await;
        // A body of known length arrives with that length, not re-chunked.
        let req = Request::post("/submit")
            .header("host", "app.test")
            .header("content-length", "11")
            .header("content-type", "text/plain")
            .body(Body::from("hello world"))
            .unwrap();
        let (status, _, body) = through(&st, req).await;
        let seen: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(seen["method"], "POST");
        assert_eq!(seen["body"], "hello world");
        assert_eq!(seen["headers"]["content-length"], "11");
        assert!(seen["headers"].get("transfer-encoding").is_none());
        assert_eq!(seen["headers"]["x-forwarded-for"], "203.0.113.9");

        // A body of unknown length is streamed.
        let chunks = futures_util::stream::iter(
            ["part one, ", "part two"].map(|c| Ok::<_, std::io::Error>(Bytes::from(c))),
        );
        let req = Request::put("/stream")
            .header("host", "app.test")
            .header("transfer-encoding", "chunked")
            .body(Body::from_stream(chunks))
            .unwrap();
        let seen: Value = serde_json::from_str(&through(&st, req).await.2).unwrap();
        assert_eq!(seen["body"], "part one, part two");
        assert_eq!(seen["headers"]["transfer-encoding"], "chunked");

        // A large body passes intact (it is never buffered whole by the proxy).
        let big = "x".repeat(3 * 1024 * 1024);
        let req = Request::post("/big")
            .header("host", "app.test")
            .header("content-length", big.len().to_string())
            .body(Body::from(big.clone()))
            .unwrap();
        let seen: Value = serde_json::from_str(&through(&st, req).await.2).unwrap();
        assert_eq!(seen["body"].as_str().unwrap().len(), big.len());

        // An explicit empty body sends none.
        let req = Request::post("/empty")
            .header("host", "app.test")
            .header("content-length", "0")
            .body(Body::empty())
            .unwrap();
        let seen: Value = serde_json::from_str(&through(&st, req).await.2).unwrap();
        assert_eq!(seen["body"], "");
    }

    #[tokio::test]
    async fn app_statuses_pass_through_and_a_dead_app_is_a_502() {
        let (_dir, st) = proxy_to_echo().await;
        let (status, _, _) = through(
            &st,
            Request::get("/teapot")
                .header("host", "app.test")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT);

        // A route whose app is gone.
        let (_held, dead) = crate::server::testing::silent_port();
        st.routes.write().unwrap().insert("dead.test".into(), dead);
        let (status, _, body) = through(
            &st,
            Request::get("/")
                .header("host", "dead.test")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert!(body.contains("did not respond"));
    }

    #[tokio::test]
    async fn a_request_to_a_sleeping_service_wakes_it_or_says_it_could_not() {
        use crate::server::testing;
        let dir = tempfile::tempdir().unwrap();
        let st = testing::state(dir.path());
        let ask = |host: &'static str| {
            let st = st.clone();
            async move {
                through(
                    &st,
                    Request::get("/")
                        .header("host", host)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
            }
        };
        // Asleep behind this address, but the deployment is gone.
        st.sleeping
            .write()
            .unwrap()
            .insert("nap.test".into(), "nosuchdep".into());
        let (status, _, body) = ask("nap.test").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(body.contains("did not wake"), "{body}");

        // Something else woke it while this request waited: it is sent on.
        let proj = st.db.create_project("shop").unwrap();
        let env = st.db.environment(&proj.id, "production").unwrap().unwrap();
        let svc = testing::service(&st, &proj.id, "web");
        let dep = st
            .db
            .create_deployment(&svc.id, &env.id, "upload", None)
            .unwrap();
        let app = upstream().await;
        st.db.set_port(&dep.id, app).unwrap();
        st.db.set_status(&dep.id, "active", None).unwrap();
        st.rebuild_routes();
        st.routes.write().unwrap().clear();
        st.sleeping
            .write()
            .unwrap()
            .insert("web.shop.localhost".into(), dep.id.clone());
        // The routes are read again after the wake; put them back as the
        // waker would have.
        let st2 = st.clone();
        let again = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            st2.rebuild_routes();
        });
        let lock = st.deploy_lock(&svc.id, &env.id);
        let held = lock.lock().await;
        let waiting = tokio::spawn(ask("web.shop.localhost"));
        again.await.unwrap();
        drop(held);
        let (status, headers, _) = waiting.await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers.get("x-app").unwrap(), "yes");
        // The request was counted, and is over.
        let idle = st.activity.idle_for(app, std::time::Instant::now());
        assert!(idle.is_some_and(|d| d < std::time::Duration::from_secs(5)));
    }

    /// A service of project `shop` whose deployment answers on `port`.
    fn deployed(st: &AppState, name: &str, port: u16, status: &str) -> (String, String) {
        let proj = match st.db.project("shop").unwrap() {
            Some(proj) => proj,
            None => st.db.create_project("shop").unwrap(),
        };
        let env = st.db.environment(&proj.id, "production").unwrap().unwrap();
        let svc = crate::server::testing::service(st, &proj.id, name);
        let dep = st
            .db
            .create_deployment(&svc.id, &env.id, "upload", None)
            .unwrap();
        st.db.set_port(&dep.id, port).unwrap();
        st.db.set_status(&dep.id, status, None).unwrap();
        st.rebuild_routes();
        (svc.id, env.id)
    }

    /// Requests, 4xx and 5xx counted for a service and not yet stored.
    fn counted(st: &AppState, of: &(String, String)) -> (u64, u64, u64) {
        let tally = st.tallies.read().unwrap().of_service(&of.0, &of.1);
        tally.and_then(|t| t.peek(0)).map_or((0, 0, 0), |p| {
            (p.requests, p.client_errors, p.server_errors)
        })
    }

    fn get(host: &str, path: &str) -> Request<Body> {
        Request::get(path)
            .header("host", host)
            .body(Body::empty())
            .unwrap()
    }

    #[tokio::test]
    async fn requests_of_a_service_are_counted_and_others_are_not() {
        let dir = tempfile::tempdir().unwrap();
        let st = crate::server::testing::state(dir.path());
        let app = deployed(&st, "web", upstream().await, "active");
        let (_held, dead_port) = crate::server::testing::silent_port();
        let dead = deployed(&st, "dead", dead_port, "active");

        for (host, path, want) in [
            ("web.shop.localhost", "/", 200),
            ("WEB.shop.localhost:8080", "/teapot", 418),
            ("dead.shop.localhost", "/", 502),
            ("unknown.shop.localhost", "/", 404),
        ] {
            let status = through(&st, get(host, path)).await.0;
            assert_eq!(status.as_u16(), want, "{host}{path}");
        }
        assert_eq!(counted(&st, &app), (2, 1, 0));
        assert_eq!(counted(&st, &dead), (1, 0, 1));

        // Freeway's own business on a service's address is not the service's.
        st.challenges
            .lock()
            .unwrap()
            .insert("tok".into(), "tok.answer".into());
        let ask = get("web.shop.localhost", "/.well-known/acme-challenge/tok");
        assert_eq!(through(&st, ask).await.0, StatusCode::OK);
        let certs = dir.path().join("certs");
        std::fs::create_dir_all(&certs).unwrap();
        let name = "web.shop.localhost";
        let made = rcgen::generate_simple_self_signed(vec![name.to_string()]).unwrap();
        std::fs::write(certs.join(format!("{name}.crt")), made.cert.pem()).unwrap();
        let key = made.signing_key.serialize_pem();
        std::fs::write(certs.join(format!("{name}.key")), key).unwrap();
        let store = Arc::new(crate::server::tls::CertStore::new(&certs));
        st.tls.set((store, 443)).unwrap();
        assert_eq!(
            through(&st, get(name, "/")).await.0,
            StatusCode::PERMANENT_REDIRECT
        );
        assert_eq!(counted(&st, &app), (2, 1, 0));
    }

    #[tokio::test]
    async fn a_service_that_could_not_be_woken_counts_as_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = crate::server::testing::state(dir.path());
        // An engine that is not there, so that waking fails.
        let (exits, _) = tokio::sync::mpsc::unbounded_channel();
        Arc::get_mut(&mut st).unwrap().runtime = crate::server::runtime::Runtime::new(
            false,
            "no-such-engine".into(),
            dir.path().join("volumes"),
            exits,
            1024,
        );
        let nap = deployed(&st, "nap", 1, "asleep");
        let status = through(&st, get("nap.shop.localhost", "/")).await.0;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        // Its address is gone with the failed wake; the count is not.
        assert!(st.sleeping.read().unwrap().is_empty());
        assert_eq!(counted(&st, &nap), (1, 0, 1));
        assert_eq!(crate::server::requests::store(&st, 100), 1);
    }

    #[test]
    fn host_header_normalization() {
        assert_eq!(host_only("Web-Demo.localhost:8080"), "web-demo.localhost");
        assert_eq!(host_only("example.com"), "example.com");
        assert_eq!(host_only("example.com."), "example.com");
        assert_eq!(host_only("[::1]:8080"), "[::1]");
        assert_eq!(host_only("[::1]"), "[::1]");
        assert_eq!(host_only(""), "");
    }
}
