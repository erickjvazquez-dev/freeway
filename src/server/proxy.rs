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

/// Request bodies up to this size are sent with a known length; larger ones are streamed.
const BUFFER_LIMIT: u64 = 8 * 1024 * 1024;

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
    let forwarded_for = match parts
        .headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
    {
        Some(prev) => format!("{prev}, {}", peer.ip()),
        None => peer.ip().to_string(),
    };
    for (name, value) in [
        ("x-forwarded-for", forwarded_for.as_str()),
        ("x-forwarded-host", raw_host.as_str()),
        ("x-forwarded-proto", "http"),
    ] {
        if let Ok(v) = value.parse() {
            headers.insert(name, v);
        }
    }

    let length = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let chunked = parts.headers.contains_key(header::TRANSFER_ENCODING);
    let mut out = st.http.request(parts.method, url).headers(headers);
    out = match length {
        Some(0) => out,
        None if !chunked => out,
        Some(n) if n <= BUFFER_LIMIT => {
            match axum::body::to_bytes(body, BUFFER_LIMIT as usize).await {
                Ok(bytes) => out.body(bytes),
                Err(_) => {
                    return page(
                        StatusCode::BAD_REQUEST,
                        "Bad request",
                        "The request body could not be read.",
                    )
                }
            }
        }
        _ => out.body(reqwest::Body::wrap_stream(body.into_data_stream())),
    };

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
    use super::host_only;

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
