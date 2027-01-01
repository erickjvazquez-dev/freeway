#!/usr/bin/env bash
# QA of `freeway server --print-unit` under a real systemd, on the docker
# runtime: installs the printed unit, deploys a site, kills the server, restarts
# the service, and checks the site each time. It needs Linux with systemd as
# the init system, sudo without a password and a container engine, which is a
# CI runner. Anywhere else it skips (exit 0), unless UNIT_QA_REQUIRE is set.
set -uo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
cd "$(dirname "$0")/../.."
ROOT="$(pwd)"
UNIT=freeway-qa
INSTALLED="/etc/systemd/system/$UNIT.service"

skip() {
  echo "UNIT QA: SKIPPED — $1"
  # Where the check is required (CI), a skip must not pass for a success.
  [ -n "${UNIT_QA_REQUIRE:-}" ] && exit 1
  exit 0
}
[ "$(uname -s)" = "Linux" ] || skip "not Linux"
[ -d /run/systemd/system ] || skip "systemd is not this system's init"
sudo -n true 2>/dev/null || skip "no sudo without a password"
docker info >/dev/null 2>&1 || skip "no container engine is running"
# Never write over a unit somebody else installed.
[ -e "$INSTALLED" ] && { echo "UNIT QA: RED — $INSTALLED already exists"; exit 1; }

cargo build --quiet || { echo "UNIT QA: RED — build failed"; exit 1; }
FREEWAY="$ROOT/target/debug/freeway"
WORK="$(mktemp -d)"
export FREEWAY_CONFIG_DIR="$WORK/config"
unset FREEWAY_SERVER FREEWAY_TOKEN
API=18578
PROXY=18580
fails=0
ok() { echo "  ok   $1"; }
fail() { echo "  FAIL $1"; fails=$((fails + 1)); }

cleanup() {
  (cd "$WORK/site" 2>/dev/null && "$FREEWAY" delete --project --yes >/dev/null 2>&1)
  sudo systemctl disable --now "$UNIT" >/dev/null 2>&1
  sudo rm -f "$INSTALLED"
  sudo systemctl daemon-reload
  rm -rf "$WORK"
}
trap cleanup EXIT

main_pid() { systemctl show -p MainPID --value "$UNIT"; }
served() { # tries: is the site answering through the proxy?
  for _ in $(seq 1 "$1"); do
    curl -s --max-time 5 -H "Host: site.unitqa.localhost" "http://127.0.0.1:$PROXY/" | grep -qF "unit one" && return 0
    sleep 0.5
  done
  return 1
}
containers() { docker ps -q --no-trunc --filter label=freeway=1 | sort | tr '\n' ' '; }

echo "UNIT QA: the printed unit"
"$FREEWAY" server --data-dir "$WORK/data" --api-addr "127.0.0.1:$API" --proxy-addr "127.0.0.1:$PROXY" \
  --runtime docker --health-timeout 180 --print-unit >"$WORK/$UNIT.service" \
  || { echo "UNIT QA: RED — --print-unit failed"; exit 1; }
# The check also reads the units this one names, so a complaint that does not
# mention this unit is about the machine, and is shown without failing.
if systemd-analyze verify "$WORK/$UNIT.service" >"$WORK/verify.log" 2>&1; then
  ok "systemd accepts the unit"
elif grep -q "$UNIT.service" "$WORK/verify.log"; then
  fail "systemd-analyze verify: $(head -c 400 "$WORK/verify.log")"
else
  echo "  note systemd-analyze verify complained about other units only: $(head -c 300 "$WORK/verify.log")"
fi
grep -q "^User=$(id -un)$" "$WORK/$UNIT.service" && ok "it runs the server as the user who printed it" \
  || fail "no User=$(id -un) line in the unit"

sudo cp "$WORK/$UNIT.service" "$INSTALLED" && sudo systemctl daemon-reload
sudo systemctl enable --now "$UNIT" >"$WORK/enable.log" 2>&1 || fail "enable --now: $(head -c 300 "$WORK/enable.log")"
for _ in $(seq 1 100); do [ -f "$WORK/data/server.json" ] && break; sleep 0.2; done
if [ "$(systemctl is-active "$UNIT")" = "active" ] && [ "$(systemctl is-enabled "$UNIT")" = "enabled" ]; then
  ok "the service is active, and enabled for the next start of the machine"
else
  fail "the service is $(systemctl is-active "$UNIT") / $(systemctl is-enabled "$UNIT")"
  sudo journalctl -u "$UNIT" -n 40 --no-pager
  echo "UNIT QA: RED — $fails check(s) failed"
  exit 1
fi
[ "$(ps -o user= -p "$(main_pid)" | tr -d ' ')" = "$(id -un)" ] && ok "the server's process belongs to that user" \
  || fail "the server runs as $(ps -o user= -p "$(main_pid)")"

echo "UNIT QA: an app under it"
"$FREEWAY" login --data-dir "$WORK/data" >/dev/null || { echo "UNIT QA: RED — login failed"; sudo journalctl -u "$UNIT" -n 40 --no-pager; exit 1; }
mkdir -p "$WORK/site"
echo "unit one" >"$WORK/site/index.html"
(cd "$WORK/site" && "$FREEWAY" init unitqa >/dev/null && "$FREEWAY" up >"$WORK/up.log" 2>&1) || { fail "the deploy"; tail -20 "$WORK/up.log"; }
served 20 && ok "a site deployed under the service is served" || fail "the site is not served"
before="$(containers)"

echo "UNIT QA: the server is killed"
old="$(main_pid)"
kill -9 "$old"
new="$old"
for _ in $(seq 1 60); do
  new="$(main_pid)"
  [ "$new" != "$old" ] && [ "$new" != "0" ] && [ "$(systemctl is-active "$UNIT")" = "active" ] && break
  sleep 0.5
done
if [ "$new" != "$old" ] && [ "$new" != "0" ]; then ok "systemd started the server again"; else fail "no new server process (was $old, is $new)"; fi
served 40 && ok "the site is served again" || { fail "the site is not served after the kill"; sudo journalctl -u "$UNIT" -n 40 --no-pager; }
[ "$(containers)" = "$before" ] && ok "by the same container: nothing was deployed again" \
  || fail "the containers changed: before [$before] after [$(containers)]"

echo "UNIT QA: the service is restarted"
sudo systemctl restart "$UNIT"
served 40 && ok "the site is served after a restart of the service" || { fail "the site is not served after the restart"; sudo journalctl -u "$UNIT" -n 40 --no-pager; }
[ "$(containers)" = "$before" ] && ok "by the same container" || fail "the containers changed: before [$before] after [$(containers)]"

echo "UNIT QA: the container engine is restarted"
old="$(main_pid)"
sudo systemctl restart docker
served 60 && ok "the site is served again" || { fail "the site is not served after the engine's restart"; (cd "$WORK/site" && "$FREEWAY" status); sudo journalctl -u "$UNIT" -n 40 --no-pager; }
sleep 5
served 1 && ok "and still is 5 s later" || { fail "the site is gone 5 s later"; (cd "$WORK/site" && "$FREEWAY" status; "$FREEWAY" logs | tail -20); }
[ "$(main_pid)" = "$old" ] && ok "by the same server process" || fail "the server was started again"

echo "UNIT QA: the engine comes up after the server"
sudo systemctl stop docker.socket docker "$UNIT"
sudo systemctl start --no-block "$UNIT" --job-mode=ignore-dependencies
sleep 5
served 1 && fail "the site is served without an engine, so this shows nothing"
sudo systemctl start docker
served 60 && ok "the site is served once the engine is up" || { fail "the site is not served"; (cd "$WORK/site" && "$FREEWAY" status); sudo journalctl -u "$UNIT" -n 40 --no-pager; }
[ "$(containers)" = "$before" ] && ok "by the same container" || fail "the containers changed: before [$before] after [$(containers)]"

echo "UNIT QA: plain processes and their limits"
(cd "$WORK/site" && "$FREEWAY" delete --project --yes) >/dev/null 2>&1 || fail "the project could not be deleted"
sudo systemctl stop "$UNIT"
"$FREEWAY" server --data-dir "$WORK/plain" --api-addr "127.0.0.1:$API" --proxy-addr "127.0.0.1:$PROXY" \
  --runtime process --print-unit >"$WORK/$UNIT.service" || fail "--print-unit for plain processes"
sudo cp "$WORK/$UNIT.service" "$INSTALLED" && sudo systemctl daemon-reload && sudo systemctl start "$UNIT"
for _ in $(seq 1 100); do [ -f "$WORK/plain/server.json" ] && break; sleep 0.2; done
"$FREEWAY" login --data-dir "$WORK/plain" >/dev/null || fail "login to the server of plain processes"
group="/sys/fs/cgroup$(systemctl show -p ControlGroup --value "$UNIT")"
app() { # name, start command: with 64 MiB and a quarter of a core
  mkdir -p "$WORK/$1" && echo x >"$WORK/$1/readme.txt"
  (cd "$WORK/$1" && { "$FREEWAY" link plain || "$FREEWAY" init plain; "$FREEWAY" add "$1" --start "$2" --worker on --memory 64 --cpus 0.25
    "$FREEWAY" link plain "$1" && "$FREEWAY" up --detach; }) >"$WORK/$1.log" 2>&1
}
share() { # what the busy app uses of a core, in percent, over 4 s
  local file from to
  file="$(ls "$group"/app-*/cpu.max | while read -r m; do d="$(dirname "$m")"; grep -q "^nr_throttled [1-9]" "$d/cpu.stat" && echo "$d/cpu.stat"; done | head -1)"
  [ -n "$file" ] || { echo none; return; }
  from="$(sed -n 's/^usage_usec //p' "$file")"; sleep 4; to="$(sed -n 's/^usage_usec //p' "$file")"
  echo $(((to - from) / 40000))
}
limited() { # when
  local used=none
  for _ in $(seq 1 40); do used="$(share)"; [ "$used" != none ] && break; sleep 0.5; done
  [ "$used" != none ] && [ "$used" -ge 15 ] && [ "$used" -le 30 ] && ok "$1 an app that never rests gets its quarter of a core ($used%)" \
    || { fail "$1 the busy app uses $used% of a core"; ls -l "$group"; tail -15 "$WORK/busy.log"; (cd "$WORK/busy" && "$FREEWAY" logs | tail -8); }
}
app busy 'while :; do :; done'
limited "under the unit"
app greedy 'x=$(head -c 200000000 /dev/zero | tr "\0" x); echo "has ${#x}"; sleep 600'
killed=0
for _ in $(seq 1 60); do killed="$(sed -n 's/^oom_kill //p' "$group/memory.events")"; [ "${killed:-0}" -gt 0 ] && break; sleep 0.5; done
[ "${killed:-0}" -gt 0 ] && ok "one that takes more memory than its limit is stopped by the kernel" || { fail "nothing was stopped for its memory"; (cd "$WORK/greedy" && "$FREEWAY" logs | tail -8); }
(cd "$WORK/greedy" && "$FREEWAY" logs) | grep -q "has 200000000" && fail "the app got all the memory it asked for"
[ "$(systemctl is-active "$UNIT")" = active ] && ok "and the server is not stopped with it" || fail "the server is $(systemctl is-active "$UNIT")"
(cd "$WORK/greedy" && "$FREEWAY" delete --yes) >/dev/null 2>&1
old="$(main_pid)"; kill -9 "$old"
for _ in $(seq 1 60); do new="$(main_pid)"; [ "$new" != "$old" ] && [ "$new" != 0 ] && break; sleep 0.5; done
limited "after the server was killed"
(cd "$WORK/busy" && "$FREEWAY" delete --project --yes) >/dev/null 2>&1

if [ "$fails" -eq 0 ]; then
  echo "UNIT QA: GREEN"
else
  echo "UNIT QA: RED — $fails check(s) failed"
  exit 1
fi
