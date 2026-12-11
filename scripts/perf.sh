#!/usr/bin/env bash
# Paired candidate-vs-base latency comparison on an idle dedicated machine. Exits 1 on a regression.
#   scripts/perf.sh revyl|boat|boat-win|here [--base main] [--cand HEAD] [--rounds 6] [--n 10] [--publish]
# revyl: macOS on a Revyl M5 Pro cloud Mac (needs ~/.revyl/bin/revyl signed in, or REVYL_API_KEY).
# boat:  Linux (Xvfb + AT-SPI2) on a Boat VM via software-factory's boat-run.py (BOAT_RUN to override).
# boat-win: Windows 11 in dockur's QEMU/KVM on a Boat VM from the win11-base snapshot (scripts/perf-remote-windows.sh).
# here:  this machine, when it is itself a dedicated perf VM (Boat CI runner); set PERF_MACHINE.
# Receipt lands in bench/results/ (git-ignored). --publish also copies it to bench/receipts/<os>.json
# and regenerates the README table; commit both. The README reads the receipt's base side.
set -euo pipefail
target=${1:?usage: scripts/perf.sh revyl|boat|boat-win [--base main] [--cand HEAD] [--rounds 6] [--n 10] [--publish]}
shift
base=main cand=HEAD rounds=6 n=10 publish=0 sentinel=0
while [ $# -gt 0 ]; do
  case $1 in
    --base) base=$2; shift 2 ;;
    --cand) cand=$2; shift 2 ;;
    --rounds) rounds=$2; shift 2 ;;
    --n) n=$2; shift 2 ;;
    --publish) publish=1; shift ;;
    --sentinel-ms) sentinel=$2; shift 2 ;; # inject a known candidate delay to prove the gate fires
    *) echo "unknown arg $1" >&2; exit 2 ;;
  esac
done

root=$(git rev-parse --show-toplevel)
cd "$root"
base_sha=$(git rev-parse "$base^{commit}")
cand_sha=$(git rev-parse "$cand^{commit}")
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
pack=$work/pack
mkdir -p "$pack/base" "$pack/cand" "$pack/harness"
git archive "$base_sha" | tar -x -C "$pack/base" && echo "$base_sha" >"$pack/base/.perf-sha"
git archive "$cand_sha" | tar -x -C "$pack/cand" && echo "$cand_sha" >"$pack/cand/.perf-sha"
# One harness for both sides: this checkout's bench/, so both builds are measured identically.
cp -R bench "$pack/harness/bench" && rm -rf "$pack/harness/bench/results" "$pack/harness/bench/receipts"
cp scripts/perf-remote.sh scripts/perf-remote-windows.sh tests/e2e/linux-gtk-app.py tests/fixtures/windows/Fixture.cs tests/fixtures/windows/build.ps1 "$pack/harness/"
log=$work/remote.log
echo "perf: $target, base $base (${base_sha:0:7}) vs cand $cand (${cand_sha:0:7}), $rounds rounds x n=$n" >&2

status=0
case $target in
  revyl)
    os=macos
    R=${REVYL_BIN:-$HOME/.revyl/bin/revyl}
    tar -czf "$work/pack.tgz" -C "$pack" .
    if [ -n "${PERF_REVYL_ID:-}" ]; then
      id=$PERF_REVYL_ID # reuse a running computer (kept running afterwards)
    else
      id=$("$R" computer create --wait --wait-timeout 5m --timeout 2h --session-profile none --json |
        node -e 'let s="";process.stdin.on("data",d=>s+=d).on("end",()=>{const m=s.match(/"computer_session_id":"([^"]+)"/);if(!m)process.exit(1);console.log(m[1])})')
      trap '"$R" computer stop "$id" >/dev/null 2>&1 || true; rm -rf "$work"' EXIT
    fi
    echo "perf: revyl computer $id" >&2
    "$R" computer upload "$id" "$work/pack.tgz" perf/pack.tgz >/dev/null
    rx() { "$R" computer exec "$id" --no-stream --timeout "${2:-60s}" -- /bin/bash -lc "$1" 2>/dev/null | grep -v -E '^(computer_session_id|operation_id)='; }
    rx 'pkill -f "[p]erf/w/harness" || true; rm -f perf/exit perf/log; [ -d perf/w ] && mv perf/w perf/trash.$$; (rm -rf perf/trash.* </dev/null >/dev/null 2>&1 &);
        mkdir -p perf/w && tar -xzf perf/pack.tgz -C perf/w && cd perf/w && export CARGO_TARGET_DIR=$HOME/perf-cargo-target &&
        perl -MPOSIX=setsid -e "setsid; exec @ARGV" bash -c "bash harness/perf-remote.sh revyl-m5-pro '"$rounds $n $sentinel"' >../log 2>&1; echo \$? >../exit" </dev/null >/dev/null 2>&1 &
        echo launched' >&2 || true # exec reports failure when it leaves a detached job behind; polling decides
    while :; do
      sleep 30
      st=$(rx 'cat perf/exit 2>/dev/null || { pgrep -f "[p]erf-remote.sh" >/dev/null && echo RUNNING || echo 3; }; tail -n 1 perf/log >&2' || echo RUNNING)
      case $st in *RUNNING*) continue ;; esac
      break
    done
    "$R" computer download "$id" perf/log "$log" >/dev/null
    status=$(printf '%s' "$st" | tr -dc '0-9')
    ;;
  boat | boat-win)
    BOAT_RUN=${BOAT_RUN:-$HOME/software-factory/plugins/software-factory/tools/boat-run.py}
    (cd "$pack" && git init -q && git add -A && git -c user.name=perf -c user.email=perf@localhost commit -qm pack)
    if [ "$target" = boat ]; then
      os=linux from=() cmd=(bash harness/perf-remote.sh boat-linux-large)
    else
      os=windows from=(--from win11-base) cmd=(bash harness/perf-remote-windows.sh boat-win11-large)
    fi
    python3 "$BOAT_RUN" exec --repo "$pack" --type large ${from[@]+"${from[@]}"} --max-wait 6600 -- \
      "${cmd[@]}" "$rounds" "$n" "$sentinel" | tee "$log" | grep -v '^PERF_RECEIPT_B64:' >&2 || status=$?
    ;;
  here)
    # This machine is itself the dedicated perf VM (a Boat CI runner). PERF_MACHINE names it.
    os=$( [ "$(uname)" = Darwin ] && echo macos || echo linux )
    (cd "$pack" && bash harness/perf-remote.sh "${PERF_MACHINE:?set PERF_MACHINE}" "$rounds" "$n" "$sentinel") | tee "$log" | grep -v '^PERF_RECEIPT_B64:' >&2 || status=$?
    ;;
  *) echo "target must be revyl, boat, boat-win or here" >&2; exit 2 ;;
esac

grep -v '^PERF_RECEIPT_B64:' "$log" | tail -n 25 >&2 || true
line=$(grep '^PERF_RECEIPT_B64:' "$log" | tail -n 1 || true)
if [ -z "$line" ]; then
  echo "perf: no receipt came back (remote exit $status)" >&2
  exit 2
fi
mkdir -p bench/results
out=bench/results/paired-$os-${cand_sha:0:7}-vs-${base_sha:0:7}.json
printf '%s' "${line#PERF_RECEIPT_B64:}" | base64 -d | gunzip >"$out"
echo "perf: receipt $out (remote exit $status)" >&2
if [ "$publish" = 1 ]; then
  mkdir -p bench/receipts && cp "$out" "bench/receipts/$os.json"
  node bench/claims.mjs --write
fi
exit "$status"
