# computah

**The native computer use driver. Fast. Cross-platform. Built in Rust.**

Agents read accessibility trees, click/type/scroll/select text, move windows across multiple monitors, and capture occlusion-proof screenshots **in the background without stealing your active window or moving your mouse**. When an app genuinely needs focus (hovers, custom drags, clipboard shortcuts), agents acquire a crash-proof OS foreground lease (`flock` / `LockFileEx`) with hardware `Escape` abort.

## Quickstart (Install from Repo)

Requires **Node.js 20+** and **Rust 1.89+** (prebuilt release binaries are configured in `.github/workflows/release.yml`).

```bash
git clone https://github.com/kaanarici/computah.git && cd computah
cargo build --release
(cd mcp && npm install && npm run build)
```

### Verify permissions & displays

```bash
node mcp/dist/host/computer-use-mcp-cli.js doctor
```

On macOS, `doctor` checks Accessibility, Screen Recording, Input Monitoring (optional), displays, and live app discovery, and prints direct System Settings deep links for any missing permission.

### Connect your agent client

Print, apply, or cleanly remove client config with `install` / `uninstall`:

```bash
# Claude Code, Claude Desktop, Codex, Cursor, OpenCode, or Antigravity
node mcp/dist/host/computer-use-mcp-cli.js install claude
node mcp/dist/host/computer-use-mcp-cli.js install codex --apply
node mcp/dist/host/computer-use-mcp-cli.js install cursor --apply
node mcp/dist/host/computer-use-mcp-cli.js install antigravity --apply
node mcp/dist/host/computer-use-mcp-cli.js uninstall cursor
```

Run a one-shot script from the terminal without MCP setup:

```bash
node mcp/dist/host/computer-use-mcp-cli.js eval 'return await computer.listDisplays();' --json
```

Embed directly from **Node/TypeScript** (`import { createComputah } from "computah-driver"`) or **Python** (zero-dependency client in [sdk/python](sdk/python/README.md)).

Scope a session to specific apps with repeatable `--app`, block additional apps with `--deny-app` (or `COMPUTAH_DENY_APPS`), or enable optional payment-card screenshot scrubbing with `--scrub-cards` (`COMPUTAH_SCRUB_CARDS=1`):

```bash
node mcp/dist/host/computer-use-mcp-cli.js --app Notes --app Calculator
node mcp/dist/host/computer-use-mcp-cli.js --deny-app "System Settings" --scrub-cards
```

Give your agent [SKILL.md](SKILL.md) as its operating guide. For multi-monitor `displayId` placement, remote SSH/Tailscale driving, and isolated desktops, see [docs/remote-and-spaces.md](docs/remote-and-spaces.md).

## How It Works

The MCP server exposes a single `repl` tool backed by an isolated **QuickJS** VM (256 MB memory cap, no `require`/`process`/`fetch`/filesystem/shell) whose only API is the frozen `computer` global:

```js
const te = computer.getApp("TextEdit");
await te.open();
const { nodes } = await te.readNodes();
const editor = nodes.find((n) => n.role === "text_area");
await te.type(editor, "Alpha beta gamma\nSecond line: beta delta");
await te.selectText(editor, "beta", { prefix: "line: ", suffix: " delta" });
await te.type(editor, "OMEGA"); // automatically uses keys mode to replace only the selection
```

See [SKILL.md](SKILL.md) for the agent-facing quick reference and [docs/driver.md](docs/driver.md) for the full cross-OS architecture, wire protocol, and macOS `--disclaim` TCC model.

## Measured Latency (macOS Apple Silicon, Release Build)

Measured via `node bench/primitives.mjs --n 25` (after 2 warmups, 0 focus steals, 0 cursor moves across 50 Hz witness):

| Operation | Native Driver (p50) | Full MCP `repl` (p50) |
|---|---:|---:|
| `displays` (3 monitors) | 0.17 ms | 5.65 ms |
| `apps` (with code identity) | 1.39 ms | — |
| `windows` (with bounds) | 3.16 ms | — |
| `observe` / `readNodes` (Calculator) | 8.26 ms (p95 9.87 ms, min 7.17 ms) | 14.29 ms (min 12.66 ms) |
| `screenshot` (window-scoped) | 8.92–12.23 ms (min 8.13 ms) | 16.25–16.43 ms (min 15.19 ms) |
| Background `read` + `click` | — | 18.74 ms (min 17.59 ms) |
| MCP server cold `initialize` | — | 108.4 ms |

Run the regression benchmark suite locally:

```bash
node bench/primitives.mjs --out bench/results/baseline-primitives.json
node bench/workflows.mjs  --out bench/results/baseline-workflows.json
node bench/compare.mjs bench/results/baseline-primitives.json bench/results/candidate-primitives.json
```

## Cross-Platform Support

| OS | Background Accessibility | Background Input | Occlusion-Proof Capture | Multi-Monitor & DPI | Cross-Agent Foreground Lease |
|---|---|---|---|---|---|
| **macOS 15+** | AXUIElement (batched + Chromium AX) | AX actions + targeted `CGEvent` | SkyLight / `ScreenCaptureKit` | Active displays + `Size->Pos` commit settle + Space detection | `flock` + `CGEventTap` Escape abort |
| **Windows 10 1903+ / 11** | UI Automation (`CUIAutomation8` cache + Chromium warm-up) | UIA patterns (`Invoke`/`Toggle`/`Value`/`Scroll`/`TextPattern`) + `PostMessageW` | `PrintWindow(PW_RENDERFULLCONTENT)` | `PerMonitorAwareV2` + `GetDpiForMonitor` | Handle-bound `LockFileEx` + `WH_KEYBOARD_LL` Escape abort |
| **Linux (X11 / Xvfb)** | AT-SPI2 over `zbus` (multi-PID + unresponsive-peer backoff) | AT-SPI2 actions + `EditableText` (`SelectText` / surgical replace) + `Value` / `ScrollTo` | XComposite backing pixmap | XRandR 1.5 monitors + EWMH (`_NET_FRAME_EXTENTS`) | `flock` + XTest + Escape abort |

### Verification Status

All tests below were run by the authors on real macOS (Apple Silicon), Ubuntu 24.04 X11, and Windows 11 24H2 (QEMU/KVM) environments:

- **macOS:** Regression suites (`bench/primitives.mjs`, `bench/workflows.mjs`, `bench/multimonitor.mjs`, `bench/jarvis-parallel.mjs`) pass across 3 mixed-DPI monitors (`2x` Retina + `1x` externals with negative origins) with **0 focus steals and 0 cursor moves** on a 50 Hz AppKit/CoreGraphics witness, plus cross-agent `flock` contention and `SIGKILL` crash takeover.
- **Linux (Ubuntu 24.04 X11):** Verified in GitHub Actions CI (Xvfb + Openbox + AT-SPI2 + GTK3 click, multiline typing readback, and 2-process `flock` crash takeover) and on real X11 desktops (Chrome, Electron, LibreOffice, GTK3, Qt5/Qt6). True background zero-focus/zero-cursor isolation uses semantic AT-SPI2 actions; Xvfb headless virtual displays also allow XTest fallback, and Wayland capture fails closed until PipeWire ScreenCast lands.
- **Windows 11 24H2:** Verified in GitHub Actions CI (display enumeration, Notepad UIA observe, and 2-process `LockFileEx` crash takeover) and on Windows 11 24H2 VMs behind fullscreen occluders (`PrintWindow(PW_RENDERFULLCONTENT)`). *(Note: `observe`, `PrintWindow`, and `SetFrame` are focus- and cursor-silent, while some WinUI 3/UWP/Chromium UIA providers self-activate on `Invoke`/`SetValue` — see [docs/driver.md](docs/driver.md).)*
- **Correctness & Fuzzing:** 8,000+ deterministic property and stateful `ComputerEngine` fuzz trials in [property_fuzz.rs](crates/computah/tests/property_fuzz.rs) covering snapshot pinning, lease fencing, coordinate projection, and secret redaction.
- **Benchmarks:** Full end-to-end LLM benchmark results will be published here once complete, unmodified standalone runs across all three OSes finish.

## Safety Floor & Threat Model

- **Always blocked apps**: Password managers (`1Password`, `Bitwarden`, `Keychain Access`, `Passwords`, `KeePassXC`, `LastPass`, `Dashlane`, `Proton Pass`, `gnome-keyring`, etc.), OS authentication/lock/elevation prompts (`SecurityAgent`, `AuthorizationHost`, `consent.exe`, `CredentialUIBroker`, `polkit`, etc.), and `computah` itself. Add extra app blocks with repeatable `--deny-app <name|id>` or `COMPUTAH_DENY_APPS`.
- **Always blocked fields**: Password, passcode, PIN, OTP/verification code, CVV, credit card, and secret/API key inputs are redacted (`(secret, hidden)`) and refused for input.
- **Optional payment card scrubbing**: Pass `--scrub-cards` (or `COMPUTAH_SCRUB_CARDS=1`) to redact Luhn-valid 12–19 digit card numbers (`[redacted card]`) and pause screenshots for 10 minutes when a card number appears in text.
- **Blocked key chords**: OS session/lock/switcher shortcuts (`ctrl+cmd+q`, `shift+cmd+q`, `cmd+tab`, `cmd+space`, `ctrl+alt+delete`, `win+l`, etc.) are always blocked. Clipboard shortcuts (`cmd+c`/`cmd+x`/`cmd+v` on all platforms, plus `ctrl+c`/`ctrl+x`/`ctrl+v` on Windows and Linux; `ctrl+c` stays allowed on macOS) are blocked in background mode so your clipboard is never disturbed.
- **Snapshot pinning**: Every element ref and screenshot coordinate is pinned to `(lease_id, snapshot_id, generation, window_bounds)` and fails closed if the window moves or changes underneath.
- **Direct execution in scope**: In standalone MCP mode, actions inside allowed apps that pass the safety floor execute directly without interactive confirmation prompts. Use `--app <name>` to restrict sessions to only the apps you want an agent to touch.

## Development & Tests

```bash
# Rust checks & tests
cargo clippy --all-targets -- -D warnings
cargo test

# MCP checks, build & tests
cd mcp
npm run typecheck
npm run build
npm test
```

## License

MIT — see [LICENSE](LICENSE).
