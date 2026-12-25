#!/usr/bin/env bash
# The quality gate: formatting, lints as errors, every test. Exits non-zero on any failure.
set -euo pipefail
export PATH="/c/Users/erick/.cargo/bin:$HOME/.cargo/bin:$PATH"
cd "$(dirname "$0")/.."
mkdir -p target
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
set +e
cargo test 2>&1 | tee target/gate.log | grep -E "^test result|FAILED|panicked"
set -e
if grep -qE "FAILED|panicked|^error(\[|:)" target/gate.log; then
  kept="target/gate-red-$(date +%Y%m%d-%H%M%S).log"
  cp target/gate.log "$kept"
  grep -nE "FAILED|panicked|^error(\[|:)" target/gate.log | head -15
  echo "full log kept at $kept"
  echo "GATE: RED"
  exit 1
fi
awk '/^test result/ {p+=$4; f+=$6} END {print "GATE: GREEN — passed:", p, "failed:", f; exit (f>0 || p==0)}' target/gate.log
