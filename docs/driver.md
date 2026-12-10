# Driver Architecture

`computah` splits cleanly into two layers:

1. **Native OS driver (`crates/computah`, Rust 1.89+, ~2 MB release binary `computah`)**: talks directly to OS accessibility, window management, capture, and input APIs over a bounded line-delimited NDJSON protocol on stdio or Unix domain socket (`--serve-socket`).
2. **MCP server & QuickJS REPL (`mcp/`, package & CLI `computah-driver`, Node.js 22.19+)**: exposes a single `repl` tool backed by a frozen `computer` global inside an isolated QuickJS VM (256 MB memory cap, 100,000 interrupt budget, 300 s wall clock, 128 KiB return text cap, 1 MB `store()` cap, no `require`/`process`/`fetch`/filesystem/shell).

## Platform Backends

| Capability | macOS (15+) | Windows (10 1903+ / 11) | Linux (X11 / Xvfb) |
|---|---|---|---|
| Background AX tree | AXUIElement (batched attrs + persistent IDs + Chromium AX activation) | UI Automation (`CUIAutomation8` + `IUIAutomationCacheRequest` + auto-reconnect + Chromium lazy-UIA warm-up) | AT-SPI2 over `zbus` |
| Background actions | `AXPress`, `AXSetValue`, `AXSelectedTextRange`, targeted `CGEvent` click/scroll/keys | UIA `Invoke`, `Toggle`, `Value`, `Scroll`, `SelectionItem`, `TextPattern` (`select_text`), legacy `PostMessageW` (occluded & cursor-silent; some WinUI 3/UWP/Chromium UIA providers self-activate on `Invoke`/`SetValue`) | AT-SPI2 `DoAction`, `EditableText`, `Value`, `Selection`, `ScrollTo` |
| Occlusion-proof capture | Window-scoped SkyLight / `ScreenCaptureKit` (JPEG/PNG) | `PrintWindow(PW_RENDERFULLCONTENT)` with hang probe + PNG budget fit | XComposite backing pixmap + PNG encoder |
| Multi-monitor & DPI | `CGGetActiveDisplayList` + `NSScreen` visible frames + `Size->Pos->Size->Pos` commit settle | `PerMonitorAwareV2` + `EnumDisplayMonitors` + `GetDpiForMonitor` + `SetWindowPos` | XRandR 1.5 monitors + EWMH `_NET_FRAME_EXTENTS` |
| Foreground takeover | Exclusive `flock` lease + CGEventTap physical Escape abort *(requires optional Input Monitoring)* + focus restoration | Exclusive handle-bound `LockFileEx` + `WH_KEYBOARD_LL` physical Escape abort | Exclusive `flock` lease + XTest + Escape abort |
| Crash-proof lease recovery | OS kernel releases `flock` immediately on `SIGKILL` | OS kernel releases `LockFileEx` immediately on `TerminateProcess` | OS kernel releases `flock` immediately on `SIGKILL` |

### Zero-External-FFI Rationale (macOS & Linux X11)

The macOS (`objc_rt.rs`, `cf_helpers.rs`, `ffi.rs`) and Linux X11 (`xlib.rs`, `x11.rs`) layers bind directly to system libraries (`CoreFoundation`, `CoreGraphics`, `ApplicationServices`, `ScreenCaptureKit`, `libX11`, `libXtst`, `libXcomposite`, `libXrandr`) rather than pulling in heavy wrapper crate trees. This keeps the release binary at ~2 MB, avoids transitive ABI churn, lets optional private macOS SPIs load strictly via `dlsym` with public fallbacks, and enforces `unsafe_op_in_unsafe_fn = "deny"` and `undocumented_unsafe_blocks = "warn"` with `catch_unwind` across native callbacks.

## Snapshot Pinning & Safety Floor

- Every `observe` returns a `snapshot_id` and per-element `element_token` bound to `(lease_id, generation, window_bounds)`. Actions fail closed (`stale_snapshot`, `stale_element`, `window_moved`) if the window moves or the element disappears.
- **Single-authority safety floor** (enforced in Rust `crates/computah/src/policy.rs`, with MCP host auto-deny and session allow/deny lists in `mcp/src/host/`):
  - **Host app auto-deny**: `computah-driver` walks its parent process chain at startup and denies the agent's own host app or launching terminal by default (falling back to a per-OS known agent-host list when detached). Opt out with `--allow-host-app` / `COMPUTAH_ALLOW_HOST_APP=1`.
  - **Always-blocked apps**: Password managers (`1Password`, `Bitwarden`, `Keychain Access`, `Passwords`, `KeePassXC`, `KeePass`, `LastPass`, `Dashlane`, `Proton Pass`, `NordPass`, `Strongbox`, `Keeper`, `RoboForm`, `MacPass`, `Enpass`, `gnome-keyring`, `Seahorse`, `KWalletManager 5/6`), OS auth/lock/elevation prompts (`SecurityAgent`, `AuthorizationHost`, `consent.exe`, `CredentialUIBroker`, `LogonUI`, `LockApp`, `polkit` agents), and `computah`/`computah-driver`. Extend with `--deny-app <name|id>` (unions with `COMPUTAH_DENY_APPS`).
  - **Sensitive fields**: Password, passcode, PIN, OTP, CVV, payment card, seed/recovery phrase, and secret/API key inputs (including multilingual labels and Cyrillic/Greek homoglyph folding, backed by AX secure-role checks) are redacted (`(secret, hidden)`) and refused for input.
  - **Optional payment-card scrubbing** (`--scrub-cards` / `COMPUTAH_SCRUB_CARDS=1`): redacts Luhn-valid card numbers in AX text reads and pauses screenshots and `/preview/stream` for 10 minutes once an AX read encounters a card number. Raw pixels on `/preview/stream` are not OCR'd.
  - **Per-OS blocked key chords**:
    - macOS: `ctrl+cmd+q`, `shift+cmd+q`, `alt+shift+cmd+q`, `alt+cmd+escape`, `cmd+tab`, `cmd+space`, `ctrl+cmd+power`, `ctrl+alt+delete`, Finder Trash chords (`shift/alt+cmd+backspace/delete`); background clipboard: `cmd+c/x/v` (`ctrl+c` stays allowed).
    - Windows: `win+l`, `win+r`, `win+d`, `win+x`, `win+tab`, `win+space`, `alt+tab`, `alt+escape`, `ctrl+shift+escape`, `ctrl+escape`, `ctrl+alt+delete`; background clipboard: `ctrl+c/x/v`.
    - Linux: `super+l`, `super+d`, `super+tab`, `super+space`, `alt+tab`, `ctrl+alt+delete`, `ctrl+alt+backspace`, `ctrl+alt+l`; background clipboard: `ctrl+c/x/v`.
- **Standalone execution model**: Actions inside allowed apps that pass the safety floor execute directly without interactive confirmation dialogs. Scope sessions with `--app <name>` whenever you want tight boundaries.

## macOS Permissions (TCC) & `--disclaim`

macOS attributes Accessibility and Screen Recording permissions to the responsible process.

- When `computah` runs as a plain CLI binary (including current unsigned GitHub Release tarballs), macOS charges TCC permissions to the parent terminal or IDE.
- If you package `computah` inside your own signed `.app` bundle, passing `--disclaim` (automatic when invoked from `*.app/Contents/MacOS/` or with `COMPUTAH_DISCLAIM=1`) invokes `responsibility_spawnattrs_setdisclaim` + `POSIX_SPAWN_SETEXEC` (preserving the child PID) so macOS attaches TCC grants directly to that `.app` bundle.

## Cross-Agent Concurrency & Control Lane

Both stdio (`run_stdio_daemon`) and shared Unix socket (`--serve-socket`) daemons split each client into a reserved control lane (`health`, `status`, `keepalive`, `stop`, `end_foreground`, `shutdown`, `displays`, `create_display`, `remove_display`) and a FIFO data-plane worker (`apps`, `windows`, `start`, `observe`, `act`, `preview`, `foreground`) so `stop` never queues behind a slow action. Whenever an agent requests `foreground()`, the driver acquires a non-thread-affine OS file lock (`COMPUTAH_FOREGROUND_LOCK`, wait via `COMPUTAH_FOREGROUND_WAIT_MS`, default 500 ms). Contending agents receive `foreground_busy`, and if a holder crashes, the OS kernel immediately frees the lock.
