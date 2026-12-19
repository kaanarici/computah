#!/usr/bin/env bash
set -euo pipefail
export COMPUTAH_BIN="$CARGO_TARGET_DIR/release/computah" REPRO_VERBOSE=1
driver=(node tests/trust/mbt-live.mjs --mode reliability)
status=0
modes=(off)
if [[ "$SOURCE_KIND" == live ]]; then
  modes=(off on)
  if [[ "$REPLICA" == 2 ]]; then modes=(on off); fi
fi
for mode in "${modes[@]}"; do
  export UNICODE_WATCH="$mode"
  echo "source=$SOURCE_KIND replica=$REPLICA watch=$mode"
  for log in driver readback; do echo "watch=$mode" >> "$COMPUTAH_TRACE_AX/$log.log"; done
  start=$(wc -l < "$COMPUTAH_TRACE_AX/driver.log")
  "${driver[@]}" --case mid-unicode --runs 2 || status=1
  tail -n "+$((start + 1))" "$COMPUTAH_TRACE_AX/driver.log"
  "${driver[@]}" --case slow-unicode --runs 1 || status=1
  "${driver[@]}" --plant-fault=wrong-text --expect-fail || status=1
  "${driver[@]}" --case unicode --runs 50 || status=1
  passed=0
  for i in {1..50}; do
    echo "watch=$mode scenario=$i/50"
    if node scenarios/repro.mjs run macos-background-unicode-typing | tee "$RUNNER_TEMP/result" &&
       grep -q '^ok   macos-background-unicode-typing \[pass\] -> pass' "$RUNNER_TEMP/result"; then
      passed=$((passed + 1))
    else
      status=1
    fi
  done
  echo "watch=$mode scenarios=$passed/50"
done
grep -q 'delivered=' "$COMPUTAH_TRACE_AX/driver.log"
grep -q 'AXValue=' "$COMPUTAH_TRACE_AX/readback.log"
exit "$status"
