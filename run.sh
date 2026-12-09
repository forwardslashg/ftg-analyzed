#!/usr/bin/env bash
# ./run.sh [serve|import <paths..>|embed [--rebuild] [--retry-skipped]|summarize [--pause|--resume|--plan-only|--cancel|--queue|--all|--upgrade|--retry-failed|--prioritize ids]|status|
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
  summarize) if [[ " $* " =~ \ --(pause|resume|plan-only|rebuild-tz|cancel|queue|all|upgrade|retry-failed|prioritize)[\ =] ]]; then exec "$BIN" summarize "$@"; fi
             ensure_ollama; exec "$BIN" summarize "$@" ;;
  bench-embed) ensure_ollama; exec "$BIN" bench-embed "$@" ;;
  delete-chat) ensure_qdrant; exec "$BIN" delete-chat "$@" ;;
  status|models|gen-fixture|prune) exec "$BIN" "$CMD" "$@" ;;
  mock-serve)
    # No GPU needed: fake Ollama on :11435 (deterministic embeddings/answers).
    # A mock we started is recorded in data/mock-ollama.pid. If something on
    # :11435 answers with a different mock version/build (or is an older mock
    # without /mock/version), it is restarted only if we can prove we own it:
    # the pid file names a live process whose command line is this repo's
    # binary running `mock-ollama`. Otherwise it is left alone and we stop.
    MOCK=""
    MOCK_PORT="${DA_MOCK_PORT:-11435}"
    # Check the serve port before starting anything, so a busy port doesn't
    # leave a half-started mock behind (and the error is clear).
    SERVE_BIND="$("$BIN" print-bind)"
    SERVE_PORT="${SERVE_BIND##*:}"
    if [ -n "$(ss -ltnH "sport = :$SERVE_PORT" 2>/dev/null)" ]; then
      echo "mock-serve: the serve address $SERVE_BIND is already in use; not starting the mock Ollama."
      echo "stop that server yourself, or use another port (DA_BIND=127.0.0.1:<port>)."
      exit 1
    fi
    WANT="$("$BIN" mock-ollama --print-version)"
    pidf=data/mock-ollama.pid
    owns_mock() {
      local pid cmd pcwd
      [ -f "$pidf" ] || return 1
      pid="$(cat "$pidf" 2>/dev/null)"
      [[ "$pid" =~ ^[0-9]+$ ]] && kill -0 "$pid" 2>/dev/null || return 1
      cmd="$(tr '\0' ' ' < "/proc/$pid/cmdline" 2>/dev/null)"
      pcwd="$(readlink "/proc/$pid/cwd" 2>/dev/null || true)"
      [[ "$cmd" == *discord-analyzer*mock-ollama* && "$pcwd" == "$(pwd)" ]] || return 1
      # ...and it must be the process actually listening on the mock port.
      listener_pid | grep -qx "$pid"
    }
    listener_pid() {
      ss -ltnpH "sport = :$MOCK_PORT" 2>/dev/null | grep -o 'pid=[0-9]*' | cut -d= -f2 | sort -u
    }
    start_mock() {
      "$BIN" mock-ollama --bind "127.0.0.1:$MOCK_PORT" > data/mock-ollama.log 2>&1 &
      MOCK=$!
      echo "$MOCK" > "$pidf"
    }
    if curl -fsS -o /dev/null "http://127.0.0.1:$MOCK_PORT/api/tags" 2>/dev/null; then
      HAVE="$(curl -fsS "http://127.0.0.1:$MOCK_PORT/mock/version" 2>/dev/null || true)"
      if [ "$HAVE" = "$WANT" ]; then
        echo "mock Ollama on 127.0.0.1:$MOCK_PORT is the current build; reusing it"
      elif owns_mock; then
        echo "stale mock Ollama on 127.0.0.1:$MOCK_PORT (started by this checkout); restarting it"
        kill "$(cat "$pidf")" 2>/dev/null || true
        for _ in $(seq 1 20); do curl -fsS -o /dev/null "http://127.0.0.1:$MOCK_PORT/api/tags" 2>/dev/null || break; sleep 0.25; done
        rm -f "$pidf"
        start_mock
      else
        echo "the Ollama mock on 127.0.0.1:$MOCK_PORT is stale or unknown and was not started by this checkout's run.sh; not touching it."
        echo "stop it yourself, or run with DA_MOCK_PORT=<other port>."
        exit 1
      fi
    else
      start_mock
    fi
    if [ -n "$MOCK" ]; then
      if [ "${DA_KEEP_MOCK:-0}" = "1" ]; then
        echo "mock Ollama started (pid $MOCK); DA_KEEP_MOCK=1: it keeps running after mock-serve exits"
        trap 'echo "mock-serve exited; mock Ollama (pid $MOCK) left running (DA_KEEP_MOCK=1)"' EXIT
      else
        echo "mock Ollama started (pid $MOCK); it will be stopped when mock-serve exits (set DA_KEEP_MOCK=1 to keep it running)"
        trap 'kill $MOCK 2>/dev/null; rm -f "$pidf"; echo "mock-serve exited; stopped the mock Ollama it started (pid $MOCK)"' EXIT
      fi
      trap 'exit 143' TERM INT
    fi
    export DA_OLLAMA_URL="http://127.0.0.1:$MOCK_PORT"
    echo "to use this mock from another terminal (e.g. ./run.sh embed), run:"
    echo "  export DA_OLLAMA_URL=http://127.0.0.1:$MOCK_PORT"
    sleep 0.5; ensure_qdrant
    "$BIN" embed && "$BIN" serve "$@" ;;
  qdrant) ensure_qdrant; echo "qdrant up" ;;
  stop) stop_qdrant ;;
  *) echo "unknown command $CMD"; sed -n '2,3p' "$0"; exit 1 ;;
esac
