#!/usr/bin/env bash
# QA against real containers: starts a freeway server on the docker runtime,
# deploys a static site, a Node app that reads a variable, and a redis image,
# and checks each through the proxy. Skips (exit 0) when no engine is running.
set -uo pipefail
# Git Bash would rewrite arguments such as /health into Windows paths.
export MSYS_NO_PATHCONV=1 MSYS2_ARG_CONV_EXCL='*'
export PATH="$HOME/.cargo/bin:$PATH"
cd "$(dirname "$0")/../.."
ROOT="$(pwd)"
# Everything printed is also kept, with the server's log beside it, so a check
# that fails once can still be read after a caller has filtered the output.
mkdir -p "$ROOT/target"
exec > >(tee "$ROOT/target/qa-last.log") 2>&1

# A coverage run has just built the binary with the tests and says so: building
# it again here relinks it (the tests pull in one more library), and the data
# the tests wrote would no longer match it.
if [ -z "${QA_NO_BUILD:-}" ]; then
  cargo build --quiet || { echo "QA: RED — build failed"; exit 1; }
fi
FREEWAY="${CARGO_TARGET_DIR:-$ROOT/target}/debug/freeway"
unset FREEWAY_SERVER FREEWAY_TOKEN

# The dashboard check and the certificate check have servers, folders and ports
# of their own, so they run beside the main part. What they print is shown at
# the end, in one piece each. They are started before this script opens the
# pipe that keeps its own server alive, so they cannot hold it open.
SIDE="$(mktemp -d)"
QA_NO_BUILD=1 ./.ccf/hooks/dashboard.sh >"$SIDE/dashboard.log" 2>&1 &
DASHBOARD=$!
# The dashboard check needs no container engine, so its result always counts.
dashboard_result() {
  local rc
  wait "$DASHBOARD"; rc=$?
  cat "$SIDE/dashboard.log"
  return $rc
}

if ! docker info >/dev/null 2>&1; then
  dashboard_result || exit 1
  rm -rf "$SIDE"
  echo "QA: SKIPPED — no container engine is running"
  # Where the check is required (CI), a skip must not pass for a success.
  [ -n "${QA_REQUIRE:-}" ] && exit 1
  exit 0
fi

# Certificates from an ACME authority, against a test authority in a container.
FREEWAY_BIN="$FREEWAY" ./.ccf/hooks/acme-qa.sh >"$SIDE/acme.log" 2>&1 &
ACME=$!
WORK="$(mktemp -d)"
command -v cygpath >/dev/null && WORK="$(cygpath -m "$WORK")"
export FREEWAY_CONFIG_DIR="$WORK/config"
PROXY=18480
fails=0

# The server's input is a pipe this script holds open. Closing it asks the
# server to stop by itself, which also lets a coverage build write its results.
mkdir -p "$WORK/copies"
start_server() {
  exec 9> >("$FREEWAY" server --data-dir "$WORK/data" --api-addr 127.0.0.1:18478 --proxy-addr 127.0.0.1:$PROXY \
    --runtime docker --health-timeout 180 --copy-backups-to "$WORK/copies" --stop-on-stdin-close >>"$WORK/server.log" 2>&1)
  SERVER=$!
}
stop_server() {
  exec 9>&-
  for _ in $(seq 1 100); do kill -0 "$SERVER" 2>/dev/null || break; sleep 0.2; done
}
start_server

cleanup() {
  (cd "$WORK/site" 2>/dev/null && "$FREEWAY" delete --project --yes >/dev/null 2>&1)
  stop_server
  # A server that has to be killed writes no coverage data, so say so.
  kill -0 "$SERVER" 2>/dev/null && echo "QA: note — the server did not stop by itself within 20 s and was killed"
  kill "$SERVER" ${ENGINE:-} 2>/dev/null
  wait "$SERVER" 2>/dev/null
  sleep 1
  cp "$WORK/server.log" "$ROOT/target/qa-last-server.log" 2>/dev/null
  # On an early exit the two side checks may still run; they clean up after
  # themselves, so they are left to finish.
  wait "$DASHBOARD" "$ACME" 2>/dev/null
  rm -rf "$WORK" "$SIDE"
}
trap cleanup EXIT

for _ in $(seq 1 100); do [ -f "$WORK/data/server.json" ] && break; sleep 0.2; done
"$FREEWAY" login --data-dir "$WORK/data" >/dev/null || { echo "QA: RED — login failed"; cat "$WORK/server.log"; exit 1; }

check() { # name, host, path, expected substring
  local body
  body="$(curl -s --max-time 10 -H "Host: $2" "http://127.0.0.1:$PROXY$3")"
  if printf '%s' "$body" | grep -qF -- "$4"; then
    echo "  ok   $1"
  else
    echo "  FAIL $1 — wanted '$4', got: $(printf '%s' "$body" | head -c 200)"
    fails=$((fails + 1))
  fi
}

# What this run's own server made in the engine, one "kind name" a line. Other
# Freeway servers on the machine may deploy meanwhile, so a mere count would
# not do. Each name holds an id, and the server's database knows its own.
# `remember` is for before a delete, after which the ids are gone from there.
remember() { cat "$WORK/data/freeway.db"* >>"$WORK/known-ids"; }
mine() { # [-a: stopped containers too]
  {
    docker ps ${1:-} --filter label=freeway=1 --format 'container {{.Names}}'
    docker images 'freeway/*' --format 'image {{.Repository}}:{{.Tag}}'
    docker volume ls --filter name=freeway- --format 'volume {{.Name}}'
    docker network ls --filter name=freeway- --format 'network {{.Name}}'
  } | while read -r kind name; do
    id="$(printf '%s' "$name" | grep -oE '[0-9a-f]{12}' | head -1)"
    [ -n "$id" ] && grep -qaF "$id" "$WORK/known-ids" && echo "$kind $name"
  done
}

mkdir -p "$WORK/site" "$WORK/api"
echo "static one" >"$WORK/site/index.html"
echo "SECRET=do-not-serve" >"$WORK/site/.env"
cat >"$WORK/api/package.json" <<'JSON'
{ "name": "api", "version": "1.0.0", "scripts": { "start": "node server.js" } }
JSON
cat >"$WORK/api/server.js" <<'JS'
const http = require("http");
console.log("boot " + process.pid + " " + Date.now());
process.on("SIGTERM", () => setTimeout(() => { console.log("saved before the end"); process.exit(0); }, 700));
http.createServer((req, res) => {
  if (req.url === "/health") return res.end("ok");
  if (req.url.startsWith("/slow/")) return setTimeout(() => res.end("slow answer"), 1000 * req.url.slice(6));
  if (req.url === "/crash") { console.log("crashing on request"); process.exit(1); }
  res.end(`host=${require("os").hostname()} greeting=${process.env.GREETING} redis=${process.env.REDIS_URL} lines=${(process.env.MULTI || "").split("\n").length} spaced=[${process.env.SPACED}]`);
}).listen(process.env.PORT, "0.0.0.0");
JS

echo "QA: static site"
(cd "$WORK/site" && "$FREEWAY" init qa >/dev/null && "$FREEWAY" up >"$WORK/up1.log" 2>&1) || { fails=$((fails + 1)); tail -20 "$WORK/up1.log"; }
check "static site is served" site.qa.localhost / "static one"
# This project's own network. Checks that look for a container by what it is
# called there look only here: another run, or a real app, can have one too.
net="freeway-$(sed -n 's/.*"project": *"\([0-9a-f]*\)".*/\1/p' "$WORK/site/.freeway.json" | head -1)-production"
docker network inspect "$net" >/dev/null 2>&1 || { echo "  FAIL no network named $net"; fails=$((fails + 1)); }
if curl -s --max-time 10 -H "Host: site.qa.localhost" "http://127.0.0.1:$PROXY/.env" | grep -q "do-not-serve"; then
  echo "  FAIL a hidden file was served from the container"; fails=$((fails + 1))
else
  echo "  ok   hidden files are not served from the container"
fi
echo "static two" >"$WORK/site/index.html"
(cd "$WORK/site" && "$FREEWAY" up >"$WORK/up2.log" 2>&1) || { fails=$((fails + 1)); tail -20 "$WORK/up2.log"; }
check "redeploy replaces the old version" site.qa.localhost / "static two"

# Built beside the next parts, as its extensions take a while; looked at below.
mkdir -p "$WORK/php/vendor"
echo '<?php echo "php ", $_SERVER["REQUEST_URI"];' >"$WORK/php/index.php"
for f in .env vendor/x.php page.txt; do echo secret >"$WORK/php/$f"; done
(cd "$WORK/php" && "$FREEWAY" link qa >/dev/null && "$FREEWAY" add phpapp >/dev/null && "$FREEWAY" link qa phpapp >/dev/null && "$FREEWAY" up >"$WORK/php.log" 2>&1) 9>&- &
php=$!
echo "QA: a worker"
mkdir -p "$WORK/worker"
printf 'FROM busybox:1.36\nCMD while true; do echo "one more job"; sleep 1; done\n' >"$WORK/worker/Dockerfile"
(cd "$WORK/worker" && "$FREEWAY" link qa >/dev/null && "$FREEWAY" add worker --worker on >/dev/null && "$FREEWAY" -s worker up >"$WORK/worker.log" 2>&1) \
  && grep -q "one more job" "$WORK/worker.log" && grep -q "Live. It is a worker" "$WORK/worker.log" && echo "  ok   an app without a port goes live" || { echo "  FAIL a worker"; tail -20 "$WORK/worker.log"; fails=$((fails + 1)); }
said="$(cd "$WORK/worker" && "$FREEWAY" -s worker set --start 'sleep 2; exit 0' >/dev/null; "$FREEWAY" -s worker up 2>&1)"
grep -q "exited within 5 seconds" <<<"$said" && echo "  ok   one that stops at once does not" || { echo "  FAIL a worker that stops: $said"; fails=$((fails + 1)); }
(cd "$WORK/worker" && "$FREEWAY" -s worker set --start 'echo "all done"; sleep 7' --restart on-failure >/dev/null && "$FREEWAY" -s worker up) >"$WORK/worker.log" 2>&1 || { fails=$((fails + 1)); tail -20 "$WORK/worker.log"; }
for _ in $(seq 1 40); do said="$(cd "$WORK/worker" && "$FREEWAY" status 2>&1 | grep " worker ")"; grep -q finished <<<"$said" && break; sleep 0.5; done
grep -q finished <<<"$said" && [ "$(cd "$WORK/worker" && "$FREEWAY" -s worker logs | grep -c "^all done")" = 1 ] && echo "  ok   one that is done is finished, and not started again" || { echo "  FAIL a finished worker: $said"; (cd "$WORK/worker" && "$FREEWAY" -s worker logs | tail); fails=$((fails + 1)); }
(cd "$WORK/worker" && "$FREEWAY" -s worker delete --yes) >/dev/null 2>&1
echo "QA: a Dockerfile in another place"
mkdir -p "$WORK/mono/apps/one/docker"
echo "whole source" >"$WORK/mono/shared.txt"
echo "one folder" >"$WORK/mono/apps/one/here.txt"
printf 'FROM busybox:1.36\nCOPY shared.txt /www/index.html\nEXPOSE 8123\nCMD exec httpd -f -p 8123 -h /www\n' >"$WORK/mono/apps/one/docker/whole"
printf 'FROM busybox:1.36\nCOPY here.txt /www/index.html\nEXPOSE 8124\nCMD exec httpd -f -p 8124 -h /www\n' >"$WORK/mono/apps/one/docker/part"
printf '[build]\ndockerfilePath = "docker/part"\n' >"$WORK/mono/apps/one/railway.toml"
(cd "$WORK/mono" && "$FREEWAY" link qa >/dev/null && "$FREEWAY" add whole --dockerfile apps/one/docker/whole >/dev/null && "$FREEWAY" add part --root apps/one >/dev/null \
  && "$FREEWAY" -s whole up >"$WORK/mono.log" 2>&1 && "$FREEWAY" -s part up >>"$WORK/mono.log" 2>&1) || { fails=$((fails + 1)); tail -20 "$WORK/mono.log"; }
check "a named Dockerfile is built with the whole source" whole.qa.localhost / "whole source"
check "one folder is built with the Dockerfile its railway.toml names" part.qa.localhost / "one folder"
said="$(cd "$WORK/mono" && "$FREEWAY" -s whole set --dockerfile no/such >/dev/null; "$FREEWAY" -s whole up 2>&1)"
grep -q "has no file no/such" <<<"$said" && echo "  ok   a Dockerfile that is not there is said" || { echo "  FAIL a missing Dockerfile: $said"; fails=$((fails + 1)); }
(cd "$WORK/mono" && "$FREEWAY" -s whole delete --yes; "$FREEWAY" -s part delete --yes) >/dev/null 2>&1
echo "QA: a deno app"
mkdir -p "$WORK/deno"
echo '{"imports":{"ms":"npm:ms@2.1.3"}}' >"$WORK/deno/deno.json"
echo 'import ms from "ms"; Deno.serve({ port: +Deno.env.get("PORT")! }, () => new Response("deno " + ms(60000)));' >"$WORK/deno/main.ts"
(cd "$WORK/deno" && "$FREEWAY" link qa >/dev/null && "$FREEWAY" add denoapp >/dev/null && "$FREEWAY" link qa denoapp >/dev/null \
  && "$FREEWAY" up >"$WORK/deno.log" 2>&1) || { fails=$((fails + 1)); tail -20 "$WORK/deno.log"; }
said="$(curl -s -m 20 -H "Host: denoapp.qa.localhost" "http://127.0.0.1:$PROXY/")"
[ "$said" = "deno 1m" ] && echo "  ok   a deno app is built with its package and answers" || { echo "  FAIL deno said: $said"; fails=$((fails + 1)); }
(cd "$WORK/deno" && "$FREEWAY" delete --yes >/dev/null 2>&1)
echo "QA: redis template"
(cd "$WORK/site" && "$FREEWAY" add cache --template redis >"$WORK/redis.log" 2>&1) || { fails=$((fails + 1)); tail -20 "$WORK/redis.log"; }
said="$(cd "$WORK/site" && "$FREEWAY" -s cache run -- redis-cli -h cache ping 2>&1)"
grep -q NOAUTH <<<"$said" && echo "  ok   redis refuses a client without the password" || { echo "  FAIL redis without the password said: $said"; fails=$((fails + 1)); }
said="$(cd "$WORK/site" && "$FREEWAY" -s cache run -- 'REDISCLI_AUTH="$REDIS_PASSWORD" redis-cli -h cache ping' 2>&1)"
grep -q PONG <<<"$said" && echo "  ok   and answers one that has it" || { echo "  FAIL redis with the password said: $said"; fails=$((fails + 1)); }
said="$(cd "$WORK/site" && echo 'client list' | "$FREEWAY" -s cache connect 2>&1)"
grep -q "cmd=client" <<<"$said" && ! grep -q NOAUTH <<<"$said" && echo "  ok   freeway connect opens its client, signed in" || { echo "  FAIL connect to redis said: $said"; fails=$((fails + 1)); }
said="$(cd "$WORK/site" && echo x | "$FREEWAY" connect 2>&1)"; code=$?
grep -q "no database client" <<<"$said" && [ "$code" != 0 ] && echo "  ok   and says so where there is none" || { echo "  FAIL connect to an app: exit $code, $said"; fails=$((fails + 1)); }
echo "QA: a project from a file"
mkdir -p "$WORK/file"
cat >"$WORK/file/freeway.toml" <<'TOML'
[services.store]
image = "redis:7-alpine"
start = 'exec redis-server --requirepass "$PW"'
port = 6379
volume = "/data"
memory = 128
variables = { PW = { generate = true } }
[services.front]
image = "busybox:1.36"
start = 'mkdir -p /www && printf "AUTH %s\r\nECHO it-works\r\nQUIT\r\n" "$PW" | nc store 6379 | tr -d "\r" >/www/index.html && exec httpd -f -p 8080 -h /www'
port = 8080
variables = { PW = "${{store.PW}}" }
[shared]
KEY = { generate = true }
TOML
(cd "$WORK/file" && "$FREEWAY" init fromfile >/dev/null && "$FREEWAY" config apply --yes >"$WORK/file.log" 2>&1) || { fails=$((fails + 1)); tail -20 "$WORK/file.log"; }
said="$(curl -s -m 20 -H "Host: front.fromfile.localhost" "http://127.0.0.1:$PROXY/" | grep -c '^it-works$')"
(cd "$WORK/file" && "$FREEWAY" config plan --check >"$WORK/file-plan.log" 2>&1); code=$?
[ "$said $code" = "1 0" ] && echo "  ok   two services from a file reach each other, and the plan is then empty" || { echo "  FAIL from a file: $said, plan $code"; cat "$WORK/file-plan.log"; fails=$((fails + 1)); }
(cd "$WORK/file" && "$FREEWAY" delete --project --yes >/dev/null 2>&1)
echo "QA: s3 template"
# Its image has an entry point that is not a shell, which the start command and
# one-off commands have to take the place of.
(cd "$WORK/site" && "$FREEWAY" add files --template s3 >"$WORK/s3.log" 2>&1) || { fails=$((fails + 1)); tail -20 "$WORK/s3.log"; }
s3key="$(cd "$WORK/site" && "$FREEWAY" -s files variables | sed -n 's/^ROOT_SECRET_ACCESS_KEY=//p' | tr -d '\r')"
s3() { local key="$1" path="$2"; shift 2; curl -s -m 20 --resolve "files.qa.localhost:$PROXY:127.0.0.1" --aws-sigv4 aws:amz:us-east-1:s3 --user "app:$key" "$@" "http://files.qa.localhost:$PROXY$path"; }
s3 "$s3key" /photos -X PUT; s3 "$s3key" /photos/a/b.txt -X PUT -H 'content-type: text/x-mine' --data-binary first
said="$(s3 "$s3key" /photos/a/b.txt -w ' %{http_code} %{content_type}') $(s3 wrong /photos/a/b.txt -o /dev/null -w '%{http_code}')"
[ "$said" = "first 200 text/x-mine 403" ] && echo "  ok   a file is stored, and refused to a wrong key" || { echo "  FAIL s3 said: $said"; fails=$((fails + 1)); }
said="$(cd "$WORK/site" && "$FREEWAY" -s files run -- 'echo one-off $((6 * 7))' 2>&1)"
grep -q "one-off 42" <<<"$said" && echo "  ok   a one-off command runs in an image with an entry point of its own" || { echo "  FAIL one-off: $said"; fails=$((fails + 1)); }
said="$(cd "$WORK/site" && "$FREEWAY" -s files backup 2>&1)"; id="$(sed -n 's/^Made backup \([0-9a-f]*\).*/\1/p' <<<"$said")"
s3 "$s3key" /photos/a/b.txt -X PUT --data-binary second
said="$(cd "$WORK/site" && "$FREEWAY" -s files backup restore "$id" 2>&1)"
said="$(s3 "$s3key" /photos/a/b.txt -w ' %{http_code} %{content_type}')"
[ "$said" = "first 200 text/x-mine" ] && echo "  ok   a restored file has its type as well" || { echo "  FAIL after the restore s3 said: $said"; fails=$((fails + 1)); }
(cd "$WORK/site" && "$FREEWAY" -s files delete --yes >/dev/null 2>&1)
# A database through a redeploy and then a deploy that cannot start. That one
# takes the whole time limit, so it runs beside the checks below and is looked
# at under "a deploy that fails gives the data back".
kept() { (cd "$WORK/store" && "$FREEWAY" run -- "REDISCLI_AUTH=\"\$REDIS_PASSWORD\" redis-cli -h store $1" 2>&1) | tail -1 | tr -d '\r'; }
mkdir -p "$WORK/store"
(cd "$WORK/site" && "$FREEWAY" add store --template redis >"$WORK/store.log" 2>&1) || { fails=$((fails + 1)); tail -20 "$WORK/store.log"; }
(cd "$WORK/store" && "$FREEWAY" link qa store >/dev/null)
kept "set v 42" >/dev/null
(cd "$WORK/store" && "$FREEWAY" deploy >"$WORK/store2.log" 2>&1) || { fails=$((fails + 1)); tail -20 "$WORK/store2.log"; }
said="$(kept "get v")"
[ "$said" = 42 ] && echo "  ok   what redis held in memory is there after a redeploy" || { echo "  FAIL after a redeploy redis said: $said"; fails=$((fails + 1)); }
(cd "$WORK/store" && "$FREEWAY" backup) >"$WORK/backup.log" 2>&1 && grep -q "^Made backup" "$WORK/backup.log" && echo "  ok   a volume is backed up" || { echo "  FAIL backup"; cat "$WORK/backup.log"; fails=$((fails + 1)); }
backup="$(sed -n 's/^Made backup \([0-9a-f]*\).*/\1/p' "$WORK/backup.log")"
(cd "$WORK/store" && "$FREEWAY" backup schedule '* * * * *' --keep 1) >"$WORK/schedule.log" 2>&1 || { echo "  FAIL backup schedule"; cat "$WORK/schedule.log"; fails=$((fails + 1)); }
# It starts within a minute. The rest is for an engine that is stuck for a
# while, seen on a desktop: 4 minutes for what takes seconds.
for (( until = SECONDS + 300; SECONDS < until; )); do
  said="$(cd "$WORK/store" && "$FREEWAY" backup list 2>&1)"; grep -q " B  on schedule" <<<"$said" && break; sleep 1
done
(cd "$WORK/store" && "$FREEWAY" backup unschedule) >/dev/null 2>&1
grep -q " B  on schedule" <<<"$said" && echo "  ok   and by itself on a schedule" || { echo "  FAIL no backup on schedule: $said"; fails=$((fails + 1)); }
kept "set v 7" >/dev/null; kept "set later 1" >/dev/null
(cd "$WORK/store" && "$FREEWAY" backup restore "$backup") >"$WORK/restore.log" 2>&1 || { echo "  FAIL restore"; cat "$WORK/restore.log"; fails=$((fails + 1)); }
said="$(kept "get v") $(kept "exists later")"
[ "$said" = "42 0" ] && echo "  ok   a restore brings back what was there, and only that" || { echo "  FAIL after a restore redis said: $said"; fails=$((fails + 1)); }
before="$(cd "$WORK/store" && "$FREEWAY" backup list | sed -n 's/^\([0-9a-f]*\) .*before restoring.*/\1/p')"
(cd "$WORK/store" && "$FREEWAY" backup restore "$before") >"$WORK/restore2.log" 2>&1 || { echo "  FAIL restoring what was there before"; cat "$WORK/restore2.log"; fails=$((fails + 1)); }
said="$(kept "get v") $(kept "exists later")"
[ "$said" = "7 1" ] && echo "  ok   and what it replaced can be restored too" || { echo "  FAIL after going back redis said: $said"; fails=$((fails + 1)); }
(cd "$WORK/store" && "$FREEWAY" backup restore "$backup" && "$FREEWAY" backup download "$backup" b.tar.gz) >"$WORK/restore3.log" 2>&1
said="$(cd "$WORK/store" && tar -tzf b.tar.gz 2>&1)"
grep -q dump.rdb <<<"$said" && echo "  ok   a backup can be downloaded" || { echo "  FAIL the download: $said"; cat "$WORK/restore3.log"; fails=$((fails + 1)); }
# What is missing in the second folder is looked for every minute.
for _ in $(seq 1 90); do copy="$(ls "$WORK"/copies/backups/qa-store-*/*"-$backup.tar.gz" 2>/dev/null)"; [ -n "$copy" ] && break; sleep 1; done
[ -n "$copy" ] && cmp -s "$copy" "$WORK/store/b.tar.gz" && ls "$WORK"/copies/server/freeway-*.db >/dev/null 2>&1 && echo "  ok   and is in the second folder, with the server's database" || { echo "  FAIL the second folder holds: $(find "$WORK/copies" -type f | head -20)"; fails=$((fails + 1)); }
kept "set v 9" >/dev/null
said="$(cd "$WORK/store" && "$FREEWAY" backup upload b.tar.gz 2>&1)"
backup="$(sed -n 's/^Uploaded as backup \([0-9a-f]*\).*/\1/p' <<<"$said")"
(cd "$WORK/store" && "$FREEWAY" backup restore "${backup:-none}") >"$WORK/restore4.log" 2>&1
[ "$(kept "get v")" = 42 ] && echo "  ok   and uploaded and restored" || { echo "  FAIL the upload: $said"; cat "$WORK/restore4.log"; fails=$((fails + 1)); }
(cd "$WORK/store" && mkdir -p etc && echo x >etc/passwd && tar -czf bad.tar.gz etc)
said="$(cd "$WORK/store" && "$FREEWAY" backup upload bad.tar.gz 2>&1)"
grep -q "not a backup made by freeway" <<<"$said" && echo "  ok   any other archive is refused" || { echo "  FAIL a foreign archive: $said"; fails=$((fails + 1)); }
(cd "$WORK/store" && "$FREEWAY" set --start 'exit 7' >/dev/null && "$FREEWAY" deploy >"$WORK/store3.log" 2>&1; echo $? >"$WORK/store3.exit") 9>&- &
broken=$!

# An app that exits every 4 s. It is given its time to crash while the checks
# below run, and looked at under "a container that keeps crashing".
mkdir -p "$WORK/flappy"
cat >"$WORK/flappy/package.json" <<'JSON'
{ "name": "flappy", "version": "1.0.0", "scripts": { "start": "node server.js" } }
JSON
cat >"$WORK/flappy/server.js" <<'JS'
require("http").createServer((req, res) => res.end("ok")).listen(process.env.PORT, "0.0.0.0");
setTimeout(() => { console.log("giving up the ghost"); process.exit(1); }, 4000);
JS
(cd "$WORK/site" && "$FREEWAY" add flappy >/dev/null)
(cd "$WORK/flappy" && "$FREEWAY" link qa flappy >/dev/null && "$FREEWAY" up --detach >"$WORK/up4.log" 2>&1) || { fails=$((fails + 1)); tail -20 "$WORK/up4.log"; }

echo "QA: a php app"
wait "$php" || { fails=$((fails + 1)); tail -20 "$WORK/php.log"; }
said=""
for p in / /none /page.txt /.env /%2eenv //.env /index.php/../.env /vendor/x.php; do
  said="$said$(curl -s -m 20 --path-as-is -o "$WORK/php.out" -w '%{http_code}' -H "Host: phpapp.qa.localhost" "http://127.0.0.1:$PROXY$p") "
done
[ "$said" = "200 200 200 403 403 403 403 403 " ] && echo "  ok   a php app answers, and its .env and libraries are refused" || { echo "  FAIL php said: $said"; fails=$((fails + 1)); }
(cd "$WORK/php" && "$FREEWAY" delete --yes >/dev/null 2>&1)
echo "QA: node app with variables and a health check"
(cd "$WORK/site" && "$FREEWAY" add api >/dev/null)
(cd "$WORK/api" && "$FREEWAY" link qa api >/dev/null \
  && "$FREEWAY" set --healthcheck /health --memory 96 --cpus 0.5 >/dev/null \
  && "$FREEWAY" variables --shared set WORD=hola SPARE=x >/dev/null && "$FREEWAY" variables unset --shared SPARE >/dev/null && "$FREEWAY" variables set 'GREETING=${{WORD}}' 'WORD=${{shared.WORD}}' 'REDIS_URL=${{cache.REDIS_URL}}' "MULTI=$(printf 'one\ntwo\nthree')" 'SPACED= "two  spaces" # kept ' >/dev/null \
  && "$FREEWAY" up >"$WORK/up3.log" 2>&1) || { fails=$((fails + 1)); tail -30 "$WORK/up3.log"; }
check "node app sees its variable, by way of a shared one" api.qa.localhost / "greeting=hola"
check "reference to another service resolves" api.qa.localhost / "redis=redis://default:"
check "a value of several lines arrives whole" api.qa.localhost / "lines=3"
check "spaces, quotes and # arrive as typed" api.qa.localhost / 'spaced=[ "two  spaces" # kept ]'
find_api() {
  # The one with the api's memory limit: the engine cannot filter by alias.
  api_container="$(docker ps --filter "network=$net" --format '{{.Names}} {{.Image}}' | while read -r n i; do docker inspect "$n" --format '{{.HostConfig.Memory}}' | grep -qx 100663296 && echo "$n"; done | head -1)"
}
find_api
limits="$(docker inspect "$api_container" --format '{{.HostConfig.Memory}} {{.HostConfig.NanoCpus}}' 2>/dev/null)"
[ "$limits" = "100663296 500000000" ] && echo "  ok   the memory and processor limits are on the container" || { echo "  FAIL limits on the container: '$limits', wanted '100663296 500000000'"; fails=$((fails + 1)); }
stats="$(cd "$WORK/api" && "$FREEWAY" stats 2>&1)"
echo "$stats" | grep -q "of 96 MiB" && echo "$stats" | grep -q "% of one core" \
  && echo "  ok   usage is reported against the limit" || { echo "  FAIL usage: $stats"; fails=$((fails + 1)); }
# A command on a schedule: added now, checked at the end of the run.
(cd "$WORK/api" && "$FREEWAY" cron add "* * * * *" -- node -e 'console.log("cron sees " + process.env.GREETING)' >/dev/null) || { echo "  FAIL the schedule could not be added"; fails=$((fails + 1)); }
cron_added=$(date +%s)
ran="$(cd "$WORK/api" && "$FREEWAY" run -- node -e 'console.log("run sees " + process.env.GREETING)' 2>&1)"
echo "$ran" | grep -q "run sees hola" && echo "  ok   a one-off command runs in the service's image with its variables" || { echo "  FAIL one-off command: $ran"; fails=$((fails + 1)); }
(cd "$WORK/api" && "$FREEWAY" run -- exit 7 >/dev/null 2>&1) && { echo "  FAIL a failing one-off command was reported as a success"; fails=$((fails + 1)); } || echo "  ok   a failing one-off command is reported as failed"
# A shell: what one line sets the next line sees, and it ends with its input.
shelled="$(cd "$WORK/api" && printf 'cd /tmp\nKEPT=kept\necho "shell $KEPT in $(pwd) sees $GREETING"\n' | "$FREEWAY" shell 2>&1)"
echo "$shelled" | grep -q "shell kept in /tmp sees hola" && echo "  ok   a shell keeps its state between lines and has the service's variables" || { echo "  FAIL shell: $shelled"; fails=$((fails + 1)); }
# A shell inside the running container: the same machine the app answers
# from, where a new container of the build is another one.
served_from="$(curl -s --max-time 10 -H "Host: api.qa.localhost" "http://127.0.0.1:$PROXY/" | sed -n 's/^host=\([^ ]*\).*/\1/p')"
inside="$(cd "$WORK/api" && printf 'echo "inside $(hostname) sees $GREETING"\n' | "$FREEWAY" shell --running 2>&1)"
echo "$inside" | grep -q "inside $served_from sees hola" && [ -n "$served_from" ] && echo "  ok   a shell with --running is inside the container that serves the app" || { echo "  FAIL shell --running: app on '$served_from', shell said: $inside"; fails=$((fails + 1)); }
beside="$(cd "$WORK/api" && printf 'echo "beside $(hostname)"\n' | "$FREEWAY" shell 2>&1)"
echo "$beside" | grep -q "beside $served_from" && { echo "  FAIL a plain shell ran in the serving container"; fails=$((fails + 1)); } || echo "  ok   a plain shell is a container of its own"
# In a terminal: asked of the API, as this script has none. The shell says
# its size, takes a changed one, and ends with what it started.
key="$(cat "$WORK/data/admin-token")"
api_id="$(sed -n 's/.*"service": *"\([0-9a-f]*\)".*/\1/p' "$WORK/api/.freeway.json" | head -1)"
in_terminal() { # query, what the shell must say of the machine it is on
  local base="http://127.0.0.1:18478/api/v1" out="$WORK/terminal.txt" session=""
  curl -sN --max-time 60 -X POST -H "Authorization: Bearer $key" "$base/services/$api_id/shell?rows=31&cols=97$1" >"$out" 9>&- & local reader=$!
  for _ in $(seq 1 60); do session="$(sed -n 's/.*"session":"\([0-9a-f]*\)".*/\1/p' "$out")"; [ -n "$session" ] && break; sleep 0.5; done
  typed() { curl -s -o /dev/null -X POST -H "Authorization: Bearer $key" -H 'Content-Type: application/json' -d "$1" "$base/shells/$session/input"; }
  typed '{"text":"stty size; sleep 317 & tty\n"}'; sleep 1
  typed '{"size":[40,120]}'; sleep 1
  typed '{"text":"stty size; echo on-$(hostname)-$GREETING\n"}'; sleep 1
  typed '{"text":"exit\n"}'
  wait "$reader"
  local missing=""
  for want in '"terminal":true' '31 97' '/dev/pts/' '40 120' "$2" '"ok":true'; do grep -qF -- "$want" "$out" || missing="$missing [$want]"; done
  [ -z "$missing" ] && echo "  ok   a shell in a terminal$3" || { echo "  FAIL a terminal$3 did not say$missing:"; cut -c1-300 "$out" | head -20; fails=$((fails + 1)); }
}
in_terminal "" "-hola" ", in a container of its own"
in_terminal "&running=true" "on-$served_from-hola" ", in the running container"
sleep 1
[ "$(docker exec "$api_container" sh -c 'n=0; for p in /proc/[0-9]*; do tr "\0" " " < $p/cmdline 2>/dev/null | grep -q "^sleep 317" && n=$((n+1)); done; echo $n')" = 0 ] && echo "  ok   and what it started ended with it" || { echo "  FAIL a terminal's shell left something running"; fails=$((fails + 1)); }
# What such a shell leaves running is stopped with it: nothing stays beside the app.
left_by_shell() { docker exec "$api_container" sh -c 'n=0; for p in /proc/[0-9]*; do tr "\0" " " < $p/cmdline 2>/dev/null | grep -q "^sleep 311" && n=$((n+1)); done; echo $n'; }
(cd "$WORK/api" && printf 'sleep 311 &\necho started\n' | "$FREEWAY" shell --running >/dev/null 2>&1) || true
sleep 2
lingering="$(left_by_shell)"
[ "$lingering" = "0" ] && echo "  ok   what a shell in the running container started ends with the shell" || { echo "  FAIL $lingering command(s) left running in the app's container after the shell"; fails=$((fails + 1)); }
running_before="$(docker inspect "$api_container" --format '{{.State.Running}} {{.RestartCount}}' 2>/dev/null)"
[ "$running_before" = "true 0" ] && echo "  ok   the app kept running through both" || { echo "  FAIL after the shells, the app's container: '$running_before'"; fails=$((fails + 1)); }
# The command on a schedule runs in such a container too, for a moment each
# minute. One that a shell left would stay: only names seen every time count.
one_off() { docker ps --filter "network=$net" --format '{{.Names}}' | grep '^freeway-run-' | sort; }
sleep 2
left="$(one_off)"
for _ in $(seq 1 10); do [ -z "$left" ] && break; sleep 1; left="$(comm -12 <(echo "$left") <(one_off))"; done
[ -z "$left" ] && echo "  ok   a shell that ended left no container" || { echo "  FAIL one-off containers left after the shell:"; for c in $left; do docker ps --no-trunc --filter "name=$c" --format '       {{.Names}} {{.Status}} {{.Command}}'; done; fails=$((fails + 1)); }
# A port of its own: plain TCP from outside reaches the service's container.
(cd "$WORK/api" && "$FREEWAY" set --tcp-port 17391 >/dev/null 2>&1) || { echo "  FAIL a public port could not be set"; fails=$((fails + 1)); }
raw=000
for _ in 1 2 3 4 5 6 7 8; do
  raw="$(curl -s -o /dev/null -m 5 -w '%{http_code}' http://127.0.0.1:17391/ || true)"
  [ "$raw" != 000 ] && break
  sleep 1
done
[ "$raw" != 000 ] && echo "  ok   the service answers on its public port (HTTP $raw over plain TCP)" || { echo "  FAIL nothing answered on the public port"; fails=$((fails + 1)); }
(cd "$WORK/api" && "$FREEWAY" set --tcp-port 0 >/dev/null 2>&1) || true
sleep 4
curl -s -o /dev/null -m 3 http://127.0.0.1:17391/ && { echo "  FAIL the public port stayed open after it was closed"; fails=$((fails + 1)); } || echo "  ok   a closed public port refuses connections"
# Sleep when idle: stopped after a minute without a request, kept, and
# started again by the next request, which is answered.
(cd "$WORK/api" && "$FREEWAY" set --sleep-after 1 >/dev/null 2>&1) || { echo "  FAIL sleep when idle could not be set"; fails=$((fails + 1)); }
slept=""
for _ in $(seq 1 110); do
  sleep 1
  (cd "$WORK/api" && "$FREEWAY" status 2>/dev/null | grep -qE "api +asleep") && { slept=yes; break; }
done
[ -n "$slept" ] && echo "  ok   a service nobody asks for goes to sleep" || { echo "  FAIL the idle service did not go to sleep"; fails=$((fails + 1)); }
# An app that does not act on the stop signal is given ten seconds by the engine.
for _ in $(seq 1 20); do
  state="$(docker inspect "$api_container" --format '{{.State.Running}}' 2>/dev/null)"
  [ "$state" = "false" ] && break
  sleep 1
done
[ "$state" = "false" ] && echo "  ok   its container is stopped and kept" || { echo "  FAIL the sleeping service's container: running='$state'"; fails=$((fails + 1)); }
woke_at=$(date +%s)
check "a request wakes it and is answered" api.qa.localhost / "greeting=hola"
took=$(( $(date +%s) - woke_at )); echo "       (the waking request took about $took s)"
# The request above gives up after 10 s; the app must wake all the same.
if [ "$took" -ge 9 ]; then
  sleep 10
  echo "       slow: the app's log, and the load on the engine's machine"
  (cd "$WORK/api" && "$FREEWAY" logs 2>&1 | tail -8 | sed 's/^/         /'); docker run --rm --network none redis:7-alpine cat /proc/loadavg 2>&1 | sed 's/^/         /'
fi
state="$(docker inspect "$api_container" --format '{{.State.Running}}' 2>/dev/null)"
[ "$state" = "true" ] && echo "  ok   the same container runs again" || { echo "  FAIL after waking, the container: running='$state'"; fails=$((fails + 1)); }
(cd "$WORK/api" && "$FREEWAY" logs 2>/dev/null | grep -q "Awake in") && echo "  ok   the log says when it slept and woke" || { echo "  FAIL no word of waking in the log"; fails=$((fails + 1)); }
(cd "$WORK/api" && "$FREEWAY" logs 2>/dev/null | grep -qE "keeps stopping|stopped from outside|The engine starts it again") && { echo "  FAIL going to sleep was reported as a crash"; fails=$((fails + 1)); } || echo "  ok   going to sleep is not taken for a crash"
(cd "$WORK/api" && "$FREEWAY" set --sleep-after 0 >/dev/null 2>&1) || true
# The schedule added above may be having its turn at this very moment (it
# runs through the same path), so a container seen here gets time to finish.
for _ in $(seq 1 40); do
  [ "$(docker ps -aq --filter "network=$net" --filter name=freeway-run- | wc -l | tr -d ' ')" = "0" ] && [ "$(find "$WORK/data/logs" -name '*.env' | wc -l | tr -d ' ')" = "0" ] && break
  sleep 0.5
done
left_run="$(docker ps -aq --filter "network=$net" --filter name=freeway-run- | wc -l | tr -d ' ')"
[ "$left_run" = "0" ] && echo "  ok   no one-off container is left behind" || { echo "  FAIL $left_run one-off container(s) left"; fails=$((fails + 1)); }
left_env="$(find "$WORK/data/logs" -name '*.env' | wc -l | tr -d ' ')"
[ "$left_env" = "0" ] && echo "  ok   no variables file is left on disk" || { echo "  FAIL $left_env variables file(s) left on disk"; fails=$((fails + 1)); }

echo "QA: a container that crashes"
# It has started more than once already: waking from sleep is a start too.
boots_before="$(cd "$WORK/api" && "$FREEWAY" logs 2>/dev/null | grep -c "^boot ")"
[ "$boots_before" = 2 ] && echo "  ok   what the app said while it woke is in the logs" || { echo "  FAIL wanted 2 boot lines after waking, found $boots_before"; fails=$((fails + 1)); }
curl -s --max-time 10 -H "Host: api.qa.localhost" "http://127.0.0.1:$PROXY/crash" >/dev/null
back=0
for _ in $(seq 1 60); do
  sleep 0.5
  curl -s --max-time 5 -H "Host: api.qa.localhost" "http://127.0.0.1:$PROXY/health" | grep -q "^ok$" && { back=1; break; }
done
[ "$back" = "1" ] && echo "  ok   the engine started it again" || { echo "  FAIL the crashed container did not come back"; fails=$((fails + 1)); }
# The copying asks the engine a few things first, which takes longer on a busy
# machine. Late is fine and the time is printed; missing is not.
back_at=$(date +%s)
for _ in $(seq 1 40); do
  boots="$(cd "$WORK/api" && "$FREEWAY" logs 2>/dev/null | grep -c "^boot ")"
  [ "$boots" -gt "$boots_before" ] && break
  sleep 1
done
# Not twice either: what is copied late must not be copied again.
sleep 2
boots="$(cd "$WORK/api" && "$FREEWAY" logs 2>/dev/null | grep -c "^boot ")"
echo "       (the output was there after about $(( $(date +%s) - back_at - 2 )) s)"
[ "$boots" = "$((boots_before + 1))" ] && echo "  ok   output after the restart is in the logs" || {
  echo "  FAIL wanted $((boots_before + 1)) boot lines in the logs, found $boots"; fails=$((fails + 1))
  (cd "$WORK/api" && "$FREEWAY" logs | tail -8)
  echo "--- the engine's own copy:"; docker logs --timestamps --tail 12 "$api_container" 2>&1
  docker inspect "$api_container" --format 'finished {{.State.FinishedAt}} started {{.State.StartedAt}} restarts {{.RestartCount}}'
}

echo "QA: a container that keeps crashing"
state=""
for _ in $(seq 1 120); do
  sleep 1
  (cd "$WORK/flappy" && "$FREEWAY" status 2>/dev/null | grep -qE "flappy +crashed") && state=crashed
  [ "$state" = "crashed" ] && break
done
[ "$state" = "crashed" ] && echo "  ok   it is marked crashed" || { echo "  FAIL wanted flappy crashed, got '$state'"; (cd "$WORK/flappy" && "$FREEWAY" logs | tail -12); fails=$((fails + 1)); }
(cd "$WORK/flappy" && "$FREEWAY" logs 2>/dev/null | grep -q "keeps stopping") && echo "  ok   the logs say why" || { echo "  FAIL no reason in the logs"; fails=$((fails + 1)); }

(cd "$WORK/site" && "$FREEWAY" status)
# Looked at for a few seconds: the store may be between two versions.
remember
for _ in $(seq 1 20); do
  left="$(mine | grep -c '^container ')"
  [ "$left" = 4 ] && break
  sleep 0.5
done
[ "$left" = 4 ] && echo "  ok   exactly one container per service" || { echo "  FAIL expected 4 containers, found $left: $(mine | grep '^container ' | tr '\n' ' ')"; fails=$((fails + 1)); }

echo "QA: several copies of a service"
# The engine cannot filter by a name on a network, so each container is asked.
# With -a, stopped ones count too.
copies_of_api() {
  docker ps $1 --filter "network=$net" --format '{{.Names}}' | sort | while read -r n; do
    docker inspect "$n" --format '{{range .NetworkSettings.Networks}}{{.Aliases}}{{end}}' 2>/dev/null | grep -qw api && echo "$n"
  done
}
hosts_seen() { for _ in $(seq 1 "$1"); do curl -s --max-time 10 -H "Host: api.qa.localhost" "http://127.0.0.1:$PROXY/" | sed 's/ .*//'; echo; done | grep host= | sort -u | wc -l | tr -d ' '; }
(cd "$WORK/api" && "$FREEWAY" set --replicas 2 >/dev/null && "$FREEWAY" deploy >"$WORK/up5.log" 2>&1) || { fails=$((fails + 1)); tail -20 "$WORK/up5.log"; }
# The deploy command returns when the new version is live; the one it
# replaced is stopped just after, so give that a moment.
for _ in $(seq 1 20); do [ "$(copies_of_api "" | wc -l | tr -d ' ')" = "2" ] && break; sleep 0.5; done
[ "$(copies_of_api "" | wc -l | tr -d ' ')" = "2" ] && echo "  ok   two containers run, and the old one is gone" || { echo "  FAIL copies running: $(copies_of_api "" | tr '\n' ' ')"; fails=$((fails + 1)); }
seen="$(hosts_seen 6)"
[ "$seen" = "2" ] && echo "  ok   requests are shared between the copies" || { echo "  FAIL requests reached $seen copies, wanted 2"; fails=$((fails + 1)); }
stats="$(cd "$WORK/api" && "$FREEWAY" stats 2>&1)"
echo "$stats" | grep -qE "^Network +[0-9.]+ (B|kB|MB) in, [0-9.]+ (B|kB|MB) out" && echo "$stats" | grep -q "^Disk " && ! echo "$stats" | grep -q "^Network    0 B in" \
  && echo "  ok   network and disk traffic are reported: $(echo "$stats" | grep "^Network")" || { echo "  FAIL no traffic figures: $stats"; fails=$((fails + 1)); }
echo "$stats" | grep -q "of 192 MiB" && echo "  ok   usage adds the copies up" || { echo "  FAIL usage with two copies: $stats"; fails=$((fails + 1)); }
# Asleep with two copies, then asked by several at once: no request may reach
# a copy that is not answering yet.
(cd "$WORK/api" && "$FREEWAY" set --sleep-after 1 >/dev/null 2>&1) || { echo "  FAIL sleep when idle could not be set"; fails=$((fails + 1)); }
slept=""
for _ in $(seq 1 110); do
  sleep 1
  (cd "$WORK/api" && "$FREEWAY" status 2>/dev/null | grep -qE "api +asleep") && { slept=yes; break; }
done
[ -n "$slept" ] && echo "  ok   a service with two copies goes to sleep" || { echo "  FAIL the idle service with two copies did not go to sleep"; fails=$((fails + 1)); }
# Waited for by name: a bare wait would also wait for the server.
pids=""; woken="$(date +%s)"
for i in 1 2 3 4 5 6; do
  curl -s -o /dev/null --max-time 60 -w '%{http_code}' -H "Host: api.qa.localhost" "http://127.0.0.1:$PROXY/" >"$WORK/wake$i.code" 9>&- &
  pids="$pids $!"
done
wait $pids
codes="$(for i in 1 2 3 4 5 6; do cat "$WORK/wake$i.code"; echo; done | tr '\n' ' ')"
[ "$codes" = "200 200 200 200 200 200 " ] && echo "  ok   six requests at once wake a sleeping service with two copies, and all are answered" || { echo "  FAIL six requests at once to a sleeping service with two copies, got: $codes after $(($(date +%s) - woken)) s"; fails=$((fails + 1))
  # Seen once and not explained (FLAKE-7): what each part says at that moment.
  echo "    docker answers in $( { TIMEFORMAT=%R; time docker info >/dev/null 2>&1; } 2>&1) s"
  for c in $(copies_of_api -a); do docker inspect --format '    {{.Name}} {{.State.Status}}, started {{.State.StartedAt}}, ended {{.State.FinishedAt}}, exit {{.State.ExitCode}}' "$c"; docker logs --timestamps --tail 4 "$c" 2>&1 | sed 's/^/      /'; done
  (cd "$WORK/api" && "$FREEWAY" status; "$FREEWAY" logs) 2>&1 | tail -25 | sed 's/^/    /'
}
# This app does not end when told to, and has 10 s. Who asks for it meanwhile
# does not wait for that; for both copies in turn it was over 20 s.
took=$(($(date +%s) - woken)); [ "$took" -lt 10 ] && echo "  ok   without waiting until an app that does not end is given up on (${took} s)" || { echo "  FAIL they waited ${took} s for the app to end"; fails=$((fails + 1)); }
# Started by `npm start` in a shell: both copies are told, and wait for no more
# than they need.
saved="$(cd "$WORK/api" && "$FREEWAY" logs 2>&1 | grep -c "saved before the end")"
[ "$saved" -ge 2 ] && echo "  ok   an app is told when it has to end, and can save first" || { echo "  FAIL $saved of 2 copies saved before they ended"; fails=$((fails + 1)); }
(cd "$WORK/api" && "$FREEWAY" set --sleep-after 0 >/dev/null 2>&1) || true
docker stop "$(copies_of_api "" | tail -1)" >/dev/null 2>&1
bad=0; for _ in $(seq 1 6); do curl -s --max-time 10 -H "Host: api.qa.localhost" "http://127.0.0.1:$PROXY/" | grep -q "greeting=hola" || bad=$((bad + 1)); done
[ "$bad" = "0" ] && echo "  ok   with one copy stopped every request is still answered" || { echo "  FAIL $bad of 6 requests failed with one copy stopped"; fails=$((fails + 1)); }
# The first copy now crashes again and again, for real: its own app is told
# to exit, inside its container, each time the engine has started it again.
second="$(copies_of_api -a | grep -- '-r[0-9]*$' | head -1)"
first="$(copies_of_api -a | grep -v -- '-r[0-9]*$' | head -1)"
# The copy stopped by hand above was taken out of service, and that is said once.
for _ in $(seq 1 20); do (cd "$WORK/api" && "$FREEWAY" logs 2>/dev/null) | grep -q "Copy 2 keeps stopping or was stopped" && break; sleep 0.5; done
said="$( (cd "$WORK/api" && "$FREEWAY" logs 2>/dev/null) | grep -c "The container stopped. The engine starts it again")"
(cd "$WORK/api" && "$FREEWAY" logs 2>/dev/null) | grep -q "was stopped from outside" && [ "$said" -le 1 ] \
  && echo "  ok   a copy stopped by hand is taken out of service without a show of restarts" || { echo "  FAIL a copy stopped by hand: $said restart lines"; fails=$((fails + 1)); }
# Two fresh copies for the next check.
(cd "$WORK/api" && "$FREEWAY" deploy >"$WORK/up5b.log" 2>&1) || { fails=$((fails + 1)); tail -20 "$WORK/up5b.log"; }
for _ in $(seq 1 20); do [ "$(copies_of_api "" | wc -l | tr -d ' ')" = "2" ] && break; sleep 0.5; done
second="$(copies_of_api "" | grep -- '-r[0-9]*$' | head -1)"
first="$(copies_of_api "" | grep -v -- '-r[0-9]*$' | head -1)"
crash_log() { (cd "$WORK/api" && "$FREEWAY" logs 2>/dev/null); }
for _ in $(seq 1 90); do
  crash_log | grep -q "The first copy keeps stopping" && break
  docker exec "$first" node -e 'require("http").get("http://127.0.0.1:"+process.env.PORT+"/crash").on("error",()=>{})' >/dev/null 2>&1
  sleep 1
done
crash_log | grep -q "The first copy keeps stopping. It is taken out of service; 1 still running" \
  && echo "  ok   a first copy that keeps crashing is taken out of service" || { echo "  FAIL the crashing first copy was not taken out (first=$first second=$second): $(crash_log | grep "==>" | tail -14 | tr "\n" " ")"; fails=$((fails + 1)); }
bad=0; for _ in $(seq 1 6); do curl -s --max-time 10 -H "Host: api.qa.localhost" "http://127.0.0.1:$PROXY/" | grep -q "greeting=hola" || bad=$((bad + 1)); done
[ "$bad" = "0" ] && echo "  ok   the other copy answers every request" || { echo "  FAIL $bad of 6 requests failed after the first copy was taken out"; fails=$((fails + 1)); }
for _ in $(seq 1 20); do [ "$(docker inspect -f '{{.State.Running}}' "$first" 2>/dev/null)" != "true" ] && break; sleep 0.5; done
[ "$(docker inspect -f '{{.State.Running}}' "$first" 2>/dev/null)" != "true" ] && echo "  ok   and it is no longer run, stopped or removed" || { echo "  FAIL the crashing copy is still being run"; fails=$((fails + 1)); }
(cd "$WORK/api" && "$FREEWAY" set --replicas 1 >/dev/null && "$FREEWAY" deploy >"$WORK/up6.log" 2>&1) || { fails=$((fails + 1)); tail -20 "$WORK/up6.log"; }
for _ in $(seq 1 20); do [ "$(copies_of_api -a | wc -l | tr -d ' ')" = "1" ] && break; sleep 0.5; done
left_copies="$(copies_of_api -a | wc -l | tr -d ' ')"
[ "$left_copies" = "1" ] && echo "  ok   back to one copy, and the stopped one was removed too" || { echo "  FAIL $left_copies api containers left, wanted 1"; fails=$((fails + 1)); }

echo "QA: a command on a schedule"
# It fires at the next minute and is noticed within 30 s of that.
# The checks before this one take longer than that by now, and a look may
# land in the middle of a run, so a full further minute is allowed as well.
cron_wait=$(date +%s)
while [ $(( $(date +%s) - cron_added )) -lt 100 ] || [ $(( $(date +%s) - cron_wait )) -lt 75 ]; do
  (cd "$WORK/api" && "$FREEWAY" cron) | grep -q "(ok " && break
  sleep 3
done
crons="$(cd "$WORK/api" && "$FREEWAY" cron 2>&1)"
echo "$crons" | grep -q "(ok " && echo "  ok   the scheduled command ran in the service and succeeded" || { echo "  FAIL schedule: $crons"; fails=$((fails + 1)); }
(cd "$WORK/api" && "$FREEWAY" cron remove "$(echo "$crons" | head -1 | cut -d' ' -f1)" >/dev/null) || fails=$((fails + 1))

echo "QA: usage over time"
# Sampled once a minute; the api service has been up for longer than that by now.
for _ in $(seq 1 25); do (cd "$WORK/api" && "$FREEWAY" stats 2>/dev/null) | grep -q "^Last hour" && break; sleep 3; done
past="$(cd "$WORK/api" && "$FREEWAY" stats 2>&1 | grep "^Last hour")"
echo "$past" | grep -qE "memory peaked at [0-9.]+ (MiB|GiB); processor averaged [0-9.]+%.*; network [0-9.]+ (B|kB|MB) in, [0-9.]+ (B|kB|MB) out; disk [0-9.]+ (B|kB|MB) read, [0-9.]+ (B|kB|MB) written \([0-9]+ samples\)" \
  && echo "  ok   samples of real usage are kept: $past" || { echo "  FAIL no usage history: $(cd "$WORK/api" && "$FREEWAY" stats 2>&1 | tr '\n' ' ')"; fails=$((fails + 1)); }

echo "QA: nothing piles up in the engine"
site_id="$(sed -n 's/.*"service": *"\([^"]*\)".*/\1/p' "$WORK/site/.freeway.json")"
for n in three four five six; do
  echo "static $n" >"$WORK/site/index.html"
  (cd "$WORK/site" && "$FREEWAY" up >"$WORK/up-$n.log" 2>&1) || { fails=$((fails + 1)); tail -5 "$WORK/up-$n.log"; }
done
check "the sixth version is served" site.qa.localhost / "static six"
kept=0
for _ in $(seq 1 40); do
  kept="$(docker images -q "freeway/$site_id" | wc -l | tr -d ' ')"
  [ "$kept" = "4" ] && break
  sleep 0.5
done
[ "$kept" = "4" ] && echo "  ok   six deploys leave four images (the live one and three to go back to)" || { echo "  FAIL wanted 4 images of the site, found $kept"; fails=$((fails + 1)); }

echo "QA: a deploy that fails gives the data back"
wait "$broken"
[ "$(cat "$WORK/store3.exit")" != 0 ] && echo "  ok   a container that exits at once does not go live" || { echo "  FAIL a container that exits at once went live"; tail -5 "$WORK/store3.log"; fails=$((fails + 1)); }
said="$(kept "get v")"
[ "$said" = 42 ] && echo "  ok   and the version before it is back with its data" || { echo "  FAIL after a failed deploy redis said: $said"; tail -5 "$WORK/store3.log"; fails=$((fails + 1)); }

echo "QA: an image that keeps data, without a volume"
(cd "$WORK/site" && "$FREEWAY" add plain --image redis:7 >"$WORK/plain.log" 2>&1) || { fails=$((fails + 1)); tail -5 "$WORK/plain.log"; }
grep -q "keeps data in /data but the service has no volume" "$WORK/plain.log" && echo "  ok   the deploy log says the data is not kept" || { echo "  FAIL no note about the data"; tail -5 "$WORK/plain.log"; fails=$((fails + 1)); }
unnamed="$(docker ps -q --filter "network=$net" --filter ancestor=redis:7 | xargs docker inspect --format '{{range .Mounts}}{{.Name}}{{"\n"}}{{end}}' | grep -E '^[0-9a-f]{64}$' | sort)"
[ -n "$unnamed" ] || { echo "  FAIL the image has no unnamed volume, so the check below shows nothing"; fails=$((fails + 1)); }

echo "QA: an environment is made from another and deleted"
trial="${net%-production}-trial"
of_trial() { docker ps -a --filter "network=$trial" --format 'container {{.Names}}'; docker volume ls --format 'volume {{.Name}}' | grep -E -- '^volume freeway-.*-trial(\.b)?$'; docker network ls --format 'network {{.Name}}' | grep -xF "network $trial"; }
mkdir -p "$WORK/envs"
(cd "$WORK/envs" && "$FREEWAY" link qa cache && "$FREEWAY" environment trial --from production && "$FREEWAY" deploy) >"$WORK/envs.log" 2>&1 || { echo "  FAIL redis was not deployed to a new environment"; tail -12 "$WORK/envs.log"; fails=$((fails + 1)); }
kinds="$(of_trial | cut -d' ' -f1 | sort -u | tr '\n' ' ')"
[ "$kinds" = "container network volume " ] && echo "  ok   it runs there with a volume and a network of its own" || { echo "  FAIL the new environment has only: $kinds"; fails=$((fails + 1)); }
(cd "$WORK/envs" && "$FREEWAY" environment trial --delete --yes) >"$WORK/envs.log" 2>&1 || { echo "  FAIL it could not be deleted"; tail -5 "$WORK/envs.log"; fails=$((fails + 1)); }
for _ in $(seq 1 60); do left="$(of_trial)"; [ -z "$left" ] && break; sleep 0.5; done
[ -z "$left" ] && echo "  ok   deleting it leaves no container, volume or network" || { echo "  FAIL left after deleting it: $(echo "$left" | tr '\n' ',')"; fails=$((fails + 1)); }
(cd "$WORK/envs" && "$FREEWAY" status 2>/dev/null | grep -qE "cache +active") && echo "  ok   and production's own still runs" || { echo "  FAIL production's service is not active after it"; fails=$((fails + 1)); }

echo "QA: an uploaded service comes along into a pull request's preview"
# The pull request's own app need not build for this: the rest of the project
# is started first. Its branch is GitHub's public example.
mkdir -p "$WORK/uploaded" && echo "uploaded once" >"$WORK/uploaded/index.html"
(cd "$WORK/uploaded" && "$FREEWAY" init prev && "$FREEWAY" up \
  && "$FREEWAY" add asked --repo https://github.com/octocat/Hello-World --branch test) >"$WORK/prev.log" 2>&1
hook="$(cd "$WORK/uploaded" && "$FREEWAY" webhook --previews -s asked 2>>"$WORK/prev.log")"
notice() { # the action
  local body sum
  body='{"action":"'$1'","number":7,"pull_request":{"head":{"ref":"test","repo":{"full_name":"o/h"}},"base":{"repo":{"full_name":"o/h"}}}}'
  sum="$(printf %s "$body" | openssl dgst -sha256 -hmac "$(echo "$hook" | awk '/^Secret /{print $2}')" | sed 's/.*= *//')"
  curl -s -m 60 -H "X-GitHub-Event: pull_request" -H "X-Hub-Signature-256: sha256=$sum" -H "Content-Type: application/json" \
    --data "$body" "http://127.0.0.1:18478$(echo "$hook" | sed -n 's/^Payload URL.*address>//p')"
}
at() { curl -s -m 5 -H "Host: uploaded.$1prev.localhost" "http://127.0.0.1:$PROXY/"; }
of_preview() { docker ps -a --filter name=freeway- --format '{{.Names}} {{.Networks}}' | grep -c -- '-pr-7$'; }
said="$(notice opened)"
for _ in $(seq 1 120); do [ "$(at pr-7.)" = "uploaded once" ] && break; sleep 0.5; done
[ "$(at pr-7.)" = "uploaded once" ] && [ "$(of_preview)" = 1 ] && echo "  ok   it answers there, in a container of its own" || { echo "  FAIL it is not in the preview ($(of_preview) containers; $said)"; tail -12 "$WORK/prev.log"; fails=$((fails + 1)); }
said="$(notice closed)"
for _ in $(seq 1 60); do [ "$(of_preview)" = 0 ] && break; sleep 0.5; done
[ "$(of_preview)" = 0 ] && [ "$(at "")" = "uploaded once" ] && echo "  ok   closing it removes that one, and production's still answers" || { echo "  FAIL after closing: $(of_preview) containers left, production says: $(at "" | head -c 200) ($said)"; fails=$((fails + 1)); }
(cd "$WORK/uploaded" && "$FREEWAY" deploy) >"$WORK/prev.log" 2>&1 && echo "  ok   and its build is still there to deploy" || { echo "  FAIL production's build went with the preview"; tail -5 "$WORK/prev.log"; fails=$((fails + 1)); }
(cd "$WORK/uploaded" && "$FREEWAY" delete --project --yes) >/dev/null 2>&1

echo "QA: a request in progress during a deploy"
# Where a deploy takes longer than the short request, a long one is tried. The
# old version is given 30 seconds to finish.
for secs in 8 25; do
  curl -s --max-time 60 -H "Host: api.qa.localhost" "http://127.0.0.1:$PROXY/slow/$secs" >"$WORK/slow.txt" 9>&- & slow=$!
  sleep 0.5
  (cd "$WORK/api" && "$FREEWAY" deploy >"$WORK/slow.log" 2>&1) || { fails=$((fails + 1)); tail -5 "$WORK/slow.log"; }
  kill -0 "$slow" 2>/dev/null && break
done
kill -0 "$slow" 2>/dev/null && echo "  ok   the new version is live while the old one still answers" || { echo "  FAIL the request ended before the deploy did, so this shows nothing"; fails=$((fails + 1)); }
wait "$slow"
grep -q "slow answer" "$WORK/slow.txt" && echo "  ok   and the old one finishes its answer" || { echo "  FAIL the request got: $(head -c 200 "$WORK/slow.txt")"; fails=$((fails + 1)); }

echo "QA: the server stops and starts again"
# What an app says meanwhile belongs in its log, once.
find_api
boots="$(cd "$WORK/api" && "$FREEWAY" logs 2>/dev/null | grep -c "^boot ")"
api_port="$(docker port "$api_container" | sed -n 's/.*127.0.0.1:\([0-9]*\)$/\1/p' | head -1)"
stop_server
kill -0 "$SERVER" 2>/dev/null && { echo "  FAIL the server did not stop within 20 s"; fails=$((fails + 1)); } || echo "  ok   the server stops while its containers run"
curl -s -o /dev/null --max-time 3 "http://127.0.0.1:$PROXY/" && { echo "  FAIL something still answers for the server"; fails=$((fails + 1)); }
curl -s --max-time 10 "http://127.0.0.1:$api_port/crash" >/dev/null
for _ in $(seq 1 60); do sleep 0.5; curl -s --max-time 5 "http://127.0.0.1:$api_port/health" | grep -q "^ok$" && break; done
# The engine comes up after the server, as when a machine starts: until then
# the address the server asks has nobody behind it.
engine() { node .ccf/hooks/late-engine.mjs 18477 "$ENDPOINT" 9>&- & ENGINE=$!; }
ENDPOINT="${DOCKER_HOST:-$(docker context inspect -f '{{.Endpoints.docker.Host}}')}"
usual="${DOCKER_HOST:-}"
export DOCKER_HOST=tcp://127.0.0.1:18477
start_server
if [ -n "$usual" ]; then DOCKER_HOST="$usual"; else unset DOCKER_HOST; fi
for _ in $(seq 1 60); do grep -q "waiting for the container engine" "$WORK/server.log" && break; sleep 0.5; done
grep -q "waiting for the container engine" "$WORK/server.log" && echo "  ok   a server that starts before the engine says it waits" || { echo "  FAIL the server does not say it waits for the engine"; fails=$((fails + 1)); }
engine
for _ in $(seq 1 60); do curl -s --max-time 5 -H "Host: api.qa.localhost" "http://127.0.0.1:$PROXY/health" | grep -q "^ok$" && break; sleep 0.5; done
check "the app is served by the new server" api.qa.localhost / "greeting=hola"
sleep 3
said="$(cd "$WORK/api" && "$FREEWAY" logs 2>/dev/null)"
[ "$(grep -c "^boot " <<<"$said") $(grep -c "^crashing on request" <<<"$said")" = "$((boots + 1)) 1" ] && echo "  ok   what the app said while the server was down is in the logs, once" || { echo "  FAIL wanted $((boots + 1)) boots and 1 crash in the logs:"; echo "$said" | tail -12; fails=$((fails + 1)); }

# The engine is away for a moment under a running server, which must not lose
# sight of the containers: what the app says afterwards is still in its log.
kill "$ENGINE"; sleep 5; engine
check "an app is served although the engine was away" api.qa.localhost /health "ok"
curl -s --max-time 10 "http://127.0.0.1:$api_port/crash" >/dev/null
for _ in $(seq 1 60); do
  said="$(cd "$WORK/api" && "$FREEWAY" logs 2>/dev/null)"
  [ "$(grep -c "^boot " <<<"$said")" -ge "$((boots + 2))" ] && break; sleep 0.5
done
[ "$(grep -c "^boot " <<<"$said") $(grep -c "^crashing on request" <<<"$said")" = "$((boots + 2)) 2" ] && echo "  ok   and what it says afterwards is in the logs, once" || { echo "  FAIL wanted $((boots + 2)) boots and 2 crashes in the logs:"; echo "$said" | tail -12; fails=$((fails + 1)); }

remember
kinds="$(mine -a | cut -d' ' -f1 | sort -u | tr '\n' ' ')"
[ "$kinds" = "container image network volume " ] || { echo "  FAIL before the delete only these were found, so the check below shows little: $kinds"; fails=$((fails + 1)); }
(cd "$WORK/site" && "$FREEWAY" delete --project --yes >/dev/null 2>&1) || { echo "  FAIL the project could not be deleted"; fails=$((fails + 1)); }
for _ in $(seq 1 60); do
  left="$(mine -a)"
  [ -z "$left" ] && break
  sleep 0.5
done
[ -z "$left" ] && echo "  ok   deleting the project removes its images, volumes, networks and containers" \
  || { echo "  FAIL left after the delete: $(echo "$left" | tr '\n' ',')"; fails=$((fails + 1)); }

left="$(docker volume ls -q | grep -cxF "${unnamed:-none}")"
[ "$left" = 0 ] && echo "  ok   and its unnamed volume" || { echo "  FAIL $left unnamed volume(s) left after the delete"; fails=$((fails + 1)); }

dashboard_result || fails=$((fails + 1))
wait "$ACME" || fails=$((fails + 1))
cat "$SIDE/acme.log"

if [ "$fails" -eq 0 ]; then echo "QA: GREEN"; else echo "QA: RED — $fails check(s) failed"; cat "$WORK/server.log" | tail -20; exit 1; fi
