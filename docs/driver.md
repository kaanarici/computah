# Driver Architecture

`computah` splits cleanly into two layers:

1. **Native OS driver (`crates/computah`, Rust, ~1.9 MB release binary)**: talks directly to OS accessibility, window management, capture, and input APIs over a bounded line-delimited NDJSON protocol on stdio.
2. **MCP server & QuickJS REPL (`mcp/`, TypeScript/Node 24+)**: exposes a single `repl` tool backed by a frozen `computer` global inside an isolated QuickJS VM (256 MB memory cap, no `require`/`process`/`fetch`/filesystem/shell).

## Platform Backends

| Capability | macOS (15+) | Windows (10 1903+ / 11) | Linux (X11 / Xvfb) |
|---|---|---|---|
| Background AX tree | AXUIElement (batched attrs + persistent IDs + Chromium AX activation) | UI Automation (`CUIAutomation8` + `IUIAutomationCacheRequest` + auto-reconnect + Chromium lazy-UIA warm-up) | AT-SPI2 over `zbus` |
| Background actions | `AXPress`, `AXSetValue`, `AXSelectedTextRange`, targeted `CGEvent` click/scroll/keys | UIA `Invoke`, `Toggle`, `Value`, `Scroll`, `SelectionItem`, `TextPattern` (`select_text`), legacy `PostMessageW` (occluded & cursor-silent; some WinUI 3/UWP/Chromium UIA providers self-activate on `Invoke`/`SetValue`) | AT-SPI2 `DoAction`, `EditableText`, `Value`, `Selection`, `ScrollTo` |
| Occlusion-proof capture | Window-scoped SkyLight / `ScreenCaptureKit` (JPEG/PNG) | `PrintWindow(PW_RENDERFULLCONTENT)` with hang probe + PNG budget fit | XComposite backing pixmap + PNG encoder |
| Multi-monitor & DPI | `CGGetActiveDisplayList` + `NSScreen` visible frames + `Size->Pos->Size->Pos` commit settle | `PerMonitorAwareV2` + `EnumDisplayMonitors` + `GetDpiForMonitor` + `SetWindowPos` | XRandR 1.5 monitors + EWMH `_NET_FRAME_EXTENTS` |
| Foreground takeover | Exclusive `flock` lease + CGEventTap physical Escape abort + focus restoration | Exclusive handle-bound `LockFileEx` + `WH_KEYBOARD_LL` physical Escape abort | Exclusive `flock` lease + XTest + Escape abort |
| Crash-proof lease recovery | OS kernel releases `flock` immediately on `SIGKILL` | OS kernel releases `LockFileEx` immediately on `TerminateProcess` | OS kernel releases `flock` immediately on `SIGKILL` |

## Snapshot Pinning & Safety Floor

- Every `observe` returns a `snapshot_id` and per-element `element_token` bound to `(lease_id, generation, window_bounds)`. Actions fail closed (`stale_snapshot`, `stale_element`, `window_moved`) if the window moves or the element disappears.
- **Safety floor** (enforced in both TypeScript and Rust):
  - Password managers (`1Password`, `Bitwarden`, `Keychain Access`, `Passwords`, `KeePassXC`, etc.), OS auth/lock/elevation prompts (`SecurityAgent`, `AuthorizationHost`, `consent.exe`, `polkit`, etc.), and `computah` itself are always blocked. Pass `--deny-app <name|id>` (or `COMPUTAH_DENY_APPS`) to deny additional apps.
  - Password, OTP, CVV, and payment fields are redacted (`(secret, hidden)`) and refused for input.
  - Optional payment-card scrubbing (`--scrub-cards` / `COMPUTAH_SCRUB_CARDS=1`) redacts Luhn-valid card numbers in text and pauses screenshots for 10 minutes.
  - OS session/lock/switcher chords (`ctrl+cmd+q`, `shift+cmd+q`, `cmd+tab`, `cmd+space`, `ctrl+alt+delete`, `win+l`, etc.) are always refused; clipboard chords (`cmd+c`/`cmd+x`/`cmd+v`, plus `ctrl+c`/`ctrl+x`/`ctrl+v` on Windows/Linux) are refused in background mode so the user's clipboard is never disturbed.
- **Standalone execution model**: Actions inside allowed apps that pass the safety floor execute directly without interactive confirmation dialogs. Scope sessions with `--app <name>` whenever you want tight boundaries.

## macOS Permissions (TCC) & `--disclaim`

macOS attributes Accessibility and Screen Recording permissions to the responsible process.

- When `computah` runs as a plain CLI binary from a terminal or IDE, macOS charges TCC permissions to that parent terminal or IDE.
- When packaged as a signed, notarized `Computah.app` bundle, the supervisor automatically passes `--disclaim`, which invokes `responsibility_spawnattrs_setdisclaim` + `POSIX_SPAWN_SETEXEC` (preserving the child PID) so macOS attaches Accessibility and Screen Recording grants directly to `Computah.app` and preserves them across updates.

## Cross-Agent Concurrency

Multiple agents can read and act in background mode simultaneously on different apps or monitors without touching the user's cursor or active window. Whenever an agent requests `foreground()`, the driver acquires a non-thread-affine OS file lock (`COMPUTAH_FOREGROUND_LOCK`, configurable wait via `COMPUTAH_FOREGROUND_WAIT_MS`, default 500 ms). Contending agents receive a typed `foreground_busy` error, and if a holder crashes, the OS kernel immediately frees the lock.
