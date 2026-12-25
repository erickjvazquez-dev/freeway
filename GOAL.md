# freeway — goal and backlog

**North star:** anyone can run their own Railway: one Rust binary on a server
they control, where `freeway up` in an app's folder gives a live URL, safely, with
no downtime on redeploy.

Each item is done only when a test proves it. Items marked (owner) need a
decision or action from the owner and are not for the loop to settle.

## TOP PRIORITY


- [ ] SEC-2 Token management: create, list and revoke tokens from the CLI and API; show the admin token only once.
- [ ] SEC-3 Rate-limit failed logins on the API.
- [ ] P1 Proxy WebSocket and other upgraded connections.
- [ ] P1 Docker end-to-end test in the gate when an engine is available (today: `.ccf/hooks/qa.sh` only).
- [ ] P1 Process runtime: children must not outlive a server that is killed outright (Windows job object, Unix parent-death signal). A clean stop already stops them.

## Next

- [ ] TLS on the proxy with automatic certificates (ACME).
- [ ] Deploy on git push: webhook endpoint per service, with a shared secret.
- [ ] Restart policy for the process runtime (restart a crashed app with backoff).
- [ ] Detect a crashed container and mark its deployment (today only processes are watched).
- [ ] Resource limits per service (memory, CPU) on the docker runtime.
- [ ] Build cache and pruning of old images.
- [ ] Stream logs (server-sent events) instead of polling; keep runtime logs bounded (rotation).
- [ ] Health check for non-HTTP container services that is better than "stayed up 15 seconds".
- [ ] Pass variables to containers without putting them on the `docker run` command line.
- [ ] Streaming upload to disk instead of holding the tarball in memory.
- [ ] More templates: mysql, mongodb, minio.
- [ ] Roles: read-only and deploy-only tokens, per-project scope.
- [ ] Metrics per service (requests, status codes, CPU, memory) in the dashboard.
- [ ] Cron services and one-off commands (`freeway run`).
- [ ] Multiple replicas of a service behind the proxy.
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
- [x] Clean shutdown on Ctrl-C, SIGTERM or stdin close; a restarted server brings its apps back (tested).
