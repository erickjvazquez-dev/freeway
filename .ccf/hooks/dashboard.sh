#!/usr/bin/env bash
# QA for the dashboard: a real server (process runtime), one deployed site,
# and a headless browser clicking through the pages. Skips (exit 0) when
# there is no Chromium-based browser or no Node to drive it.
set -uo pipefail
export MSYS_NO_PATHCONV=1 MSYS2_ARG_CONV_EXCL='*'
export PATH="$HOME/.cargo/bin:$PATH"
cd "$(dirname "$0")/../.."
ROOT="$(pwd)"
command -v cygpath >/dev/null && ROOT="$(cygpath -m "$ROOT")"

BROWSER=""
for candidate in "/c/Program Files (x86)/Microsoft/Edge/Application/msedge.exe" \
  "/c/Program Files/Google/Chrome/Application/chrome.exe" \
  "$(command -v chromium 2>/dev/null)" "$(command -v google-chrome 2>/dev/null)" "$(command -v microsoft-edge 2>/dev/null)"; do
  [ -n "$candidate" ] && [ -x "$candidate" ] && { BROWSER="$candidate"; break; }
done
if [ -z "$BROWSER" ] || ! command -v node >/dev/null; then
  echo "DASHBOARD QA: SKIPPED — needs a Chromium-based browser and Node"
  [ -n "${QA_REQUIRE:-}" ] && exit 1
  exit 0
fi

command -v cygpath >/dev/null && BROWSER="$(cygpath -m "$BROWSER")"
if [ -z "${QA_NO_BUILD:-}" ]; then
  cargo build --quiet || { echo "DASHBOARD QA: RED — build failed"; exit 1; }
fi
FREEWAY="${CARGO_TARGET_DIR:-$ROOT/target}/debug/freeway"
WORK="$(mktemp -d)"
command -v cygpath >/dev/null && WORK="$(cygpath -m "$WORK")"
export FREEWAY_CONFIG_DIR="$WORK/config"
unset FREEWAY_SERVER FREEWAY_TOKEN

"$FREEWAY" server --data-dir "$WORK/data" --api-addr 127.0.0.1:18578 --proxy-addr 127.0.0.1:18580 \
  --runtime process >"$WORK/server.log" 2>&1 &
SERVER=$!
cleanup() {
  (cd "$WORK/site" 2>/dev/null && "$FREEWAY" delete --project --yes >/dev/null 2>&1)
  kill "$SERVER" 2>/dev/null
  wait "$SERVER" 2>/dev/null
  sleep 1
  rm -rf "$WORK" 2>/dev/null
}
trap cleanup EXIT

for _ in $(seq 1 100); do [ -f "$WORK/data/server.json" ] && break; sleep 0.2; done
mkdir -p "$WORK/site" && echo "<h1>hello</h1>" >"$WORK/site/index.html"
"$FREEWAY" login --data-dir "$WORK/data" >/dev/null \
  && (cd "$WORK/site" && "$FREEWAY" init demo >/dev/null && "$FREEWAY" up >/dev/null && "$FREEWAY" up >/dev/null) \
  || { echo "DASHBOARD QA: RED — could not set up the demo project"; tail -20 "$WORK/server.log"; exit 1; }

echo "DASHBOARD QA"
if node "$ROOT/.ccf/hooks/dashboard.mjs" "$BROWSER" http://127.0.0.1:18578 "$(cat "$WORK/data/admin-token")" "$WORK"; then
  echo "DASHBOARD QA: GREEN"
else
  echo "DASHBOARD QA: RED"
  exit 1
fi
