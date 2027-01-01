//! Accepts connections for the API and the proxy, with the limits a server
//! exposed to a network needs: a client must send its request head within a
//! time limit, and there is a ceiling on open connections. Without these, a
//! handful of machines holding connections open could tie the server up.

use axum::{body::Body, extract::ConnectInfo, Router};
use hyper_util::{
    rt::{TokioExecutor, TokioIo, TokioTimer},
    server::conn::auto::Builder,
    service::TowerToHyperService,
};
use std::{sync::Arc, time::Duration};
use tokio::{net::TcpListener, sync::Semaphore};
use tower::ServiceExt;

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// How long a client has to send a complete request head.
    pub header_read: Duration,
    /// Open connections allowed at once. Further ones are closed on arrival.
    pub max_connections: usize,
}

/// Serve `app` on `listener` until the task is dropped. Handlers can read the
/// client's address with `ConnectInfo<SocketAddr>`.
pub async fn serve(listener: TcpListener, app: Router, limits: Limits) -> std::io::Result<()> {
    serve_on(listener, app, limits, None).await
}

/// Present on every request that arrived over HTTPS.
#[derive(Clone, Copy, Debug)]
pub struct Secure;

/// As `serve`, over TLS. A client must finish the handshake within the time
/// it would have to send a request head.
pub async fn serve_tls(
    listener: TcpListener,
    app: Router,
    limits: Limits,
    tls: tokio_rustls::TlsAcceptor,
) -> std::io::Result<()> {
    serve_on(listener, app, limits, Some(tls)).await
}

async fn serve_on(
    listener: TcpListener,
    app: Router,
    limits: Limits,
    tls: Option<tokio_rustls::TlsAcceptor>,
) -> std::io::Result<()> {
    let slots = Arc::new(Semaphore::new(limits.max_connections));
    let mut builder = Builder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(limits.header_read);
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(_) => {
                // Usually "too many open files". Give connections a moment to close.
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        // At the ceiling, the new connection is dropped rather than queued:
        // the ones being served keep working.
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            continue;
        };
        let _ = stream.set_nodelay(true);
        let app = app.clone();
        let builder = builder.clone();
        let tls = tls.clone();
        tokio::spawn(async move {
            match tls {
                None => connection(builder, stream, app, peer, false).await,
                Some(tls) => {
                    let shaken = tokio::time::timeout(limits.header_read, tls.accept(stream));
                    if let Ok(Ok(stream)) = shaken.await {
                        connection(builder, stream, app, peer, true).await;
                    }
                }
            }
            drop(slot);
        });
    }
}

async fn connection<S>(
    builder: Builder<TokioExecutor>,
    stream: S,
    app: Router,
    peer: std::net::SocketAddr,
    secure: bool,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let service = tower::service_fn(move |mut req: hyper::Request<hyper::body::Incoming>| {
        req.extensions_mut().insert(ConnectInfo(peer));
        if secure {
            req.extensions_mut().insert(Secure);
        }
        app.clone().oneshot(req.map(Body::new))
    });
    let _ = builder
        .serve_connection_with_upgrades(TokioIo::new(stream), TowerToHyperService::new(service))
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::time::Instant;

    /// A server with tight limits, and the address it listens on.
    async fn start(max_connections: usize) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/",
            get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move {
                format!("hello {}", peer.ip())
            }),
        );
        let limits = Limits {
            header_read: Duration::from_millis(400),
            max_connections,
        };
        tokio::spawn(serve(listener, app, limits));
        addr
    }

    /// True once the server has closed the connection (within `within`).
    fn closed_by_server(stream: &mut TcpStream, within: Duration) -> bool {
        // macOS refuses this on a connection the other side has closed.
        if stream.set_read_timeout(Some(within)).is_err() {
            return true;
        }
        let mut buf = [0u8; 1024];
        let started = Instant::now();
        loop {
            match stream.read(&mut buf) {
                Ok(0) => return true,
                Ok(_) => {
                    if started.elapsed() > within {
                        return false;
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    return false
                }
                Err(_) => return true,
            }
        }
    }

    /// The answer to one request; empty if the server closed the connection.
    fn get_once(addr: SocketAddr) -> String {
        let mut s = TcpStream::connect(addr).unwrap();
        let mut text = String::new();
        // Each step can find the connection closed already.
        let _ = s
            .set_read_timeout(Some(Duration::from_secs(5)))
            .and_then(|()| s.write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"))
            .and_then(|()| s.read_to_string(&mut text));
        text
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn serves_requests_and_knows_the_client_address() {
        let addr = start(8).await;
        let text = tokio::task::spawn_blocking(move || get_once(addr))
            .await
            .unwrap();
        assert!(text.starts_with("HTTP/1.1 200"), "{text}");
        assert!(text.ends_with("hello 127.0.0.1"), "{text}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_client_that_never_finishes_its_request_head_is_disconnected() {
        let addr = start(8).await;
        tokio::task::spawn_blocking(move || {
            // Sends nothing at all.
            let mut silent = TcpStream::connect(addr).unwrap();
            // Sends half a request head and stops.
            let mut partial = TcpStream::connect(addr).unwrap();
            partial.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n").unwrap();
            assert!(
                closed_by_server(&mut partial, Duration::from_secs(5)),
                "a half-sent head was held open"
            );
            assert!(
                closed_by_server(&mut silent, Duration::from_secs(5)),
                "a silent connection was held open"
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_connection_left_idle_after_a_request_is_closed() {
        let addr = start(8).await;
        tokio::task::spawn_blocking(move || {
            let mut s = TcpStream::connect(addr).unwrap();
            s.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
            let mut buf = [0u8; 1024];
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let n = s.read(&mut buf).unwrap();
            assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200"));
            // The request is done and the connection is kept alive. Saying
            // nothing more must not hold it open for ever.
            assert!(
                closed_by_server(&mut s, Duration::from_secs(5)),
                "an idle keep-alive connection was held open"
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn connections_past_the_ceiling_are_closed_and_slots_are_reused() {
        let addr = start(2).await;
        tokio::task::spawn_blocking(move || {
            // Two requests in flight (heads incomplete) fill both slots...
            let mut a = TcpStream::connect(addr).unwrap();
            let mut b = TcpStream::connect(addr).unwrap();
            a.write_all(b"GET / HTTP/1.1\r\n").unwrap();
            b.write_all(b"GET / HTTP/1.1\r\n").unwrap();
            std::thread::sleep(Duration::from_millis(100));
            // ...so a third is closed straight away, well before the head timeout.
            let mut c = TcpStream::connect(addr).unwrap();
            let started = Instant::now();
            assert!(
                closed_by_server(&mut c, Duration::from_millis(300)),
                "the third connection was not refused"
            );
            assert!(started.elapsed() < Duration::from_millis(300));
            // Once the first two are gone, the server serves again.
            drop(a);
            drop(b);
            let started = Instant::now();
            loop {
                if get_once(addr).starts_with("HTTP/1.1 200") {
                    break;
                }
                assert!(
                    started.elapsed() < Duration::from_secs(5),
                    "slots were not released"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
        })
        .await
        .unwrap();
    }
}
