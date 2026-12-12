#!/usr/bin/env bash
# Fails when code grows back after a cut. Each ceiling is the area's line count when its last
# cut landed, plus 2%. A commit that raises a ceiling must say why in its message.
set -uo pipefail
cd "$(git rev-parse --show-toplevel)"
fail=0

budget() { # area ceiling
  local n
  n=$(git ls-files -- "$1" | grep -E '\.(rs|ts|js|mjs)$' | tr '\n' '\0' | xargs -0 cat | wc -l | tr -d ' ')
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

budget crates/computah/src 56264
budget crates/computah/tests 10011
budget mcp/src 14989

gone 'cachedTargetFor|lastSnapshotId' mcp/src
gone 'AtomicFileJournal|NonReplayableJournal|COMPUTAH_JOURNAL_DIR|non_replayable_write_failed' crates mcp/src sdk ':!*.md'

# Import knots in mcp/src may not grow (baseline mcp/.tangle.json). Runs where tangle.py is installed.
tangle=${TANGLE_PY:-$HOME/software-factory/plugins/software-factory/tools/tangle.py}
if [ -f "$tangle" ]; then
  python3 "$tangle" --repo . --only mcp/src --check mcp/.tangle.json >/dev/null || { echo "loc-budget: mcp/src import knots grew" >&2; fail=1; }
fi
exit "$fail"
