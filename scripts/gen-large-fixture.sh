#!/usr/bin/env bash
# Make a big synthetic export to stress the streaming importer, e.g.:
#   scripts/gen-large-fixture.sh 60 /tmp/da-big   -> ~60 MB single-channel JSON + the small set
set -euo pipefail
cd "$(dirname "$0")/.."
MB="${1:-60}"; OUT="${2:-fixtures-out/large}"
BIN=./target/release/discord-analyzer; [ -x "$BIN" ] || BIN=./target/debug/discord-analyzer
"$BIN" gen-fixture --out "$OUT" --size-mb "$MB" --set-scale 1
echo "now: ./run.sh import $OUT   (watch RSS with: /usr/bin/time -v ./run.sh import $OUT)"
