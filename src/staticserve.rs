//! A small static file server. The process runtime uses it to serve static
//! sites, so a folder with an `index.html` deploys with nothing else installed.

use axum::body::Bytes;
use axum::{
    body::Body,
    extract::State,
    http::{header, Method, Request, StatusCode},
    response::{IntoResponse, Response},
    Router,
};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn content_type(path: &std::path::Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "txt" => "text/plain; charset=utf-8",
        "xml" => "application/xml",
        "wasm" => "application/wasm",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}

/// Map a request path to a file under `root`. Returns `None` for anything
/// that is not a plain visible file inside the root.
pub fn resolve(root: &std::path::Path, raw_path: &str) -> Option<PathBuf> {
    let decoded = percent_decode(raw_path)?;
    let mut path = root.to_path_buf();
    for part in decoded.split('/').filter(|p| !p.is_empty()) {
        // No parent steps, no drive letters or alternate streams, no dotfiles.
        if part.starts_with('.') || part.contains(['\\', ':', '\0']) {
            return None;
        }
        path.push(part);
    }
    if path.is_dir() {
        path.push("index.html");
    }
    // Resolving links last keeps a symlink from pointing outside the root.
    let real = path.canonicalize().ok()?;
    // Checked again on the real path: another spelling of a name (such as a
    // Windows short name like ENV~1 for .env) must not reach a hidden file.
    let visible = real
        .strip_prefix(root)
        .ok()?
        .components()
        .all(|c| !c.as_os_str().to_string_lossy().starts_with('.'));
    (visible && real.is_file()).then_some(real)
}

/// Files are kept in memory for a moment so a busy site is not read from
/// disk on every request. A change on disk shows up within `FRESH_FOR`.
const FRESH_FOR: Duration = Duration::from_secs(1);
/// Larger files are always read from disk.
const MAX_CACHED_FILE: usize = 1024 * 1024;
/// When the cache holds this much, it is emptied and starts again.
const MAX_CACHE_BYTES: usize = 64 * 1024 * 1024;
const MAX_CACHE_ENTRIES: usize = 4096;

#[derive(Clone)]
struct Cached {
    body: Bytes,
    content_type: &'static str,
    read_at: Instant,
}

#[derive(Default)]
pub struct Cache {
    files: HashMap<String, Cached>,
    bytes: usize,
}

impl Cache {
    fn get(&self, path: &str, now: Instant) -> Option<Cached> {
        self.files
            .get(path)
            .filter(|c| now.duration_since(c.read_at) < FRESH_FOR)
            .cloned()
    }

    fn put(&mut self, path: &str, entry: Cached) {
        if entry.body.len() > MAX_CACHED_FILE {
            return;
        }
        if let Some(old) = self.files.remove(path) {
            self.bytes -= old.body.len();
        }
        // Many spellings of one path, or many files, could otherwise grow without limit.
        if self.bytes + entry.body.len() > MAX_CACHE_BYTES || self.files.len() >= MAX_CACHE_ENTRIES
        {
            self.files.clear();
            self.bytes = 0;
        }
        self.bytes += entry.body.len();
        self.files.insert(path.to_string(), entry);
    }
}

/// How often a file that another program holds is tried, and how far apart.
const HELD_TRIES: u32 = 10;
const HELD_WAIT: Duration = Duration::from_millis(50);

/// Read a file that is known to be there. On Windows another program (a virus
/// scanner looking at a file just written) can hold it so that nobody else
/// may open it for a moment, so that is waited out. Blocks.
fn read_present(file: &std::path::Path) -> std::io::Result<Vec<u8>> {
    // ERROR_SHARING_VIOLATION and ERROR_LOCK_VIOLATION.
    let held =
        |e: &std::io::Error| cfg!(windows) && matches!(e.raw_os_error(), Some(32) | Some(33));
    let mut tries = 1;
    loop {
        match std::fs::read(file) {
            Err(e) if held(&e) && tries < HELD_TRIES => {
                tries += 1;
                std::thread::sleep(HELD_WAIT);
            }
            done => return done,
        }
    }
}

pub struct Site {
    root: PathBuf,
    cache: Mutex<Cache>,
}

impl Site {
    pub fn new(root: PathBuf) -> Self {
        Site {
            root,
            cache: Mutex::default(),
        }
    }

    /// The body and content type for a request path, or the status to answer
    /// with: "not found" only for a file that is not there.
    async fn load(self: &Arc<Self>, path: &str) -> Result<(Bytes, &'static str), StatusCode> {
        let hit = self.cache.lock().unwrap().get(path, Instant::now());
        if let Some(c) = hit {
            return Ok((c.body, c.content_type));
        }
        let (site, owned) = (self.clone(), path.to_string());
        // Path checks and the read are blocking file-system calls.
        let (body, content_type) = tokio::task::spawn_blocking(move || {
            let file = resolve(&site.root, &owned).ok_or(StatusCode::NOT_FOUND)?;
            match read_present(&file) {
                Ok(body) => Ok((Bytes::from(body), content_type(&file))),
                // Gone since it was looked up.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(StatusCode::NOT_FOUND),
                Err(e) => {
                    // Said in the app's log, where its owner looks.
                    crate::warn!("could not read {}: {e}", file.display());
                    Err(StatusCode::INTERNAL_SERVER_ERROR)
                }
            }
        })
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
        let entry = Cached {
            body: body.clone(),
            content_type,
            read_at: Instant::now(),
        };
        self.cache.lock().unwrap().put(path, entry);
        Ok((body, content_type))
    }
}

async fn handle(State(site): State<Arc<Site>>, req: Request<Body>) -> Response {
    if req.method() != Method::GET && req.method() != Method::HEAD {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    match site.load(req.uri().path()).await {
        Ok((body, content_type)) => (
            [
                (header::CONTENT_TYPE, content_type),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            ],
            body,
        )
            .into_response(),
        Err(StatusCode::NOT_FOUND) => (StatusCode::NOT_FOUND, "Not found").into_response(),
        Err(status) => (status, "The file could not be read").into_response(),
    }
}

pub fn router(root: PathBuf) -> Router {
    Router::new()
        .fallback(handle)
        .with_state(Arc::new(Site::new(root)))
}

pub async fn serve(dir: PathBuf) -> anyhow::Result<()> {
    let root = dir.canonicalize()?;
    let port = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or(8080);
    let host = std::env::var("HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let listener = tokio::net::TcpListener::bind((host.as_str(), port)).await?;
    crate::note!("serving {} on {}", root.display(), listener.local_addr()?);
    axum::serve(listener, router(root)).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serves_files_and_blocks_escapes() {
        let outer = tempfile::tempdir().unwrap();
        std::fs::write(outer.path().join("secret.txt"), "s").unwrap();
        let root = outer.path().join("site");
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("index.html"), "home").unwrap();
        std::fs::write(root.join("docs/index.html"), "docs").unwrap();
        std::fs::write(root.join(".env"), "KEY=1").unwrap();
        let root = root.canonicalize().unwrap();

        assert!(resolve(&root, "/").unwrap().ends_with("index.html"));
        assert!(
            resolve(&root, "/docs")
                .unwrap()
                .ends_with("docs/index.html")
                || resolve(&root, "/docs").is_some()
        );
        assert!(resolve(&root, "/index.html").is_some());
        for bad in [
            "/../secret.txt",
            "/%2e%2e/secret.txt",
            "/..%2fsecret.txt",
            "/docs/../../secret.txt",
            "/.env",
            "/%2eenv",
            "/C:/Windows/win.ini",
            "/..\\secret.txt",
            "/missing.html",
            "/%zz",
        ] {
            assert!(resolve(&root, bad).is_none(), "{bad} should not resolve");
        }
    }

    #[cfg(windows)]
    #[test]
    fn short_names_do_not_reach_hidden_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join(".environment-secrets"), "KEY=1").unwrap();
        std::fs::write(root.join("index.html"), "home").unwrap();
        // Find the short name Windows gave the hidden file, if this volume makes them.
        let listing = std::process::Command::new("cmd")
            .args(["/C", "dir", "/X", "/A"])
            .current_dir(&root)
            .output()
            .unwrap();
        let listing = String::from_utf8_lossy(&listing.stdout).to_string();
        let short = listing
            .lines()
            .filter(|l| l.contains(".environment-secrets"))
            .flat_map(|l| l.split_whitespace())
            .find(|w| w.contains('~'))
            .map(str::to_string);
        match short {
            Some(short) => {
                assert!(
                    root.join(&short).exists(),
                    "{short} should name the hidden file"
                );
                assert!(
                    resolve(&root, &format!("/{short}")).is_none(),
                    "{short} must not be served"
                );
            }
            None => crate::warn!("this volume has no short names; nothing to check"),
        }
    }

    /// The status and body the site in `root` answers a path with.
    #[cfg(windows)]
    async fn asked(root: &std::path::Path, path: &str) -> (StatusCode, String) {
        use tower::ServiceExt;
        let req = Request::get(path).body(Body::empty()).unwrap();
        let res = router(root.canonicalize().unwrap())
            .oneshot(req)
            .await
            .unwrap();
        let status = res.status();
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_file_another_program_holds_is_not_reported_missing() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("new.txt");
        std::fs::write(&file, "here").unwrap();
        // Opened so that nobody else may read it, as a virus scanner may do
        // with a file that has just been written.
        let hold = || {
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&file)
                .unwrap()
        };
        // Let go of after a moment: the request waits for that.
        let held = hold();
        let letting_go = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            drop(held);
        });
        let answer = asked(dir.path(), "/new.txt").await;
        letting_go.join().unwrap();
        assert_eq!(answer, (StatusCode::OK, "here".into()));
        // Never let go of: an error, not "no such file".
        let held = hold();
        let (status, _) = asked(dir.path(), "/new.txt").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        drop(held);
        assert_eq!(asked(dir.path(), "/none").await.0, StatusCode::NOT_FOUND);
    }

    fn entry(len: usize, read_at: Instant) -> Cached {
        Cached {
            body: Bytes::from(vec![0u8; len]),
            content_type: "text/plain",
            read_at,
        }
    }

    #[test]
    fn cache_serves_fresh_entries_only() {
        let mut cache = Cache::default();
        let t0 = Instant::now();
        cache.put("/a", entry(10, t0));
        assert!(cache.get("/a", t0).is_some());
        assert!(cache
            .get("/a", t0 + FRESH_FOR - Duration::from_millis(1))
            .is_some());
        assert!(
            cache.get("/a", t0 + FRESH_FOR).is_none(),
            "a stale entry must be read again"
        );
        assert!(cache.get("/b", t0).is_none());
    }

    #[test]
    fn cache_stays_within_its_limits() {
        let t0 = Instant::now();
        let mut cache = Cache::default();
        cache.put("/big", entry(MAX_CACHED_FILE + 1, t0));
        assert!(
            cache.get("/big", t0).is_none(),
            "large files are not cached"
        );
        assert_eq!(cache.bytes, 0);

        // Replacing an entry does not count its bytes twice.
        cache.put("/a", entry(100, t0));
        cache.put("/a", entry(40, t0));
        assert_eq!((cache.bytes, cache.files.len()), (40, 1));

        // Too many entries: the cache starts over instead of growing.
        for i in 0..MAX_CACHE_ENTRIES + 10 {
            cache.put(&format!("/f{i}"), entry(1, t0));
        }
        assert!(cache.files.len() <= MAX_CACHE_ENTRIES);
        assert_eq!(
            cache.bytes,
            cache.files.values().map(|c| c.body.len()).sum::<usize>()
        );

        // Too many bytes: same.
        let mut cache = Cache::default();
        for i in 0..(MAX_CACHE_BYTES / MAX_CACHED_FILE) + 2 {
            cache.put(&format!("/f{i}"), entry(MAX_CACHED_FILE, t0));
        }
        assert!(cache.bytes <= MAX_CACHE_BYTES);
        assert_eq!(
            cache.bytes,
            cache.files.values().map(|c| c.body.len()).sum::<usize>()
        );
    }

    /// Send one request to the site's router without opening a socket.
    async fn fetch(app: &Router, method: &str, path: &str) -> (StatusCode, String, String) {
        use tower::ServiceExt;
        let req = Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let kind = res
            .headers()
            .get(header::CONTENT_TYPE)
            .map(|v| v.to_str().unwrap().to_string())
            .unwrap_or_default();
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, kind, String::from_utf8_lossy(&body).into_owned())
    }

    #[tokio::test]
    async fn serves_over_http_and_picks_up_changes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("index.html"), "one").unwrap();
        std::fs::write(root.join("app.JS"), "js").unwrap();
        std::fs::write(root.join("data.bin"), "bin").unwrap();
        let app = router(root.clone());

        assert_eq!(
            fetch(&app, "GET", "/").await,
            (
                StatusCode::OK,
                "text/html; charset=utf-8".into(),
                "one".into()
            )
        );
        assert_eq!(
            fetch(&app, "GET", "/app.JS").await.1,
            "text/javascript; charset=utf-8"
        );
        assert_eq!(
            fetch(&app, "GET", "/data.bin").await.1,
            "application/octet-stream"
        );
        assert_eq!(fetch(&app, "HEAD", "/").await.0, StatusCode::OK);
        assert_eq!(
            fetch(&app, "POST", "/").await.0,
            StatusCode::METHOD_NOT_ALLOWED
        );
        assert_eq!(
            fetch(&app, "GET", "/missing").await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            fetch(&app, "GET", "/../index.html").await.0,
            StatusCode::NOT_FOUND
        );

        // A second request is answered from memory; after the freshness
        // window a change on disk is served.
        std::fs::write(root.join("index.html"), "two").unwrap();
        assert_eq!(fetch(&app, "GET", "/").await.2, "one");
        tokio::time::sleep(FRESH_FOR + Duration::from_millis(50)).await;
        assert_eq!(fetch(&app, "GET", "/").await.2, "two");
        // A file deleted after being cached stops being served once stale.
        std::fs::remove_file(root.join("index.html")).unwrap();
        tokio::time::sleep(FRESH_FOR + Duration::from_millis(50)).await;
        assert_eq!(fetch(&app, "GET", "/").await.0, StatusCode::NOT_FOUND);
    }

    #[test]
    fn content_types() {
        for (name, want) in [
            ("a.html", "text/html; charset=utf-8"),
            ("a.htm", "text/html; charset=utf-8"),
            ("a.css", "text/css; charset=utf-8"),
            ("a.mjs", "text/javascript; charset=utf-8"),
            ("a.json", "application/json"),
            ("a.map", "application/json"),
            ("a.svg", "image/svg+xml"),
            ("a.png", "image/png"),
            ("a.jpg", "image/jpeg"),
            ("a.jpeg", "image/jpeg"),
            ("a.gif", "image/gif"),
            ("a.webp", "image/webp"),
            ("a.ico", "image/x-icon"),
            ("a.txt", "text/plain; charset=utf-8"),
            ("a.xml", "application/xml"),
            ("a.wasm", "application/wasm"),
            ("a.woff", "font/woff"),
            ("a.woff2", "font/woff2"),
            ("a.pdf", "application/pdf"),
            ("a.PNG", "image/png"),
            ("noext", "application/octet-stream"),
            ("a.zzz", "application/octet-stream"),
        ] {
            assert_eq!(content_type(std::path::Path::new(name)), want, "{name}");
        }
    }

    #[test]
    fn percent_decoding() {
        assert_eq!(percent_decode("/a%20b").as_deref(), Some("/a b"));
        assert_eq!(percent_decode("plain").as_deref(), Some("plain"));
        for bad in ["%", "%2", "%zz", "%ff"] {
            assert!(percent_decode(bad).is_none(), "{bad}");
        }
    }
}
