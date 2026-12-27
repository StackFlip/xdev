#!/usr/bin/env sh
set -eu

root=$(CDPATH='' cd -P "$(dirname "$0")/.." && pwd)
exec cargo run --locked --offline --quiet --manifest-path "$root/Cargo.toml" -p xdev-tasks -- corpus-gate1 "$@"
