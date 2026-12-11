#!/usr/bin/env bash
# Runs ON a Boat VM started from the win11-base snapshot (Windows 11 in dockur's QEMU/KVM, with a runner in the
# signed-in user's desktop session that executes PowerShell posted to :9922 and shares ~/win-data as \\host.lan\Data).
# Cross-builds both trees of the pack scripts/perf.sh ships (MSVC target, as releases are), boots Windows, and runs
# bench/paired.mjs inside its desktop session against the WinForms fixture, a Notepad window in front of it.
# Prints the sealed receipt as one base64 line, as perf-remote.sh does.
#   bash harness/perf-remote-windows.sh <machine-kind> <rounds> <n> [sentinel-ms]
set -euo pipefail
machine=$1 rounds=$2 n=$3 sentinel=${4:-0}
pack=$(pwd)
share=$HOME/win-data/perf
token=$(tr -d '\r\n ' <"$HOME/win-oem/token.txt")
guest() { # guest <timeout-s>: PowerShell on stdin, run in the guest's desktop session
  curl -sf -m "$1" -H "X-Token: $token" --data-binary @- http://127.0.0.1:9922/exec |
    python3 -c 'import json,sys; r=json.load(sys.stdin); sys.stdout.write(r.get("stdout") or ""); sys.stderr.write((r.get("stderr") or "")+(r.get("error") or "")); sys.exit(r["exitCode"] if isinstance(r.get("exitCode"),int) else 1)'
}

[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
export CARGO_TARGET_DIR=$pack/.target
for side in base cand; do
  echo "perf-remote: building $side @ $(cat "$side/.perf-sha") for x86_64-pc-windows-msvc" >&2
  (cd "$side" && cargo xwin build --release --locked -q --target x86_64-pc-windows-msvc -p computah &&
    mkdir -p target/release && cp "$CARGO_TARGET_DIR/x86_64-pc-windows-msvc/release/computah.exe" target/release/)
  (cd "$side/mcp" && npm ci --silent --no-audit --no-fund && npm run build --silent)
done
rm -rf "$share" && mkdir -p "$share"
cp -R base cand "$share/"
cp -R harness/bench "$share/bench"
mkdir -p "$share/fixture" && cp harness/Fixture.cs harness/build.ps1 "$share/fixture/"

docker inspect windows >/dev/null 2>&1 ||
  docker run -d --name windows -p 127.0.0.1:9922:9922 --device=/dev/kvm --device=/dev/net/tun --cap-add NET_ADMIN \
    -v "$HOME/win-storage:/storage" -v "$HOME/win-oem:/oem" -v "$HOME/win-data:/data" --stop-timeout 120 \
    -e VERSION=11 -e RAM_SIZE=8G -e CPU_CORES=4 dockurr/windows >/dev/null
docker start windows >/dev/null
for _ in $(seq 1 90); do curl -sf -m 5 -H "X-Token: $token" http://127.0.0.1:9922/health >/dev/null && break; sleep 10; done
echo '"up"' | guest 30 >/dev/null || { echo "perf-remote: the Windows runner never answered" >&2; exit 2; }

# The guest runner ends a call after 300 s, so the Python install (the witness needs it) runs detached and is polled.
echo "if (-not (Test-Path 'C:\Program Files\Python312\python.exe')) { Invoke-WebRequest -UseBasicParsing https://www.python.org/ftp/python/3.12.10/python-3.12.10-amd64.exe -OutFile C:\py312.exe; Start-Process C:\py312.exe -ArgumentList '/quiet','InstallAllUsers=1','Include_launcher=0','Include_test=0','Include_doc=0' }" | guest 120
for _ in $(seq 1 60); do
  echo "if (Test-Path 'C:\Program Files\Python312\python.exe') { 'yes' }" | guest 30 | grep -q yes && break
  sleep 10
done
# Copy the pack to C:\perf, build the fixture, put it up with Notepad in front of it (checked), and start
# paired.mjs detached in the desktop session.
guest 280 <<EOF
\$ErrorActionPreference = 'Stop'
Get-Process ComputahFixture, notepad, computah -ErrorAction SilentlyContinue | Stop-Process -Force
if (Test-Path C:\perf) { Remove-Item -Recurse -Force C:\perf }
robocopy \\\\host.lan\\Data\\perf C:\perf /E /NFL /NDL /NJH /NJS /NP | Out-Null
& C:\perf\fixture\build.ps1
# Both streams redirected, so the fixture holds none of the runner's pipes open.
\$fixture = Start-Process C:\perf\fixture\build\ComputahFixture.exe -ArgumentList list -PassThru -NoNewWindow -RedirectStandardOutput C:\perf\fixture.log -RedirectStandardError C:\perf\fixture.err
Start-Sleep 3
Add-Type 'using System; using System.Runtime.InteropServices; public static class Fg { [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow(); [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint p); }'
\$front = [uint32]0
for (\$i = 0; \$i -lt 10 -and (Get-Process -Id \$front -ErrorAction SilentlyContinue).ProcessName -ne 'Notepad'; \$i++) {
  Start-Process notepad.exe
  Start-Sleep 3
  [void][Fg]::GetWindowThreadProcessId([Fg]::GetForegroundWindow(), [ref]\$front)
}
if ((Get-Process -Id \$front -ErrorAction SilentlyContinue).ProcessName -ne 'Notepad') { throw "Notepad never came to the front (front pid \$front)" }
\$env:Path = 'C:\Program Files\Python312;' + \$env:Path
\$env:APP_PID = \$fixture.Id
\$env:PERF_MACHINE = '$machine'
Set-Content C:\perf\run.cmd @('node C:\perf\bench\paired.mjs --base C:\perf\base --cand C:\perf\cand --rounds $rounds --n $n --sentinel-ms $sentinel --out C:\perf\receipt.json > C:\perf\log 2>&1', '>C:\perf\exit echo %errorlevel%')
Start-Process cmd.exe -ArgumentList '/c','C:\perf\run.cmd' -WindowStyle Minimized
"started fixture pid \$(\$fixture.Id)"
EOF

status=
for _ in $(seq 1 330); do
  sleep 10
  status=$(echo 'if (Test-Path C:\perf\exit) { (Get-Content C:\perf\exit).Trim() }' | guest 30 | tr -dc 0-9 || true)
  [ -n "$status" ] && break
done
echo 'Get-Content C:\perf\log -Tail 25; if (Test-Path C:\perf\receipt.json) { Copy-Item C:\perf\receipt.json \\host.lan\Data\perf\receipt.json -Force }' | guest 60 >&2 || true
[ -f "$share/receipt.json" ] && echo "PERF_RECEIPT_B64:$(gzip -c "$share/receipt.json" | base64 | tr -d '\n')"
exit "${status:-2}"
