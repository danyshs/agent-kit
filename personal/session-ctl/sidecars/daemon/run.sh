#!/bin/sh
# Sidecar launcher for Rust session-ctl daemon (execs static binary directly).
set -eu
SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
PLUGIN_ROOT=$(CDPATH='' cd -- "$SCRIPT_DIR/../.." && pwd)
exec "$PLUGIN_ROOT/bin/session-ctl" daemon --plugin-root "$PLUGIN_ROOT"
