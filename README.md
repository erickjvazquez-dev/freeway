# ferro

Deploy apps to your own server: push a folder, get a URL.

ferro is a small, self-hosted platform in the spirit of Railway, written in Rust.
One binary is the server (API, deploy pipeline, reverse proxy, web dashboard)
and the command-line client. It stores everything in one SQLite file.

> Status: early. It works end to end on one machine and has a test suite, but it
> has not been run in production. See [What is missing](#what-is-missing).
> "ferro" is a working name.

## What it does

- **Deploy a folder** with `ferro up`. ferro works out how to build and start
  Node, Python, Rust, Go and static sites; a `Dockerfile` or `Procfile` overrides that.
- **Deploy an image or a git repository** as a service (`ferro add db --image postgres:16`).
- **No-downtime deploys.** The new version must start answering before traffic
  moves to it. If it never does, the old version keeps serving.
- **A URL per service**: `http://<service>.<project>.<base-domain>`, plus custom domains.
- **Variables** per service and environment, with references between services:
  `DATABASE_URL=${{postgres.DATABASE_URL}}`.
- **Environments** (production, staging, ...) with separate variables and deployments.
- **Private networking** between a project's containers, by service name.
- **Volumes**, **deploy logs**, **rollback** to an earlier build.
- **Templates**: `ferro add db --template postgres` (also `redis`).
- **A dashboard** on the API port.

## Quick start

```sh
cargo install --path .

# 1. Run the server (keep it running).
ferro server

# 2. In another terminal: log in to the local server.
ferro login

# 3. Deploy an app from its folder.
cd my-app
ferro init          # creates a project named after the folder
ferro up            # builds, starts, prints the URL
```

With the defaults, apps are served on port 8080 under `localhost`, for example
`http://my-app.my-app.localhost:8080`. Browsers resolve `*.localhost` to this
machine on their own. The dashboard is at `http://127.0.0.1:7878`; sign in with
the token in `~/.ferro/server/admin-token`.

## Runtimes

| Runtime | Each deployment is | Use it for |
|---|---|---|
| `docker` | a container (`docker`, or any compatible CLI via `--container-cli podman`) | real use |
| `process` | a plain child process on the host, **with no isolation** | trying ferro, tests |

`ferro server` picks `docker` when a container engine answers, otherwise
`process` (and says so). Force one with `--runtime`. Image services, volumes
mounted at a path, and private networking need the `docker` runtime. Under
`process`, a service with a volume gets a folder in `FERRO_VOLUME_DIR` instead.

## Commands

```
ferro server                     run the server
ferro login [--server URL --token T]
ferro init [name]                create a project, link this folder
ferro link <project> [service]   link this folder to an existing project
ferro up [--service name] [-d]   deploy this folder
ferro add <name> --image IMG | --repo URL | --template postgres|redis
ferro deploy [deployment]        deploy again, or roll back to an earlier deployment
ferro logs [-f]                  log of the latest deployment
ferro variables [set K=V ... | unset K ...]
ferro set --start CMD --build CMD --port N --healthcheck /path --volume /data
ferro domain [host] [--remove]   show addresses, attach or detach a custom domain
ferro environment [name]         list environments, or switch (creates it if new)
ferro status | list | down | delete [--project] --yes
```

Add `-e <environment>` to any command to work in another environment.

## How an app must behave

It must listen on the port in the `PORT` variable. ferro also sets
`FERRO_PROJECT_NAME`, `FERRO_SERVICE_NAME`, `FERRO_ENVIRONMENT_NAME`,
`FERRO_PUBLIC_DOMAIN` and `FERRO_PRIVATE_DOMAIN`.

A deployment goes live when the app answers. Set a health check path
(`ferro set --healthcheck /health`) to require a successful response from that
path instead; this is the stricter and recommended setting for containers.

## Running it on a real server

```sh
ferro server --api-addr 127.0.0.1:7878 --proxy-addr 0.0.0.0:80 --base-domain apps.example.com
```

Point a wildcard DNS record (`*.apps.example.com`) at the server. ferro does not
terminate TLS yet: put Caddy, nginx or a Cloudflare tunnel in front of the proxy
port for HTTPS, and keep the API port on loopback (reach it over SSH or a VPN),
because it is plain HTTP and its token gives full control.

## Security model

- Every API call needs a bearer token. Only a hash of each token is stored.
- Anyone with a token can run code on the server: that is what deploying is.
  There is one level of access for now.
- Under the `docker` runtime apps are isolated as far as containers isolate.
  Under the `process` runtime they run as the server's own user.
- App ports are bound to loopback; the proxy is the only way in.
- **Variables are stored unencrypted** in the SQLite file. Protect the data folder.

## What is missing

Tracked in [GOAL.md](GOAL.md). The larger gaps: TLS and automatic certificates,
WebSocket proxying, encrypted variables, more than one access level, deploy on
git push, resource limits, metrics, and running across more than one machine.

## Development

```sh
cargo test          # unit tests plus end-to-end tests against a real server
./.ccf/gate.sh      # format check, lints as errors, tests
./.ccf/hooks/qa.sh  # dashboard in a headless browser, then real containers (needs Docker)
```

## License

MIT
