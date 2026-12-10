<div align="center">

# computah (`computah-driver`)

**The native computer use driver. Fast. Cross-platform. Built in Rust.**

[![CI](https://github.com/kaanarici/computah/actions/workflows/ci.yml/badge.svg)](https://github.com/kaanarici/computah/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.89%2B-orange.svg)](Cargo.toml)
[![Node](https://img.shields.io/badge/Node.js-22.19%2B-green.svg)](mcp/package.json)
[![Platforms](https://img.shields.io/badge/Platforms-macOS%20%7C%20Windows%20%7C%20Linux-lightgrey.svg)](#cross-platform-support)

[Quickstart](#quickstart) · [How It Works](#how-it-works) · [Latency](#measured-latency) · [Platforms](#cross-platform-support) · [Safety](#safety-floor) · [Docs](#documentation)

</div>

---

`computah` (MCP package & CLI: **`computah-driver`**) lets AI agents read accessibility trees, click, type, scroll, select text, arrange windows across monitors, and capture occlusion-proof screenshots **in the background — without stealing your active window or moving your mouse**.

- **True background control** — Drive native and browser apps via OS accessibility APIs and window-scoped capture while you keep working uninterrupted.
- **Built for parallel agents** — Multi-monitor placement (`displayId`), headless macOS virtual displays (`createDisplay`), a shared macOS capture daemon, and crash-proof OS foreground leases (`flock` / `LockFileEx`) with physical `Escape` abort *(requires optional Input Monitoring on macOS)*.
- **Fast, single-binary core** — ~2 MB Rust driver (`computah`) paired with a sandboxed QuickJS MCP `repl` (`computah-driver`, ~8 ms native observe on Apple Silicon).
- **Fail-closed safety floor** — Password managers, OS auth/elevation prompts, secret/password fields, per-OS lock/switcher chords, and the agent's own host app are refused; every action is pinned to `(lease, snapshot, window bounds)`.

---

## Quickstart

Requires **Node.js 22.19+** and **Rust 1.89+** (or download a prebuilt native `computah` archive from [GitHub Releases](https://github.com/kaanarici/computah/releases); macOS release binaries are currently unsigned/un-notarized).

### 1. Build

```bash
git clone https://github.com/kaanarici/computah.git && cd computah
cargo build --release
(cd mcp && npm install && npm run build)
```

*(Optional: link the `computah-driver` CLI locally with `cd mcp && npm link`. The npm bin is named `computah-driver` so it never shadows the native `computah` binary.)*

### 2. Check permissions & displays

```bash
node mcp/dist/host/computer-use-mcp-cli.js doctor
```

On macOS, `doctor` checks Accessibility, Screen Recording, Input Monitoring (optional, needed for hardware `Escape` abort), active displays, and live app discovery, and prints direct System Settings links for any missing permission.

### 3. Connect to your agent client

Print, apply, or cleanly remove `computah-driver` MCP configuration for **Claude Code**, **Claude Desktop**, **Codex**, **Cursor**, **OpenCode**, or **Antigravity**:

```bash
node mcp/dist/host/computer-use-mcp-cli.js install claude
node mcp/dist/host/computer-use-mcp-cli.js install cursor --apply
node mcp/dist/host/computer-use-mcp-cli.js install codex --apply
node mcp/dist/host/computer-use-mcp-cli.js install antigravity --apply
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

**Embed directly from Node / TypeScript** *(from a local checkout; `import { createComputah } from "computah-driver"` once published on npm)*:

```mjs
import { createComputah } from "./mcp/dist/index.js";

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

When an app genuinely needs focus (hovers, custom drags, clipboard shortcuts), agents call `app.foreground()` to acquire a cross-process OS lease (`flock` / `LockFileEx`). Pressing `Escape` immediately aborts control *(requires optional Input Monitoring on macOS)*.

---

## Measured Latency

Measured on macOS Apple Silicon (release build) via `node bench/primitives.mjs --n 25 --strict-cursor` after 2 warmups, with a 50 Hz witness verifying zero focus steals and zero cursor moves (real-world latency varies with system load):

| Operation | Native Driver (p50) | Full MCP `repl` (p50) |
|---|---:|---:|
| `displays` | **~0.2 ms** | **~6–8 ms** |
| `apps` (with code identity) | **~1.4–3.8 ms** | — |
| `windows` (with bounds) | **~3.2–4.4 ms** | — |
| `observe` / `readNodes` (Calculator) | **~8.3 ms** | **~14–19 ms** |
| `screenshot` (window-scoped) | **~9–17 ms** | **~16–24 ms** |
| Background `read` + `click` | — | **~19 ms** |
| MCP server cold `initialize` | — | **~108–136 ms** |

<details>
<summary><b>Run the local latency & workflow regression benchmarks</b></summary>

```bash
node bench/primitives.mjs --strict-cursor --out bench/results/baseline-primitives.json
node bench/workflows.mjs  --out bench/results/baseline-workflows.json
node bench/compare.mjs bench/results/baseline-primitives.json bench/results/candidate-primitives.json
```

</details>

---

## Cross-Platform Support

| Platform | Background Accessibility | Background Input | Occlusion-Proof Capture | Multi-Monitor & Spaces | Foreground Lease |
|---|---|---|---|---|---|
| **macOS 15+** | Batched `AXUIElement` + Chromium AX | AX actions + targeted `CGEvent` | SkyLight / `ScreenCaptureKit` | Mixed-DPI displays + `CGVirtualDisplay` + Space detection | `flock` + `CGEventTap` `Escape` abort *(needs Input Monitoring)* |
| **Windows 10 / 11** | `CUIAutomation8` cache + Chromium warm-up | UIA patterns (`Invoke` / `Toggle` / `Value` / `Scroll` / `TextPattern`) + `PostMessageW` | `PrintWindow(PW_RENDERFULLCONTENT)` | `PerMonitorAwareV2` + `GetDpiForMonitor` | Handle-bound `LockFileEx` + `WH_KEYBOARD_LL` `Escape` abort |
| **Linux (X11 / Xvfb)** | AT-SPI2 (`zbus`) + multi-PID & unresponsive-peer backoff | AT-SPI2 actions + `EditableText` / `Value` / `ScrollTo` | XComposite backing pixmap | XRandR 1.5 + EWMH (`_NET_FRAME_EXTENTS`) | `flock` + XTest + `Escape` abort |

### Verification Status

- **macOS (Apple Silicon + GitHub Actions `macos-latest`)** — Rust `clippy`/`test`, MCP tests, Python SDK tests, plus local regression suites (`primitives`, `workflows`, `multimonitor`, `parallel-stress`) covering mixed-DPI displays, `CGVirtualDisplay`, and cross-agent `flock` contention / `SIGKILL` crash takeover.
- **Linux (Ubuntu 24.04 X11 in CI)** — Verified in CI on `ubuntu-24.04` (Xvfb + Openbox + AT-SPI2 + GTK3 click, multiline typing readback, and 2-process `flock` crash takeover). Wayland capture fails closed until PipeWire ScreenCast lands.
- **Windows (CI `windows-latest` Server + QEMU/KVM Win 11 24H2)** — Verified in CI on `windows-latest` (display enumeration, Notepad UIA observe, 2-process `LockFileEx` crash takeover) and additionally tested on Windows 11 24H2 in QEMU/KVM. *(Note: `observe`, `PrintWindow`, and `SetFrame` are focus- and cursor-silent; some WinUI 3 / UWP / Chromium UIA providers self-activate on `Invoke`/`SetValue` — see [docs/driver.md](docs/driver.md).)*
- **Property Tests** — Deterministic property tests in [property_fuzz.rs](crates/computah/tests/property_fuzz.rs) (a 400-step stateful `ComputerEngine` scenario plus 11,000+ randomized pure-function checks covering snapshot pinning, lease fencing, coordinate projection, per-OS chord policy, and secret redaction).

---

## Safety Floor

All safety-floor checks are enforced authoritatively in the native Rust driver (`crates/computah/src/policy.rs`) plus MCP session scoping:

| Protection | Behavior |
|---|---|
| **Host app auto-deny (default)** | `computah-driver` walks its parent process chain at startup (macOS `.app` bundle + CLI aliases, Linux `/proc` + `.desktop`, Windows CIM process tree) and refuses to drive the agent's own host app or launching terminal (e.g., Claude, Codex, Cursor, T3 Code, Antigravity, Terminal, iTerm2, Windows Terminal). Falls back to a per-OS known agent-host list when detached. Opt out explicitly with `--allow-host-app` (`COMPUTAH_ALLOW_HOST_APP=1`). |
| **Always-blocked apps** | Password managers (`1Password`, `Bitwarden`, `Keychain Access`, `Passwords`, `KeePassXC`, `KeePass`, `LastPass`, `Dashlane`, `Proton Pass`, `NordPass`, `Strongbox`, `Keeper`, `RoboForm`, `MacPass`, `Enpass`, `gnome-keyring`, `Seahorse`, `KWalletManager 5/6`), OS auth/lock/elevation prompts (`SecurityAgent`, `AuthorizationHost`, `consent.exe`, `CredentialUIBroker`, `LogonUI`, `LockApp`, `polkit` GNOME/KDE/MATE/`lxpolkit`/`xfce-polkit`/`hyprpolkitagent`), and `computah`/`computah-driver`. Extend with `--deny-app` (unions with `COMPUTAH_DENY_APPS`). |
| **Always-blocked fields** | Password, passcode, PIN, OTP/verification code, CVV, credit card, seed/recovery phrase, and secret/API key inputs (including non-English labels like `Passwort`, `Mot de passe`, `Contraseña` and Cyrillic/Greek homoglyph folding, backed by AX secure-role checks) are redacted as `(secret, hidden)` and refused for input. |
| **Payment card scrubbing** | Opt in with `--scrub-cards` (`COMPUTAH_SCRUB_CARDS=1`) to redact Luhn-valid 12–19 digit card numbers in AX text reads as `[redacted card]` and pause screenshots and `/preview/stream` for 10 minutes once an AX read encounters a card number. *(Raw pixel frames on `/preview/stream` are not OCR'd.)* |
| **Per-OS blocked key chords** | **macOS:** `ctrl+cmd+q`, `shift+cmd+q`, `alt+shift+cmd+q`, `alt+cmd+escape`, `cmd+tab`, `cmd+space`, `ctrl+cmd+power`, `ctrl+alt+delete`, Trash chords (`shift/alt+cmd+backspace/delete`); background clipboard: `cmd+c/x/v` (`ctrl+c` stays allowed). **Windows:** `win+l`, `win+r`, `win+d`, `win+x`, `win+tab`, `win+space`, `alt+tab`, `alt+escape`, `ctrl+shift+escape`, `ctrl+escape`, `ctrl+alt+delete`; background clipboard: `ctrl+c/x/v`. **Linux:** `super+l`, `super+d`, `super+tab`, `super+space`, `alt+tab`, `ctrl+alt+delete`, `ctrl+alt+backspace`, `ctrl+alt+l`; background clipboard: `ctrl+c/x/v`. |
| **Snapshot pinning** | Every ref and screenshot coordinate is pinned to `(lease_id, snapshot_id, generation, window_bounds)` and fails closed if the window moves or changes underneath. |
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
| [docs/driver.md](docs/driver.md) | Cross-OS architecture, FFI rationale, NDJSON wire protocol, and macOS `--disclaim` TCC model |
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

## License

MIT — see [LICENSE](LICENSE).
