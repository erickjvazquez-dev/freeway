#!/usr/bin/env bash
# What action.yml runs: installs the command line, links the folder to the
# project, and runs the given commands. Everything arrives in variables, so
# nothing from a workflow is pasted into this script.
set -euo pipefail

fail() { echo "::error::freeway: $1"; exit 1; }
[ -n "${FREEWAY_SERVER:-}" ] || fail "the input \"server\" is empty"
# Also what a pull request from a fork gets for a secret.
[ -n "${FREEWAY_TOKEN:-}" ] || fail "the input \"token\" is empty: is the secret set, and may this workflow read it?"

export FREEWAY_INSTALL_DIR="$RUNNER_TEMP/freeway/bin"
# Nothing is saved: a runner can be a machine that is used again.
export FREEWAY_CONFIG_DIR="$RUNNER_TEMP/freeway/config"
FREEWAY_VERSION="$VERSION" sh "$(dirname "$0")/../../install.sh"
export PATH="$FREEWAY_INSTALL_DIR:$PATH"

if [ -n "$PROJECT" ]; then
  if [ -n "$SERVICE" ]; then freeway link -- "$PROJECT" "$SERVICE"; else freeway link -- "$PROJECT"; fi
fi
unset VERSION PROJECT SERVICE
exec bash -euo pipefail -c "$COMMANDS"
