#!/usr/bin/env bash
# Gets a real certificate from an ACME test authority (Pebble, in a
# container) for an app served by a freshly started freeway, then checks the
# app answers over HTTPS with that certificate. Skips without Docker.
set -u
# When run from qa.sh this would be the pipe that keeps its server alive;
# nothing started here may hold it open.
exec 9>&- 2>/dev/null
cd "$(dirname "$0")/../.."
export MSYS_NO_PATHCONV=1
command -v docker >/dev/null && docker info >/dev/null 2>&1 || { echo "ACME QA: SKIPPED (no container engine)"; exit 0; }

BIN="${FREEWAY_BIN:-target/debug/freeway}"
[ -x "$BIN" ] || BIN="$BIN.exe"
[ -x "$BIN" ] || { echo "ACME QA: no freeway binary at $BIN (run cargo build)"; exit 1; }
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"

W="$(mktemp -d)"
case "$(uname -s)" in MINGW*|MSYS*) W="$(cygpath -m "$W")";; esac
HOST=acme-app.test
PANEL=acme-panel.test
PEBBLE="freeway-acme-qa-$$"
fails=0
ok()   { echo "  ok   $1"; }
bad()  { echo "  FAIL $1"; fails=$((fails+1)); }
check(){ if [ "$2" = "$3" ]; then ok "$1"; else bad "$1 (got '$2', wanted '$3')"; fi; }

cleanup() {
  exec 9>&- 2>/dev/null
  docker rm -f "$PEBBLE" >/dev/null 2>&1
  sleep 1
  rm -rf "$W" 2>/dev/null
}
trap cleanup EXIT

# The authority. It checks names by asking port 5002 of whatever the name
# resolves to; the name is pointed at this machine.
docker run -d --name "$PEBBLE" --add-host "$HOST:host-gateway" --add-host "$PANEL:host-gateway" \
  -e PEBBLE_VA_NOSLEEP=1 -e PEBBLE_WFE_NONCEREJECT=0 \
  -p 127.0.0.1:14000:14000 -p 127.0.0.1:15000:15000 \
  ghcr.io/letsencrypt/pebble:latest >/dev/null || { echo "ACME QA: could not start the test authority"; exit 1; }
docker cp "$PEBBLE:/test/certs/pebble.minica.pem" "$W/minica.pem" >/dev/null
for _ in $(seq 1 30); do
  curl -s --cacert "$W/minica.pem" https://localhost:14000/dir >/dev/null && break; sleep 0.5
done

export FREEWAY_CONFIG_DIR="$W/config"
exec 9> >("$BIN" server --data-dir "$W/data" --api-addr 127.0.0.1:17901 \
  --proxy-addr 0.0.0.0:5002 --tls-addr 127.0.0.1:17943 --runtime process --repo-poll 0 \
  --api-domain "$PANEL" --acme https://localhost:14000/dir --acme-ca-file "$W/minica.pem" \
  --stop-on-stdin-close > "$W/server.log" 2>&1)
for _ in $(seq 1 40); do curl -s http://127.0.0.1:17901/health >/dev/null && break; sleep 0.25; done

mkdir -p "$W/site" && echo "served over https" > "$W/site/index.html"
(
  cd "$W/site" || exit 1
  "$BIN" login --data-dir "$W/data" >/dev/null &&
  "$BIN" init acmeqa >/dev/null &&
  "$BIN" up >/dev/null &&
  "$BIN" domain "$HOST" >/dev/null
) || bad "deploying the test site"

check "the site answers over plain HTTP" \
  "$(curl -s -H "Host: $HOST" http://127.0.0.1:5002/)" "served over https"

# The certificate arrives by itself.
for _ in $(seq 1 90); do [ -f "$W/data/certs/$HOST.crt" ] && break; sleep 1; done
[ -f "$W/data/certs/$HOST.crt" ] && ok "a certificate was issued for $HOST" || bad "no certificate after 90 s"

# The authority's root changes on every start; it is published on its
# management port. openssl does the checking: the system's curl may use a
# TLS library that reads certificate files differently.
curl -sk https://localhost:15000/roots/0 > "$W/root.pem"
verify() { echo | openssl s_client -connect 127.0.0.1:17943 -servername "$HOST" -CAfile "$1" -verify_return_error 2>&1 | grep -q "Verify return code: 0 (ok)" && echo 1 || echo 0; }
check "the certificate served for $HOST is signed by the authority" "$(verify "$W/root.pem")" "1"
check "and is not accepted by someone who trusts another authority" "$(verify "$W/minica.pem")" "0"
check "the site answers over HTTPS" \
  "$(curl -sk --resolve "$HOST:17943:127.0.0.1" "https://$HOST:17943/")" "served over https"
check "plain HTTP is now sent on to HTTPS" \
  "$(curl -s -o /dev/null -w '%{http_code} %{redirect_url}' -H "Host: $HOST" "http://127.0.0.1:5002/page?x=1")" "308 https://$HOST:17943/page?x=1"
check "the command line shows the HTTPS address" \
  "$(cd "$W/site" && "$BIN" domain | grep -c "https://$HOST:17943")" "1"
check "nothing is left of the check" \
  "$(curl -s -o /dev/null -w '%{http_code}' -H 'Host: nowhere.test' http://127.0.0.1:5002/.well-known/acme-challenge/x)" "404"
check "the account is kept for next time" "$([ -s "$W/data/acme-account.json" ] && echo yes)" "yes"
# The dashboard and API at a name of their own.
for _ in $(seq 1 60); do [ -f "$W/data/certs/$PANEL.crt" ] && break; sleep 1; done
panel() { curl -sk --resolve "$PANEL:17943:127.0.0.1" -o /dev/null -w '%{http_code}' "$@"; }
TOKEN="$(cat "$W/data/admin-token")"
check "the dashboard is served at its own name over HTTPS" "$(panel "https://$PANEL:17943/")" "200"
check "and the API, with a token" "$(panel -H "Authorization: Bearer $TOKEN" "https://$PANEL:17943/api/v1/projects")" "200"
check "and not without one" "$(panel "https://$PANEL:17943/api/v1/projects")" "401"
check "a token sent there in the clear is refused" \
  "$(curl -s -o /dev/null -w '%{http_code}' -H "Host: $PANEL" -H "Authorization: Bearer $TOKEN" http://127.0.0.1:5002/api/v1/projects)" "403"
check "a browser that starts in the clear is sent to HTTPS" \
  "$(curl -s -o /dev/null -w '%{http_code} %{redirect_url}' -H "Host: $PANEL" http://127.0.0.1:5002/)" "308 https://$PANEL:17943/"
# The command line over HTTPS, with a certificate of one's own. "localhost" is
# the one name that resolves everywhere without touching the system.
mkdir -p "$W/data2/certs"
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 2 -subj "/CN=qa root" \
  -keyout "$W/root2.key" -out "$W/root2.pem" 2>/dev/null
openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -subj "/CN=localhost" \
  -keyout "$W/data2/certs/localhost.key" -out "$W/leaf.csr" 2>/dev/null
printf 'subjectAltName=DNS:localhost\nbasicConstraints=CA:FALSE\n' >"$W/leaf.ext"
openssl x509 -req -in "$W/leaf.csr" -CA "$W/root2.pem" -CAkey "$W/root2.key" -CAcreateserial -days 2 \
  -extfile "$W/leaf.ext" -out "$W/data2/certs/localhost.crt" 2>/dev/null
"$BIN" server --data-dir "$W/data2" --api-addr 127.0.0.1:17902 --proxy-addr 127.0.0.1:17903 --tls-addr 127.0.0.1:17944 \
  --api-domain localhost --runtime process --repo-poll 0 >"$W/server2.log" 2>&1 & SECOND=$!
for _ in $(seq 1 40); do curl -s http://127.0.0.1:17902/health >/dev/null && break; sleep 0.25; done
login() { env FREEWAY_CONFIG_DIR="$W/config2" "$@" "$BIN" login --server https://localhost:17944 --token "$(cat "$W/data2/admin-token")" 2>&1; }
check "the command line does not log in to a server it cannot verify" "$(login FREEWAY_CA_FILE= | grep -c "Logged in")" "0"
check "and does when told which certificate to trust" "$(login FREEWAY_CA_FILE="$W/root2.pem" | grep -c "Logged in")" "1"
kill "$SECOND" 2>/dev/null; wait "$SECOND" 2>/dev/null
check "it is not asked for again while fresh" "$(grep -c "$HOST is now served over HTTPS" "$W/server.log")" "1"

if [ "$fails" -gt 0 ]; then
  echo "--- server log"; tail -20 "$W/server.log"
  echo "--- authority log"; docker logs "$PEBBLE" 2>&1 | tail -15
  echo "ACME QA: RED ($fails failed)"; exit 1
fi
echo "ACME QA: GREEN"
