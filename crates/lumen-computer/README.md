# `lumen-computer`

Cross-platform native desktop accessibility, occluded window capture, and background focus-preserving input driver for AI agents (macOS, Linux X11/AT-SPI, and Windows 11 UIA).

`lumen-computer` runs as a local JSON-RPC 2.0 helper process over newline-delimited stdio and pairs with the MCP + sandboxed QuickJS `repl` server (`service/src/host/computer-use-mcp.ts`) and supervisor (`service/src/features/computer-use/`).

## Design Goals

- **Background-first automation**: Operate leased desktop apps without stealing keyboard focus, raising windows, moving the physical mouse cursor, or disturbing the user's clipboard. Foreground activation is explicit and temporary (`foreground` / `end_foreground`).
- **Structured accessibility before pixels**: Read semantic accessibility trees (`AXUIElement` on macOS, AT-SPI2 on Linux, UI Automation on Windows) with compact structural diffing, calibrated window-local screenshots, and live post-action readback (`Confirmed`, `SuspectedNoop`, `Unverifiable`, `Partial`, `Refused`).
- **Fail-closed safety floor**:
  - Refuses password, one-time-code, and payment fields before delivering input.
  - Blocks sensitive OS authentication and credential manager surfaces.
  - Enforces per-app leases and an in-flight revocation fence so `stop` or human takeover aborts immediately without releasing stuck buttons or leaving focus stolen.
  - Mutation-scoped macOS focus-guard event tap with zero idle polling threads.
- **Split control/data transport**: Control RPCs (`health`, `stop`, `end_foreground`) run independently of long-running data-lane RPCs (`read`, `act`, `screenshot`), allowing immediate cancellation even when a target app's accessibility server stalls.

## Architecture

```text
crates/lumen-computer/src/
  lib.rs, main.rs       CLI entry point & JSON-RPC stdio server
  protocol.rs           Wire types, action requests, surfaces, rects
  policy.rs             Safety floor, sensitive-field & menu-role classifiers
  lease.rs              Per-app leases, foreground leases, revocation tokens
  tree.rs, diff.rs      Accessibility tree snapshots & structural diffing
  receipt.rs            Typed ActionEffect & ReadbackEvidence receipts
  driver.rs             PlatformDriver trait & cross-OS contracts
  engine/               Lease validation, action orchestration, state store
  platform/
    planner.rs          Pure geometry, drag/easing, event-tap & overlay logic
    macos/              AXUIElement, SkyLight/SCK capture, CGEventPostToPid,
                        mutation-scoped focus guard, pasteboard restoration
    linux/              X11 + AT-SPI2 accessibility, capture, and input
    windows/            UI Automation, GDI/DXGI capture, clipboard, Win32 input
```

## Building & Testing

```bash
# Run unit and contract tests (skipping live macOS desktop tests)
cargo test -p lumen-computer --lib --tests -- --skip live_macos

# Lint macOS and Windows targets
cargo clippy -p lumen-computer --all-targets -- -D warnings
cargo clippy -p lumen-computer --target x86_64-pc-windows-msvc --all-targets -- -D warnings

# Build release binary
cargo build -p lumen-computer --release
```

### MCP Server & Code-Mode Suite

```bash
# Type-check and test the TypeScript supervisor, MCP server, and QuickJS repl helpers
cd service
npx tsc --noEmit
node --test src/host/computer-use-mcp.test.ts \
  src/runtime/code-mode-helpers.test.ts \
  src/features/computer-use/*.test.ts
```

## Platform Notes

- **macOS**: Requires Accessibility and Screen Recording permissions (plus Input Monitoring for the mutation-scoped background focus guard). Background mutations use `CGEventPostToPid` + `AXUIElement` and preserve user focus and window Z-order. Foreground mode yields immediately on human mouse/keyboard input.
- **Linux**: Targets X11 + AT-SPI2 sessions.
- **Windows**: Targets Windows 11 UI Automation + Win32.
