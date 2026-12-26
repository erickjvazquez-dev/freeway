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
use std::{net::SocketAddr, sync::Arc};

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
    State(st): State<Arc<AppState>>,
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
    let port = st.routes.read().unwrap().get(&host).copied();
    let Some(port) = port else {
        return page(
            StatusCode::NOT_FOUND,
            "Nothing is deployed here",
            "No running service answers on this address. If you just deployed, check that the deployment succeeded.",
        );
    };

    let path = req
        .uri()
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or("/");
    let url = format!("http://127.0.0.1:{port}{path}");
    let (parts, body) = req.into_parts();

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
    let proto = match claimed("x-forwarded-proto") {
        Some(p) if p.eq_ignore_ascii_case("https") => "https",
        _ => "http",
    };
    for (name, value) in [
        ("x-forwarded-for", forwarded_for.as_str()),
        ("x-forwarded-host", raw_host.as_str()),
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
    let mut out = st.http.request(parts.method, url).headers(headers);
    if has_body {
        // The body is passed along as it arrives, never held in memory. A
        // known length is kept, so the app sees the same framing the client sent.
        if let Some(length) = length {
            out = out.header(header::CONTENT_LENGTH, length);
        }
        out = out.body(reqwest::Body::wrap_stream(body.into_data_stream()));
    }

    match out.send().await {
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

pub fn router(st: Arc<AppState>) -> Router {
    Router::new().fallback(handle).with_state(st)
}

#[cfg(test)]
mod tests {
    use super::*;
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
        let res = router(st.clone()).oneshot(req).await.unwrap();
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

        // A route whose app is gone: bind a port, then close it.
        let dead = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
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
