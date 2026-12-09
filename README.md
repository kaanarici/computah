<div align="center">

# computah

**The native computer use driver. Fast. Cross-platform. Built in Rust.**

[![CI](https://github.com/kaanarici/computah/actions/workflows/ci.yml/badge.svg)](https://github.com/kaanarici/computah/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.89%2B-orange.svg)](Cargo.toml)
[![Node](https://img.shields.io/badge/Node.js-20%2B-green.svg)](mcp/package.json)
[![Platforms](https://img.shields.io/badge/Platforms-macOS%20%7C%20Windows%20%7C%20Linux-lightgrey.svg)](#cross-platform-support)

[Quickstart](#quickstart) · [How It Works](#how-it-works) · [Latency](#measured-latency) · [Platforms](#cross-platform-support) · [Safety](#safety-floor) · [Docs](#documentation)

</div>

---

`computah` lets AI agents read accessibility trees, click, type, scroll, select text, arrange windows across monitors, and capture occlusion-proof screenshots **in the background — without stealing your active window or moving your mouse**.

- **True background control** — Drive native and browser apps via OS accessibility APIs and window-scoped capture while you keep working uninterrupted (`0` focus steals, `0` cursor moves).
- **Built for parallel agents** — Multi-monitor placement (`displayId`), headless virtual displays (`createDisplay`), a shared macOS capture daemon, and crash-proof OS foreground leases (`flock` / `LockFileEx`) with hardware `Escape` abort.
- **Fast, single-binary core** — ~2 MB Rust driver paired with a sandboxed QuickJS MCP `repl` (`~8 ms` native observe, `~14 ms` full MCP round-trip).
- **Fail-closed safety floor** — Password managers, OS auth/elevation prompts, and secret/password fields are always refused; every action is pinned to `(lease, snapshot, window bounds)`.

---

## Quickstart

Requires **Node.js 20+** and **Rust 1.89+**.

### 1. Build

```bash
git clone https://github.com/kaanarici/computah.git && cd computah
cargo build --release
(cd mcp && npm install && npm run build)
```

### 2. Check permissions & displays

```bash
node mcp/dist/host/computer-use-mcp-cli.js doctor
```

On macOS, `doctor` checks Accessibility, Screen Recording, Input Monitoring (optional), active displays, and live app discovery, and prints direct System Settings links for any missing permission.

### 3. Connect to your agent client

Print, apply, or cleanly remove MCP configuration for **Claude Code**, **Claude Desktop**, **Codex**, **Cursor**, **OpenCode**, or **Antigravity**:

```bash
node mcp/dist/host/computer-use-mcp-cli.js install claude
node mcp/dist/host/computer-use-mcp-cli.js install cursor --apply
node mcp/dist/host/computer-use-mcp-cli.js install codex --apply
node mcp/dist/host/computer-use-mcp-cli.js install antigravity --apply
```

> Give your agent [SKILL.md](SKILL.md) as its operating guide. Pass `--app <name>` to scope a session, `--deny-app <name>` to block extra apps, or `--scrub-cards` to redact payment card numbers. Remove any client config later with `uninstall <client>`.

<details>
<summary><b>One-shot CLI, scoping flags, and Node / Python SDKs</b></summary>

**One-shot QuickJS scripts from the terminal (no MCP client required):**

```bash
node mcp/dist/host/computer-use-mcp-cli.js eval 'return await computer.listDisplays();' --json
printf 'return await computer.listApps();\n' | node mcp/dist/host/computer-use-mcp-cli.js eval --json
```

**Session scoping & privacy flags:**

```bash
# Allow only specific apps
node mcp/dist/host/computer-use-mcp-cli.js --app Notes --app Calculator

# Block extra apps and enable Luhn payment-card scrubbing + screenshot pause
node mcp/dist/host/computer-use-mcp-cli.js --deny-app "System Settings" --scrub-cards
```

**Embed directly from Node / TypeScript:**

```ts
import { createComputah } from "computah-driver";

const cu = await createComputah();
const res = await cu.eval(`return await computer.listDisplays();`);
await cu.close();
```

**Embed from Python** (zero external dependencies — see [sdk/python/README.md](sdk/python/README.md)):

```python
from computah import Computah

with Computah() as cu:
    print(cu.displays())
```

</details>

---

## How It Works

```text
  MCP Client / Agent (Claude, Codex, Cursor, custom SDK)
         │  single `repl` tool (stdio or loopback HTTP + Bearer token)
         ▼
  QuickJS Sandbox (256 MB cap · no fs/net/shell · frozen `computer` global)
         │  NDJSON over stdio / shared Unix socket / SSH
         ▼
  Native Rust Driver (`computah`, ~2 MB release binary)
    ├── macOS    AXUIElement (batched) · targeted CGEvent · SkyLight / ScreenCaptureKit · CGVirtualDisplay
    ├── Windows  UI Automation (CUIAutomation8) · UIA patterns + PostMessageW · PrintWindow · LockFileEx
    └── Linux    AT-SPI2 (zbus) · EditableText / Value / ScrollTo · XComposite · XRandR 1.5 · flock
```

Agents script multi-step UI operations in a single tool call instead of burning turns on screenshot-click loops:

```js
const te = computer.getApp("TextEdit");
await te.open();
const { nodes } = await te.readNodes();
const editor = nodes.find((n) => n.role === "text_area");

await te.type(editor, "Alpha beta gamma\nSecond line: beta delta");
await te.selectText(editor, "beta", { prefix: "line: ", suffix: " delta" });
await te.type(editor, "OMEGA"); // automatically switches to keys mode to replace only the selection
```

When an app genuinely needs focus (hovers, custom drags, clipboard shortcuts), agents call `computer.foreground(app)` to acquire a cross-process OS lease (`flock` / `LockFileEx`). Pressing `Escape` immediately aborts control.

---

## Measured Latency

Measured on macOS Apple Silicon (release build) via `node bench/primitives.mjs --n 25` after 2 warmups, with **0 focus steals** and **0 cursor moves** verified by a 50 Hz witness:

| Operation | Native Driver (p50) | Full MCP `repl` (p50) |
|---|---:|---:|
| `displays` (3 monitors) | **0.17 ms** | **5.65 ms** |
| `apps` (with code identity) | **1.39 ms** | — |
| `windows` (with bounds) | **3.16 ms** | — |
| `observe` / `readNodes` (Calculator) | **8.26 ms** *(min 7.17 ms, p95 9.87 ms)* | **14.29 ms** *(min 12.66 ms)* |
| `screenshot` (window-scoped) | **8.92–12.23 ms** *(min 8.13 ms)* | **16.25–16.43 ms** *(min 15.19 ms)* |
| Background `read` + `click` | — | **18.74 ms** *(min 17.59 ms)* |
| MCP server cold `initialize` | — | **108.4 ms** |

<details>
<summary><b>Run the local latency & workflow regression benchmarks</b></summary>

```bash
node bench/primitives.mjs --out bench/results/baseline-primitives.json
node bench/workflows.mjs  --out bench/results/baseline-workflows.json
node bench/compare.mjs bench/results/baseline-primitives.json bench/results/candidate-primitives.json
```

</details>

---

## Cross-Platform Support

| Platform | Background Accessibility | Background Input | Occlusion-Proof Capture | Multi-Monitor & Spaces | Foreground Lease |
|---|---|---|---|---|---|
| **macOS 15+** | Batched `AXUIElement` + Chromium AX | AX actions + targeted `CGEvent` | SkyLight / `ScreenCaptureKit` | Mixed-DPI displays + `CGVirtualDisplay` + Space detection | `flock` + `CGEventTap` `Escape` abort |
| **Windows 10 / 11** | `CUIAutomation8` cache + Chromium warm-up | UIA patterns (`Invoke` / `Toggle` / `Value` / `Scroll` / `TextPattern`) + `PostMessageW` | `PrintWindow(PW_RENDERFULLCONTENT)` | `PerMonitorAwareV2` + `GetDpiForMonitor` | Handle-bound `LockFileEx` + `WH_KEYBOARD_LL` `Escape` abort |
| **Linux (X11 / Xvfb)** | AT-SPI2 (`zbus`) + multi-PID & unresponsive-peer backoff | AT-SPI2 actions + `EditableText` / `Value` / `ScrollTo` | XComposite backing pixmap | XRandR 1.5 + EWMH (`_NET_FRAME_EXTENTS`) | `flock` + XTest + `Escape` abort |

### Verification Status

All checks below are run on real macOS (Apple Silicon), Ubuntu 24.04 X11, and Windows 11 24H2 (QEMU/KVM) environments plus 3-OS GitHub Actions CI:

- **macOS** — Regression suites (`primitives`, `workflows`, `multimonitor`, `jarvis-parallel`) pass across 3 mixed-DPI displays (`2x` Retina + `1x` externals with negative origins) with **0 focus steals and 0 cursor moves**, plus live `CGVirtualDisplay` creation/teardown, cross-agent `flock` contention, and `SIGKILL` crash takeover.
- **Linux (Ubuntu 24.04 X11)** — Verified in CI (Xvfb + Openbox + AT-SPI2 + GTK3 click, multiline typing readback, and 2-process `flock` crash takeover) and on real X11 desktops (Chrome, Electron, LibreOffice, GTK3, Qt5/Qt6). Wayland capture fails closed until PipeWire ScreenCast lands.
- **Windows 11 24H2** — Verified in CI (display enumeration, Notepad UIA observe, 2-process `LockFileEx` crash takeover) and behind fullscreen occluders via `PrintWindow`. *(Note: `observe`, `PrintWindow`, and `SetFrame` are focus- and cursor-silent; some WinUI 3 / UWP / Chromium UIA providers self-activate on `Invoke`/`SetValue` — see [docs/driver.md](docs/driver.md).)*
- **Property Fuzzing** — 8,000+ deterministic stateful `ComputerEngine` fuzz trials in [property_fuzz.rs](crates/computah/tests/property_fuzz.rs) covering snapshot pinning, lease fencing, coordinate projection, and secret redaction.
- **End-to-End Agent Benchmarks** — Full unmodified standalone runs across macOS, Linux, and Windows will be published here once complete.

---

## Safety Floor

| Protection | Behavior |
|---|---|
| **Always-blocked apps** | Password managers (`1Password`, `Bitwarden`, `Keychain Access`, `Passwords`, `KeePassXC`, `LastPass`, `Dashlane`, `Proton Pass`, `gnome-keyring`, etc.), OS auth/lock/elevation prompts (`SecurityAgent`, `AuthorizationHost`, `consent.exe`, `CredentialUIBroker`, `polkit`), and `computah` itself. Extend with `--deny-app` or `COMPUTAH_DENY_APPS`. |
| **Always-blocked fields** | Password, passcode, PIN, OTP/verification code, CVV, credit card, and secret/API key inputs are redacted as `(secret, hidden)` and refused for input. |
| **Payment card scrubbing** | Opt in with `--scrub-cards` (or `COMPUTAH_SCRUB_CARDS=1`) to redact Luhn-valid 12–19 digit card numbers as `[redacted card]` and pause screenshots for 10 minutes. |
| **Blocked key chords** | OS session/lock/switcher chords (`ctrl+cmd+q`, `shift+cmd+q`, `cmd+tab`, `cmd+space`, `ctrl+alt+delete`, `win+l`) are always blocked. Clipboard shortcuts (`cmd+c/x/v` everywhere, plus `ctrl+c/x/v` on Windows/Linux; `ctrl+c` remains allowed on macOS) are blocked in background mode. |
| **Snapshot pinning** | Every ref and screenshot coordinate is pinned to `(lease_id, snapshot_id, generation, window_bounds)` and fails closed if the window moves or changes underneath. |
| **Execution scope** | In standalone MCP mode, actions inside allowed apps that pass the safety floor execute directly without interactive prompts. Use `--app <name>` to restrict an agent to specific apps. |

---

## Documentation

| Document | Contents |
|---|---|
| [SKILL.md](SKILL.md) | Agent-facing operating guide & `computer` QuickJS API reference |
| [docs/driver.md](docs/driver.md) | Cross-OS architecture, NDJSON wire protocol, and macOS `--disclaim` TCC model |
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
cd sdk/python && COMPUTAH_HELPER_BIN=../../target/release/computah python3 -m unittest discover -v
```

## License

MIT — see [LICENSE](LICENSE).
