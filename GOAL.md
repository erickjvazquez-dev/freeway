# freeway — goal and backlog

**North star:** anyone can run their own Railway: one Rust binary on a server
they control, where `freeway up` in an app's folder gives a live URL, safely, with
no downtime on redeploy.

Each item is done only when a test proves it. Items marked (owner) need a
decision or action from the owner and are not for the loop to settle.

## Standing rules (owner, 2026-12-25)

- **Coverage:** every line that can be tested is tested. Measured with `cargo llvm-cov`;
  the floor in `.ccf/coverage-floor` only moves up. Lines that cannot be reached by a
  test are listed with the reason, never hidden.
- **Performance:** measure first (`examples/bench.rs`), change, measure again with the old
  and new binaries alternated. Record both in `docs/quality.md`. No claimed gain without numbers.
- **Reuse:** prefer an existing, working library over new code, but only after
  `cargo audit` is clean for it and a security review of how it is used.
- **Honesty:** a skipped check is reported as skipped, a red gate is never committed.

## TOP PRIORITY

### Real test: deploy context-forge with Freeway (owner, 2026-12-26)

The owner's direction: deploy his own repos with Freeway, starting with `context-forge` (on Railway today), and iterate until Freeway matches or surpasses Railway. Gaps found on the way go here first.

- [x] REAL-1 `freeway up` failed on the first try: the CLI reused a connection the server had closed while the folder was packed. The CLI now lets go of quiet connections after 2 s. Probe: 1 of 60 requests timed at the server's limit failed before, 0 of 60 after.
- [x] REAL-2 context-forge is live on a local Freeway server (docker runtime), 2026-12-26: `/v1/health` 200 through the proxy; it kept serving through a hard kill and restart of the server; a redeploy took 11 s with cached layers and 422 of 422 requests sent during it returned 200. Four builds before that failed on TLS errors from this machine's network during pip downloads.
- [x] REAL-6 Images, volumes and networks piled up for ever (46 images and 15 volumes on this machine after the test runs; every context-forge deploy added a tag on a 12 GB image). Old images are removed on deploy (the live one and three to go back to stay), and deleting a service or project removes its images, volumes and networks. Checked in the container QA.
- [x] REAL-9 context-forge deployed straight from its private GitHub repository (`freeway add from-git --repo … --branch master`), 2026-12-26: cloned, commit shown in the log, settings read, live in 15 s with cached layers, `/v1/health` 200. Over two repository checks with nothing new, no deployment was started. Not shown on the real repository: a new commit being picked up (that needs a push to it; covered by the unit test against a local repository).
- [x] REAL-10 Deploy on a new commit, seen on the real repository (2026-12-26): the recorded commit of the from-git service was set one behind in the test database; within 24 s the repository check compared the commits, found a watched path changed (`server/tools/smart_query.py`), and deployed without anyone asking. The 13 watch patterns of context-forge were read from its `railway.toml`. An existing database was upgraded on start. Not seen on the real repository: a commit being skipped (its latest commit changes a watched path); the test against a local repository covers that.
- [x] REAL-11 `freeway deploy` and `freeway logs` take no `--service`; working on a second service of a project means linking another folder. Fixed: `-s/--service <name>` on every command.
- [x] REAL-7 context-forge keeps its data in `/data`, which Railway holds in a volume set in its dashboard. On Freeway it needs `freeway set --volume /data`; nothing tells the user. Say so when a Dockerfile sets a data folder or declares `VOLUME`. Done: the deploy log names the data folders a Dockerfile declares (`VOLUME`, `…DATA_DIR=`) when the service has no volume, with the command to add one.
- [x] REAL-17 Preview seen on context-forge (2026-12-26), with signed pull_request notices sent by hand to the local server (no pull request was opened on the real repository): a notice from a fork was ignored; `opened` for branch `master` created `pr-9001`, built it and answered 200 on its own address after 38 s (two copies, as the service is set); production kept answering; `closed` removed the environment and its containers. A first try naming a branch that does not exist failed at the clone, as it should, but nothing told the sender why: a failed preview is only visible in `freeway status`/logs for that environment.
- [x] REAL-16 Usage history seen on context-forge (2026-12-26): four minutes after the server started, the dashboard's service page showed memory 1.5 GiB and processor 1.1% of one core over 4 samples for the two-copy service; screenshots taken in light and dark mode and looked at.
- [x] REAL-15 Schedules and replicas seen on context-forge (2026-12-26): an every-minute `freeway cron` job ran in the app's image and was listed as ok 32 s later; `set --replicas 2` and a redeploy started and health-checked a second copy before going live, 8 of 8 requests answered, `stats` showed 1.6 GiB of 4.0 GiB (two copies, 2 GiB limit each), and with the second copy stopped 8 of 8 requests were still answered. The test schedule was removed afterwards.
- [x] REAL-14 Limits, usage and one-off commands seen on context-forge (2026-12-26): `freeway stats` showed 777 MiB of 31.3 GiB before a limit; `freeway run -- python -c …` printed the image's Python version and the app's data folder variable; after `set --memory 2048 --cpus 2` and a redeploy the container carried both limits, `stats` showed 798 MiB of 2.0 GiB, and health answered 200.
- [x] REAL-13 HTTPS and the volume note seen on context-forge (2026-12-26): with a test certificate in the certs folder, `/v1/health` answered 200 over HTTPS with the certificate verified; a host with no certificate got no connection; plain HTTP still worked. The redeploy log said the app keeps data in `/data` with no volume and gave the command. HTTP/2 over TLS was not observed (this curl spoke HTTP/1.1).
- [x] REAL-12 Webhook seen on the real repository (2026-12-26), timed check off: unsigned and wrongly signed notices got 401; a signed notice with nothing new started nothing; with the recorded commit set one behind, 25 s passed with no deploy, then a signed notice deployed the newer commit and the app answered 200.
- [x] REAL-8 A build that fails on a network error is not tried again. Offer `freeway up --retries N`, or retry once when the build log shows a download error. Done for image builds: two more tries when the output shows a network error (5 s, then 20 s). Not done: the process runtime's install steps.
- [x] REAL-3 The health check path and timeout of `railway.toml` / `railway.json` are used when the service has none of its own (tested end to end). Not read yet: start and build commands, `dockerfilePath`, watch patterns, restart policy.
- [x] REAL-4 The port a Dockerfile `EXPOSE`s is used when the service has no port set (unit-tested; not yet seen on a real container, since context-forge uses 8080, which was already the default).
- [x] REAL-5 `.freeway.json` appeared as an untracked file in the app's repository. `init`, `link` and `up` now list it in the repository's own `.git/info/exclude` (local, never committed) and say so once.


- [x] FLAKE-2 CI failed once (3ec9eee, Ubuntu): an app found its port taken ("Address already in use") between freeway picking it and the app binding it, with 15 test servers starting apps at once. A start that fails with that message is now tried once more on another port (first copy only, not extra copies). The window itself remains: the port is still picked by binding and releasing it.
- [x] REAL-18 Preview with what the app talks to (2026-12-28, context-forge + a redis service): a signed pull_request notice sent by hand gave `pr-9003` with the app and its own redis both active in 36 s, app health 200; on close no container, volume or network of the preview was left (the first trial left the network; fixed). Image services come along empty with production's variables; services built from a repository or an upload do not. Not tested: a notice from GitHub itself.
- [x] REAL-19 The health check sent an HTTP request to a redis service, which redis logged as a possible attack, and such a service took 15 s to go live. A container with no health path is now checked by a connection that must be kept open, with no request sent. Measured on the redis service of the test project: 15.6 / 15.8 s and one warning per deploy before, 0.7 / 0.9 s and none after.
- [x] REAL-20 `freeway shell` (2026-12-28): a shell in a new container of the live build with the service's variables, volume and network. Seen on context-forge: `cd` and a variable set on one line held on the next, Python 3.11.18 answered, the project's redis answered PONG by name, 0.9 s for six lines; a shell stopped mid-command left no container after 1 s. Limits: it is not the running container; no terminal, so no prompt, no line editing and no full-screen programs; 1 hour and 16 shells at most. Not done: a shell inside the running container, a real terminal.
- [x] REAL-21 A database reached from outside (2026-12-28, the redis of the test project): `freeway set --tcp-port 16379` and four seconds later a PING from the host got +PONG in 7 ms; it still answered after a redeploy; a second service asking for the same port was refused; `--tcp-port 0` closed it. Limits: production only; the port is opened on the proxy's address with no allow-list; with several copies it reaches the first.
- [x] REAL-22 A build whose image was removed from outside (2026-12-28, after old test images were deleted by hand): a rollback to it made the engine try to fetch `freeway/<service>:<deployment>` from a public registry (refused there, the live app kept serving). Freeway never fetches its own builds now, and says the build is gone and to deploy again. Seen on the real case; the missing-image case has no automated test.
- [x] PERF-2 Copies of a deployment start together, four at a time: the two-copy deploy of context-forge went from 59.8 s to 22.5 s and 23.2 s (docs/quality.md). Not measured: more than two copies.
- [x] REAL-23 Sleep when idle (2026-12-29, context-forge on the test server, `--sleep-after 1`): asleep 76 s after its last request (checked every 15 s); the request that woke it was answered with 200 after 11.8 s, of which 9.5 s is the app's own start; the next took 5 ms. A request being answered, a response still being sent and an open WebSocket all count as in use. Not measured: the memory given back, a service with several copies, more than one request arriving while it wakes.
- [x] REAL-24 A shell in the running container left its commands behind (2026-12-29, the context-forge test container): `sleep 311` started through `docker exec -i` was still running 4 s after the client was killed. Everything such a shell starts now carries a mark in its environment and is stopped when the shell ends, also after a clean exit. The container QA checks that nothing is left, and with the cleanup taken out that check fails (1 command left), so it is a real guard.
- [x] REAL-25 After a restart of the machine nothing started the server again (2026-12-29: the machine restarted at 08:55; the apps' containers came back with Docker, but both local servers stayed down until someone started them at about 19:22). Once the test server was started, both context-forge apps answered 200 within about 2 s from the same containers, nothing deployed again, so the server was the only missing piece. `freeway server <settings> --print-unit` now prints a systemd unit for those settings (Linux only). Shown under a real systemd in a throwaway container: `systemd-analyze verify` clean, the server active and answering as the unprivileged user, listening on port 80, a new process and 200 again within 6 s of `kill -9`, and active with 200 after a restart of the container. On the docker runtime it is checked on every push under the CI runner's own systemd (`.ccf/hooks/unit-qa.sh`, first run green on 356e53e): the unit is enabled, a site is deployed under it, and after `kill -9` of the server and after a restart of the service the site is served again by the same container. Not shown: a restart of a real machine, anything for Windows or macOS (still open).
- [x] REAL-26 On Windows a stopped command could go on (2026-12-29; the gate went red once on "the command went on after its reader left", with no change since the last green run). `taskkill /T /F` ends children before the shell and reaches only processes whose parent is alive. Measured with every processor busy, 100 stops each: the shell ran its next step in 47 without the fix and 0 with it; and a process whose parent had ended survived the stop every time (now a test, which fails without the fix). Each command is now put in a Windows job object, and stopping it ends the whole job; the old stop stays as a second step for what the shell starts in the instant before it is in the job. Process runtime on Windows only; Linux signals the whole process group.
- [x] REAL-27 Apps (not one-off commands) on the Windows process runtime were still stopped with `taskkill /T` alone. Shown with three tests that fail without the fix: a process whose parent had ended went on after the app was stopped, after the app ended by itself, and after its supervisor was killed outright. Each app is now in a job object owned by its supervisor, and the job ends with the supervisor however that ends. Consequence: on Windows, what an app's start command leaves in the background ends when the app's own process ends. Not covered: what the shell starts in the instant before it is put in the job.
- [x] REAL-28 Waking a sleeping service with two copies turned requests away (2026-12-29, from-git on the test server, two copies, `--sleep-after 1`): of eight requests arriving at once while it was asleep, four got a 502. The wake started both copies but waited only for the first to answer, then shared requests between both. It now waits for every copy: the same eight requests all got 200 (13.8 s, the app's start). With one copy (context-forge) eight at once had all got 200 from a single wake before the change. The container QA sends six at once at a sleeping two-copy service; not shown: that this check fails without the fix (its test app starts in under a second). Memory given back while asleep, measured on the same service (one run): its two containers used 1,563 MiB awake; the engine's machine had 26,514 MiB available awake, 28,103 asleep (+1,589) and 26,668 once woken.
- [x] QA-1 The container QA ran its parts one after the other. The dashboard and certificate checks now run beside the main part, and the app that has to crash is deployed early. Same 82 checks, in CI (one run each, 066b362 and 0d36540): the script from about 340 s to about 230 s, the containers job from 377 s to 273 s, the coverage job from 419 s to 307 s.
- [x] REAL-29 The static file server answered "404 Not found" for a file it could not read for any reason. On Windows a file another program holds for a moment (a virus scanner on a file just written) then looked missing. Such a file is now waited for, up to half a second, and a file that still cannot be read is a 500 with a line in the app's log. The test fails without the fix (404) and passes with it. It fits a failure seen once on 2026-12-30 (`/migrated.txt` "Not found" right after a pre-deploy command wrote it), but that it was the cause is not shown.
- [x] CLI-1 `freeway stats | head -1` ended in a panic when the reader closed the pipe, as did any command that prints. A command now ends without a word and with exit code 141, as a program stopped by a closed pipe does. The server had the same fault and it was worse: started with nobody reading its output it did not come up at all, and later prints could have ended it or skipped its clean shutdown. It now goes on. Both tests fail without the fix.
- [ ] FLAKE-2 Seen once in the container QA (2026-12-28): an app that exits every 4 s was not marked crashed within 120 s (three checks of that one step failed). The next run of the same code passed. Cause not found; the failed run's output was not kept. The QA now keeps its output and the server's log on every run (`target/qa-last.log`, `target/qa-last-server.log`); find the cause if it recurs.
- [ ] FLAKE-3 Seen once on Windows (2026-12-30, gate red): in `apps_do_not_outlive_a_server_that_was_killed` one of two apps just deployed did not accept a connection within 500 ms, before the server was killed. Not reproduced: 8 runs of the test alone, 8 suite runs two at once, 8 four at once. Cause not found. The test now says which app, the error, whether a second try works, the port now in use and the app's log.
- [ ] FLAKE-1 Seen once on Windows (2026-12-26): after a failed deploy the old version answered 502. Not reproduced in 52 further runs; the test now prints status and logs when it happens. Find the cause if it recurs.
- [ ] COV-1 Coverage campaign. Floor 92 (CI on Linux 94.74%, Windows 93.37%, tests and container QA together). Left: `cli.rs` and the rest of `server/runtime.rs`.
- [ ] PERF-1 Proxy speed. Done: hyper client instead of reqwest (likely 5–10% faster, see docs/quality.md). Left: measure on a quiet machine; look at per-request allocations (URL string, header copies); the proxy does each request twice, so the ceiling is about half of direct speed.



## Where Freeway stands against Railway

From my knowledge of Railway, not checked against its current documentation. "Yes" means tested here.

| Railway has | Freeway |
|---|---|
| Deploy a folder from the CLI | Yes |
| Dockerfile builds; automatic builds for Node, Python, Go, Rust, static | Yes (fewer languages detected) |
| Variables, references between services, encrypted at rest | Yes |
| Environments | Yes |
| Volumes | Yes (no backups) |
| Health checks, restart on crash | Yes |
| Rollback | Yes (last three builds) |
| Deploy logs | Yes: followed live from the CLI across deployments and in the dashboard; `freeway logs --grep TEXT [-i]` shows only the lines with a text and the dashboard has a search box over the log (plain text, one deployment at a time) |
| Private networking between services | Yes on docker (network alias) |
| Config in the repository (railway.toml) | Partly: health check only |
| Database templates | Partly: postgres, redis |
| Custom domains | Yes |
| Automatic HTTPS for app domains | Yes: certificates from Let's Encrypt or any ACME authority, renewed automatically (`--acme`); tested against a test authority, not yet against Let's Encrypt itself. HTTP is redirected to HTTPS once a name has a certificate. No wildcard certificates (needs DNS-01) |
| Deploy on git push (GitHub) | Partly: the server checks each repository every minute and deploys a new commit; and `freeway webhook` gives a signed endpoint for instant deploys (GitHub signature format only) |
| Preview environments per pull request | Partly: `freeway webhook --previews` deploys each same-repository pull request to `pr-<number>`, starts the project's image services (a database, a cache) in it, empty, and removes everything on close; services built from another repository do not come along; GitHub only, and not yet tried with a notice from GitHub itself |
| Watch paths (skip deploys that change nothing that runs) | Yes, from `railway.toml` |
| Pre-deploy command (migrations) | Yes, from `railway.toml` |
| Cron jobs, one-off commands with the service variables | Yes: `freeway run` and `freeway cron` (Railway runs a cron as its own service; here it is a command in an existing one) |
| A shell in the service (`railway ssh`) | Partly: `freeway shell` is a shell in a new container of the live build with its variables, volume and network, and `freeway shell --running` is one inside the running container (docker runtime); no terminal (no prompt, no full-screen programs) |
| Metrics (CPU, memory, requests) | Partly: live usage, a day of per-minute history with network and disk totals, request counts, 4xx and 5xx counts and answer times counted by the proxy on both runtimes, charts for the last hour in the dashboard (processor, memory, network, requests, answer time); alerts to a web address on failures and crashes; none on thresholds; no percentiles |
| Resource limits | Yes on docker: `freeway set --memory` and `--cpus` |
| Replicas, more than one machine, regions | Partly: `--replicas N` on one machine (docker runtime); no second machine, no regions |
| TCP proxy for non-HTTP services from outside | Yes: `freeway set --tcp-port N` opens a port on the server for the service (production only; you choose the port, Railway assigns one) |
| Sleep when idle | Yes on the docker runtime: `freeway set --sleep-after MINUTES`; the container is stopped and kept, and the next request starts it and waits. Not on the process runtime, and not for a service with a public TCP port |
| Teams and roles | Partly: tokens with a role (`admin`, `deploy` for CI, `read`); neither of the last two can read variables; a token can be for one project only (`--project`). No users |
| Hosted for you, billing | Not a goal: Freeway is self-hosted |

Where Freeway is already ahead: one binary with no account, runs on your own machine at no cost, a process runtime that needs no container engine, and it reads a Railway project as it is.

Order of work toward parity: automatic HTTPS, deploy on git push, watch paths and pre-deploy command (both in railway.toml), metrics and resource limits, cron and one-off commands, then replicas.

## Next

- [x] TLS on the proxy with automatic certificates (ACME); tested against a test authority, not Let's Encrypt itself.
- [ ] Deploy on git push, next steps: a per-service switch to turn it off; other environments than production.
- [x] Resource limits per service (memory, CPU) on the docker runtime.
- [ ] Build cache limits (the engine's build cache is never pruned).
- [x] Logs without polling: `freeway logs -f` holds one request open until there is something new (a line shows after a median 46 ms where it took 337 ms, see docs/quality.md) and goes on into the deployment that replaces the one it follows. The dashboard follows the same way since 2026-12-29: a line shows after 108 to 125 ms where polling took 1455 to 1540 ms, and a quiet log costs no requests.
- [x] Health check for non-HTTP container services: a connection that must be kept open, no request sent (REAL-19).
- [ ] More templates: mysql, mongodb, minio.
- [x] Roles: read-only and deploy-only tokens (`freeway token create NAME --role read|deploy`). The check is one function over method and path that refuses what it does not know; the last token that may do everything cannot be revoked.
- [x] Tokens scoped to one project: `freeway token create NAME --project P [--role R]`. Such a token sees and changes only that project, cannot make projects or manage tokens, and goes when the project is deleted. Paths with percent-encoding are refused to every limited token, so a name cannot read one way to the check and another way to the handler.
- [x] Metrics per service (requests, status codes, CPU, memory) in the dashboard. Requests, 4xx, 5xx and answer times are counted by the proxy on both runtimes, kept a day, shown by `freeway stats`, `GET /services/{id}/requests/history` and the service page; CPU and memory are for containers only.
- [x] Cron services and one-off commands (`freeway run`, `freeway cron`).
- [x] Previews of pull requests: signed `pull_request` webhook events create `pr-<number>` (production's variables copied), build the request's branch, redeploy on push, and remove everything on close; forks, bad branch names and more than 20 previews per project are refused. Tested with a real local git repository and the HTTP route. Not done: delivery from GitHub itself not seen; other services of the project are not deployed into the preview; no comment back on the pull request; GitLab.
- [x] Usage history: sampled once a minute for services in containers, kept a day in SQLite, `GET /services/{id}/usage/history?minutes=`, two charts on the dashboard's service page (checked in a headless browser, including keyboard reading and the table), a summary line in `freeway stats`. `freeway stats` also shows network in/out and disk read/written since the containers started, added up over copies (2026-12-28; container QA sees real figures). Network totals are kept with each sample and the last-hour line of `stats` sums them, counting a restart of the counters correctly (2026-12-28). The dashboard shows a third tile, network a minute, on the same hour as the other two (2026-12-28; browser checks, and seen with real context-forge data in light and dark). Disk totals are kept with each sample too and summed in the last-hour line of `stats` (2026-12-28; not on the dashboard). Not done: longer than a day, the process runtime.
- [x] Multiple replicas of a service behind the proxy: `freeway set --replicas N` (up to 16, docker runtime, not with a volume). Each copy is health-checked before the deployment goes live; requests take turns; a copy that is not accepting connections is passed over; `stats` adds the copies up. Container QA runs two copies, sees both answer, stops one and sees no failed request. Not done: copies on the process runtime; a copy that keeps crashing is now taken out of rotation and logged while the others serve (2026-12-26; this now holds for the first copy too: the next copy takes over its port, and only when the last one goes is the deployment marked crashed; container QA now crash-loops a real first copy and sees the other answer every request; a copy stopped by hand with `docker stop` is taken out at once and said so, instead of five restarts that never happened being logged); a copy whose app hangs while its port stays open still gets its turn.
- [x] Alerts: `freeway alerts set URL` (one address a project) is POSTed to when a deployment fails or a service crashes for good. Tested with receivers on this machine: unit tests (once per change, message shape, three tries, no redirect, sealed, permissions) and end to end (a failed deploy and a crash on server restart give one message each; a successful deploy and a removed address give none). A message waiting for its next try holds up no other, and what is being deleted raises no alert (unit tests; the deletion was not reproduced on a running server). The crash after repeated exits is tested through `app_exited` in a unit test, not end to end. Not tested: Slack or Discord themselves, an HTTPS receiver, the waits of 5 and 30 s at their real length. Messages waiting to be retried are lost if the server stops.
- [ ] More than one machine.
- [ ] Release binaries and an install script.

## Owner decisions (owner)

- [x] Product name: Freeway (chosen by the owner, 2026-12-25). Whether the name is free of conflicts is unchecked.
- [x] Published at github.com/erickjvazquez-dev/freeway, public (owner, 2026-12-25).
- [x] License: MIT (confirmed by the owner, 2026-12-25).

## Done

- [x] Single binary: server, CLI, dashboard.
- [x] Deploy a folder, an image or a git repository; build detection for Node, Python, Rust, Go, static.
- [x] No-downtime switch; a failed deploy leaves the old version serving.
- [x] Reverse proxy by hostname; custom domains; environments; variables with references.
- [x] Volumes, private networking, rollback, postgres and redis templates.
- [x] End-to-end tests against a real server (process runtime).
- [x] QA hooks: dashboard in a headless browser; static, Node and redis deploys on real containers.
- [x] A service deleted mid-deploy does not leave its app running (regression test).
- [x] SEC-1 Variables are encrypted at rest (XChaCha20-Poly1305, key file beside the database, bound to their row).
- [x] HTTPS listener (`--tls-addr`): certificates read from `<data-dir>/certs` by host name, wildcard one level, reloaded when the files change, mismatched key refused; apps see `x-forwarded-proto: https`. Tested with generated certificates. Uses rustls with ring (no post-quantum key exchange).
- [x] `freeway cron`: commands in a service on five-field schedules (UTC), own parser and date arithmetic checked against a slow reference for four years of days; a run is noted before it starts (no double run after a restart), overlapping runs are skipped, last result and the end of its output are kept. Container QA waits for a real firing. Not done: time zones, `@daily` names, a history of runs.
- [x] `freeway run -- <command>` runs one command in the live build with the service's variables, volume, network and limits (15 min limit, output returned, nothing left behind). `preDeployCommand` and `startCommand` from `railway.toml` are used; a failing pre-deploy command fails the deployment before the old version is touched. E2e on the process runtime and container QA on docker. Output is shown while the command runs (2026-12-28; e2e on the process runtime checks the first line arrives before the last). Interrupting the CLI stops the command and what it started (e2e on the process runtime; seen on a real context-forge container, gone within a second). Not done: interactive shells.
- [x] Resource limits (`--memory`, `--cpus`) on containers and live usage (`freeway stats`, `GET /services/<id>/usage`). Container QA checks the limits on the real container and usage reported against the limit. Not done: limits for the process runtime, usage history, usage in the dashboard.
- [x] Plain HTTP is redirected (308) to HTTPS for a name with a certificate, unless `--keep-http` or a trusted proxy says it already was HTTPS; addresses shown are `https://` for such names. Checked in the ACME QA.
- [x] ACME (`--acme`): certificates got and renewed over HTTP-01 for every served name, account kept, failed names retried after an hour, a new pair checked before it replaces the old one. `.ccf/hooks/acme-qa.sh` gets a real certificate from Pebble in a container and verifies the served chain with openssl. Not tested: Let's Encrypt itself (needs a public server), and a renewal over time (only the date rule is unit-tested).
- [ ] HTTPS follow-ups: DNS-01 for wildcards; a certificate for the API/dashboard.
- [x] Webhook: `POST /hooks/<service>` with a GitHub-style HMAC-SHA256 signature makes the server check that repository at once. Secret stored encrypted, shown once, replaceable, removable. Tested with GitHub's documented example signature. Not tested: a delivery from GitHub itself (this machine is not reachable from it). Not done: GitLab's token header.
- [x] Watch paths: `watchPatterns` in `railway.toml` / `railway.json` decide whether a new commit is deployed. Only file lists are fetched to compare commits (1.7 s and 250 KB on the context-forge repository). If the comparison fails, the commit is deployed.
- [x] A service with a repository is deployed again when its branch has a new commit (checked every 60 s, `--repo-poll`; unit-tested against a local repository). A commit whose build failed is not retried.
- [x] Container variables are kept off the `docker run` command line (private file removed after start; values of several lines through the command's environment). Exception: a value of several lines under a name the engine command reads itself, such as `PATH`.
- [x] Containers: one that stops five times in a row without running for a minute is marked crashed, removed and taken out of the proxy (checked in the container QA).
- [x] Containers: output printed after the engine restarts a crashed container is kept in the logs, with a line saying it was restarted (checked in the container QA, which runs in CI).
- [x] An app whose supervisor is killed outright is stopped by the server (from a process-id note the supervisor keeps) and started again, so nothing runs unwatched.
- [x] Process runtime: an app that exits on its own is started again after 1, 2, 4, 8 then 16 seconds; after five exits in a row it is marked crashed. Staying up for a minute resets the count.
- [x] Rollback: the last three replaced builds of a service are kept, so `freeway deploy <id>` brings an earlier deployment back.
- [x] Container deployment checks run in CI on every push (static site, redis, Node app, dashboard); a skip there is a failure.
- [x] PERF-0 Benchmark comparison script (5 alternated rounds, median and range); spread is now about 5%. The security work cost no measurable speed.
- [x] Apps on the process runtime stop when the server dies, even if it is killed outright (each runs under `freeway supervise`). Test fails on the old code, passes on the new.
- [x] WebSocket and other protocol upgrades pass through the proxy (checked with a real WebSocket app on the process runtime).
- [x] SEC-2 Tokens can be created, listed and revoked from the CLI and API; the last token cannot be revoked. The `admin-token` file is kept on purpose (owner-only), because `freeway login` on the same machine reads it; revoke the admin token after creating another to retire it.
- [x] SEC-3 Failed logins are limited to 20 a minute per address; a locked-out address gets 429 even with a correct token.
- [x] SEC-6 Uploads stream to disk (peak memory on a 150 MiB upload: 234 MB → 19 MB); queue limits per service and per server.
- [x] SEC-7 Forwarded headers are believed only from proxies listed with `--trusted-proxy`.
- [x] SEC-8 Idle keep-alive connections are closed (was already the case; now proven by a test).
- [x] SEC-5 Request-head timeout and connection ceiling on both listeners; proxied bodies are streamed; silent apps are cut off.
- [x] SEC-4 Deployment logs are capped (16 MiB by default); a timed-out build step stops everything it started.
- [x] Security review by a separate agent: 10 findings fixed with tests, 4 tracked above (docs/quality.md).
- [x] First performance pass, measured: proxy throughput 4.5x to 7x, redeploy 17% to 38% faster (docs/quality.md).
- [x] Dependency audit in the loop and in CI; SQLite advisory RUSTSEC-2026-0459 cleared.
- [x] Coverage measured (83.69% of lines) with an enforced floor.
- [x] Clean shutdown on Ctrl-C, SIGTERM or stdin close; a restarted server brings its apps back (tested).
