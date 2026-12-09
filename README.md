# lumen-computer

A native, background-first OS computer-use driver (Rust) and standalone MCP server (`repl` over QuickJS) for macOS, Windows, and Linux.

Designed so agents can inspect and operate desktop apps **without stealing your cursor, keyboard focus, or clipboard** — and coordinate cleanly when multiple agents run concurrently on the same machine.

## Architecture

- **Native Rust helper (`crates/lumen-computer`)** communicating over length-bounded NDJSON stdio:
  - **Background-first input & perception**
    - **macOS (15+):** Batched Accessibility (AX) tree reads with structural diffing, `CGEventPostToPid` background routing, `NSEventTypeMouseEntered` hover priming, `AXSelectedChildren` / `AXPress` / `AXSetValue` semantic actions, `AXSelectedTextRange` surgical text selection (`selectText`), and SkyLight / ScreenCaptureKit occlusion-proof per-window capture.
    - **Windows (10 1903+ / 11):** UI Automation (UIA) semantic actions + persistent COM cache, HWND capture, and Win32 input routing.
    - **Linux:** AT-SPI2 semantics + X11/Xvfb XComposite capture and XTest input, with Wayland portal capability probing.
  - **Zero-clipboard background mode:** Background actions never touch the user's shared system clipboard.
  - **Explicit foreground control with hardware Escape abort:** When an app genuinely requires foreground focus, `enter_foreground()` engages a hardware Escape monitor (macOS Quartz HID tap, Windows `WH_KEYBOARD_LL`, Linux XInput2 raw key monitor) that immediately trips in-flight revocation fences and restores cursor/focus.
  - **Crash-proof cross-agent foreground lease:** Independent agent processes run background automation concurrently with zero contention, while explicit `enter_foreground()` acquires an OS-level advisory file lock (`flock` on Unix, handle-bound `LockFileEx` on Windows). If a holder crashes or receives `SIGKILL`, the kernel releases the lease immediately.
  - **Multi-monitor primitives:** `listDisplays()` exposes every active display's bounds, usable visible bounds (excluding menu bar / Dock / taskbar), scale factor, and primary flag; `setFrame()` moves and resizes windows across displays.
  - **Built-in safety floor:** Credential managers, system security prompts, password fields (`AXSecureTextField` / UIA password controls), macOS Secure Input, and locked sessions are refused fail-closed in the driver.

- **Standalone MCP server (`mcp/`)**:
  - Exposes a single QuickJS-sandboxed `repl` tool with the `computer` API (`listDisplays`, `listApps`, `getApp`, `read`, `readNodes`, `find`, `screenshot`, `click`, `type`, `press`, `scroll`, `drag`, `selectText`, `setFrame`, `foreground`, `batch`, `wait`, `stop`).
  - Supports `--transport stdio` (default) and `--transport http`, plus `--app <name-or-bundle-id>` allowlist scoping.

## Quickstart

### Requirements

- **Rust** 1.89+ (edition 2024)
- **Node.js** 24+
- **macOS:** Grant Accessibility + Screen Recording (and Input Monitoring for foreground HID Escape lock) to your terminal / host app.

### 1. Build the native driver

```bash
cargo build --release
```

This produces `target/release/lumen-computer` (or `target/release/lumen-computer.exe` on Windows), which the MCP server discovers automatically.

### 2. Install MCP dependencies

```bash
cd mcp && npm install
```

### 3. Run the MCP server

```bash
# Restrict to specific apps (recommended):
node mcp/src/host/computer-use-mcp-cli.ts --app "Google Chrome" --app "Notes"

# Or allow all non-blocked apps:
node mcp/src/host/computer-use-mcp-cli.ts
```

> **Security note (headless CLI mode):** When run via `computer-use-mcp-cli.ts` without an interactive desktop host, apps matching your `--app` / `LUMEN_ALLOWED_APPS` allowlist (or all non-blocked apps if omitted) are pre-authorized. The server prints the active scope to `stderr` at startup. System credential / security apps, password inputs, and locked sessions remain blocked by the driver's safety floor.

### MCP client configuration (Claude Code / Codex / Cursor / T3 Code)

```json
{
  "mcpServers": {
    "lumen-computer": {
      "command": "node",
      "args": [
        "/path/to/lumen-computer/mcp/src/host/computer-use-mcp-cli.ts",
        "--app",
        "Google Chrome"
      ]
    }
  }
}
```

## Verification

```bash
# Rust unit + integration tests & strict lints
cargo test
cargo clippy --all-targets -- -D warnings

# MCP typecheck & tests
cd mcp && npm run typecheck && npm test
```

## License

MIT — see [LICENSE](LICENSE).
