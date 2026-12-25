//! Performance benchmark. Starts a real server (process runtime) from the
//! given binary, deploys a static site, and measures what a user would feel:
//!
//! - requests per second and latency through the proxy,
//! - the same straight to the app (so the proxy's own cost is visible),
//! - API latency,
//! - how long `freeway up` takes from command to live.
//!
//! Usage: cargo run --release --example bench -- <path to freeway binary> [requests]
//! Prints one JSON object. Numbers from different machines are not comparable.

use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

struct Load {
    rps: f64,
    p50_ms: f64,
    p99_ms: f64,
    errors: usize,
}

/// Send `total` GET requests over `concurrency` keep-alive connections.
async fn load(
    url: String,
    host: Option<String>,
    token: Option<String>,
    total: usize,
    concurrency: usize,
) -> Load {
    let client = reqwest::Client::builder()
        .pool_max_idle_per_host(concurrency)
        .build()
        .unwrap();
    let next = Arc::new(AtomicUsize::new(0));
    let errors = Arc::new(AtomicUsize::new(0));
    let started = Instant::now();
    let mut workers = Vec::new();
    for _ in 0..concurrency {
        let (client, url, host, token, next, errors) = (
            client.clone(),
            url.clone(),
            host.clone(),
            token.clone(),
            next.clone(),
            errors.clone(),
        );
        workers.push(tokio::spawn(async move {
            let mut times = Vec::new();
            while next.fetch_add(1, Ordering::Relaxed) < total {
                let mut req = client.get(&url);
                if let Some(h) = &host {
                    req = req.header("Host", h);
                }
                if let Some(t) = &token {
                    req = req.bearer_auth(t);
                }
                let t0 = Instant::now();
                let ok = match req.send().await {
                    Ok(res) if res.status().is_success() => res.bytes().await.is_ok(),
                    _ => false,
                };
                if ok {
                    times.push(t0.elapsed());
                } else {
                    errors.fetch_add(1, Ordering::Relaxed);
                }
            }
            times
        }));
    }
    let mut times = Vec::new();
    for w in workers {
        times.extend(w.await.unwrap());
    }
    let elapsed = started.elapsed().as_secs_f64();
    times.sort();
    let at =
        |q: f64| times.get(((times.len() as f64 * q) as usize).min(times.len().saturating_sub(1)));
    let ms = |d: Option<&Duration>| d.map(|d| d.as_secs_f64() * 1000.0).unwrap_or(f64::NAN);
    Load {
        rps: times.len() as f64 / elapsed,
        p50_ms: ms(at(0.50)),
        p99_ms: ms(at(0.99)),
        errors: errors.load(Ordering::Relaxed),
    }
}

fn cli(bin: &Path, cwd: &Path, config: &Path, args: &[&str]) -> String {
    let out = Command::new(bin)
        .args(args)
        .current_dir(cwd)
        .env("FREEWAY_CONFIG_DIR", config)
        .env_remove("FREEWAY_SERVER")
        .env_remove("FREEWAY_TOKEN")
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success(),
        "`freeway {}` failed:\n{text}",
        args.join(" ")
    );
    text
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

struct Stop(Child);
impl Drop for Stop {
    fn drop(&mut self) {
        // Closing stdin asks the server to stop cleanly, which also stops the app.
        drop(self.0.stdin.take());
        for _ in 0..100 {
            if let Ok(Some(_)) = self.0.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.0.kill();
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let bin = PathBuf::from(
        args.next()
            .expect("usage: bench <path to freeway binary> [requests]"),
    )
    .canonicalize()
    .expect("the freeway binary was not found");
    let total: usize = args.next().and_then(|n| n.parse().ok()).unwrap_or(20_000);

    let dir = tempfile::tempdir().unwrap();
    let (data, config, site) = (
        dir.path().join("data"),
        dir.path().join("config"),
        dir.path().join("site"),
    );
    std::fs::create_dir_all(&site).unwrap();
    // About 4 KiB, a small but realistic page.
    std::fs::write(
        site.join("index.html"),
        "<p>hello from the benchmark</p>\n".repeat(128),
    )
    .unwrap();

    let server = Command::new(&bin)
        .args([
            "server",
            "--api-addr",
            "127.0.0.1:0",
            "--proxy-addr",
            "127.0.0.1:0",
        ])
        .args([
            "--runtime",
            "process",
            "--stop-on-stdin-close",
            "--data-dir",
        ])
        .arg(&data)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _stop = Stop(server);
    let info: serde_json::Value = loop {
        if let Some(v) = std::fs::read_to_string(data.join("server.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
        {
            break v;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let (api, proxy) = (
        info["api"].as_str().unwrap().to_string(),
        info["proxy"].as_str().unwrap().to_string(),
    );
    let token = std::fs::read_to_string(data.join("admin-token")).unwrap();

    cli(
        &bin,
        dir.path(),
        &config,
        &["login", "--data-dir", data.to_str().unwrap()],
    );
    cli(&bin, &site, &config, &["init", "bench"]);

    // Deploy time: the first deploy creates the service; the rest replace a live version.
    let mut deploys = Vec::new();
    for _ in 0..7 {
        let t0 = Instant::now();
        cli(&bin, &site, &config, &["up"]);
        deploys.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    let first_deploy_ms = deploys.remove(0);

    let link: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(site.join(".freeway.json")).unwrap())
            .unwrap();
    let http = reqwest::blocking::Client::new();
    let status: serde_json::Value = http
        .get(format!(
            "http://{api}/api/v1/services/{}",
            link["service"].as_str().unwrap()
        ))
        .bearer_auth(&token)
        .send()
        .unwrap()
        .json()
        .unwrap();
    let app_port = status["active"]["host_port"].as_u64().unwrap();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let host = Some("site.bench.localhost".to_string());
    // Warm up connections and caches before measuring.
    rt.block_on(load(
        format!("http://{proxy}/"),
        host.clone(),
        None,
        2_000,
        64,
    ));
    let through = rt.block_on(load(
        format!("http://{proxy}/"),
        host.clone(),
        None,
        total,
        64,
    ));
    let direct = rt.block_on(load(
        format!("http://127.0.0.1:{app_port}/"),
        None,
        None,
        total,
        64,
    ));
    let single = rt.block_on(load(format!("http://{proxy}/"), host, None, total / 10, 1));
    let api_load = rt.block_on(load(
        format!("http://{api}/api/v1/projects"),
        None,
        Some(token),
        total / 4,
        16,
    ));

    let round = |x: f64| (x * 100.0).round() / 100.0;
    let report = |l: &Load| serde_json::json!({ "rps": l.rps.round(), "p50_ms": round(l.p50_ms), "p99_ms": round(l.p99_ms), "errors": l.errors });
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "requests": total,
            "proxy_64_connections": report(&through),
            "app_direct_64_connections": report(&direct),
            "proxy_1_connection": report(&single),
            "api_list_projects_16_connections": report(&api_load),
            "first_deploy_ms": first_deploy_ms.round(),
            "redeploy_ms_median_of_6": median(deploys).round(),
            "binary_bytes": std::fs::metadata(&bin).map(|m| m.len()).unwrap_or(0),
        }))
        .unwrap()
    );
}
