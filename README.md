# freeway

Deploy apps to your own server: push a folder, get a URL.

freeway is a small, self-hosted platform in the spirit of Railway, written in Rust.
One binary is the server (API, deploy pipeline, reverse proxy, web dashboard)
and the command-line client. It stores everything in one SQLite file.

> Status: early. It works end to end on one machine and has a test suite, but it
> has not been run in production. See [What is missing](#what-is-missing).

## What it does

- **Deploy a folder** with `freeway up`. freeway works out how to build and start
  Node, Python, Rust, Go, Ruby, PHP, Java, Elixir, Deno, static sites and a `start.sh`; a `Dockerfile` or `Procfile` overrides that. The version is the one the app asks for (`.nvmrc`, `.node-version`, `engines`, `.python-version`, `runtime.txt`, `requires-python`, `go.mod`, `.ruby-version`, `Gemfile`, `composer.json`, `pom.xml`, `build.gradle`, `mix.exs`); without one, Node 24, Python 3.13, Go 1.27, Ruby 3.4, PHP 8.4, Java 21, Elixir 1.18.
- **Deploy an image or a git repository** as a service (`freeway add web --image nginx:1`). The port is the one the image names; with several, or none, `--port` says which. A start command, if set, takes the place of the image's own entry point and runs in `sh`.
- **No-downtime deploys.** The new version must start answering before traffic
  moves to it. If it never does, the old version keeps serving. The version
  that is replaced gets up to 30 seconds to finish the requests it is
  answering, and is then asked to end. A service with
  a volume is the exception: two versions must not have the same data open, so
  the running one is stopped first, HTTP requests wait for the new one, and the
  old one is started again if the new one never answers.
- **A URL per service**: `http://<service>.<project>.<base-domain>`, plus custom domains.
- **Variables** per service and environment, with references between services:
  `DATABASE_URL=${{postgres.DATABASE_URL}}`, or to its own as `${{KEY}}`; a reference inside what is referred to is followed.
- **Environments** (production, staging, ...) with separate variables and deployments.
- **Private networking** between a project's containers, by service name.
- **Volume backups**: `freeway backup` stops the app cleanly while requests wait, copies its volume and starts it again; `freeway backup restore ID` unpacks the data into a second volume while the app runs, backs up what is there, and only then changes over; if anything fails before that, nothing has changed. It needs disk space for both. `freeway backup schedule "0 3 * * *" --keep 7` does it every night at 03:00 UTC and keeps the last seven; one that was missed because the server was off is made when it is back, and one that fails is sent to the project's alerts address. The files stay in the server's data folder, which is no help if that disk is lost: start the server with `--copy-backups-to FOLDER` (see [Losing the server's disk](#losing-the-servers-disk)). `freeway backup download ID FILE` saves one by hand, and `freeway backup upload FILE` takes it in again, on this server or another. It works on both runtimes, and a backup made on one can be restored on the other. On the process runtime on Windows an app is ended without being asked first, so what it had not yet written is not in the backup, and a backup with symbolic links in it can only be restored there by an account that may create them. (Postgres, MySQL and MongoDB keep their passwords in their data: after restoring into a new service, set its password variables to those of the old one.) They are not encrypted, only an admin token can fetch them, and deleting the service deletes them (not their copies in the second folder). No `freeway run` or scheduled command starts meanwhile; one that is already running is not stopped. Docker runtime only. All of this is in the dashboard too, on the page of a service with a volume.
- **A limit on the build cache**: Docker keeps the steps of every image build and by default does not give the space back. `freeway server --build-cache-gb 20` removes the oldest of it after each deploy, down to 20 GB; what an existing image uses is not counted. It is off unless you set it, because Docker has one build cache for the whole machine: it also removes what your other projects have cached, which they then build again. It needs a Docker that knows `docker builder prune --max-used-space`; one that does not is said in the server's output.
- **Volumes**, **deploy logs**, **rollback** to an earlier build.
- **Deploy on push**: a service created from a repository is deployed again when its branch gets a new commit. The server checks every minute (`--repo-poll`), so it works on a machine the git host cannot reach. `freeway set --deploy-on-push off` turns this off for one service: its commits then wait for `freeway deploy`, or are deployed when you turn it on again (previews of pull requests have their own switch). Other environments are deployed by hand until they get a branch of their own: `freeway environment staging`, then `freeway branch develop`, and from its first deploy on staging follows `develop` while production follows the service's branch; `freeway branch` lists them. With `watchPatterns` in `railway.toml`, a commit that changes none of those paths is skipped. For a deploy the moment you push, `freeway webhook` prints an address and a secret to add as a webhook on GitHub, GitLab, Gitea or Forgejo; the server must be reachable from there. A push notice is accepted only with a valid signature (HMAC-SHA256), or from GitLab with the secret itself (its field "Secret token"; its newer signing tokens are not supported, so use an HTTPS address), and its contents are not trusted: it only makes the server check the repository at once.
- **Builds survive a flaky network**: an image build that fails on a network error (a dropped download, a registry rate limit) is tried again twice; a build that fails because the app is broken is not.
- **Data that would be lost is pointed out**: if an app's Dockerfile or image declares a data folder and the service has no volume, the deploy log says so and gives the command to add one.
- **Automatic HTTPS**: `freeway server --tls-addr 0.0.0.0:443 --proxy-addr 0.0.0.0:80 --acme letsencrypt` gets a certificate for every name an app is served at and renews it in the last third of its life. The name must point at the server and port 80 must reach it (the HTTP-01 check). `--acme` also takes `letsencrypt-staging` or the address of any ACME directory; `--acme-ca-file` trusts a private one. A name that fails is tried again an hour later. Once a name has a certificate, plain-HTTP requests for it are sent on to HTTPS (`--keep-http` turns that off), and `freeway status` and `freeway domain` show its `https://` address.
- **Or your own certificates**: put `<host>.crt` (certificate chain) and `<host>.key` in `<data-dir>/certs`; `_.example.com.crt` covers every name one level under `example.com`. A replaced pair is picked up without a restart.
- **Limits and usage**: `freeway set --memory 512 --cpus 1` caps what each copy of a service may use (swap is capped with memory, so the limit is a real one). Plain processes are held to it on Windows, and on Linux when the server has a control group of its own, as the systemd unit from `--print-unit` gives it (print it again if yours is older than this); elsewhere, and on macOS, the limits are not applied and the app's log says so. One-off commands of plain processes are not limited. `freeway stats` shows what a service is using against its limit (the whole machine where it has none), with the network and disk traffic since it started. For plain processes disk traffic is left out on Windows, and the network traffic of one process is not known.
- **Previews of pull requests**: `freeway webhook --previews` makes the service's webhook also accept pull request events (on GitLab: merge request events). Each pull request from a branch of the repository is built from that branch and deployed to an environment of its own (`pr-<number>`, at `service.pr-<number>.project.<domain>`), starting with production's variables. A push to the pull request deploys it again; closing it removes the environment, its builds and its logs. Pull requests from forks are not deployed, since their code would run with your variables. The rest of the project comes along: databases and other images start empty, services from the same repository are built from the pull request's branch, and services from other repositories from their usual one. All of them, workers too, start with production's variables, so one that acts on something outside the project does so twice. A service whose files were uploaded runs the build production runs, in a container of its own; on a server without containers it is left out, as both would write to the same folder.
- **Usage over time**: what each running service uses is sampled once a minute and kept for a day. The service page in the dashboard shows memory, processor and network traffic over the last hour, with each minute readable by pointer or arrow keys and as a table; `freeway stats` adds a one-line summary of the hour.
- **Requests**: the proxy counts what it answers for each service, on either runtime: how many requests, how many were refused (4xx) or failed (5xx), and how long the answers took (the time until the answer began, so waking a sleeping service is in it): the average, the slowest, and the time 95% of them stayed within, which is at most an eighth too high and is left out while the hour holds requests from before Freeway kept it. The counts are kept a minute at a time for a day, and are stored when the server is stopped cleanly. `freeway stats` sums up the last hour, the service page in the dashboard charts it with a table, and `GET /api/v1/services/<id>/requests/history?minutes=` returns it. Addresses nothing is deployed at, certificate checks and redirects to HTTPS are not counted.
- **A port for a database**: `freeway set --tcp-port 5432` opens that port on the server and passes plain TCP to the service, for anything that is not HTTP. It works within seconds, without a deploy, follows the service across deploys, and `--tcp-port 0` closes it. The port is opened on the address the proxy listens on, and anyone who can reach it can connect, so give the service a password. Production only.
- **Sleep when idle**: `freeway set --sleep-after 30` stops a service after 30 minutes without a request and starts it again on the next one, which waits while the app starts (0 keeps it awake). Waking is a start, not a deploy: the container is kept, and an app that runs as a plain process is started from the same build. A service with a public TCP port stays awake.
- **Replicas**: `freeway set --replicas 3` then `freeway deploy` runs three copies of a service, as containers or as plain processes. Every copy must pass the health check before the new version takes over; requests are shared between them in turn, and a copy that stops accepting connections is skipped. A plain process that ends is started again while the others go on answering. A request that only reads (GET, HEAD, OPTIONS) is sent once more to another copy if the one answering it goes away. A service with a volume stays at one copy.
- **Scheduled commands**: `freeway cron add "0 3 * * *" -- npm run cleanup` runs a command in the service every night at 03:00 UTC, with its variables and volume. `freeway cron` lists them with how each last went, and the end of the output of one that failed. A command still running when its next turn comes is not started twice.
- **Workers**: `freeway set --worker on` is for an app that takes no requests, such as a chat bot or one that reads a queue. It gets no address, and a deploy is live once the app has stayed up for five seconds. It is restarted when it stops, like any other; `--restart never` or `--restart on-failure` leaves one that is done as `finished` (such an app is not started again by the container engine either, when the engine itself restarts). A `Procfile` with only a `worker:` line starts with that.
- **Several apps in one repository**: `freeway add web --repo URL --root apps/web` builds a service from one folder of the source, and only a new commit that changes something in that folder deploys it (its `watchPatterns`, if it has them, decide instead). `--dockerfile docker/api.Dockerfile` builds from a Dockerfile with another name or place; without `--root` it can copy from the whole source.
- **A project in a file**: `freeway config pull` writes `freeway.toml` with every service of the project: settings (named as the flags of `freeway set`), domains, scheduled commands, backup schedule and variables. `freeway config plan` shows what would change on the server to match the file, and `freeway config apply --yes` changes it and deploys the services that need it, those that others refer to first. Values of variables are never written to the file or shown: they are `{ keep = true }` (set by hand), or `{ generate = true }` (a password made up once). What is on the server and not in the file stays unless you add `--remove`, and services are never deleted this way. `plan --check` ends with exit code 2 if anything differs, for CI.
- **Coming from Railway**: the health check path and timeout in `railway.toml` or `railway.json`, and the port a `Dockerfile` exposes, are used unless the service sets its own. So are its `buildCommand`, its `dockerfilePath`, its `startCommand`, its `watchPatterns`, and its `preDeployCommand`, which is run in the new build before it takes over (a database migration, say): if it fails, the deployment fails and the old version keeps serving.
- **Restarts**: on the process runtime, an app that exits on its own is started again (after 1, 2, 4, 8, 16 seconds); after five exits in a row it is marked crashed.
- **Activity**: `freeway activity` shows who did what in the project (deployed, changed variables, opened a shell, downloaded a backup), by the name of the token used; `--all` covers the whole server, deleted projects too. The latest 5,000 entries of each project are kept. It never holds variable names, values or commands. Deploys started by a git push are in the deployment list, not here.
- **Alerts**: `freeway alerts set URL` gives a project one web address that Freeway POSTs to when a deployment fails, or a running service is taken out of service because it keeps crashing or does not wake. It also warns when a service with a memory limit has used at least 90% of it for five minutes. `freeway alerts limits --memory 80 --cpu 150 --errors 5 --slow 500` changes that share and adds three more, which are off until set: percent of one core for five minutes, percent of requests failing (5xx) and milliseconds that 95% of the answers stay within, the last two over the last five minutes and only from ten requests on. `off` turns one off. The project page in the dashboard sets the address and the limits too. Each is told once, until the figure has dropped by a ninth of the limit. Memory and processor are for containers only. When a disk of the server itself is nearly full (under a tenth free, and under 10 GB), every project's address is told, and the server's output says so; on Linux the container engine's disk is watched too. A single restart is not reported, nor one copy of several stopping, nor a deployment cut short because its service is being deleted. The message is JSON with a line in `text` and `content` (what Slack-style and Discord-style receivers show) plus `project`, `environment`, `service`, `deployment`, `status` and `error`; it has not been tried with Slack or Discord themselves. It is tried three times, and messages waiting to be retried are lost if the server stops. The address is stored encrypted and only its host is shown again; because the server calls it from its own network, setting it takes an admin token that is not limited to a project.
- **Templates**: `freeway add db --template postgres` (also `mysql`, `mongodb`, `redis` and `s3`): the image, a volume for its data, generated passwords, and an address other services can refer to. `s3` stores files over the S3 protocol ([VersityGW](https://github.com/versity/versitygw)): give an app's S3 library `${{files.S3_URL}}` as its endpoint, `${{files.ROOT_ACCESS_KEY_ID}}` and `${{files.ROOT_SECRET_ACCESS_KEY}}` as its keys, `us-east-1` as the region, and path-style addresses.
- **A dashboard** on the API port.

## Install

Linux (x86_64 and ARM64) and macOS:

```sh
curl -fsSL https://raw.githubusercontent.com/erickjvazquez-dev/freeway/main/install.sh | sh
```

Windows, in PowerShell:

```powershell
irm https://raw.githubusercontent.com/erickjvazquez-dev/freeway/main/install.ps1 | iex
```

Both download the [latest release](https://github.com/erickjvazquez-dev/freeway/releases/latest),
check it against its checksums and put one program in a folder of yours. They
say so if that folder is not in your `PATH`. The programs are not signed, so
Windows and macOS may warn about one you download by hand. On macOS (11 or later,
Apple silicon and Intel) the tests and a deployment on the `process` runtime are
run for every release; the `docker` runtime has not been tried there.

With Rust, from source: `cargo install --git https://github.com/erickjvazquez-dev/freeway`.

## Quick start

```sh
# 1. Run the server (keep it running).
freeway server

# 2. In another terminal: log in to the local server.
freeway login

# 3. Deploy an app from its folder.
cd my-app
freeway init          # creates a project named after the folder
freeway up            # builds, starts, prints the URL
```

With the defaults, apps are served on port 8080 under `localhost`, for example
`http://my-app.my-app.localhost:8080`. Browsers resolve `*.localhost` to this
machine on their own. The dashboard is at `http://127.0.0.1:7878`; sign in with
the token in `~/.freeway/server/admin-token`.

## Runtimes

| Runtime | Each deployment is | Use it for |
|---|---|---|
| `docker` | a container (`docker`, or any compatible CLI via `--container-cli podman`) | real use |
| `process` | a plain child process on the host, **with no isolation** | trying freeway, tests |

`freeway server` picks `docker` when a container engine answers, otherwise
`process` (and says so). Force one with `--runtime`. Image services, volumes
mounted at a path, and private networking need the `docker` runtime. Under
`process`, a service with a volume gets a folder in `FREEWAY_VOLUME_DIR` instead.

## Commands

```
freeway server [--print-unit]      run the server; --print-unit prints what makes Linux, macOS or Windows run it from the start on with the same settings
freeway login [--server URL --token T]
freeway init [name]                create a project, link this folder
freeway link <project> [service]   link this folder to an existing project
freeway up [--service name] [-d]   deploy this folder
freeway add <name> --image IMG | --repo URL | --template postgres|mysql|mongodb|redis|s3
freeway deploy [deployment]        deploy again, or roll back to an earlier deployment
freeway logs [-f] [--grep TEXT [-i]]  log of the latest deployment; -f follows it live, and on into the next deployment; --grep shows only lines containing TEXT, -i in any case
freeway variables [--shared] [set K=V ... | unset K ...]   --shared: one value for all services of the environment, used as ${{shared.K}}
freeway set --start CMD --build CMD --port N --healthcheck /path --volume /data --memory MiB --cpus N
freeway stats                      requests in the last hour; processor, memory, network and disk in use right now
freeway variables import [FILE]    set every variable of a .env file
freeway run --local -- CMD         run a command on this computer with the service's variables, as in `freeway run --local -- npm run dev`
freeway run -- CMD                 run one command in the live build, with its variables and volume; output shows as it is printed
freeway connect                    the linked database's own client, signed in (psql, mysql, mongosh, redis-cli); `freeway connect < seed.sql` runs a script
freeway shell [--running]          a shell in a new container of the live build, or with --running inside the running container, in a real terminal; where apps run as plain processes, a shell in the build's folder
freeway cron [add "0 3 * * *" -- CMD | remove ID]   commands on a schedule (UTC)
freeway backup [schedule "0 3 * * *" --keep N | unschedule | list | restore ID | download ID FILE | upload FILE | remove ID]   back up the service's volume
freeway activity [--all] [--limit N]   who did what, newest first
freeway alerts [set URL | remove | test | limits]   where failures are reported, and from where on high use is
freeway domain [host] [--remove]   show addresses, attach or detach a custom domain
freeway environment [name [--from ENV | --delete --yes]]   list environments, or switch (creates it if new; --from starts it with ENV's variables; --delete removes it with its data)
freeway token list|create|revoke   manage API tokens (a new token is shown once); --role deploy for CI (look, deploy, roll back), --role read to look only; neither reads variables; --project P limits a token to one project; --expires 30d ends it by itself; the list says when each was last used
freeway branch [NAME | --remove]   which branch each environment is built from and follows
freeway webhook [--remove]         address and secret for deploys on push
freeway status | list | down | delete [--project] --yes
```

Add `-e <environment>` to any command to work in another environment, and `-s <service>` to work on another service of the project than the one this folder is linked to.

## From a GitHub workflow

This repository is also a GitHub action. It installs the command line, checked against the
release's checksums, links the folder and runs `freeway up`, or what you put in `run`. It
works on Linux and macOS runners, which must be able to reach the server.

```yaml
- uses: actions/checkout@v4
- uses: erickjvazquez-dev/freeway@v0.1.13
  with:
    server: https://freeway.example.com
    token: ${{ secrets.FREEWAY_TOKEN }}   # freeway token create ci --role deploy --project shop
    project: shop
    service: web
```

To show on each pull request what `freeway.toml` would change, and to apply it on `main`:

```yaml
    run: freeway config plan            # on main: freeway config apply --yes
```

The config commands read variables, which the `deploy` role may not: they need a token made
with `--project shop` alone, which may do everything in that one project. Whoever can change
the workflow can use the token, so give it to no more than the job needs, and use HTTPS.

## How an app must behave

It must listen on the port in the `PORT` variable. freeway also sets
`FREEWAY_PROJECT_NAME`, `FREEWAY_SERVICE_NAME`, `FREEWAY_ENVIRONMENT_NAME`,
`FREEWAY_PUBLIC_DOMAIN` and `FREEWAY_PRIVATE_DOMAIN`.

A deployment goes live when the app answers. Set a health check path
(`freeway set --healthcheck /health`) to require a successful response from that
path instead; this is the stricter and recommended setting for containers.

## Running it on a real server

```sh
freeway server --api-addr 127.0.0.1:7878 --proxy-addr 0.0.0.0:80 --base-domain apps.example.com
```

Point a wildcard DNS record (`*.apps.example.com`) at the server. For HTTPS add
`--tls-addr 0.0.0.0:443 --acme letsencrypt` (see Automatic HTTPS above), or put
Caddy, nginx or a Cloudflare tunnel in front of the proxy port. Keep the API port
on loopback, because it is plain HTTP and an admin token gives full control.

To reach the dashboard and API from elsewhere, either use SSH or a VPN, or give
them a name: `--api-domain freeway.example.com` serves them at that name on the same
addresses as the apps, over HTTPS only. A request that arrives there in the clear is
sent to HTTPS or refused, never answered. With `--acme` the name gets its certificate
like any app's. From another machine:

```sh
freeway login --server https://freeway.example.com --token <token>
```

This puts the login on the internet: anyone may try tokens (20 failures a minute per
address), so give out tokens with no more rights than needed. If your certificate is
from a private authority, set `FREEWAY_CA_FILE` to its root for the command line.

### Starting with the machine

The apps' containers start again with the container engine after a restart of
the machine, but nothing reaches them until `freeway server` runs again. It may
start before the engine does: it then waits for it. On Linux
with systemd, add `--print-unit` to the command you run the server with:

```sh
freeway server --proxy-addr 0.0.0.0:80 --base-domain apps.example.com --print-unit \
  | sudo tee /etc/systemd/system/freeway.service
sudo systemctl daemon-reload && sudo systemctl enable --now freeway
```

It prints a unit that runs the server as you, with the same settings (also those
taken from `FREEWAY_*` variables), starts it again if it stops, and lets it
listen on ports below 1024 without being root. Under the `docker` runtime your
user must be allowed to use the container engine.

On macOS the same flag prints a launchd agent, which runs while you are logged in,
as Docker Desktop does:

```sh
mkdir -p ~/Library/LaunchAgents
freeway server --print-unit > ~/Library/LaunchAgents/freeway.plist
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/freeway.plist
```

On Windows it prints a task, which runs without a window, from the start of the machine
on. In a PowerShell opened as administrator, as the user who is to run it:

```powershell
Register-ScheduledTask -TaskName freeway -Xml (freeway server --print-unit | Out-String)
Start-ScheduledTask -TaskName freeway
```

On both, what the server says is in `server.log` in its data folder (`--log-file` puts it
elsewhere). A server that dies is started again, on Windows within a minute; to stop it
there for a while, disable the task first (`Disable-ScheduledTask -TaskName freeway`).
To undo it all: `launchctl bootout gui/$(id -u)/freeway` and delete the file, or
`Stop-ScheduledTask -TaskName freeway` and `Unregister-ScheduledTask -TaskName freeway`.

## Security model

- Every API call needs a bearer token. Only a hash of each token is stored.
- Anyone with an admin or deploy token can run code on the server: that is what
  deploying is. A token has a role (`admin`, `deploy`, `read`) and can be limited
  to one project; there are no user accounts. Give each person and each CI job a
  token of its own: `freeway activity` then says which of them did what.
- Under the `docker` runtime apps are isolated as far as containers isolate.
  Under the `process` runtime they run as the server's own user.
- App ports are bound to loopback; the proxy is the only way in.
- Both ports drop clients that stall while sending a request and cap open
  connections (`--header-timeout`, `--max-connections`). Each deployment's stored
  output is capped (`--max-log-mb`).
- After 20 failed logins in a minute, an address is refused for the rest of
  that minute.
- Apps get the client's address in `X-Forwarded-For`. What a client claims in
  that header is ignored unless the connection comes from a proxy you list
  with `--trusted-proxy` (for example a TLS terminator in front of freeway).
- Variables are encrypted in the database. The key is the file `secret.key` in the data
  folder: back it up with the database, and keep it private. Without it the variables
  cannot be read. Someone who can read the whole data folder can read the variables.
- Variables reach a container through a file only the server's user can read, removed as
  soon as the container has started, or through the environment of the engine command.
  They are not on its command line. Anyone allowed to use the container engine can still
  read them with `docker inspect`; that access is equal to root on the machine.

## Losing the server's disk

`freeway server --copy-backups-to /mnt/other` copies every backup of a volume to a folder
you choose, and once a day the server's own database (projects, services, variables,
tokens), of which it keeps seven. Use another disk, a network drive, or a folder that
another program sends elsewhere; freeway itself does not upload to S3 or the like.

- The folder must exist. Freeway does not create it, so that a disk that is not mounted is
  noticed. What is missing is copied within a minute of the folder being back, and when that
  has failed for about five minutes, or the folder has not answered for as long, every alerts
  address is told.
- A backup you remove, or that made room for a newer one, is removed there too, unless the
  folder is away at that moment. When a service is deleted its copies stay; remove them yourself.
- The copies are not encrypted. The key of the variables, `secret.key` in the data folder, is
  not copied, as next to the database it would protect nothing: **save it somewhere else once**.
  Without it the variables are lost.
- Use one folder per server.

To rebuild a server: put `secret.key` and the newest `server/freeway-<day>.db`, renamed to
`freeway.db`, into an empty data folder and start the server with it. Your tokens still work.
Deploy each service again (builds are not copied), then for each volume
`freeway backup upload FILE` and `freeway backup restore ID`.

## What is missing

Tracked in [GOAL.md](GOAL.md). The larger gaps: user accounts, and running across
more than one machine.

## Development

```sh
cargo test          # unit tests plus end-to-end tests against a real server
./.ccf/gate.sh      # format check, lints as errors, tests
./.ccf/hooks/qa.sh  # dashboard in a headless browser, then real containers (needs Docker)
```

## License

MIT
