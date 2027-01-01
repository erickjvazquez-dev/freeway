#!/usr/bin/env bash
# Line coverage, compared with the floor in .ccf/coverage-floor.
# Where a container engine is running, the container QA is measured too, so the
# docker runtime counts. Without one only the tests are measured, and the line
# printed says so.
set -uo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
cd "$(dirname "$0")/../.."
# In a folder of its own: in the usual one the next plain `cargo test` runs the
# measured programs again, and each leaves a file of counts in the repository.
export CARGO_TARGET_DIR="$(pwd -W 2>/dev/null || pwd)/target/coverage"
floor="$(tr -d '[:space:]' < .ccf/coverage-floor)"
summary() { grep -E "^TOTAL" | awk -v what="$1" '{print "COVERAGE (" what "): " $(NF-3) " of lines (" $(NF-4) " of " $(NF-5) " missed)"}'; }

if [ "${COVERAGE_QA:-1}" = "1" ] && docker info >/dev/null 2>&1; then
  eval "$(cargo llvm-cov show-env --sh 2>/dev/null)"
  cargo llvm-cov clean --workspace >/dev/null 2>&1
  out="$(mktemp)"
  cargo test --quiet >"$out" 2>&1 || { tail -40 "$out"; echo "COVERAGE: tests failed"; exit 1; }
  QA_NO_BUILD=1 QA_REQUIRE=1 ./.ccf/hooks/qa.sh >"$out" 2>&1 || {
    # What failed first: it can be far from the end.
    tail -40 "$out"; echo "FAILED CHECKS:"; grep -A3 "FAIL" "$out"
    echo "COVERAGE: container QA failed"; exit 1
  }
  grep "QA: note" "$out"
  rm -f "$out"
  cargo llvm-cov report --summary-only --fail-under-lines "$floor" 2>&1 | summary "tests and container QA"; rc=${PIPESTATUS[0]}
elif [ "${COVERAGE_REQUIRE_QA:-0}" = "1" ]; then
  # Where the full measure is required (CI), a narrower one must not pass for it.
  echo "COVERAGE: no container engine, and the container QA is required here"; exit 1
else
  cargo llvm-cov --summary-only --fail-under-lines "$floor" 2>&1 | summary "tests only, no container engine"; rc=${PIPESTATUS[0]}
fi
if [ "$rc" -eq 0 ]; then
  echo "COVERAGE: at or above the floor of $floor%"
else
  echo "COVERAGE: below the floor of $floor%"; exit 1
fi
