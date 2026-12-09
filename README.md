# lumen-computer

Fast, background-first native OS computer-use driver and MCP server for **macOS**, **Windows**, and **Linux**.

Agents read accessibility trees, click/type/scroll/select text, move windows across multiple monitors, and capture occlusion-proof screenshots **in the background without stealing your active window or moving your mouse**. When an app genuinely needs focus (hovers, custom drags, clipboard shortcuts), agents acquire a crash-proof OS foreground lease (`flock` / `LockFileEx`) with hardware `Escape` abort.

## Quickstart

### 1. Build native driver + MCP server

Requires **Node.js 24+** and **Rust 1.89+** (prebuilt release binaries are built by `.github/workflows/release.yml`).

```bash
cargo build --release
cd mcp && npm install && npm run build
```

### 2. Verify permissions & displays

```bash
node mcp/dist/host/computer-use-mcp-cli.js doctor
```

On macOS, `doctor` checks Accessibility, Screen Recording, Input Monitoring (optional), displays, and live app discovery, and prints direct System Settings deep links for any missing permission.

### 3. Connect your agent client

Print or apply client config with `install`:

```bash
# Claude Code (one-liner)
node mcp/dist/host/computer-use-mcp-cli.js install claude

# Codex (~/.codex/config.toml), Cursor (~/.cursor/mcp.json), or OpenCode
node mcp/dist/host/computer-use-mcp-cli.js install codex
node mcp/dist/host/computer-use-mcp-cli.js install cursor --apply
node mcp/dist/host/computer-use-mcp-cli.js install opencode --apply
```

Scope a session to specific apps with repeatable `--app`:

```bash
node mcp/dist/host/computer-use-mcp-cli.js --app Notes --app Calculator
```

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

Measured via `node bench/primitives.mjs` (n = 10 after 2 warmups, 0 focus steals, 0 cursor moves):

| Operation | Native Driver (p50) | Full MCP `repl` (p50) |
|---|---:|---:|
| `displays` (3 monitors) | 0.18 ms | 22.6 ms |
| `apps` (with code identity) | 1.55 ms | — |
| `windows` (with bounds) | 8.67 ms | — |
| `observe` / `readNodes` (Calculator) | 16.7 ms | 49.2 ms |
| `screenshot` (window-scoped) | 31.7 ms | 56.9 ms |
| Background `read` + `click` | — | 54.8 ms |
| MCP server cold `initialize` | — | 130.1 ms |

Run the regression benchmark suite locally:

```bash
node bench/primitives.mjs --out bench/results/baseline-primitives.json
node bench/workflows.mjs  --out bench/results/baseline-workflows.json
node bench/compare.mjs bench/results/baseline-primitives.json bench/results/candidate-primitives.json
```

## Cross-Platform Support

| OS | Background AX | Background Input | Occlusion-Proof Capture | Multi-Monitor & DPI | Cross-Agent Foreground Lease |
|---|---|---|---|---|---|
| **macOS 15+** | AXUIElement (batched + Chromium AX) | AX actions + targeted `CGEvent` | SkyLight / `ScreenCaptureKit` | Active displays + `Size->Pos` commit settle | `flock` + `CGEventTap` Escape abort |
| **Windows 10 1903+ / 11** | UI Automation (`CUIAutomation8` cache) | UIA patterns (`Invoke`/`Toggle`/`Value`/`Scroll`/`TextPattern`) + legacy `PostMessageW` | `PrintWindow(PW_RENDERFULLCONTENT)` | `PerMonitorAwareV2` + `GetDpiForMonitor` | Handle-bound `LockFileEx` + `WH_KEYBOARD_LL` Escape abort |
| **Linux (X11 / Xvfb)** | AT-SPI2 over `zbus` | AT-SPI2 actions + `EditableText` + `ScrollTo` | XComposite backing pixmap | XRandR 1.5 monitors + EWMH | `flock` + XTest + Escape abort |

## Safety Floor & Threat Model

- **Always blocked apps**: Password managers (`1Password`, `Bitwarden`, `Keychain Access`, `Passwords`, `KeePassXC`, `LastPass`, `Dashlane`, `Proton Pass`, etc.) and OS security settings (`System Settings`, `SecurityAgent`, `AuthorizationHost`, etc.).
- **Always blocked fields**: Password, passcode, PIN, OTP/verification code, CVV, credit card, and secret/API key inputs are redacted (`(secret, hidden)`) and refused for input.
- **Payment card scrubbing**: Luhn-valid 12–19 digit payment card numbers observed in text are redacted (`[redacted card]`) and pause screenshots for 10 minutes.
- **Blocked key chords**: Destructive OS/session shortcuts (`cmd+q`, `cmd+tab`, `cmd+space`, `alt+f4`, `ctrl+alt+delete`, etc.) are always blocked. Clipboard shortcuts (`cmd+c`/`cmd+x`/`cmd+v`) are blocked in background mode so your clipboard is never disturbed.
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
