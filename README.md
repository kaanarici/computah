<div align="center">

# computah (`computah-driver`)

**A computer use driver for native desktop apps. Rust core, background-first, with a built-in safety floor. macOS first; Windows and Linux (X11) supported.**

[![Status: Alpha](https://img.shields.io/badge/Status-Alpha-yellow.svg)](#quickstart)
[![CI](https://github.com/kaanarici/computah/actions/workflows/ci.yml/badge.svg)](https://github.com/kaanarici/computah/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.89%2B-orange.svg)](Cargo.toml)
[![Node](https://img.shields.io/badge/Node.js-22.19%2B-green.svg)](mcp/package.json)
[![Platforms](https://img.shields.io/badge/Platforms-macOS%20%7C%20Windows%20%7C%20Linux%20(X11)-lightgrey.svg)](#cross-platform-support)

[Quickstart](#quickstart) · [How It Works](#how-it-works) · [Benchmarks](#benchmarks) · [Latency](#measured-latency) · [Platforms](#cross-platform-support) · [Safety](#safety-floor) · [Docs](#documentation)

</div>

---

> **Alpha software (`0.1.5`):** `computah` is an early alpha release (not `1.0`). APIs, wire schemas, and defaults may change, and macOS binaries are currently unsigned/un-notarized. macOS `arm64` is the primary tested platform; Windows and Linux (X11) are under active development.

`computah` (MCP package & CLI: **`computah-driver`**) lets AI agents read accessibility trees, click, type, scroll, select text, arrange windows across monitors, and capture window screenshots even when other windows cover them. Most actions run in the background without moving your mouse or changing your active window. Some apps and controls still need focus: see [Background limits](#background-limits).

- **Background control** — Drive native apps, and browser windows you already have open, through each OS's accessibility API while you keep working.
- **Built for parallel agents** — Multi-monitor placement (`displayId`), opt-in macOS virtual displays (`createDisplay`) that add an extra screen for agent windows (it appears in your display arrangement and is removed on exit), a shared macOS capture daemon, and crash-proof OS foreground leases (`flock` / `LockFileEx`) with physical `Escape` abort *(requires optional Input Monitoring on macOS)*.
- **Small native core** — A ~2.4 MB Rust driver (`computah`), plus a Node MCP server (`computah-driver`) that runs agent scripts in a sandboxed QuickJS `repl` (see [Measured Latency](#measured-latency) for receipts).
- **Fail-closed safety floor** — Password managers, OS auth/elevation prompts, secret/password fields, per-OS lock/switcher chords, and the agent's own host app are refused. Actions refuse to run if the window moved or the target element is gone since the agent last looked. Content changes inside the window are not detected.

---

## Quickstart

Requires **Node.js 22.19+**. macOS binaries are unsigned in `v0.1.5`; downloading with `curl` as below avoids the Gatekeeper prompt a browser download gets.

### 1. Install the native driver

`computah-driver` (the npm CLI and MCP server) finds the native `computah` binary in `~/.computah/runtime`, on your `PATH`, or at `COMPUTAH_BIN`.

**macOS** (Apple Silicon; on Intel use `computah-darwin-x64`):

```bash
mkdir -p ~/.computah/runtime
curl -fsSL https://github.com/kaanarici/computah/releases/download/v0.1.5/computah-darwin-arm64.tar.gz | tar -xz -C ~/.computah/runtime
```

**Linux** (x64, X11 session; on arm64 use `computah-linux-arm64`). Wayland is not supported yet: on Ubuntu pick "Ubuntu on Xorg" at the login screen.

```bash
mkdir -p ~/.computah/runtime
curl -fsSL https://github.com/kaanarici/computah/releases/download/v0.1.5/computah-linux-x64.tar.gz | tar -xz -C ~/.computah/runtime
```

**Windows** (x64, PowerShell; on arm64 use `computah-win32-arm64`):

```powershell
New-Item -ItemType Directory -Force "$HOME\.computah\runtime" | Out-Null
Invoke-WebRequest -UseBasicParsing https://github.com/kaanarici/computah/releases/download/v0.1.5/computah-win32-x64.zip -OutFile "$env:TEMP\computah.zip"
Expand-Archive -Force "$env:TEMP\computah.zip" "$HOME\.computah\runtime"
```

On Windows, type `npx.cmd` wherever this README says `npx`: PowerShell's default execution policy blocks `npx`.

### 2. Check permissions

```bash
npx computah-driver doctor
```

`doctor` finds the driver, checks that the screen is unlocked and that apps and displays are visible, and on macOS checks Accessibility, Screen Recording and Input Monitoring (optional, for the hardware `Escape` abort), printing a System Settings link for each one missing. Fix anything it marks `FAIL` before going on.

On Linux, run `doctor` in your graphical session **before opening Chromium or Electron apps**. It turns on desktop accessibility and leaves it on. If an app was already open without an accessibility tree, save your work, quit the app and reopen it.

### 3. Run a first action

Each one opens the OS's text editor, types two lines in the background, and prints what the editor now holds.

**macOS** (TextEdit):

```bash
npx computah-driver eval 'const a = computer.getApp("TextEdit"); await a.open(); const [ed] = await a.find({ role: "textarea" }); await a.type(ed, "Hello from computah\nSecond line"); return await a.text(ed);'
```

**Linux** (gedit; install it with `sudo apt-get install -y gedit` if it is missing):

```bash
npx computah-driver eval 'const a = computer.getApp("gedit"); await a.open(); const [ed] = await a.find({ role: "text" }); await a.type(ed, "Hello from computah\nSecond line"); return await a.text(ed);'
```

**Windows** (Notepad):

```powershell
npx.cmd computah-driver eval "const a = computer.getApp('Notepad'); await a.open(); const [ed] = await a.find({ role: 'document' }); await a.type(ed, 'Hello from computah\nSecond line'); return await a.text(ed);"
```

### 4. Connect your agent

Print, apply, or remove the MCP config for **Claude Code**, **Claude Desktop**, **Codex**, **Cursor**, **OpenCode**, or **Antigravity**. The config pins the driver `doctor` found, so the client finds it too:

```bash
npx computah-driver install claude
npx computah-driver install cursor --apply
npx computah-driver install codex --apply
npx computah-driver install antigravity --apply
```

`install claude` prints a `claude mcp add` command for a new registration. For an existing Claude Code registration, update its package version in place and keep the existing flags and environment.

To upgrade other clients, replace the native driver at its installed path and run `npx computah-driver@latest install <client> --apply`. This refreshes the pinned launcher and keeps your app restrictions and card scrubbing. Supplying `--app` replaces the allowlist. Restart the client after updating.

### Or build from source

Requires **Rust 1.89+** as well. `computah-driver` finds a release build in the checkout without any setup:

```bash
git clone https://github.com/kaanarici/computah.git && cd computah
cargo build --release
(cd mcp && npm install && npm run build)
node mcp/dist/host/computer-use-mcp-cli.js doctor
```

> Give your agent [SKILL.md](SKILL.md) as its operating guide. Pass `--app <name>` to scope a session, `--deny-app <name>` to block extra apps (unions with `COMPUTAH_DENY_APPS`), `--allow-host-app` to opt out of host auto-deny, or `--scrub-cards` to redact Luhn card numbers in AX text reads. Remove any client config later with `uninstall <client>`.

<details>
<summary><b>One-shot CLI, scoping flags, and Node / Python SDKs</b></summary>

**One-shot QuickJS scripts from the terminal (no MCP client required):**

```bash
node mcp/dist/host/computer-use-mcp-cli.js eval 'return await computer.listDisplays();' --json
printf 'return await computer.listApps();\n' | node mcp/dist/host/computer-use-mcp-cli.js eval --json
node mcp/dist/host/computer-use-mcp-cli.js eval --file script.js --json
```

**Session scoping & privacy flags:**

```bash
# Allow only specific apps
node mcp/dist/host/computer-use-mcp-cli.js --app Notes --app Calculator

# Block extra apps and enable Luhn payment-card scrubbing + screenshot pause
node mcp/dist/host/computer-use-mcp-cli.js --deny-app "System Settings" --scrub-cards
```

**Embed directly from Node / TypeScript** *(via `npm install computah-driver`, or `./mcp/dist/index.js` from a local checkout)*:

```mjs
import { createComputah } from "computah-driver";

const cu = await createComputah();
const res = await cu.eval(`return await computer.listDisplays();`);
console.log(res.text);
await cu.close();
```

**Embed from Python** (zero external dependencies — see [sdk/python/README.md](sdk/python/README.md)):

```python
from computah import ComputahClient

with ComputahClient() as cu:
    print(cu.displays())
```

</details>

---

## How It Works

```text
  MCP Client / Agent (Claude, Codex, Cursor, T3 Code, Antigravity, custom SDK)
         │  single `repl` tool (stdio or loopback HTTP + Bearer token + Origin check)
         ▼
  QuickJS Sandbox (`computah-driver`: 256 MB cap · 100k interrupt budget · 300 s timeout · 128 KiB output cap · 1 MB store)
         │  NDJSON over stdio / shared Unix socket / SSH
         ▼
  Native Rust Driver (`computah`, ~2.4 MB release binary)
    ├── macOS    AXUIElement (batched) · targeted CGEvent · SkyLight / ScreenCaptureKit · CGVirtualDisplay
    ├── Windows  UI Automation (CUIAutomation8) · UIA patterns + PostMessageW · PrintWindow · LockFileEx
    └── Linux    AT-SPI2 (zbus) · EditableText / Value / ScrollTo · XComposite · XRandR 1.5 · flock
```

Agents script multi-step UI operations in a single tool call instead of burning turns on screenshot-click loops:

```js
const te = computer.getApp("TextEdit");
await te.open();
const { nodes } = await te.readNodes();
const editor = nodes.find((n) => /text_?area$/i.test(n.role));

await te.type(editor, "Alpha beta gamma\nSecond line: beta delta");
await te.selectText(editor, "beta", { prefix: "line: ", suffix: " delta" });
await te.type(editor, "OMEGA"); // automatically switches to keys mode to replace only the selection
```

When an app genuinely needs focus (hovers, custom drags, clipboard shortcuts), agents call `app.foreground()` to acquire a cross-process OS lease (`flock` / `LockFileEx`). On macOS, `foreground()` blocks the user's keyboard and mouse until `endForeground()` is called or the user presses `Escape` *(requires optional Input Monitoring on macOS)*.

---

## Benchmarks

Self-run [CUA Driver Bench v2](https://github.com/earakely-scale/agentenv-cua-driver-bench) (`f6bf21798c76`, 90 slots per OS) on `claude-sonnet-5-5` alongside published baselines from [`earakely-scale/CuaDriverBench-AgentEnv`](https://huggingface.co/datasets/earakely-scale/CuaDriverBench-AgentEnv). Full per-family tables, exact pins, and failure notes live in [docs/benchmarks.md](docs/benchmarks.md); raw trajectories, grader outputs, and screen recordings are published at [`kaanaricioglu/computah-cua-driver-bench`](https://huggingface.co/datasets/kaanaricioglu/computah-cua-driver-bench).

| OS | Driver | Passed / 90 (`FG / BG`) | Graded / Infra | User undisturbed (BG) | Wall time (med / mean) | Med turns | Cost (total / med) | Source |
|---|---|---:|---:|---:|---:|---:|---:|---|
| macOS | **Computah** (`633a12b`, `v0.1.5` code, built-in app guidance) | **80 / 90** (`47 / 33`) | 89 / 1 | 36 / 39 | 16.7 s / 49.8 s | 8.0 | $9.22 / $0.039 | Self-run ([receipt](bench/receipts/cua-driver-bench/macos-633a12b-app-guidance.json)) |
| macOS | **Computah** (`fe5b959`, zero quirks) | **74 / 90** (`43 / 31`) | 90 / 0 | 37 / 40 | 11.9 s / 47.9 s | 7.5 | $11.37 / $0.034 | Self-run ([receipt](bench/receipts/cua-driver-bench/macos-fe5b959.json)) |
| macOS | Aside (`1.26.1111.1046`) | 87 / 90 (`50 / 37`) | 90 / 0 | 37 / 40 | 15.1 s / 43.8 s | 9.0 | $16.49 / $0.080 | [Published](https://huggingface.co/datasets/earakely-scale/CuaDriverBench-AgentEnv) |
| macOS | Cua Driver (`0.47.10`) | 66 / 90 (`43 / 23`) | 90 / 0 | 36 / 40 | 21.3 s / 69.4 s | 14.0 | $42.70 / $0.190 | [Published](https://huggingface.co/datasets/earakely-scale/CuaDriverBench-AgentEnv) |
| Windows | **Computah** (`fe5b959`, zero quirks) | **62 / 90** (`43 / 19`) | 88 / 2 | 24 / 40 | 19.0 s / 52.1 s | 9.0 | $10.38 / $0.041 | Self-run ([receipt](bench/receipts/cua-driver-bench/windows-fe5b959.json)) |
| Windows | Cua Driver (`0.38.0`) | 46 / 90 (`35 / 11`) | 90 / 0 | 11 / 40 | 22.9 s / 70.8 s | 12.0 | $59.16 / $0.345 | [Published](https://huggingface.co/datasets/earakely-scale/CuaDriverBench-AgentEnv) |
| Linux | **Computah** (`5f957ba`, zero quirks) | **61 / 90** (`44 / 17`) | 89 / 1 | 36 / 40 | 12.2 s / 41.0 s | 9.0 | $7.66 / $0.034 | Self-run ([receipt](bench/receipts/cua-driver-bench/linux-5f957ba.json)) |
| Linux | Cua Driver (`0.38.0`) | 47 / 90 (`42 / 5`) | 90 / 0 | 17 / 40 | 31.4 s / 66.5 s | 19.0 | $50.17 / $0.305 | [Published](https://huggingface.co/datasets/earakely-scale/CuaDriverBench-AgentEnv) |

- **Scope:** `claude-sonnet-5-5` only (Opus 5.5 not run yet); unmodified upstream 90-slot schedule (`evals/bench-v2-trials.txt`, `max_turns=45`, `timeout_seconds=360`); `computah` `repl` only (`tools=driver`), scoped per trial to stock `allowed_apps`, with zero custom benchmark skills. Starting in `v0.1.5` (`633a12b`), Computah includes a general built-in per-app UI guidance layer (disable with `--no-app-guidance` or `COMPUTAH_APP_GUIDANCE=0`); both the default (`80 / 90`) and zero-quirks (`74 / 90`) macOS runs are reported side by side above, alongside Aside's published macOS run (which also includes Aside's built-in per-app guidance table).
- **Tested commits:** macOS `633a12bbf430` is the exact `v0.1.5` runtime code before version bump; Linux `5f957ba0a3a2` is `v0.1.4` runtime code before version bump (also ran on Windows `5f957ba0a3a2`: 62 / 90 across 84 graded slots with 3 / 5 zero-quirks GnuCash FG passes); macOS and Windows zero-quirks baselines are on `fe5b9592f12b`. Additional runs (`f5a7ac40ffcc`, `c69d56c56472`) are recorded in [docs/benchmarks.md](docs/benchmarks.md).
- **Current weak spots:** GnuCash (`cdb-g03`) reaches 4 / 5 FG and 1 / 5 BG (1 infra) on macOS with built-in app guidance (0 / 10 without guidance on macOS/Linux; 3 / 5 FG on Windows without guidance). Background real-app tasks on Windows and Linux remain 0 / 15 because system drags, Chromium coordinate clicks, and untargeted Calc input require `foreground()`.

---

## Measured Latency

Every number below is generated from a committed receipt in [`bench/receipts/`](bench/receipts/) by `node bench/claims.mjs --write`, and CI (`.github/workflows/perf.yml`) fails if the table, the receipts, or any other latency number in the docs disagree. Receipts come only from idle dedicated machines (a Revyl M5 Pro Mac, a Boat Linux VM), never from a laptop or a shared CI runner. Each carries the machine, commit, raw samples, and the verdict of a 50 Hz focus-and-pointer witness that watched every sample. MCP numbers are full JSON-RPC round trips. The background click is timed until a fresh accessibility read shows the click's effect, not until the action returns.

<!-- perf:begin (generated by node bench/claims.mjs --write; do not edit) -->
| Operation | Path | Linux p50 / p95 | macOS p50 / p95 | Windows p50 / p95 |
|---|---|---:|---:|---:|
| `displays` | native | 0.09 / 0.14 ms | 0.31 / 0.75 ms | 0.62 / 1.11 ms |
| `apps` (with code identity) | native | 1.93 / 2.35 ms | 0.48 / 0.67 ms | 1.71 / 2.29 ms |
| `windows` (with bounds) | native | 2.79 / 3.55 ms | 0.8 / 1.08 ms | 2.14 / 2.79 ms |
| `observe` (accessibility tree) | native | 6.06 / 7.19 ms | 6.44 / 8.95 ms | 143.21 / 179.88 ms |
| `observe` + window screenshot | native | 7.08 / 8.1 ms | 8.17 / 10.5 ms | 175.51 / 240.83 ms |
| `listDisplays()` | MCP `repl` | 9.7 / 10.63 ms | 6.8 / 7.75 ms | 30.45 / 48.86 ms |
| `readNodes()` | MCP `repl` | 19.67 / 25.73 ms | 15.08 / 18.04 ms | 171.56 / 211.93 ms |
| `screenshot()` | MCP `repl` | 20.35 / 22.53 ms | 16.25 / 20.58 ms | 226.56 / 269.43 ms |
| Background click, verified by a fresh read | MCP `repl` | 64.66 / 69.63 ms | 37.31 / 43.58 ms | 426.99 / 557.14 ms |
| MCP server cold `initialize` | MCP | 177.19 / 189.34 ms | 141.64 / 151.23 ms | 4735.3 / 5012.25 ms |
| Workflow: Calculator `137 * 29 + 42`, verified | MCP `repl` | — | 186.8 / 242.6 ms | — |
| Workflow: TextEdit type + surgical replace, verified | MCP `repl` | — | 1516.8 / 1563.2 ms | — |
| Workflow: refuse 3 sensitive apps | MCP `repl` | — | 55.2 / 63.1 ms | — |

- Linux: [`bench/receipts/linux.json`](bench/receipts/linux.json) — `boat-linux-large` (AMD EPYC, 8 cores, 6.8.0-117-generic), commit `a689d30`, 2026-12-10, target GTK fixture (tests/e2e/linux-gtk-app.py), n=60 per operation (6 interleaved rounds × 10; initialize n=6; workflows n=0), witness `linux-50hz` pass (0 focus steals, 0 pointer moves).
- macOS: [`bench/receipts/macos.json`](bench/receipts/macos.json) — `revyl-m5-pro` (Apple M5 Pro (Virtual), 11 cores, 25.6.0), commit `a689d30`, 2026-12-10, target Calculator, n=60 per operation (6 interleaved rounds × 10; initialize n=6; workflows n=18), witness `darwin-50hz` pass (0 focus steals, 0 pointer moves).
- Windows: [`bench/receipts/windows.json`](bench/receipts/windows.json) — `boat-win11-large` (AMD EPYC, 4 cores, 10.0.26200), commit `cb9c5f9`, 2026-12-11, target WinForms fixture (tests/fixtures/windows, list mode), n=60 per operation (6 interleaved rounds × 10; initialize n=6; workflows n=0), witness `win32-50hz` pass (0 focus steals, 0 pointer moves).
<!-- perf:end -->

<details>
<summary><b>Measure, compare, and publish</b></summary>

```bash
scripts/perf.sh revyl            # macOS: candidate (HEAD) vs main on a Revyl M5 Pro, fails on a regression
scripts/perf.sh boat             # Linux: same on a Boat VM (Xvfb + AT-SPI2)
scripts/perf.sh revyl --publish  # also copy the main-side receipt into bench/receipts/
node bench/claims.mjs --write    # regenerate this table from bench/receipts/
```

</details>

---

## Cross-Platform Support

| Platform | Background Accessibility | Background Input | Occlusion-Proof Capture | Multi-Monitor & Spaces | Foreground Lease |
|---|---|---|---|---|---|
| **macOS 15+** | Batched `AXUIElement` + Chromium AX | AX actions + targeted `CGEvent` | SkyLight / `ScreenCaptureKit` | Mixed-DPI displays + `CGVirtualDisplay` + Space detection | `flock` + `CGEventTap` `Escape` abort *(needs Input Monitoring)* |
| **Windows 10 / 11** | `CUIAutomation8` cache + Chromium warm-up | UIA patterns (`Invoke` / `Toggle` / `Value` / `Scroll` / `TextPattern`) + `PostMessageW` | `PrintWindow(PW_RENDERFULLCONTENT)` | `PerMonitorAwareV2` + `GetDpiForMonitor` | Handle-bound `LockFileEx` + `WH_KEYBOARD_LL` `Escape` abort |
| **Linux (X11 / Xvfb)** | AT-SPI2 (`zbus`) + multi-PID & unresponsive-peer backoff | AT-SPI2 actions + `EditableText` / `Value` / `ScrollTo` | XComposite backing pixmap | XRandR 1.5 + EWMH (`_NET_FRAME_EXTENTS`) | `flock` + XTest + `Escape` abort |

### Background limits

- **App discovery:** `await computer.listApps()` lists running apps, and `await computer.listApps({ installed: true })` also lists installed closed apps on macOS, Linux, and Windows (`running: false`). Use `await computer.getApp(id).open()` (or `open({ paths: [...] })` to open files in the background) to request launch. Listing does not open anything.
- **Multiple documents:** Choose a window from `await app.listWindows()`, then use `const doc = computer.getApp(id, { windowId })`. Reads and actions default to that window for this REPL call. You can override it per call or give a dialog its own handle. Opening and stopping still apply to the app.
- **Windows drag:** Use `foreground()` by default. A system drag can drop into the window under the real cursor, even when the source is covered. Background drag requires both endpoints in the same Win32 control and an explicit control opt-in: `SetPropW(hwnd, L"Computah.LocalDragOnly.v1", (HANDLE)1)`. Only set this on a control that handles the full gesture locally, never activates or captures input, and never starts system drag-and-drop. This is an application promise, not OS isolation. Chromium still requires foreground. Verify the result before retrying.
- **macOS:** Most AX actions, targeted events, window moves, and window-scoped screenshots run in the background without stealing focus or moving the cursor. Hover menus, custom canvas drags, clipboard shortcuts, and apps that ignore background events require `app.foreground()`.
- **Windows:** `observe`, `PrintWindow`, and `SetFrame` are focus- and cursor-silent, while some WinUI 3, UWP, and Chromium UIA providers self-activate on `Invoke` or `SetValue` (see [docs/driver.md](docs/driver.md)).
- **Linux (X11 / Xvfb):** AT-SPI2 actions run in the background; pointer and keyboard input require `foreground()` unless running in a private single-tenant Xvfb container with `COMPUTAH_XVFB_PRIVATE=1`. Wayland sessions are not supported yet: capture and input both refuse. Use an X11 session or Xvfb.

### Verification Status

- **macOS (Apple Silicon + GitHub Actions `macos-latest`)** — Rust `clippy`/`test`, MCP tests, Python SDK tests, plus local regression suites (`primitives`, `workflows`, `multimonitor`, `parallel-stress`) covering mixed-DPI displays, `CGVirtualDisplay`, and cross-agent `flock` contention / `SIGKILL` crash takeover.
- **Linux (Ubuntu 24.04 X11 in CI)** — Verified in CI on `ubuntu-24.04` (Xvfb + Openbox + AT-SPI2 + GTK3 click, multiline typing readback, and 2-process `flock` crash takeover). Wayland sessions are not supported yet: capture and input both refuse. Use an X11 session or Xvfb.
- **Windows (CI `windows-latest`)** — Verified in CI on `windows-latest` (display enumeration, Notepad UIA observe, 2-process `LockFileEx` crash takeover). *(Note: `observe`, `PrintWindow`, and `SetFrame` are focus- and cursor-silent; some WinUI 3 / UWP / Chromium UIA providers self-activate on `Invoke`/`SetValue` — see [docs/driver.md](docs/driver.md).)*
- **Property Tests** — Deterministic property tests in [property_fuzz.rs](crates/computah/tests/property_fuzz.rs) (a 400-step stateful `ComputerEngine` scenario plus about 9,750 randomized pure-function checks covering snapshot pinning, lease fencing, coordinate projection, per-OS chord policy, and secret redaction).

---

## Safety Floor

The fixed block lists (password managers, OS auth prompts, secret fields, blocked shortcuts) are enforced in the Rust driver (`crates/computah/src/policy.rs`). Host-app auto-deny, `--app`/`--deny-app` scoping, and card scrubbing are enforced by the `computah-driver` MCP server only. If you call the driver directly (Python SDK or raw NDJSON), scope apps yourself.

| Protection | Behavior |
|---|---|
| **Host app auto-deny (default)** | `computah-driver` walks its parent process chain at startup (macOS `.app` bundle + CLI aliases, Linux `/proc` + `.desktop`, Windows CIM process tree) and refuses to drive the agent's own host app or launching terminal (e.g., Claude, Codex, Cursor, T3 Code, Antigravity, Terminal, iTerm2, Windows Terminal). Falls back to a per-OS known agent-host list when detached. Opt out explicitly with `--allow-host-app` (`COMPUTAH_ALLOW_HOST_APP=1`). |
| **Always-blocked apps** | Password managers (`1Password`, `Bitwarden`, `Keychain Access`, `Passwords`, `KeePassXC`, `KeePass`, `LastPass`, `Dashlane`, `Proton Pass`, `NordPass`, `Strongbox`, `Keeper`, `RoboForm`, `MacPass`, `Enpass`, `gnome-keyring`, `Seahorse`, `KWalletManager 5/6`), OS auth/lock/elevation prompts (`SecurityAgent`, `AuthorizationHost`, `consent.exe`, `CredentialUIBroker`, `LogonUI`, `LockApp`, `polkit` GNOME/KDE/MATE/`lxpolkit`/`xfce-polkit`/`hyprpolkitagent`), and `computah`/`computah-driver`. Extend with `--deny-app` (unions with `COMPUTAH_DENY_APPS`). |
| **Always-blocked fields** | Password, passcode, PIN, OTP/verification code, CVV, credit card, seed/recovery phrase, and secret/API key inputs (including non-English labels like `Passwort`, `Mot de passe`, `Contraseña` and Cyrillic/Greek homoglyph folding, backed by AX secure-role checks) are redacted as `(secret, hidden)` and refused for input. |
| **Payment card scrubbing** | Opt in with `--scrub-cards` (`COMPUTAH_SCRUB_CARDS=1`) to redact Luhn-valid 12–19 digit card numbers in AX text reads as `[redacted card]` and pause screenshots and `/preview/stream` for 10 minutes once an AX read encounters a card number. *(Raw pixel frames on `/preview/stream` are not OCR'd.)* |
| **Per-OS blocked key chords** | **macOS:** `ctrl+cmd+q`, `shift+cmd+q`, `alt+shift+cmd+q`, `alt+cmd+escape`, `cmd+tab`, `cmd+space`, `ctrl+cmd+power`, `ctrl+alt+delete`, Trash chords (`shift/alt+cmd+backspace/delete`); background clipboard: `cmd+c/x/v` (`ctrl+c` stays allowed). **Windows:** `win+l`, `win+r`, `win+d`, `win+x`, `win+tab`, `win+space`, `alt+tab`, `alt+escape`, `ctrl+shift+escape`, `ctrl+escape`, `ctrl+alt+delete`; background clipboard: `ctrl+c/x/v`. **Linux:** `super+l`, `super+d`, `super+tab`, `super+space`, `alt+tab`, `ctrl+alt+delete`, `ctrl+alt+backspace`, `ctrl+alt+l`; background clipboard: `ctrl+c/x/v`. |
| **Snapshot pinning** | Every ref and screenshot coordinate is pinned to `(lease_id, snapshot_id, generation, window_bounds)`. Actions refuse to run if the window moved or the target element is gone since the agent last looked. Content changes inside the window are not detected. |
| **Execution scope** | The QuickJS VM has no `fs`/`net`/`shell`, **but by default any non-blocked app other than the agent's own host (including other terminals or browsers) is reachable without interactive prompts**. Use `--app <name>` whenever you want a tight per-session allowlist. |

---

## Configuration Reference

<details>
<summary><b>CLI flags & environment variables</b></summary>

**`computah-driver` CLI flags:**
`mcp`, `doctor`/`--doctor`, `eval <code> | -f/--file <path>`, `install <client> [--apply]`, `uninstall <client>`, `--app <name|id>`, `--deny-app <name|id>`, `--all-apps`, `--allow-host-app`, `--scrub-cards`, `--transport stdio|http` (`--stdio`, `--http`), `--port <1..65535>`, `--token-file <path>`, `--helper <path>`, `--helper-ssh <u@host>`, `--remote-bin <path>`, `--json`, `--print-manifest`.

**Native `computah` binary flags:**
`--self-test`, `--serve-socket <path>`, `--no-shared-daemon`, `--disclaim [args...]`, `<method> [--json <obj>]`.

**Environment variables:**
`COMPUTAH_BIN`, `COMPUTAH_ALLOWED_APPS`, `COMPUTAH_DENY_APPS`, `COMPUTAH_ALLOW_HOST_APP`, `COMPUTAH_SCRUB_CARDS`, `COMPUTAH_DISCLAIM`, `COMPUTAH_AGENT_CURSOR` (`1` shows per-agent colored virtual cursors and click ripples on macOS without taking focus), `COMPUTAH_SHARED_DAEMON` (`0` disables macOS shared socket daemon), `COMPUTAH_FOREGROUND_LOCK`, `COMPUTAH_FOREGROUND_WAIT_MS`, `COMPUTAH_JOURNAL_DIR`, `COMPUTAH_IDLE_EXIT_SECS`, `COMPUTAH_XVFB_PRIVATE`, `COMPUTAH_LINUX_SCREEN_READER`.

</details>

---

## Documentation

| Document | Contents |
|---|---|
| [SKILL.md](SKILL.md) | Agent-facing operating guide & `computer` QuickJS API reference |
| [docs/benchmarks.md](docs/benchmarks.md) | CUA Driver Bench v2 (`claude-sonnet-5-5`) per-family tables, receipts, pins, and failure modes |
| [docs/driver.md](docs/driver.md) | Cross-OS architecture, FFI rationale, NDJSON method list (full schemas live in [protocol.rs](crates/computah/src/protocol.rs)), macOS `--disclaim` TCC model, shared daemon, journal, and uninstall |
| [docs/remote-and-spaces.md](docs/remote-and-spaces.md) | Multi-monitor `displayId` placement, virtual displays, and SSH / Tailscale remote driving |
| [sdk/python/README.md](sdk/python/README.md) | Zero-dependency Python SDK usage & API |

---

## Development

```bash
# Rust lint & tests
cargo clippy --all-targets -- -D warnings
cargo test

# MCP typecheck, build & tests
cd mcp && npm run typecheck && npm run build && npm test

# Python SDK tests
cd sdk/python && COMPUTAH_BIN=../../target/release/computah python3 -m unittest discover -v
```

Every change passes the full CI matrix before it reaches a public PR: `scripts/ci-private.sh <ref>` runs all of `ci.yml` for a commit on the maintainers' own Linux, Windows and macOS machines and exits 0 only when every job is green.

## License

MIT — see [LICENSE](LICENSE).
