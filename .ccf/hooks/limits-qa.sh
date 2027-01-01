#!/usr/bin/env bash
# QA of the limits on plain processes on Linux. The server gets a control group
# of its own, as `Delegate=` in the printed systemd unit gives it one, in a
# container that may change control groups. Checked: an app that takes too much
# memory is killed, one that never rests stays within its share of a core, and
# a server without a group of its own says that limits are not applied.
# Needs a container engine and a Linux build: LIMITS_QA_BIN, or the usual one.
set -uo pipefail
export MSYS_NO_PATHCONV=1
if [ "${1:-}" != inside ]; then
  cd "$(dirname "$0")/../.."
  ROOT="$(pwd)"
  command -v cygpath >/dev/null && ROOT="$(cygpath -m "$ROOT")"
  docker info >/dev/null 2>&1 || { echo "LIMITS QA: SKIPPED — no container engine is running"; [ -n "${QA_REQUIRE:-}" ] && exit 1; exit 0; }
  # A volume or a folder that holds debug/freeway.
  exec docker run --rm --privileged --cgroupns private -v "${LIMITS_QA_BIN:-$ROOT/target}:/built:ro" \
    -v "$ROOT/.ccf/hooks:/hooks:ro" rust:1 bash /hooks/limits-qa.sh inside
fi

F=/built/debug/freeway W="$(mktemp -d)" CG=/sys/fs/cgroup fails=0
export FREEWAY_CONFIG_DIR="$W/config"
ok() { echo "  ok   $1"; }
fail() { echo "  FAIL $1"; fails=$((fails + 1)); }
[ -f "$CG/cgroup.controllers" ] || { echo "LIMITS QA: SKIPPED — no control groups version 2 here"; [ -n "${QA_REQUIRE:-}" ] && exit 1; exit 0; }
# Everything else moves out of the way, so that the top can be divided.
mkdir -p "$CG/rest" "$CG/freeway" && for p in $(cat "$CG/cgroup.procs"); do echo "$p" >"$CG/rest/cgroup.procs" 2>/dev/null; done
echo "+cpu +memory" >"$CG/cgroup.subtree_control" || { echo "LIMITS QA: RED — this container cannot divide its control group"; exit 1; }

server() { # its control group
  rm -f "$W/data/server.json"
  (echo $BASHPID >"$CG/$1/cgroup.procs"; exec "$F" server --data-dir "$W/data" --api-addr 127.0.0.1:18678 --proxy-addr 127.0.0.1:18680 --runtime process) >>"$W/server.log" 2>&1 &
  SERVER=$!
  for _ in $(seq 1 100); do [ -f "$W/data/server.json" ] && break; sleep 0.1; done
  "$F" login --data-dir "$W/data" >/dev/null
}
app() { # name, start command
  mkdir -p "$W/$1" && echo x >"$W/$1/readme.txt"
  (cd "$W/$1" && { "$F" link lim 2>/dev/null || "$F" init lim; "$F" add "$1" --start "$2" --worker on --memory 64 --cpus 0.25; "$F" link lim "$1" && "$F" up --detach; }) >>"$W/$1.log" 2>&1
}
logs() { (cd "$W/$1" && "$F" logs 2>&1); }

echo "LIMITS QA: a server with a control group of its own"
server freeway
# One reads 200 MB into memory; with no limit it says so and stays.
app greedy 'x=$(head -c 200000000 /dev/zero | tr "\0" x); echo "has ${#x}"; sleep 600'
app busy 'while :; do :; done'
for _ in $(seq 1 60); do logs greedy | grep -qE "has 200000000|exited|crashed|Killed" && break; sleep 0.5; done
logs greedy | grep -q "has 200000000" && fail "an app limited to 64 MiB got 200 MB" || ok "an app that takes more memory than its limit does not get it"
for _ in $(seq 1 60); do logs busy | grep -q "==> Live\|is live\|Running" && break; sleep 0.5; done
killed="$(cat "$CG"/freeway/memory.events | sed -n 's/^oom_kill //p')"
[ "${killed:-0}" -gt 0 ] && ok "the kernel stopped it ($killed times)" || fail "the kernel stopped nothing: $(logs greedy | tail -5)"
stats="$(cd "$W/busy" && "$F" stats 2>&1)"
share="$(echo "$stats" | sed -n 's/^Processor *\([0-9]*\).*/\1/p')"
[ "${share:-0}" -ge 10 ] && [ "$share" -le 35 ] && ok "an app that never rests gets its quarter of a core ($share%)" || fail "processor use: $stats"
echo "$stats" | grep -q "of 64 MiB" && ok "and its use is shown against its limit" || fail "no limit shown: $stats"
groups="$(ls -d "$CG"/freeway/app-* | wc -l)"
[ "$groups" -le 2 ] && ok "an app that is started again uses no second group" || fail "$groups groups for two apps"
for a in busy greedy; do (cd "$W/$a" && "$F" down) >>"$W/$a.log" 2>&1 || fail "$a could not be stopped"; done
for _ in $(seq 1 60); do left="$(ls -d "$CG"/freeway/app-* 2>/dev/null | wc -l)"; [ "$left" = 0 ] && break; sleep 0.2; done
[ "$left" = 0 ] && ok "a stopped app leaves no group behind" || fail "$left groups left"
kill "$SERVER"; wait "$SERVER" 2>/dev/null

echo "LIMITS QA: a server that shares its control group"
server rest
(cd "$W/busy" && "$F" deploy --detach) >/dev/null 2>&1
for _ in $(seq 1 40); do logs busy | grep -q "not applied" && break; sleep 0.25; done
logs busy | grep -q "limits are not applied: the server shares its control group" && ok "the app's log says that and why" || fail "the log does not say it: $(logs busy | tail -8)"
kill "$SERVER"; wait "$SERVER" 2>/dev/null
[ "$fails" = 0 ] && { echo "LIMITS QA: GREEN"; exit 0; }
for l in "$W"/*.log; do echo "$l"; tail -n 15 "$l"; done
echo "LIMITS QA: RED — $fails check(s) failed"
exit 1
