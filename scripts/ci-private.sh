#!/usr/bin/env bash
# Full CI (.github/workflows/ci.yml, all jobs on all 3 OSes) for any commit of this checkout's GitHub repo (origin, or
# CI_REPO=owner/name), on our own machines:
#   scripts/ci-private.sh [ref]      (default HEAD; the commit must already be on origin)
# Linux jobs run on Boat CI VMs (`runs-on: boat-large`/`boat`). This script dispatches the run and brings up one
# ephemeral GitHub runner each on a fresh Revyl Mac (computah-macos) and a fresh Boat VM from the computah-win-ci
# snapshot (Windows 11 in QEMU; computah-windows). Each takes one job; both machines are deleted when the run ends.
# Per-job results land as check runs on the commit. Exits 0 only when every job passed.
# Needs: gh signed in with repo admin, ~/.revyl/bin/revyl signed in, ~/.ascii/bin/boat signed in.
set -euo pipefail
repo=${CI_REPO:-$(gh repo view --json nameWithOwner -q .nameWithOwner)}
R=${REVYL_BIN:-$HOME/.revyl/bin/revyl}
B=${BOAT_BIN:-$HOME/.ascii/bin/boat}
root=$(git rev-parse --show-toplevel)
sha=$(git -C "$root" rev-parse "${1:-HEAD}^{commit}")
gh api "repos/$repo/commits/$sha" --silent || { echo "ci-private: $sha is not on origin; push it first" >&2; exit 2; }
branch=ci/$sha
tag=${sha:0:7}-$(date +%s)
work=$(mktemp -d)
mac= win=
cleanup() {
  local rc=$?; set +e # a failed cleanup step must not turn a green run red
  mac=$(cat "$work/mac.id" 2>/dev/null) win=$(cat "$work/win.id" 2>/dev/null)
  [ -n "$mac" ] && "$R" computer stop "$mac" >/dev/null 2>&1
  [ -n "$win" ] && "$B" delete --no-update --yes "$win" >/dev/null 2>&1
  for n in revyl-$tag boat-$tag; do # a runner that never got its job stays registered
    gh api "repos/$repo/actions/runners?per_page=100" --jq ".runners[]|select(.name==\"$n\").id" 2>/dev/null |
      xargs -I{} gh api -X DELETE "repos/$repo/actions/runners/{}" >/dev/null 2>&1
  done
  gh api -X DELETE "repos/$repo/git/refs/heads/$branch" >/dev/null 2>&1
  rm -rf "$work"
  exit "$rc"
}
trap cleanup EXIT

gh api "repos/$repo/git/refs" -f ref="refs/heads/$branch" -f sha="$sha" --silent 2>/dev/null ||
  gh api -X PATCH "repos/$repo/git/refs/heads/$branch" -f sha="$sha" -F force=true --silent
since=$(date -u +%Y-%m-%dT%H:%M:%SZ)
gh workflow run ci.yml -R "$repo" --ref "$branch"
run=
for _ in $(seq 1 30); do
  run=$(gh run list -R "$repo" -w ci.yml -b "$branch" -e workflow_dispatch -L 1 --json databaseId,createdAt \
    --jq ".[]|select(.createdAt>=\"$since\").databaseId")
  [ -n "$run" ] && break
  sleep 4
done
[ -n "$run" ] || { echo "ci-private: the dispatched run never appeared" >&2; exit 2; }
echo "ci-private: ${sha:0:7} run https://github.com/$repo/actions/runs/$run" >&2

ver=$(gh api repos/actions/runner/releases/latest --jq .tag_name | tr -d v)
(umask 077 && gh api -X POST "repos/$repo/actions/runners/registration-token" --jq .token >"$work/token")

mac_up() { # fresh Revyl Mac; the runner takes the token from a file it deletes
  mac=$("$R" computer create --wait --wait-timeout 5m --timeout 2h --session-profile none --json |
    sed -n 's/.*"computer_session_id":"\([^"]*\)".*/\1/p' | head -n 1)
  [ -n "$mac" ] && echo "$mac" >"$work/mac.id"
  "$R" computer upload "$mac" "$work/token" ci-token >/dev/null
  "$R" computer exec "$mac" --no-stream --timeout 5m -- /bin/bash -lc "set -e; mkdir -p ~/ar && cd ~/ar
    curl -fsSL https://github.com/actions/runner/releases/download/v$ver/actions-runner-osx-arm64-$ver.tar.gz | tar xz
    ./config.sh --unattended --ephemeral --url https://github.com/$repo --token \"\$(cat ~/ci-token)\" --name revyl-$tag --labels computah-macos >/dev/null
    rm -f ~/ci-token
    perl -MPOSIX=setsid -e 'setsid; exec @ARGV' ./run.sh </dev/null >~/ar.log 2>&1 &
    echo runner-started" 2>&1 | tee /dev/stderr | grep -q runner-started
}
win_up() { # fresh Boat VM from computah-win-ci; scripts/ci-runner-windows.sh boots Windows and starts the runner
  win=$("$B" new --no-update --from computah-win-ci --type large --ttl 10800 --no-env --name "ci-win-$tag" --json |
    sed -n 's/.*"event":"ready".*"id":"\(bx_[a-z0-9]*\)".*/\1/p' | head -n 1)
  [ -n "$win" ] && echo "$win" >"$work/win.id"
  "$B" files put --no-update "$win" "$work/token" /home/user/win-data/ci-token >/dev/null
  "$B" files put --no-update "$win" "$root/scripts/ci-runner-windows.sh" /home/user/ci-runner-windows.sh >/dev/null
  "$B" exec --no-update --timeout 0 "$win" -- bash /home/user/ci-runner-windows.sh "$ver" "boat-$tag" "$repo" |
    jq -rj 'select(.type=="stdout" or .type=="stderr").data' | tee /dev/stderr | grep -q runner-started
}
(mac_up && echo 0 || echo 1) >"$work/mac.ok" 2>"$work/mac.log" &
(win_up && echo 0 || echo 1) >"$work/win.ok" 2>"$work/win.log" &

started=$(date +%s) seen= status=
while :; do
  sleep 30
  mac=$(cat "$work/mac.id" 2>/dev/null || true) win=$(cat "$work/win.id" 2>/dev/null || true)
  view=$(gh run view "$run" -R "$repo" --json status,conclusion,jobs 2>/dev/null) || continue
  now=$(jq -r '.jobs[]|select(.status=="completed")|"\(.name): \(.conclusion)"' <<<"$view" | sort)
  new=$(comm -13 <(echo "$seen") <(echo "$now"))
  [ -n "$new" ] && sed 's/^/ci-private: /' <<<"$new" >&2
  seen=$now
  # Each machine bills by the minute; let it go as soon as its job is done.
  grep -q '^macos: ' <<<"$new" && [ -n "$mac" ] && { "$R" computer stop "$mac" >/dev/null 2>&1 || true; }
  grep -q '^windows: ' <<<"$new" && [ -n "$win" ] && { "$B" delete --no-update --yes "$win" >/dev/null 2>&1 || true; }
  status=$(jq -r .status <<<"$view")
  [ "$status" = completed ] && break
  for os in mac win; do # a machine that failed to come up leaves its job queued forever
    job=$([ $os = mac ] && echo macos || echo windows)
    if [ "$(cat "$work/$os.ok" 2>/dev/null)" = 1 ] &&
      [ "$(jq -r ".jobs[]|select(.name==\"$job\").status" <<<"$view")" = queued ]; then
      echo "ci-private: the $job machine never came up; cancelling" >&2
      cat "$work/$os.log" >&2
      gh run cancel "$run" -R "$repo" >/dev/null || true
    fi
  done
  if [ $(($(date +%s) - started)) -gt 7200 ]; then
    echo "ci-private: over 2 h; cancelling" >&2
    gh run cancel "$run" -R "$repo" >/dev/null || true
  fi
done
mins=$((($(date +%s) - started + 59) / 60))
conclusion=$(jq -r .conclusion <<<"$view")
echo "ci-private: ${sha:0:7} $conclusion after ${mins} min: https://github.com/$repo/actions/runs/$run" >&2
[ -n "$win" ] && "$B" usage --no-update "$win" 2>/dev/null | tail -n 3 >&2
[ "$conclusion" = success ]
