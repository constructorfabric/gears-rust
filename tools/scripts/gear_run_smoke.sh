#!/usr/bin/env bash
# Build-and-run smoke test for gears.
#
# Usage: tools/scripts/gear_run_smoke.sh <gear>... ("-" = no GEAR, the full server)
#   e.g. tools/scripts/gear_run_smoke.sh oagw credstore -
#
# For each gear:
#   1. make build GEAR=<gear>  must succeed
#   2. make run   GEAR=<gear>  in the background; once cargo has finished
#      compiling and launched the server, $HEALTH_URL must answer 200 within
#      $HEALTH_TIMEOUT seconds. The server is then stopped.
# All gears are tried; exits non-zero if any failed. Logs: target/gear-run-smoke/.
#
# Env: HEALTH_URL (default http://127.0.0.1:8087/cf/healthz), HEALTH_TIMEOUT (30),
#      COMPILE_TIMEOUT (seconds `make run` may spend compiling before launch, 1800).
set -uo pipefail

HEALTH_URL="${HEALTH_URL:-http://127.0.0.1:8087/cf/healthz}"
HEALTH_TIMEOUT="${HEALTH_TIMEOUT:-30}"
COMPILE_TIMEOUT="${COMPILE_TIMEOUT:-1800}"
LOG_DIR="target/gear-run-smoke"
mkdir -p "$LOG_DIR"

[ $# -gt 0 ] || { echo "usage: $0 <gear>... ('-' = no GEAR)" >&2; exit 2; }

SUMMARY="${GITHUB_STEP_SUMMARY:-/dev/null}"
{ echo "| Gear | Build | Run (/healthz ≤ ${HEALTH_TIMEOUT}s) |"; echo "|---|---|---|"; } >>"$SUMMARY"

failed=()
server_pid=

stop_server() {
  [ -n "$server_pid" ] || return 0
  # Kill the whole process group: make -> cargo -> server.
  kill -TERM -- "-$server_pid" 2>/dev/null || kill -TERM "$server_pid" 2>/dev/null
  for _ in 1 2 3 4 5 6 7 8 9 10; do kill -0 "$server_pid" 2>/dev/null || break; sleep 1; done
  kill -KILL -- "-$server_pid" 2>/dev/null || true
  wait "$server_pid" 2>/dev/null
  server_pid=
}
trap stop_server EXIT

# Fail early if something already listens on the health port.
if curl -fsS -o /dev/null --max-time 2 "$HEALTH_URL" 2>/dev/null; then
  echo "::error::$HEALTH_URL already answers before any server was started"; exit 1
fi

for gear in "$@"; do
  if [ "$gear" = "-" ]; then label="(no GEAR)"; name="all"; gear_arg=(); else label="$gear"; name="$gear"; gear_arg=("GEAR=$gear"); fi
  build_res="❌"; run_res="—"

  echo "::group::make build ${gear_arg[*]}"
  if make build "${gear_arg[@]}" 2>&1 | tee "$LOG_DIR/$name.build.log"; then
    build_res="✅"
  fi
  echo "::endgroup::"

  if [ "$build_res" = "✅" ]; then
    echo "::group::make run ${gear_arg[*]}"
    run_log="$LOG_DIR/$name.run.log"
    : >"$run_log"
    # New session/process group so stop_server can take down the whole tree.
    # No color: phase 1 looks for cargo's "Running" line, and CI sets
    # CARGO_TERM_COLOR=always, which puts escape codes inside that line.
    if command -v setsid >/dev/null; then
      CARGO_TERM_COLOR=never setsid make run "${gear_arg[@]}" >"$run_log" 2>&1 &
    else
      set -m; CARGO_TERM_COLOR=never make run "${gear_arg[@]}" >"$run_log" 2>&1 & set +m
    fi
    server_pid=$!

    # Phase 1: wait for cargo to launch the binary (compilation, if any, is not
    # part of the health budget). Also accept make's SKIP for gears without a server.
    launched=; t=0
    while [ $t -lt "$COMPILE_TIMEOUT" ]; do
      if grep -q 'SKIP:' "$run_log"; then launched=skip; break; fi
      if grep -qE '^\s*Running `' "$run_log"; then launched=yes; break; fi
      kill -0 "$server_pid" 2>/dev/null || break
      sleep 1; t=$((t + 1))
    done

    # Phase 2: /healthz must answer 200 within HEALTH_TIMEOUT seconds.
    if [ "$launched" = skip ]; then
      run_res="⏭️ skipped (no server feature)"
    elif [ "$launched" = yes ]; then
      start=$(date +%s); healthy=
      while [ $(( $(date +%s) - start )) -lt "$HEALTH_TIMEOUT" ]; do
        if curl -fsS -o /dev/null --max-time 2 "$HEALTH_URL"; then healthy=1; break; fi
        kill -0 "$server_pid" 2>/dev/null || break
        sleep 1
      done
      if [ -n "$healthy" ]; then
        run_res="✅ $(( $(date +%s) - start ))s"
      elif kill -0 "$server_pid" 2>/dev/null; then
        run_res="❌ no 200 within ${HEALTH_TIMEOUT}s"
      else
        run_res="❌ server exited"
      fi
    else
      run_res="❌ did not launch"
    fi
    stop_server
    tail -n 200 "$run_log"
    echo "::endgroup::"
  fi

  echo "$label: build $build_res, run $run_res"
  echo "| $label | $build_res | $run_res |" >>"$SUMMARY"
  case "$build_res $run_res" in
    *❌*) failed+=("$label"); echo "::error::$label: build $build_res, run $run_res (logs in $LOG_DIR)";;
  esac
done

if [ ${#failed[@]} -gt 0 ]; then
  echo "FAILED: ${failed[*]}"; exit 1
fi
echo "All gears passed."
