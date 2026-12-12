#!/usr/bin/env bash
# Runs ON a Boat VM from the computah-win-ci snapshot (win11-base plus Git, PowerShell 7, MSVC Build Tools, rustup and
# Python 3.12 in the guest). Boots Windows and starts one ephemeral GitHub runner (label computah-windows) in the
# signed-in desktop session, so live UIA and foreground tests see a real desktop. scripts/ci-private.sh puts the
# registration token at ~/win-data/ci-token; the guest reads it from the share and deletes it.
#   bash ci-runner-windows.sh <runner-version> <runner-name> <owner/repo>
set -euo pipefail
ver=$1 name=$2 repo=$3
token=$(tr -d '\r\n ' <"$HOME/win-oem/token.txt")
guest() { # guest <timeout-s>: PowerShell on stdin, run in the guest's desktop session
  curl -sf -m "$1" -H "X-Token: $token" --data-binary @- http://127.0.0.1:9922/exec |
    python3 -c 'import json,sys; r=json.load(sys.stdin); sys.stdout.write(r.get("stdout") or ""); sys.stderr.write((r.get("stderr") or "")+(r.get("error") or "")); sys.exit(r["exitCode"] if isinstance(r.get("exitCode"),int) else 1)'
}
# Boat reports the VM ready before its restore ends: it reloads the image and recreates the snapshot's windows container
# a few seconds later. Wait for that container; create one only if it never comes, and adopt it if it wins the race.
for _ in $(seq 1 60); do docker inspect windows >/dev/null 2>&1 && break; sleep 3; done
docker inspect windows >/dev/null 2>&1 ||
  docker run -d --name windows -p 127.0.0.1:9922:9922 --device=/dev/kvm --device=/dev/net/tun --cap-add NET_ADMIN \
    -v "$HOME/win-storage:/storage" -v "$HOME/win-oem:/oem" -v "$HOME/win-data:/data" --stop-timeout 120 \
    -e VERSION=11 -e RAM_SIZE=12G -e CPU_CORES=6 dockurr/windows >/dev/null ||
  docker inspect windows >/dev/null
# Right after a restore from the snapshot, docker start can fail for a minute while the disk hydrates.
for i in $(seq 1 30); do docker start windows >/dev/null 2>&1 && break; [ "$i" = 30 ] && exit 1; sleep 10; done
for _ in $(seq 1 90); do curl -sf -m 5 -H "X-Token: $token" http://127.0.0.1:9922/health >/dev/null && break; sleep 5; done
# Start-Process without redirects, so the runner does not inherit the exec runner's pipe (it would wait on it).
guest 280 <<EOF
\$ErrorActionPreference = 'Stop'
\$ProgressPreference = 'SilentlyContinue'
# Windows reads the VM's UTC clock as Pacific time until NTP catches up; a runner started before that is 8 h fast
# and GitHub rejects its session token as not yet valid. Set the clock from the host first.
Set-TimeZone -Id UTC
Set-Date -Date ([DateTime]::Parse('$(date -u +%Y-%m-%dT%H:%M:%SZ)').ToUniversalTime()) | Out-Null
\$env:Path = "C:\Program Files\PowerShell\7;C:\Program Files\Git\cmd;C:\Program Files\Git\bin;C:\Program Files\Python312;C:\Program Files\Python312\Scripts;C:\Program Files\nodejs;\$env:USERPROFILE\.cargo\bin;" + \$env:Path
if (Test-Path C:\ar) { Remove-Item -Recurse -Force C:\ar }
New-Item -ItemType Directory C:\ar | Out-Null
Invoke-WebRequest -UseBasicParsing https://github.com/actions/runner/releases/download/v$ver/actions-runner-win-x64-$ver.zip -OutFile C:\ar\r.zip
Expand-Archive C:\ar\r.zip C:\ar
Remove-Item C:\ar\r.zip
\$t = (Get-Content \\\\host.lan\\Data\\ci-token -Raw).Trim()
Remove-Item \\\\host.lan\\Data\\ci-token
& C:\ar\config.cmd --unattended --ephemeral --url https://github.com/$repo --token \$t --name $name --labels computah-windows --replace | Out-Null
if (\$LASTEXITCODE -ne 0) { throw "runner config failed (\$LASTEXITCODE)" }
Start-Process C:\ar\run.cmd -WorkingDirectory C:\ar -WindowStyle Minimized
"runner-started"
EOF
