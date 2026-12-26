#!/usr/bin/env bash
# Security checks the loop runs every tick:
# 1. every dependency against the RustSec advisory database (cargo audit);
# 2. line coverage must not fall below the recorded floor (.ccf/coverage-floor);
#    see coverage.sh for what is measured.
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
  ./.ccf/hooks/coverage.sh || status=1
else
  echo "COVERAGE: SKIPPED — install with: cargo install cargo-llvm-cov --locked"
fi
exit $status
