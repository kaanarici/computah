# Runs in a signed-in Windows 11 desktop session, from C:\gate holding the candidate's README.md, native .zip, npm
# tarball, registry.mjs and mcp-check.mjs. The PowerShell twin of try-unix.sh: README Quickstart from those exact files.
#   try-windows.ps1 <archive.zip> <package.tgz>
param([string]$Archive, [string]$Tgz)
$ProgressPreference = 'SilentlyContinue'
$env:Path = "C:\Program Files\nodejs;$env:APPDATA\npm;" + $env:Path
Set-Location C:\gate
$script:fail = 0
foreach ($f in $Archive, $Tgz) { "BYTES $((Get-FileHash -Algorithm SHA256 $f).Hash.ToLower()) $f" } # which bytes this log is about
function Check($name, [bool]$ok) { if ($ok) { "PASS $name" } else { "FAIL $name"; $script:fail = 1 } }
$registry = Start-Process node -ArgumentList 'registry.mjs', $Tgz -WindowStyle Hidden -PassThru
Start-Sleep 2
npm.cmd config set registry http://127.0.0.1:4873/

"== 1. Install the native driver"
New-Item -ItemType Directory -Force "$HOME\.computah\runtime" | Out-Null
Expand-Archive -Force $Archive "$HOME\.computah\runtime"
Check install (Test-Path "$HOME\.computah\runtime\computah.exe")

"== 2. npx.cmd computah-driver doctor"
$doctor = npx.cmd --yes computah-driver doctor 2>&1 | Out-String
$doctor
Check doctor ($doctor -match '(?m)^Ready\.')

"== 3. First action (README)"
$first = (Select-String -Path README.md -Pattern "^npx\.cmd computah-driver eval .*getApp\('Notepad'\)" | Select-Object -First 1).Line
"PS> $first"
$out = Invoke-Expression $first 2>&1 | Out-String
$out
Check first-action ($out -match '(?m)^Second line\r?$')

"== 4. Connect your agent: install cursor --apply"
npx.cmd --yes computah-driver install cursor --apply 2>$null | Out-String
Get-Content "$HOME\.cursor\mcp.json" -Raw
node mcp-check.mjs "$HOME\.cursor\mcp.json" "const a = computer.getApp('Notepad'); await a.open(); const [ed] = await a.find({ role: 'document' }); await a.type(ed, 'via MCP config'); return await a.text(ed);" 'via MCP config' 2>&1 | Out-String
Check client-config ($LASTEXITCODE -eq 0)
# `install claude` prints a line to paste into this shell; it must parse as PowerShell.
$claude = (npx.cmd --yes computah-driver install claude 2>$null | Select-String '^claude mcp add ' | Select-Object -First 1).Line
"PS> $claude"
$errs = $null
[void][System.Management.Automation.Language.Parser]::ParseInput($claude, [ref]$null, [ref]$errs)
Check claude-command ($claude -and $errs.Count -eq 0)
npm.cmd config delete registry
# Only the registry: the guest's own exec runner may be node too.
Stop-Process -Id $registry.Id -Force -ErrorAction SilentlyContinue
exit $script:fail
