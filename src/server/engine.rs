//! What the container engine's command line cannot do for a program that has
//! no terminal itself: open one in a container. Its API can, over the same
//! local socket the command line uses.

use axum::body::Body;
use hyper::{client::conn::http1, header, Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use std::{process::Stdio, time::Duration};
use tokio::io::{AsyncRead, AsyncWrite};

pub trait Socket: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Socket for T {}

/// Rows and columns.
pub type Size = (u16, u16);

/// A terminal in a container, or beside the apps on this machine. What is
/// written to `stream` is typed there.
pub struct Terminal {
    pub stream: Box<dyn Socket>,
    pub resizer: Resizer,
}

/// Where the engine listens: `unix:///var/run/docker.sock`,
/// `npipe:////./pipe/docker_engine`.
async fn address(cli: &str) -> Result<String, String> {
    if let Ok(host) = std::env::var("DOCKER_HOST") {
        return Ok(host);
    }
    let out = tokio::process::Command::new(cli)
        .args(["context", "inspect", "-f", "{{.Endpoints.docker.Host}}"])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(10), out)
        .await
        .map_err(|_| "the container engine did not answer")?
        .map_err(|e| e.to_string())?;
    let host = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.status.success() && !host.is_empty() {
        Ok(host)
    } else {
        Err("the container engine does not say where it listens".into())
    }
}

async fn connect(host: &str) -> Result<Box<dyn Socket>, String> {
    #[cfg(unix)]
    if let Some(path) = host.strip_prefix("unix://") {
        let socket = tokio::net::UnixStream::connect(path).await;
        return Ok(Box::new(socket.map_err(|e| format!("{host}: {e}"))?));
    }
    #[cfg(windows)]
    if let Some(path) = host.strip_prefix("npipe://") {
        const ALL_BUSY: i32 = 231;
        let path = path.replace('/', "\\");
        for _ in 0..40 {
            match tokio::net::windows::named_pipe::ClientOptions::new().open(&path) {
                Ok(pipe) => return Ok(Box::new(pipe)),
                Err(e) if e.raw_os_error() == Some(ALL_BUSY) => {
                    tokio::time::sleep(Duration::from_millis(50)).await
                }
                Err(e) => return Err(format!("{host}: {e}")),
            }
        }
    }
    Err(format!("the container engine cannot be reached at {host}"))
}

/// Send one request on a connection of its own.
async fn ask(
    host: &str,
    path: &str,
    body: &Value,
    upgrade: bool,
) -> Result<hyper::Response<hyper::body::Incoming>, String> {
    let io = TokioIo::new(connect(host).await?);
    let (mut sender, conn) = http1::handshake(io).await.map_err(|e| e.to_string())?;
    tokio::spawn(conn.with_upgrades());
    let mut req = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(header::HOST, "docker")
        .header(header::CONTENT_TYPE, "application/json");
    if upgrade {
        req = req
            .header(header::CONNECTION, "Upgrade")
            .header(header::UPGRADE, "tcp");
    }
    let req = req
        .body(Body::from(body.to_string()))
        .map_err(|e| e.to_string())?;
    let answer = tokio::time::timeout(Duration::from_secs(20), sender.send_request(req));
    answer
        .await
        .map_err(|_| "the container engine did not answer")?
        .map_err(|e| e.to_string())
}

impl Terminal {
    /// Run `program`, or else a shell, in a terminal of this size in a
    /// running container, with `mark` (`NAME=value`) in its environment.
    pub async fn open(
        cli: &str,
        container: &str,
        mark: &str,
        program: Option<&str>,
        size: Size,
    ) -> Result<Self, String> {
        let shell = "command -v bash >/dev/null 2>&1 && exec bash; exec sh";
        let host = address(cli).await?;
        let wanted = json!({
            "AttachStdin": true, "AttachStdout": true, "AttachStderr": true, "Tty": true,
            "Env": [mark, "TERM=xterm-256color"],
            "Cmd": ["sh", "-c", program.unwrap_or(shell)],
        });
        let made = ask(
            &host,
            &format!("/containers/{container}/exec"),
            &wanted,
            false,
        )
        .await?;
        let status = made.status();
        let text = axum::body::to_bytes(Body::new(made.into_body()), 64 * 1024)
            .await
            .map_err(|e| e.to_string())?;
        let id = serde_json::from_slice::<Value>(&text)
            .ok()
            .and_then(|v| v["Id"].as_str().map(str::to_string))
            .ok_or_else(|| format!("the container engine answered {status}"))?;
        let started = ask(
            &host,
            &format!("/exec/{id}/start"),
            &json!({ "Detach": false, "Tty": true }),
            true,
        )
        .await?;
        if started.status() != StatusCode::SWITCHING_PROTOCOLS {
            return Err(format!(
                "the container engine answered {}",
                started.status()
            ));
        }
        let stream = hyper::upgrade::on(started)
            .await
            .map_err(|e| e.to_string())?;
        let resizer = Resizer::Engine { host, id };
        resizer.set(size).await;
        Ok(Terminal {
            stream: Box::new(TokioIo::new(stream)),
            resizer,
        })
    }

    /// A shell on this machine, in a folder and with these variables.
    pub fn here(
        folder: &std::path::Path,
        env: &[(String, String)],
        size: Size,
    ) -> Result<Self, String> {
        let (stream, screen) = super::pty::open(folder, env, size).map_err(|e| e.to_string())?;
        Ok(Terminal {
            stream: Box::new(stream),
            resizer: Resizer::Here(screen),
        })
    }
}

/// Tells a terminal its size.
pub enum Resizer {
    Engine { host: String, id: String },
    Here(std::sync::Arc<super::pty::Screen>),
}

impl Resizer {
    /// A terminal of the wrong size still works, so failing is no error.
    pub async fn set(&self, (rows, cols): Size) {
        match self {
            Resizer::Engine { host, id } => {
                let path = format!("/exec/{id}/resize?h={rows}&w={cols}");
                let _ = ask(host, &path, &json!({}), false).await;
            }
            Resizer::Here(screen) => screen.set((rows, cols)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_engine_that_is_not_there_is_an_error() {
        for host in [
            "tcp://127.0.0.1:1",
            "unix:///no/such.sock",
            "npipe:////./pipe/no-such-engine",
        ] {
            assert!(connect(host).await.is_err(), "{host}");
        }
        let missing = Terminal::open("no-such-engine", "x", "A=b", None, (24, 80)).await;
        assert!(missing.is_err());
    }
}
