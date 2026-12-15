#!/usr/bin/env bash
# Keep the existing shell entry point on the cross-platform merge gate.
set -euo pipefail
node "$(dirname "$0")/fast-check.mjs" "$@" || exit 1
