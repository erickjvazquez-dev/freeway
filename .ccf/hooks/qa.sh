#!/usr/bin/env bash
# QA against real containers: starts a ferro server on the docker runtime,
# deploys a static site, a Node app that reads a variable, and a redis image,
# and checks each through the proxy. Skips (exit 0) when no engine is running.
set -uo pipefail
# Git Bash would rewrite arguments such as /health into Windows paths.
export MSYS_NO_PATHCONV=1 MSYS2_ARG_CONV_EXCL='*'
export PATH="/c/Users/erick/.cargo/bin:$HOME/.cargo/bin:$PATH"
cd "$(dirname "$0")/../.."
ROOT="$(pwd)"

# The dashboard check needs no container engine, so it always runs first.
./.ccf/hooks/dashboard.sh || exit 1

if ! docker info >/dev/null 2>&1; then
  echo "QA: SKIPPED — no container engine is running"
  exit 0
fi

cargo build --quiet || { echo "QA: RED — build failed"; exit 1; }
FERRO="$ROOT/target/debug/ferro"
WORK="$(mktemp -d)"
command -v cygpath >/dev/null && WORK="$(cygpath -m "$WORK")"
export FERRO_CONFIG_DIR="$WORK/config"
unset FERRO_SERVER FERRO_TOKEN
PROXY=18480
fails=0

"$FERRO" server --data-dir "$WORK/data" --api-addr 127.0.0.1:18478 --proxy-addr 127.0.0.1:$PROXY \
  --runtime docker --health-timeout 180 >"$WORK/server.log" 2>&1 &
SERVER=$!

cleanup() {
  (cd "$WORK/site" 2>/dev/null && "$FERRO" delete --project --yes >/dev/null 2>&1)
  kill "$SERVER" 2>/dev/null
  wait "$SERVER" 2>/dev/null
  sleep 1
  rm -rf "$WORK"
}
trap cleanup EXIT

for _ in $(seq 1 100); do [ -f "$WORK/data/server.json" ] && break; sleep 0.2; done
"$FERRO" login --data-dir "$WORK/data" >/dev/null || { echo "QA: RED — login failed"; cat "$WORK/server.log"; exit 1; }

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

mkdir -p "$WORK/site" "$WORK/api"
echo "static one" >"$WORK/site/index.html"
cat >"$WORK/api/package.json" <<'JSON'
{ "name": "api", "version": "1.0.0", "scripts": { "start": "node server.js" } }
JSON
cat >"$WORK/api/server.js" <<'JS'
const http = require("http");
http.createServer((req, res) => {
  if (req.url === "/health") return res.end("ok");
  res.end(`greeting=${process.env.GREETING} redis=${process.env.REDIS_URL}`);
}).listen(process.env.PORT, "0.0.0.0");
JS

echo "QA: static site"
(cd "$WORK/site" && "$FERRO" init qa >/dev/null && "$FERRO" up >"$WORK/up1.log" 2>&1) || { fails=$((fails + 1)); tail -20 "$WORK/up1.log"; }
check "static site is served" site.qa.localhost / "static one"
echo "static two" >"$WORK/site/index.html"
(cd "$WORK/site" && "$FERRO" up >"$WORK/up2.log" 2>&1) || { fails=$((fails + 1)); tail -20 "$WORK/up2.log"; }
check "redeploy replaces the old version" site.qa.localhost / "static two"

echo "QA: redis template"
(cd "$WORK/site" && "$FERRO" add cache --template redis >"$WORK/redis.log" 2>&1) || { fails=$((fails + 1)); tail -20 "$WORK/redis.log"; }

echo "QA: node app with variables and a health check"
(cd "$WORK/site" && "$FERRO" add api >/dev/null)
(cd "$WORK/api" && "$FERRO" link qa api >/dev/null \
  && "$FERRO" set --healthcheck /health >/dev/null \
  && "$FERRO" variables set GREETING=hola 'REDIS_URL=${{cache.REDIS_URL}}' >/dev/null \
  && "$FERRO" up >"$WORK/up3.log" 2>&1) || { fails=$((fails + 1)); tail -30 "$WORK/up3.log"; }
check "node app sees its variable" api.qa.localhost / "greeting=hola"
check "reference to another service resolves" api.qa.localhost / "redis=redis://cache:6379"

(cd "$WORK/site" && "$FERRO" status)
left="$(docker ps --filter label=ferro=1 -q | wc -l | tr -d ' ')"
[ "$left" = "3" ] && echo "  ok   exactly one container per service" || { echo "  FAIL expected 3 containers, found $left"; fails=$((fails + 1)); }

if [ "$fails" -eq 0 ]; then echo "QA: GREEN"; else echo "QA: RED — $fails check(s) failed"; cat "$WORK/server.log" | tail -20; exit 1; fi
