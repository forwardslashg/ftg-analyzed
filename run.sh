#!/usr/bin/env bash
# ./run.sh [serve|import <paths..>|embed [--rebuild]|summarize [--pause|--resume|--plan-only]|status|
#           delete-chat <channel_id>|bench-embed [--sample N]|gen-fixture ...|mock-serve|qdrant|stop|prune [--yes]]
set -euo pipefail
umask 077   # data, logs and summaries are private (700/600)
cd "$(dirname "$0")"
BIN=./target/release/discord-analyzer
[ -x "$BIN" ] || BIN=./target/debug/discord-analyzer
[ -x "$BIN" ] || { echo "not built yet: run ./setup.sh (or cargo build --release)"; exit 1; }
CMD="${1:-serve}"; shift || true

if [ -s data/secrets/qdrant.key ]; then
  QDRANT_API_KEY="$(cat data/secrets/qdrant.key)"
  export QDRANT_API_KEY
fi

# I6: the key goes to curl through stdin (-H @-), never on the command line
# where `ps` could show it.
qdrant_up() { printf 'api-key: %s\n' "${QDRANT_API_KEY:-}" | curl -fsS -o /dev/null -H @- http://127.0.0.1:6333/collections 2>/dev/null; }
ensure_qdrant() {
  qdrant_up && return 0
  [ -x bin/qdrant ] || { echo "bin/qdrant missing: run ./setup.sh"; exit 1; }
  echo "starting qdrant (127.0.0.1:6333)..."
  QDRANT__SERVICE__API_KEY="${QDRANT_API_KEY:-}" QDRANT__TELEMETRY_DISABLED=true \
    nohup bin/qdrant --config-path data/qdrant/config.yaml > data/qdrant/qdrant.log 2>&1 &
  echo $! > data/qdrant/qdrant.pid
  for _ in $(seq 1 40); do qdrant_up && return 0; sleep 0.5; done
  echo "qdrant did not start; see data/qdrant/qdrant.log"; exit 1
}
ensure_ollama() {
  local url="${DA_OLLAMA_URL:-http://127.0.0.1:11434}"
  curl -fsS -o /dev/null "$url/api/tags" 2>/dev/null && return 0
  echo "Ollama is not answering at $url. Start it: sudo systemctl start ollama"; exit 1
}

# Stop only the Qdrant that this run.sh started: the pid file must name a live
# process whose command line is a qdrant started with this repo's
# data/qdrant/config.yaml. A stale pid file (PID reused by another program, or
# a Qdrant started by hand or by someone else) is never killed.
stop_qdrant() {
  local pidf=data/qdrant/qdrant.pid pid cmd
  [ -f "$pidf" ] || { echo "qdrant not started by run.sh (no pid file)"; return 0; }
  pid="$(cat "$pidf" 2>/dev/null)"
  if ! [[ "$pid" =~ ^[0-9]+$ ]] || ! kill -0 "$pid" 2>/dev/null; then
    rm -f "$pidf"; echo "qdrant not running (removed stale pid file)"; return 0
  fi
  cmd="$(tr '\0' ' ' < "/proc/$pid/cmdline" 2>/dev/null)"
  local pcwd; pcwd="$(readlink "/proc/$pid/cwd" 2>/dev/null || true)"
  if [[ "$cmd" == *qdrant* && ( "$cmd" == *"$(pwd)/data/qdrant/config.yaml"* || ( "$pcwd" == "$(pwd)" && "$cmd" == *"data/qdrant/config.yaml"* ) ) ]]; then
    kill "$pid" && rm -f "$pidf" && echo "qdrant stopped (pid $pid)"
  else
    echo "pid $pid in $pidf is not this repo's run.sh Qdrant; not stopping it"
  fi
}

case "$CMD" in
  serve) ensure_qdrant; ensure_ollama; exec "$BIN" serve "$@" ;;
  import) [ $# -gt 0 ] || { echo "usage: ./run.sh import /path/to/exports [more paths] [--force]"; exit 1; }; exec "$BIN" import "$@" ;;
  embed) ensure_qdrant; ensure_ollama; exec "$BIN" embed "$@" ;;
  summarize) if [[ " $* " == *" --pause "* || " $* " == *" --resume "* || " $* " == *" --plan-only "* || " $* " == *" --rebuild-tz "* ]]; then exec "$BIN" summarize "$@"; fi
             ensure_ollama; exec "$BIN" summarize "$@" ;;
  bench-embed) ensure_ollama; exec "$BIN" bench-embed "$@" ;;
  delete-chat) ensure_qdrant; exec "$BIN" delete-chat "$@" ;;
  status|models|gen-fixture|prune) exec "$BIN" "$CMD" "$@" ;;
  mock-serve)
    # No GPU needed: fake Ollama on :11435 (deterministic embeddings/answers).
    MOCK=""
    if curl -fsS -o /dev/null http://127.0.0.1:11435/api/tags 2>/dev/null; then
      echo "mock Ollama already running on 127.0.0.1:11435; reusing it"
    else
      "$BIN" mock-ollama --bind 127.0.0.1:11435 > data/mock-ollama.log 2>&1 &
      MOCK=$!
    fi
    [ -n "$MOCK" ] && trap 'kill $MOCK 2>/dev/null' EXIT
    export DA_OLLAMA_URL=http://127.0.0.1:11435
    sleep 0.5; ensure_qdrant
    "$BIN" embed && "$BIN" serve "$@" ;;
  qdrant) ensure_qdrant; echo "qdrant up" ;;
  stop) stop_qdrant ;;
  *) echo "unknown command $CMD"; sed -n '2,3p' "$0"; exit 1 ;;
esac
