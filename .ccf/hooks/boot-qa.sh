#!/usr/bin/env bash
# QA of `freeway server --print-unit` on macOS (a launchd agent) and Windows (a
# scheduled task), the way the README says to install it: a site is deployed,
# the server is killed, and the site must come back. It changes what the system
# starts by itself, so it only ever runs on a GitHub runner. unit-qa.sh is the
# same for Linux.
set -uo pipefail
if [ "${GITHUB_ACTIONS:-}" != "true" ]; then
  echo "BOOT QA: SKIPPED — only for a GitHub runner, which is thrown away afterwards"
  exit 0
fi
cd "$(dirname "$0")/../.."
API=18678
PROXY=18680
fails=0
ok() { echo "  ok   $1"; }
fail() { echo "  FAIL $1"; fails=$((fails + 1)); }

cargo build --quiet || { echo "BOOT QA: RED — build failed"; exit 1; }
WORK="$(mktemp -d)"
FREEWAY="$(pwd)/target/debug/freeway"
case "$(uname -s)" in
Darwin) system=mac ;;
*) system=windows; WORK="$(cygpath -m "$WORK")"; FREEWAY="$(cygpath -m "$FREEWAY")" ;;
esac
# A space and a letter beyond ASCII, as in many a user's folder.
DATA="$WORK/my dáta"
export FREEWAY_CONFIG_DIR="$WORK/config"
unset FREEWAY_SERVER FREEWAY_TOKEN
settings=(--data-dir "$DATA" --api-addr "127.0.0.1:$API" --proxy-addr "127.0.0.1:$PROXY" --runtime process)
ps1() { powershell -NoProfile -NonInteractive -Command "\$ErrorActionPreference='Stop'; $1"; }

if [ $system = mac ]; then
  AGENT="$HOME/Library/LaunchAgents/freeway.plist"
  [ -e "$AGENT" ] && { echo "BOOT QA: RED — $AGENT already exists"; exit 1; }
  install() {
    mkdir -p "$HOME/Library/LaunchAgents"
    "$FREEWAY" server "${settings[@]}" --print-unit >"$AGENT" && plutil -lint "$AGENT" \
      && launchctl bootstrap "gui/$(id -u)" "$AGENT"
  }
  uninstall() { launchctl bootout "gui/$(id -u)/freeway"; rm -f "$AGENT"; }
  server_pid() { lsof -nP -t -iTCP:$API -sTCP:LISTEN | head -1; }
  end_server() { kill -9 "$1"; }
  state() { launchctl print "gui/$(id -u)/freeway" | head -40; }
else
  install() {
    ps1 "Register-ScheduledTask -TaskName freeway -Xml (& '$FREEWAY' server --data-dir '$DATA' --api-addr 127.0.0.1:$API --proxy-addr 127.0.0.1:$PROXY --runtime process --print-unit | Out-String) | Out-Null; Start-ScheduledTask -TaskName freeway"
  }
  uninstall() { ps1 "Stop-ScheduledTask -TaskName freeway; Unregister-ScheduledTask -TaskName freeway -Confirm:\$false"; }
  server_pid() { netstat -ano | tr -d '\r' | awk -v a="127.0.0.1:$API" '$2 == a && $4 == "LISTENING" { print $5; exit }'; }
  end_server() { ps1 "Stop-Process -Id $1 -Force"; }
  state() { ps1 "Get-ScheduledTask freeway | Select-Object State; Get-ScheduledTaskInfo freeway | Format-List"; }
fi

cleanup() {
  uninstall >/dev/null 2>&1
  rm -rf "$WORK"
}
trap cleanup EXIT

served() { # seconds: is the site answering through the proxy?
  for _ in $(seq 1 "$1"); do
    curl -s --max-time 5 -H "Host: site.bootqa.localhost" "http://127.0.0.1:$PROXY/" | grep -qF "boot one" && return 0
    sleep 1
  done
  return 1
}
tell() { state; echo "--- server.log"; tail -30 "$DATA/server.log"; }

echo "BOOT QA: the printed unit on $system"
if install; then ok "the system takes it"; else fail "it could not be installed"; fi
for _ in $(seq 1 60); do [ -f "$DATA/server.json" ] && [ -n "$(server_pid)" ] && break; sleep 0.5; done
first="$(server_pid)"
if [ -z "$first" ]; then
  fail "no server is running"
  tell
  echo "BOOT QA: RED — $fails check(s) failed"
  exit 1
fi
ok "it starts the server"
grep -q "Z   API and dashboard" "$DATA/server.log" && ok "what the server says is in its log file" \
  || { fail "the log file does not have it"; tell; }

"$FREEWAY" login --data-dir "$DATA" >/dev/null || fail "the login"
mkdir -p "$WORK/site"
echo "boot one" >"$WORK/site/index.html"
(cd "$WORK/site" && "$FREEWAY" init bootqa >/dev/null && "$FREEWAY" up >"$WORK/up.log" 2>&1) || { fail "the deploy"; tail -20 "$WORK/up.log"; }
served 20 && ok "a site deployed on it is served" || { fail "the site is not served"; tell; }

echo "BOOT QA: the server is killed"
end_server "$first"
since=$SECONDS
# On Windows the task's trigger comes once a minute.
served 100 && ok "the site is served again after $((SECONDS - since)) s" || { fail "the site is not served"; tell; }
second="$(server_pid)"
[ -n "$second" ] && [ "$second" != "$first" ] && ok "by a new server" || fail "was process $first, is now '$second'"

echo "BOOT QA: it is taken away again"
uninstall
for _ in $(seq 1 30); do [ -z "$(server_pid)" ] && break; sleep 0.5; done
[ -z "$(server_pid)" ] && ok "the server is stopped and stays so" || fail "the server still runs"

if [ "$fails" -eq 0 ]; then
  echo "BOOT QA: GREEN"
else
  echo "BOOT QA: RED — $fails check(s) failed"
  exit 1
fi
