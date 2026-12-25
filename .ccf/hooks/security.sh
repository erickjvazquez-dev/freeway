#!/usr/bin/env bash
# Security checks the loop runs every tick:
# 1. every dependency against the RustSec advisory database (cargo audit);
# 2. line coverage must not fall below the recorded floor (.ccf/coverage-floor).
# A missing tool is reported and skipped, never counted as a pass.
set -uo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
cd "$(dirname "$0")/../.."
status=0

if cargo audit --version >/dev/null 2>&1; then
  if cargo audit --quiet; then echo "AUDIT: clean"; else echo "AUDIT: advisories found"; status=1; fi
else
  echo "AUDIT: SKIPPED — install with: cargo install cargo-audit --locked"
fi

if cargo llvm-cov --version >/dev/null 2>&1; then
  floor="$(tr -d '[:space:]' < .ccf/coverage-floor)"
  if cargo llvm-cov --summary-only --fail-under-lines "$floor" 2>&1 | grep -E "^TOTAL" | awk '{print "COVERAGE: " $(NF-3) " of lines (" $(NF-4) " of " $(NF-5) " missed)"}'; then
    echo "COVERAGE: at or above the floor of $floor%"
  else
    echo "COVERAGE: below the floor of $floor%"; status=1
  fi
else
  echo "COVERAGE: SKIPPED — install with: cargo install cargo-llvm-cov --locked"
fi
exit $status
