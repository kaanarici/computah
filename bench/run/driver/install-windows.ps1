# Stages the Windows helper and MCP server at the paths used by AgentEnv.
$ErrorActionPreference = "Stop"

function Test-Service($root) {
    (Test-Path -LiteralPath (Join-Path $root "service\src\host\computer-use-mcp-cli.ts") -PathType Leaf) -and
    (Test-Path -LiteralPath (Join-Path $root "service\package.json") -PathType Leaf)
}

$tmp = $null
try {
    $dest = if ($env:LUMEN_AGENTENV_PREFIX) { $env:LUMEN_AGENTENV_PREFIX } else { "C:\opt\agentenv\lumen" }
    $src = if ($env:LUMEN_SOURCE_DIR) { $env:LUMEN_SOURCE_DIR } else { $env:LUMEN_REPO_ROOT }
    $fromPayload = -not $src -and (Test-Path -LiteralPath "payload.tar.gz" -PathType Leaf)
    $nodeArchive = Test-Path -LiteralPath "node-win-x64.zip" -PathType Leaf
    if ($fromPayload -or $nodeArchive) {
        $tmp = Join-Path ([System.IO.Path]::GetTempPath()) ([System.Guid]::NewGuid().ToString())
        New-Item -ItemType Directory -Path $tmp | Out-Null
    }
    if ($nodeArchive) {
        Expand-Archive -LiteralPath "node-win-x64.zip" -DestinationPath $tmp
        $node = Join-Path $dest "node"
        New-Item -ItemType Directory -Force -Path $node | Out-Null
        Copy-Item -Path (Join-Path $tmp "node-v24.18.0-win-x64\*") -Destination $node -Recurse -Force
        $env:PATH = "$node;$env:PATH"
    }
    if (-not (Get-Command node -CommandType Application -ErrorAction SilentlyContinue)) {
        throw "node is required on PATH."
    }
    if ($fromPayload) {
        $src = Join-Path $tmp "payload"
        New-Item -ItemType Directory -Path $src | Out-Null
        & tar.exe -xzf payload.tar.gz -C $src
        if ($LASTEXITCODE -ne 0) { throw "could not unpack payload.tar.gz (exit $LASTEXITCODE)." }
    }
    if (-not $src) {
        $scriptRoot = Join-Path $PSScriptRoot "..\..\.."
        $src = if (Test-Service $scriptRoot) { $scriptRoot } else { (Get-Location).Path }
    }
    if (-not (Test-Service $src)) {
        throw "Missing service MCP entrypoint or package.json in $src. Set LUMEN_SOURCE_DIR to a Lumen checkout."
    }

    $helperDest = Join-Path $dest "bin\lumen-computer.exe"
    $helperOverride = if ($env:LUMEN_HELPER_BIN) { $env:LUMEN_HELPER_BIN } else { $env:LUMEN_COMPUTER_BIN }
    $helperSrc = @(
        $helperOverride
        (Join-Path $src "bin\lumen-computer.exe")
        (Join-Path $src "target\release-quick\lumen-computer.exe")
        (Join-Path $src "target\release\lumen-computer.exe")
        $helperDest
        (Join-Path $src "target\debug\lumen-computer.exe")
    ) | Where-Object { $_ -and (Test-Path -LiteralPath $_ -PathType Leaf) } | Select-Object -First 1
    if (-not $helperSrc) {
        throw "Missing lumen-computer.exe. Set LUMEN_HELPER_BIN or build the helper in $src."
    }

    New-Item -ItemType Directory -Force -Path (Join-Path $dest "bin") | Out-Null
    if ((Resolve-Path -LiteralPath $helperSrc).Path -ne (Resolve-Path -LiteralPath $helperDest -ErrorAction SilentlyContinue).Path) {
        Copy-Item -Force -LiteralPath $helperSrc -Destination $helperDest
    }
    $serviceSrc = Join-Path $src "service"
    $serviceDest = Join-Path $dest "service"
    if ((Resolve-Path -LiteralPath $serviceSrc).Path -ne (Resolve-Path -LiteralPath $serviceDest -ErrorAction SilentlyContinue).Path) {
        if (Test-Path -LiteralPath $serviceDest) { Remove-Item -Recurse -Force -LiteralPath $serviceDest }
        Copy-Item -Recurse -Force -LiteralPath $serviceSrc -Destination $serviceDest
    }
    $nodeModules = Join-Path $serviceDest "node_modules"
    if (-not (Test-Path -LiteralPath $nodeModules -PathType Container)) {
        $npm = Get-Command npm.cmd -CommandType Application -ErrorAction SilentlyContinue
        if (-not $npm) { throw "npm is required to install service dependencies." }
        if (-not (Test-Path -LiteralPath (Join-Path $serviceDest "package-lock.json") -PathType Leaf)) {
            throw "Missing service/package-lock.json."
        }
        $patchScript = Join-Path $src "scripts\apply-pi-patches.mjs"
        if ((Resolve-Path -LiteralPath $src).Path -ne (Resolve-Path -LiteralPath $dest).Path -and
            (Test-Path -LiteralPath $patchScript -PathType Leaf)) {
            $scriptsDest = Join-Path $dest "scripts"
            New-Item -ItemType Directory -Force -Path $scriptsDest | Out-Null
            Copy-Item -Force -LiteralPath $patchScript -Destination $scriptsDest
        }
        Push-Location -LiteralPath $serviceDest
        try {
            & $npm.Source ci --omit=dev
            if ($LASTEXITCODE -ne 0) { throw "npm ci failed to install service dependencies (exit $LASTEXITCODE)." }
        } finally {
            Pop-Location
        }
    }

    if (-not (Test-Service $dest) -or -not (Test-Path -LiteralPath $nodeModules -PathType Container) -or
        -not (Test-Path -LiteralPath $helperDest -PathType Leaf)) {
        throw "Staged helper or service files are missing."
    }
} catch {
    [Console]::Error.WriteLine("Lumen AgentEnv install: " + $_.Exception.Message)
    exit 1
} finally {
    if ($tmp) { Remove-Item -Recurse -Force -LiteralPath $tmp }
}
