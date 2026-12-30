#!/bin/sh
# Launch the already-built Daizy browser without cargo.
# Set CEF_PATH to your CEF binary distribution if it's not in the default location.
CEF_PATH="${CEF_PATH:-$HOME/.local/share/cef}"
export LD_LIBRARY_PATH="$CEF_PATH${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
exec "$SCRIPT_DIR/target/release/daizy-browser" "$@"
