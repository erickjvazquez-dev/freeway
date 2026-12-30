#!/usr/bin/env bash
# QA of `freeway server --build-cache-gb`. The build cache belongs to the whole
# engine, so this never uses the machine's own: it starts a second engine in a
# container and points everything here at that one with DOCKER_HOST.
set -uo pipefail
export PATH="$HOME/.cargo/bin:$PATH" MSYS_NO_PATHCONV=1
cd "$(dirname "$0")/../.."
FREEWAY="$(pwd)/target/debug/freeway"
command -v cygpath >/dev/null && FREEWAY="$(cygpath -m "$FREEWAY")"
skip() { echo "CACHE QA: SKIPPED — $1"; [ -n "${CACHE_QA_REQUIRE:-}" ] && exit 1; exit 0; }
docker info >/dev/null 2>&1 || skip "no container engine is running"
[ -n "${QA_NO_BUILD:-}" ] || cargo build --quiet || { echo "CACHE QA: RED — build failed"; exit 1; }

NAME="freeway-cache-qa-$$"
ENGINE=tcp://127.0.0.1:18750
WORK="$(mktemp -d)"
command -v cygpath >/dev/null && WORK="$(cygpath -m "$WORK")"
SERVER=
cleanup() {
  [ -n "$SERVER" ] && kill "$SERVER" 2>/dev/null && wait "$SERVER" 2>/dev/null
  env -u DOCKER_HOST docker rm -fv "$NAME" >/dev/null 2>&1
  rm -rf "$WORK"
}
trap cleanup EXIT
docker run -d --privileged --name "$NAME" -e DOCKER_TLS_CERTDIR= -p 127.0.0.1:18750:2375 docker:29-dind >/dev/null 2>&1 || skip "a second engine could not be started"
for _ in $(seq 120); do docker -H "$ENGINE" info >/dev/null 2>&1 && break; sleep 0.5; done
export DOCKER_HOST="$ENGINE" FREEWAY_CONFIG_DIR="$WORK/config"
unset FREEWAY_SERVER FREEWAY_TOKEN DOCKER_CONTEXT
[ -z "$(docker images -q)" ] || { echo "CACHE QA: RED — the second engine is not empty, so it is not ours"; exit 1; }

fails=0
check() { if [ "$1" = 0 ]; then echo "  ok   $2"; else echo "  FAIL $2"; fails=$((fails + 1)); fi; }
# The part of the cache no image uses, in whole MB.
# (Without a "Private:" line nothing is shared, and the total is that part.)
private() { docker builder du | awk '$1 == "Private:" || $1 == "Total:" { v = $2; n = v + 0; if (v ~ /GB$/) n *= 1000; else if (v !~ /MB$/) n = 0; if (!found) mb = int(n); if ($1 == "Private:") found = 1 } END { print mb + 0 }'; }
start() { # flags
  "$FREEWAY" server --data-dir "$WORK/data" --api-addr 127.0.0.1:18778 --proxy-addr 127.0.0.1:18780 --runtime docker --health-timeout 2 "$@" >"$WORK/server.log" 2>&1 & SERVER=$!
  for _ in $(seq 100); do curl -s -m 1 -o /dev/null http://127.0.0.1:18778/health && return; sleep 0.1; done
}
stop() { kill "$SERVER"; wait "$SERVER" 2>/dev/null; SERVER=; }
# The app's own port cannot be reached through the second engine, so the
# deployment itself fails. Its build is what matters here.
deploy() { printf 'FROM busybox\nRUN echo %s && dd if=/dev/zero of=/big bs=1M count=700\nRUN rm /big\nCMD ["true"]\n' "$1" >"$WORK/app/Dockerfile"; (cd "$WORK/app" && "$FREEWAY" up >"$WORK/up.log" 2>&1); }

echo "CACHE QA"
mkdir "$WORK/app"
start
"$FREEWAY" login --data-dir "$WORK/data" >/dev/null && (cd "$WORK/app" && "$FREEWAY" init cache >/dev/null)
deploy one; deploy two
grep -q "Building the image" "$WORK/up.log"; check $? "two images are built"
sleep 2; full="$(private)"; [ "$full" -gt 1200 ]; check $? "without a limit the cache is left alone ($full MB)"
stop; start --build-cache-gb 1
for _ in $(seq 60); do grep -q "build cache" "$WORK/server.log" && break; sleep 0.5; done
now="$(private)"; [ "$now" -le 1000 ] && [ "$now" -gt 0 ]; check $? "a server started with a limit of 1 GB brings it under that ($now MB)"
grep -q "Removed .* of the build cache" "$WORK/server.log"; check $? "and says how much went"
seen="$(grep -c "of the build cache" "$WORK/server.log")"
deploy three
for _ in $(seq 60); do [ "$(grep -c "of the build cache" "$WORK/server.log")" -gt "$seen" ] && break; sleep 0.5; done
now="$(private)"; [ "$(grep -c "of the build cache" "$WORK/server.log")" -gt "$seen" ] && [ "$now" -le 1000 ]; check $? "so does the next build ($now MB)"
[ "$fails" = 0 ] && { echo "CACHE QA: GREEN"; exit 0; }
tail -20 "$WORK/server.log"; echo "CACHE QA: RED — $fails failed"; exit 1
