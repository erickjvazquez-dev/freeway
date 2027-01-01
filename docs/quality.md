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
| 2026-12-25 | this commit | 83.69% (3,309 of 3,954) | 645 | tests for the static server, storage limits, file helpers, key handling |

| 2026-12-25 | SEC-4/5 commit | 85.89% (3,957 of 4,607) | 650 | tests for the listener limits, the proxy against a live app, log capping, routing |

| 2026-12-25 | CLI test commit | 88.65% (4,084 of 4,607) | 523 | end-to-end test of list, link, add with templates, environment, delete |

| 2026-12-25 | SEC-6 commit | 89.29% (4,369 of 4,893) | 524 | tests for streamed uploads, queue limits, trusted proxies |

| 2026-12-26 | supervisor and clone tests | 89.92% (4,916 of 5,467) | 551 | direct tests of the app supervisor and of cloning a repository |

| 2026-12-26 | go-live fix | 90.05% (4,975 of 5,525) | 550 | test of the go-live step |

| 2026-12-26 | health check, volume and redeploy test | 90.84% (5,120 of 5,636) | 516 | end-to-end test of health-check paths, volumes on the process runtime, redeploy by id |

| 2026-12-26 | restart decision tests | 90.34–90.42% over two runs (5,960 lines) | 571–576 | unit tests for giving up, a failed restart, and a deployment replaced during the wait. Before them the measure had slipped to 89.92%: two ticks of container code are exercised only by the container QA script, which this measure does not see |

| 2026-12-26 | container QA measured too | 93.37% (5,960 lines), Windows with Docker | 395 | `.ccf/hooks/coverage.sh` now measures the tests and the container QA together where a container engine runs; the same tests alone read 90.34%. CI measures it on Linux and refuses to fall back to the narrower measure |
| 2026-12-26 | measurement repaired, floor 93 | 93.45% (8,871 lines), Windows with Docker | 581 | The local figure had fallen to 88.41% while CI read 94.21% on the same commit. Cause: the QA script ran `cargo build` after `cargo test`; the two link the binary against different dependency sets (the tests add a certificate library), so the binary was relinked and the data the end-to-end tests had written no longer matched it on Windows. A coverage run now reuses the binary the tests built (`QA_NO_BUILD`). No test was added or removed to move the number |

The floor the gate and CI enforce is in `.ccf/coverage-floor` (93, raised from 92 on 2026-12-26 after CI measured 94.21% on Linux and the repaired local Windows run 93.45%; before that 90). The measure moves by about 0.1 between runs and machines (a few lines depend on timing), so the floor is raised only when there is clear room above it. It only moves up.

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

### 2026-12-25, after the listener limits (SEC-5)

Same method, new build against the previous one, alternated twice.

| Measure | Previous | New |
|---|---|---|
| Proxy, 64 connections, requests/s | 26,497 / 31,146 | 16,825 / 27,585 |
| Proxy, 64 connections, median latency | 1.96 / 1.88 ms | 2.20 / 1.88 ms |
| Proxy, 1 connection, requests/s | 5,173 / 4,277 | 5,302 / 5,689 |
| API list projects, requests/s | 17,687 / 19,177 | 18,734 / 19,227 |
| Redeploy (median of 6) | 765 / 798 ms | 781 / 865 ms |
| Release binary size | 9,347,072 bytes | 10,212,352 bytes |

Reading: median latency and single-connection speed are unchanged. The
64-connection throughput figures overlap but the new build's first run was low;
with this much spread between runs the benchmark cannot show a difference
smaller than about 30%. The binary grew 9% (the new connection handling).
Making the benchmark steadier is tracked as PERF-0 in GOAL.md.

### 2026-12-25, a steadier benchmark, and the cost of the security work

Two runs per build could not show a difference under about 30%. The comparison
is now a script, `.ccf/hooks/bench-compare.mjs`: it alternates the two builds
five times (swapping which goes first), uses 50,000 requests per load test, and
reports the median and the range. A difference counts only when the ranges do
not overlap. With this the spread between runs is about 5% either way.

Old is the build from before the listener limits; new is commit d729ac4, with
the log cap, listener limits, streamed bodies and uploads, trusted proxies,
login limit, tokens, WebSocket support and the app supervisor.

| Measure | Old: median (range) | New: median (range) | Change in median | Ranges overlap |
|---|---|---|---|---|
| proxy 64 conn, req/s | 40,417 (39,072–42,764) | 40,389 (38,802–42,373) | -0.1% | yes |
| proxy 64 conn, p50 ms | 1.5 (1.43–1.56) | 1.52 (1.45–1.56) | +1.3% | yes |
| proxy 64 conn, p99 ms | 2.96 (2.81–3.16) | 2.96 (2.77–3.34) | +0.0% | yes |
| proxy 1 conn, req/s | 5,059 (4,795–5,161) | 5,034 (4,841–5,282) | -0.5% | yes |
| app direct 64 conn, req/s | 91,197 (84,819–95,685) | 92,874 (85,501–96,146) | +1.8% | yes |
| API list, req/s | 18,864 (18,709–19,099) | 18,880 (18,424–18,977) | +0.1% | yes |
| first deploy, ms | 575 (572–583) | 575 (573–577) | +0.0% | yes |
| redeploy median, ms | 637 (635–699) | 693 (635–695) | +8.8% | yes |
| errors | 0 | 0 | | |
| binary, bytes | 9,347,072 | 10,512,896 | +12.5% | no |

Reading: none of the security work cost measurable speed. The one real change
is the binary, 12.5% larger. Redeploy time falls into two groups (about 635 ms
and about 695 ms) in both builds, so its median moving is not a finding.
What the table also shows: the proxy carries about 44% of what the app does
when asked directly. That gap is the target of PERF-1.

### 2026-12-25, an experiment that did not help (PERF-1)

Tried on the client that talks to apps: HTTP/1 only, no-delay, and no proxy
lookup. Measured against the build without them, same method: proxy at 64
connections 41,737 (36,853–42,783) → 40,962 (37,999–42,535) requests/s, ranges
overlapping on every measure. No gain, so the first two were not kept. The
third (never use a proxy from the environment to reach an app) was kept as a
correctness fix, not a speed one.

### 2026-12-26, a real app: context-forge on the docker runtime

The owner's Railway project (Python, FastAPI, PyTorch; 1,836 files; a 12 GB image), deployed on a local server.

| Measure | Result |
|---|---|
| First build, once the downloads went through | 494 s |
| Redeploy with cached layers | 11 s |
| Requests during a redeploy | 422 sent, 422 answered 200 |
| Server killed outright and started again | the app kept answering; `/v1/health` 200 after the restart |
| Memory of the running app | 788 MiB |
| CLI connection probe (requests timed at the server's quiet limit) | old setting 1 of 60 failed, new setting 0 of 60 |

Not measured: the same deploy on Railway, so there is no side-by-side time.

### 2026-12-31, another memory allocator: tried and not taken

The same commit (v0.1.7) with and without `mimalloc` 3.7.3 as the allocator, on
Windows, compared with `bench-compare.mjs`, 40,000 requests per test. The first 6
rounds looked like a gain, short of proof. So 12 new ones were run, with the bar
set before: higher in at least 10 of 12.

| Measure | First 6 rounds, median change within a round | 12 new rounds, the same | Higher in |
|---|---|---|---|
| proxy 64 conn, req/s | +9.8% (5 of 6) | +1.3% | 7 of 12 |
| proxy 1 conn, req/s | +14.2% (5 of 6) | +2.5% | 6 of 12 |
| API list, req/s | +2.0% (4 of 6) | +0.5% | 8 of 12 |

The most memory a server held rose from 23–26 MiB to 29–31 MiB, in every run.
More memory for no gain that can be shown, so it was left out. Not tried: Linux.

### 2026-12-30, counting requests in the proxy

Every request now updates a few counters. Measured against the build without
them (`bench-compare.mjs`, 6 alternated rounds, 40,000 requests per test, on a
machine that was not quiet: a single build ranged from 17,715 to 40,034
requests/s):

| Measure | Without, median | With, median | Within a round |
|---|---|---|---|
| proxy 64 conn, req/s | 28,207 | 29,997 | +14.5%, higher in 3 of 6 |
| proxy 1 conn, req/s | 4,022 | 3,923 | -2.8%, lower in 5 of 6 |
| API list, req/s (does not count) | 14,395 | 14,063 | -1.8%, lower in 5 of 6 |

All ranges overlap, and the API, which does no counting, moved as much as the
single connection did. So no cost was shown, and one of a few percent on a
single connection is not ruled out.

### 2026-12-26, a lower-level client for the proxy (PERF-1)

Ordinary requests are now forwarded with hyper's own client instead of
reqwest (protocol upgrades still use reqwest). The cut-off for an app that
goes silent was rebuilt for the new path and has its own test.

Four comparisons against the build before the change, 50,000 requests each:

| Comparison | Proxy 64 conn, median req/s | Proxy 1 conn, median req/s |
|---|---|---|
| 5 rounds, before the silent-app cut-off was added back | 43,222 → 46,065 (+6.6%) | 4,819 → 5,377 (+11.6%, ranges apart) |
| 5 rounds, final code | 43,539 → 45,143 (+3.7%) | 4,756 → 5,146 (+8.2%) |
| 11 rounds, final code | 37,195 → 39,929 (+7.4%) | 4,035 → 4,390 (+8.8%) |
| 9 rounds, final code, paired | 36,645 → 40,610 (+10.8%) | 4,015 → 4,308 (+7.3%) |

Reading, stated carefully: the ranges overlap in all but one cell, because the
machine was busy and drifted between rounds (the app asked directly swung from
53,000 to 91,000 requests/s in the last run). Compared round by round in that
run, the new build was faster in 7 of 9 rounds at both connection counts and
had the lower median latency in 8 of 9, while the measures the change does not
touch (the API, the app asked directly) split about evenly. Every comparison
shows a gain between 4% and 12%. So: a real gain of roughly 5–10% is likely,
not proven to the standard of non-overlapping ranges. Cost: the binary is 4.4%
larger (10,512,896 → 10,971,648 bytes).

The comparison script now also reports, per measure, in how many rounds the
new build was higher and the median change within a round.

### 2026-12-25, upload memory (SEC-6)

Peak memory of the server process while receiving one 150 MiB upload, previous
build against new, alternated twice (Windows, peak working set).

| Build | Run 1 | Run 2 |
|---|---|---|
| Previous (upload held in memory) | 234,479,616 bytes | 237,101,056 bytes |
| New (upload streamed to disk) | 18,948,096 bytes | 11,800,576 bytes |

### Sharing requests between copies (2026-12-26)

With several copies of a service the proxy first opened a connection to the
chosen copy to see that it was up, before every request. Measured with
`cargo test --release --lib what_taking_turns_costs -- --ignored --nocapture`
(4,000 requests one after another through the proxy code to an in-process
app, three rounds; Windows 11, loopback):

| Measure | Before | After |
|---|---|---|
| One copy, per request | 141 / 131 / 121 us | 131 / 130 / 139 us |
| Two copies, per request | 499 / 465 / 486 us | 134 / 131 / 135 us |
| Extra for taking turns | 358 / 334 / 365 us | 3 / 1 / -4 us |

What changed: a copy that accepted a connection within the last second is not
asked again; a forward that cannot connect clears that at once, and a request
without a body is then sent to another copy, so it is still answered. A
request with a body cannot be sent twice: the first one to meet a copy that
has just died fails (at most one in the test), where before none did. In a
Linux container the "after" figures read 165 / 163 / 164 us against 160 / 169
/ 163 us for one copy; "before" was not measured there. This is the proxy
code driven in-process, not a load test over the network.

### Going live for a service that is not a web server (2026-12-28)

A container with no health path was asked for `/` over HTTP, and a
service that never answers HTTP was only accepted after 15 seconds.
Measured with `freeway -s cache deploy` (the redis template, image already
pulled, Docker Desktop on Windows 11), wall time of the command, two runs:

| Measure | Before | After |
|---|---|---|
| Redeploy until live | 15.6 / 15.8 s | 0.7 / 0.9 s |
| "Possible SECURITY ATTACK" lines in the redis log per deploy | 1 | 0 |

What changed: the check opens a connection and sends nothing; the service
counts as up when the connection is still open a quarter of a second later
(or it spoke first). A published port with nothing listening behind it
closes the connection at once: measured here at 1 to 3 ms, three tries.
Not measured: Docker on Linux, where this path is covered by the container
QA in CI but was not timed.

### How soon a log line shows in `freeway logs -f` (2026-12-28)

The follower asked the server for more twice a second. It now asks once
and the server holds the request until the log grows, the deployment's
status changes, or 20 seconds pass.

Measured on a real app in a container (Docker Desktop on Windows 11): a
script makes a request to the app, which logs it, and times from the
app's answer to the line appearing on the follower's output. Twelve lines
a run.

| Measure | Before | After |
|---|---|---|
| Median | 337 ms | 46 ms |
| Slowest | 507 ms | 69 ms |

A first version of this change made every deploy from the CLI wait about
20 seconds on Linux after going live (a status change between two
requests went unnoticed); it showed as the Linux end-to-end tests taking
161 s where they take 14 to 22 s, and was fixed before it was committed.
The figures above are from the fixed build, where a redis redeploy from
the CLI took 0.8 s.

The figure includes the app writing the line and the container engine
passing it on. Not measured: the number of requests a quiet follower
makes (by design one every 20 seconds, where it was two a second), and
Linux.

### How soon a log line shows in the dashboard (2026-12-29)

The service page asked for more of the log every 1.5 seconds. It now uses
the request the server holds open, as `freeway logs -f` does.

Measured by the dashboard check (headless browser, process runtime, Windows
11): a line is appended to the deployment's log file and the page is read
every 100 ms until it shows. Three runs each.

| | Line shows after | Log requests in 3.5 quiet seconds |
|---|---|---|
| Before (poll every 1.5 s) | 1455, 1462, 1540 ms | 2, 2, 2 |
| After (held request) | 108, 111, 125 ms | 0, 0, 0 |

The "after" times include up to 100 ms of the check's own reading interval.
The check that counts requests fails on the old page, so polling cannot
come back unnoticed. Not measured: a browser on another machine.

### A deployment with several copies (2026-12-28)

Copies were started one after the other, each waited on until healthy.
They are now started together, four at a time, and waited on together.

Measured with `freeway deploy` on a real app built from its repository
(two copies, a slow-starting Python service; Docker Desktop on Windows 11),
wall time of the command, which includes about 8 s of cloning and building:

| Measure | Before (one run) | After (two runs) |
|---|---|---|
| Deploy until live | 59.8 s | 22.5 s, 23.2 s |

Not measured: more than two copies, and a machine where the copies starting
together compete for too little memory or processor.

## Dependency audit

`cargo audit` against the RustSec advisory database.

| Date | Crates scanned | Advisories | Action |
|---|---|---|---|
| 2026-12-25 | 218 | 1 (RUSTSEC-2026-0459, SQLite in `libsqlite3-sys` 0.30.1, medium) | upgraded `rusqlite` 0.32 to 0.44 |
| 2026-12-25 | 217 | 0 | after the upgrade |

## Images that templates use

A template only names an image; nothing of it is in Freeway. For `s3`
(2026-12-30) three were compared:

| Image | Verdict |
|---|---|
| minio | not used: official images withdrawn, project archived, holes left open |
| SeaweedFS 4 | not used: two critical advisories of 2026-11-09 (admin access without a login) name no fixed version, several other ports are open by default, and it reports usage |
| VersityGW 1.12.0 | used: Apache-2.0, one port, no start without keys, every published advisory fixed in this version or before |

Its 104 libraries and packages were looked up in the OSV database. Found: six
advisories in Go 1.27.4 (published a day after the release; five let a client
waste memory or processor time, one is about outgoing requests through a
proxy), and four in BusyBox tools that no request reaches. None exposes data.
The template runs it as `nobody`.

## Security review

An independent review of the whole codebase by a separate Claude agent
(read-only, 2026-12-25) found no critical or high issues. Sixteen findings:
two medium, the rest low or hardening.

Fixed the same day, each with a test:

| Finding | Fix |
|---|---|
| Variables that cannot be decrypted were silently dropped and the app deployed without them | the deployment fails instead |
| An upload could hold millions of empty files (no byte cost) | at most 200,000 entries |
| A repository URL could carry a password or token, stored and logged in the clear | such URLs are refused |
| Static sites in containers served hidden files such as `.env` | hidden files are removed from the image |
| A Windows short name (`ENVIRO~1`) reached a hidden file in the built-in static server | the real path is checked again |
| Deleting a project left its builds and logs on disk | they are removed |
| A service deleted at the exact moment its deployment went live could leave the app running | checked again after the switch |
| Secret files were written, then restricted | created restricted (Unix) |
| Symbolic links in a cloned repository were followed on the host | links are removed after cloning |
| An image reference could contain `..` | refused |

Fixed since, both medium findings:

- Deployment logs are capped at 16 MiB each (SEC-4).
- Both listeners drop a client that does not send its request head within 15
  seconds and refuse connections past a ceiling of 4,096; the proxy streams
  request bodies instead of holding up to 8 MiB each in memory; a silent app
  is cut off after 5 minutes (SEC-5).

- Client-supplied `X-Forwarded-For` and `X-Forwarded-Proto` are dropped unless
  the connection comes from a proxy listed with `--trusted-proxy` (SEC-7).

Correction: an earlier version of this page said a connection that sits idle
after a completed request is never timed out. A test added since shows it is
closed after the request-head timeout (15 seconds by default).

- Uploads are written to disk as they arrive, and a service can have at most 4
  deployments waiting (64 on the whole server); past that, new ones get a 429 (SEC-6).

Every finding of the review is now either fixed or recorded as not a defect.

One finding was not a defect: the base domain is already lower-cased when the
server starts.

## Binary size after HTTPS (2026-12-26)

Release build for Windows, same machine and settings (`lto = "fat"`, one codegen unit, stripped).

| Build | Size |
|---|---|
| `dca1a4f` (HTTPS listener, certificates from a folder) | 11,901,440 bytes |
| `30c59fa` (plus ACME client, certificate parsing, redirect) | 13,126,656 bytes |

Automatic certificates cost 1,225,216 bytes, 10.3% more. One build each; the size of a build does not vary between runs.
