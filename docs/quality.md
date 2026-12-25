# Quality record

Measured numbers only. Each row says how it was measured so it can be repeated.
Nothing here is an estimate.

## Line coverage

Measured with `cargo llvm-cov --summary-only` (unit tests plus the end-to-end
tests, which run the real server binary). Windows 11, process runtime. Code that
only runs under the docker runtime is exercised by `.ccf/hooks/qa.sh`, which this
figure does not include.

| Date | Commit | Lines covered | Lines missed | Note |
|---|---|---|---|---|
| 2026-12-25 | 1f865c2 | 80.65% (2,900 of 3,596) | 696 | first measurement |

Lowest files at the first measurement: `server/runtime.rs` 44%, `staticserve.rs` 48%,
`cli.rs` 68%, `server/deploy.rs` 73%.

## Performance

Measured with `cargo run --release --example bench -- <binary> 20000`: a real
server on the process runtime serving a 4 KiB static page, 20,000 requests over
64 keep-alive connections from the same machine (Windows 11, loopback). The old
and new binaries were run alternately, twice each; both runs are shown because
the spread between runs is large. Numbers from another machine are not comparable.

| Measure | Before (b8e6382 plus the SQLite upgrade) | After | Change |
|---|---|---|---|
| Proxy, 64 connections, requests/s | 5,085 / 5,239 | 23,275 / 35,835 | 4.5x to 7x |
| Proxy, 64 connections, median latency | 11.1 / 11.8 ms | 2.1 / 1.7 ms | about 6x lower |
| Proxy, 1 connection, requests/s | 1,660 / 1,879 | 4,327 / 4,863 | about 2.6x |
| App directly, 64 connections, requests/s | 5,473 / 6,198 | 47,266 / 85,948 | 8x to 14x |
| API list projects, 16 connections, requests/s | 17,481 / 18,959 | 16,689 / 18,679 | unchanged |
| First deploy of a static site | 1,085 / 1,030 ms | 639 / 574 ms | about 40% faster |
| Redeploy (median of 6) | 1,117 / 1,025 ms | 927 / 632 ms | 17% to 38% faster |
| Release binary size | 10,592,256 bytes | 9,347,072 bytes | 12% smaller |

What changed (2026-12-25):

- The built-in static file server keeps small files in memory for one second
  and does its file-system work off the request threads. Before, every request
  checked the path and read the file from disk on a request thread. This is
  where the request-rate gain comes from: the app itself was the limit, not the proxy.
- Health checks start at 10 ms intervals and back off, instead of a fixed 250 ms;
  the CLI polls every 60 ms while a deployment is moving, instead of 500 ms.
- Release builds use full link-time optimization and one codegen unit.

After this change the proxy is the limit (about 36k requests/s through it against
about 86k straight to the app), so it is the next thing to measure and improve.

## Dependency audit

`cargo audit` against the RustSec advisory database.

| Date | Crates scanned | Advisories | Action |
|---|---|---|---|
| 2026-12-25 | 218 | 1 (RUSTSEC-2026-0459, SQLite in `libsqlite3-sys` 0.30.1, medium) | upgraded `rusqlite` 0.32 to 0.44 |
| 2026-12-25 | 217 | 0 | after the upgrade |
