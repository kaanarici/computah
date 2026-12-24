#!/usr/bin/env bash
# Fails when code grows back after a cut. Each ceiling is the area's line count when its last
# cut landed, plus 2%. A commit that raises a ceiling must say why in its message.
set -uo pipefail
cd "$(git rev-parse --show-toplevel)"
fail=0

budget() { # area ceiling
  local n
  n=$(git ls-files -- "$1" "${@:3}" | grep -E '\.(rs|ts|js|mjs)$' | tr '\n' '\0' | xargs -0 cat | wc -l | tr -d ' ')
  if [ "$n" -gt "$2" ]; then
    echo "loc-budget: $1 has $n lines, ceiling $2" >&2
    fail=1
  else
    echo "loc-budget: $1 $n/$2"
  fi
}
gone() { # pattern paths... — code a cut removed must not come back
  local pattern=$1
  shift
  if git grep -nE "$pattern" -- "$@"; then
    echo "loc-budget: removed code is back (/$pattern/)" >&2
    fail=1
  fi
}

budget crates/computah/src 59554
budget crates/computah/tests 10011
budget mcp/src 15240
budget mcp/src 9705 ':!*.test.ts'

gone 'cachedTargetFor|lastSnapshotId|PAUSED_ALLOWED_ACTIONS|OPENED_WINDOW_POLL_MS|groupGridFields|spreadsheetCell' mcp/src
gone 'AtomicFileJournal|NonReplayableJournal|COMPUTAH_JOURNAL_DIR|non_replayable_write_failed' crates mcp/src sdk ':!*.md'
# One bulk UIA read of a list that never ends hangs the app for good. Use ChildReader. FindAllBuildCache is for browsers.
gone 'TreeScope_(Children|Descendants)|FindAll\(' crates/computah/src/platform/windows

exit "$fail"
