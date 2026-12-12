#!/usr/bin/env bash
# Runs ON a fresh Boat VM from the computah-win-ci snapshot (Windows 11 in dockur's QEMU, a runner in the signed-in
# desktop session on :9922, ~/win-data shared as \\host.lan\Data), from a directory holding try-windows.ps1 and the
# files it names. Boots Windows, copies the files to C:\gate and runs try-windows.ps1 in the desktop session.
#   bash try-windows.sh <archive.zip> <package.tgz>
set -euo pipefail
token=$(tr -d '\r\n ' <"$HOME/win-oem/token.txt")
guest() { # guest <timeout-s>: PowerShell on stdin, run in the guest's desktop session
  curl -sf -m "$1" -H "X-Token: $token" --data-binary @- http://127.0.0.1:9922/exec |
    python3 -c 'import json,sys; r=json.load(sys.stdin); sys.stdout.write(r.get("stdout") or ""); sys.stderr.write((r.get("stderr") or "")+(r.get("error") or "")); sys.exit(r["exitCode"] if isinstance(r.get("exitCode"),int) else 1)'
}
# As in ci-runner-windows.sh: the restore recreates the windows container a few seconds after the VM reports ready.
for _ in $(seq 1 60); do docker inspect windows >/dev/null 2>&1 && break; sleep 3; done
docker inspect windows >/dev/null 2>&1 ||
  docker run -d --name windows -p 127.0.0.1:9922:9922 --device=/dev/kvm --device=/dev/net/tun --cap-add NET_ADMIN \
    -v "$HOME/win-storage:/storage" -v "$HOME/win-oem:/oem" -v "$HOME/win-data:/data" --stop-timeout 120 \
    -e VERSION=11 -e RAM_SIZE=12G -e CPU_CORES=6 dockurr/windows >/dev/null || docker inspect windows >/dev/null
for i in $(seq 1 30); do docker start windows >/dev/null 2>&1 && break; [ "$i" = 30 ] && exit 1; sleep 10; done
for _ in $(seq 1 90); do curl -sf -m 5 -H "X-Token: $token" http://127.0.0.1:9922/health >/dev/null && break; sleep 5; done
rm -rf "$HOME/win-data/gate" && mkdir -p "$HOME/win-data/gate" && cp ./* "$HOME/win-data/gate/"
guest 120 <<EOF2
\$ErrorActionPreference = 'Stop'
Set-TimeZone -Id UTC
Set-Date -Date ([DateTime]::Parse('$(date -u +%Y-%m-%dT%H:%M:%SZ)').ToUniversalTime()) | Out-Null
if (Test-Path C:\gate) { Remove-Item -Recurse -Force C:\gate }
robocopy \\\\host.lan\\Data\\gate C:\gate /E /NFL /NDL /NJH /NJS /NP | Out-Null
Set-Content C:\gate\run.cmd @('powershell -NoProfile -ExecutionPolicy Bypass -File C:\gate\try-windows.ps1 $1 $2 > C:\gate\log 2>&1', '>C:\gate\exit echo %errorlevel%')
Start-Process cmd.exe -ArgumentList '/c','C:\gate\run.cmd' -WindowStyle Minimized
"started"
EOF2
status=
for _ in $(seq 1 90); do
  sleep 10
  status=$(echo 'if (Test-Path C:\gate\exit) { (Get-Content C:\gate\exit).Trim() }' | guest 30 | tr -dc 0-9 || true)
  [ -n "$status" ] && break
done
echo 'Get-Content C:\gate\log' | guest 60 || true
exit "${status:-2}"
