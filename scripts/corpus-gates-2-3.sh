#!/bin/sh
# Keep the caller's directory for relative binary, manifest, and report paths.
set -eu
repo=$(CDPATH= cd -P "$(dirname "$0")/.." && pwd)
exec cargo run --locked --offline --quiet --manifest-path "$repo/Cargo.toml" \
    -p xdev-tasks -- corpus-rehearsal "$@"
