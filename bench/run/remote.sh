#!/usr/bin/env bash
# Runs on the bench host (a Boat Ubuntu 24.04 VM; for macOS this Mac, whose Lume runs the macOS 26 VM): builds computah from src.tgz, stages it as the
# `computah` computer driver in the pinned Cua Driver Bench checkout, runs the probe and each trial with stock task files
# (the driver swapped in by `agent-env run --set`), and keeps every output under out/. run.py drives it.
#   remote.sh <linux|windows|macos> <model> <task>...
set -uo pipefail
export COPYFILE_DISABLE=1 # macOS tar: no ._ AppleDouble files in the payload
os=$1 model=$2
shift 2
W=$(cd "$(dirname "$0")/.." && pwd) # ~/benchrun: src.tgz, harness/, key, out/
H=$W/harness OUT=$W/out
. "$H/lock.env"
mkdir -p "$OUT/trials"
exec >>"$OUT/remote.log" 2>&1
python3 "$H/collect.py" "$OUT" --mark
say() { printf '%s %s\n' "$(date -u +%FT%TZ)" "$*"; }
fact() { python3 - "$OUT/host.json" "$1" "$2" <<'EOF'
import json, sys, pathlib
p = pathlib.Path(sys.argv[1]); d = json.loads(p.read_text()) if p.exists() else {}
d[sys.argv[2]] = sys.argv[3]; p.write_text(json.dumps(d, indent=1) + "\n")
EOF
}
finish() {
  rc=$?
  rm -f "$W/key" "$W/model.env"
  say "collecting this run's instances and their objects"
  python3 "$H/collect.py" "$OUT" || say "collect.py failed"
  { docker ps -a; docker images; df -h; } >"$OUT/host-after.txt" 2>&1
  echo "$rc" >"$OUT/exit"
}
trap finish EXIT
step() { say "== $*"; "$@" || { say "FAILED: $*"; echo "$*" >"$OUT/setup-failed"; exit 1; }; }

say "remote.sh os=$os model=$model tasks=$*"
fact os "$os"; fact model "$model"; fact uname "$(uname -a)"
fact bench "$BENCH_REPO@$BENCH_COMMIT"; fact agentenv "$AGENTENV_VERSION"; fact litellm "$LITELLM_VERSION"

host_setup() {
  if [ "$os" = macos ]; then
    fact image "$(sw_vers -productName) $(sw_vers -productVersion), $(sysctl -n hw.ncpu) CPU, $(($(sysctl -n hw.memsize) / 1073741824)) GB"
    # One VM at a time: this laptop is shared and loaded, so a running Lume VM means someone else's run.
    if lume ls 2>/dev/null | grep -q ' running '; then say "a Lume VM is already running"; return 1; fi
    curl -sf http://127.0.0.1:5000/v2/ >/dev/null || { say "no OCI registry on 127.0.0.1:5000 (agent-env needs one)"; return 1; }
    return 0
  fi
  fact image "$(. /etc/os-release && echo "$PRETTY_NAME"), $(nproc) vCPU, $(free -g | awk '/Mem:/{print $2}') GB"
  if [ "$os" = windows ]; then
    [ -w /dev/kvm ] || { say "no writable /dev/kvm"; return 1; }
    command -v x86_64-w64-mingw32-gcc >/dev/null ||
      { sudo -n apt-get update -qq && sudo -n DEBIAN_FRONTEND=noninteractive apt-get install -y -qq mingw-w64 >/dev/null; } || return 1
    rustup target add x86_64-pc-windows-gnu >/dev/null 2>&1 || return 1
  fi
  # agent-env's containers reach the host (registry, relay) over docker's bridges, which Boat's ufw drops.
  if sudo -n ufw status 2>/dev/null | grep -q 'Status: active'; then
    sudo -n ufw allow in on docker0 >/dev/null && sudo -n ufw allow from 172.16.0.0/12 >/dev/null || return 1
  fi
  local reg=public.ecr.aws/docker/library/registry:2
  docker inspect registry >/dev/null 2>&1 ||
    { docker pull -q $reg >/dev/null && docker run -d -p 5000:5000 --restart always --name registry $reg >/dev/null; }
}

bench_setup() {
  local py=python3; [ "$os" = macos ] && py=$(command -v python3.12 || command -v python3.13)
  # litellm's PyPI releases were hijacked twice in 2026: resolve once (dry run, nothing installed), lock every package
  # by sha256, require litellm's hash to be one lock.env pins, install with --require-hashes, then scan site-packages.
  rm -rf "$W/venv" && "$py" -m venv "$W/venv" && "$W/venv/bin/pip" install -q -U pip || return 1
  "$W/venv/bin/pip" install -q --dry-run --ignore-installed --report "$OUT/pip-report.json" \
    "agentenv-framework==$AGENTENV_VERSION" "litellm==$LITELLM_VERSION" || return 1
  python3 - "$OUT/pip-report.json" "$OUT/requirements.lock" "$LITELLM_SHA256S" <<'EOF' || return 1
import json, sys
rep, lock, allowed = json.load(open(sys.argv[1])), [], set(sys.argv[3].split(","))
for i in rep["install"]:
    name, ver = i["metadata"]["name"], i["metadata"]["version"]
    sha = (i["download_info"].get("archive_info") or {}).get("hashes", {}).get("sha256")
    if not sha: sys.exit(f"no sha256 for {name}")
    if name.lower() == "litellm" and sha not in allowed: sys.exit(f"litellm {ver} sha256 {sha} is not pinned in lock.env")
    lock.append(f"{name}=={ver} --hash=sha256:{sha}")
open(sys.argv[2], "w").write("\n".join(sorted(lock)) + "\n")
EOF
  "$W/venv/bin/pip" install -q --require-hashes --no-deps -r "$OUT/requirements.lock" || return 1
  "$W/venv/bin/python" - "$OUT" <<'EOF' || return 1
import pathlib, sys, sysconfig
sp = pathlib.Path(sysconfig.get_paths()["purelib"])
bad = [p.name for p in sp.iterdir() if p.name in ("cook.pth", "cook.py", "sitecustomize.py", "usercustomize.py")
       or (p.suffix == ".pth" and p.name != "distutils-precedence.pth")]
pathlib.Path(sys.argv[1], "site-packages-check.txt").write_text(f"{sp}\nunexpected: {bad}\n")
sys.exit(f"unexpected files in site-packages: {bad}" if bad else 0)
EOF
  if [ ! -d "$W/bench/.git" ]; then git clone -q "$BENCH_REPO" "$W/bench" || return 1; fi
  git -C "$W/bench" checkout -q --force "$BENCH_COMMIT" && git -C "$W/bench" clean -qfdx -e artifacts/taskpack || return 1
  (cd "$W/bench" && "$W/venv/bin/python" tools/taskpack.py) || return 1
}

build_driver() {
  rm -rf "$W/src" && mkdir -p "$W/src" && tar -xzf "$W/src.tgz" -C "$W/src" || return 1
  cd "$W/src" || return 1
  local exe=computah triple=''
  [ "$os" = windows ] && triple=x86_64-pc-windows-gnu exe=computah.exe
  cargo build -q --release -p computah ${triple:+--target $triple} || return 1
  (cd mcp && npm ci -s --no-audit --no-fund && npm run -s build) || return 1
  local d=$W/bench/envs/computah p=$W/payload
  rm -rf "$d" "$p" && mkdir -p "$d" "$p/bin" "$p/service" || return 1
  cp "$H/driver/"* "$d/" || return 1
  cp "target/${triple:+$triple/}release/$exe" "$p/bin/computah${triple:+.exe}" || return 1
  cp -R mcp/package.json mcp/package-lock.json mcp/tsconfig*.json mcp/src mcp/dist mcp/node_modules "$p/service/" || return 1
  tar -czf "$d/payload.tar.gz" -C "$p" bin service || return 1
  local arch=amd64; [ "$os" = macos ] && arch=arm64
  printf '["%s", "%s"]\n' "$os" "$arch" >"$d/payload-target.json"
  # The driver checks at readiness that the server it runs serves exactly this manifest.
  node mcp/dist/host/computer-use-mcp-cli.js --print-manifest >"$d/mcp.json" || return 1
  fact computah_sha256 "$(shasum -a 256 "$p/bin/"* | cut -c1-64)"
  fact node "$(node --version)"
  fact rustc "$(rustc --version)"
}

model_env() {
  # The key never reaches argv or the log: agent-env reads it from the environment of each run.
  [ -s "$W/key" ] || { say "no model key at $W/key"; return 1; }
  python3 - "$W/key" "$W/model.env" <<'EOF'
import json, shlex, sys, os
key = open(sys.argv[1]).read().strip()
lines = ["export LITELLM_BASE_URL=https://api.anthropic.com", f"export LITELLM_API_KEY={shlex.quote(key)}",
         f"export LITELLM_EXTRA_HEADERS={shlex.quote(json.dumps({'x-api-key': key}))}"]
fd = os.open(sys.argv[2], os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
os.write(fd, ("\n".join(lines) + "\n").encode())
EOF
}

# The env ids a task deploys, each run with the computah driver; trials also hide AgentEnv's computer_* tools so the
# agent acts through computah's repl alone, as the README's protocol says. The probe keeps them: it checks them.
sets() {
  local task=$1 tools=$2
  python3 - "$W/bench/tasks/$task.json" "$tools" "$os" <<'EOF'
import json, sys
steps = json.load(open(sys.argv[1]))
for env in sorted({s["env_id"] for s in steps if s.get("type") == "deploy_env"}):
    print(f"--set envs/{env}.driver=computah")
    if sys.argv[2] == "driver":
        print(f"--set envs/{env}.tools=driver")
EOF
}

# The task's target apps as the bench itself names them: its macos-aside-<task> twin scopes its driver to exactly
# them (the same apps on every OS). Prints a JSON list, or nothing when the bench declares none.
targets() {
  python3 - "$W/bench/tasks" "${1#"$prefix"}" <<'EOF'
import json, pathlib, sys
f = pathlib.Path(sys.argv[1]) / f"macos-aside-{sys.argv[2]}.json"
for step in json.loads(f.read_text()) if f.is_file() else []:
    apps = (step.get("env_params") or {}).get("driver_settings", {}).get("allowed_apps")
    if step.get("type") == "deploy_env" and apps:
        print(json.dumps(apps))
        break
EOF
}

limit() { # GNU timeout where there is one (Linux); macOS has none, so an alarm ends the trial there (exit 142)
  if command -v timeout >/dev/null; then timeout -k 60 "$@"; else perl -e '$t = shift; alarm $t; exec @ARGV' "$@"; fi
}

run_one() { # run_one <index> <task> <tools> [extra agent-env args...]
  local i=$1 task=$2 tools=$3
  shift 3
  local dir=$OUT/trials/$(printf %02d "$i")-$task
  mkdir -p "$dir"
  [ -f "$W/bench/tasks/$task.json" ] || { echo "no such task file: tasks/$task.json" >"$dir/run.log"; echo 2 >"$dir/exit"; return; }
  # Scope the driver to the task's target apps (README: allowed_apps = the task's target app). The probe checks the
  # driver itself and targets no app, so it runs unscoped. A trial whose task declares no targets is not run.
  local scope=$W/bench/envs/computah/allowed_apps.json want=null
  rm -f "$scope"
  if [ "$task" != probe ]; then
    want=$(targets "$task")
    [ -n "$want" ] || { echo "the bench declares no target apps for $task" >"$dir/run.log"; echo 3 >"$dir/exit"; return; }
    echo "$want" >"$scope"
  fi
  echo "$want" >"$dir/allowed_apps.json"
  # shellcheck disable=SC2046
  local args=(run . --task "$task" --model "$model" $(sets "$task" "$tools") "$@")
  printf '%s\n' "agent-env ${args[*]}" >"$dir/command"
  date -u +%FT%TZ >"$dir/started"
  say "trial $i: $task"
  (cd "$W/bench" && . "$W/model.env" && limit "${TRIAL_TIMEOUT_S:-5400}" "$W/venv/bin/agent-env" -v "${args[@]}") \
    >"$dir/run.log" 2>&1
  echo $? >"$dir/exit"
  date -u +%FT%TZ >"$dir/ended"
  say "trial $i: $task exit $(cat "$dir/exit")"
}

prefix=''; [ "$os" = linux ] || prefix=$os-
step host_setup
step bench_setup
step build_driver
step model_env
fact bench_tree "$(git -C "$W/bench" rev-parse HEAD)"

i=0
case $os in
  linux) run_one $i probe both ;;
  windows) run_one $i probe both --set envs/desktop.computer=windows-11 ;;
  macos) run_one $i probe both --set envs/desktop.computer=macos-26 ;;
esac
if [ "$(cat "$OUT/trials/00-probe/exit")" != 0 ]; then
  say "probe failed; no trials run"
  exit 1
fi
for task in "$@"; do
  i=$((i + 1))
  run_one $i "$task" driver
done
say "done"
