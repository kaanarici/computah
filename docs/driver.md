# Driver Architecture

`computah` has two layers:

1. **Native driver (`crates/computah`, Rust 1.89+, binary `computah`)**: calls the OS accessibility, window, capture and input APIs and serves a bounded line-delimited NDJSON protocol on stdio or a Unix socket (`--serve-socket`).
2. **MCP server and CLI (`mcp/`, package `computah-driver`, Node.js 22.19+)**: exposes one `repl` tool that runs agent JavaScript in a QuickJS VM with a frozen `computer` global and no `require`, `process`, `fetch`, filesystem or shell.

## Platform Backends

| Capability | macOS 15+ | Windows | Linux (X11 / Xvfb) |
|---|---|---|---|
| Accessibility tree | `AXUIElement`, batched attributes, Chromium AX activation | UI Automation with cache requests and Chromium warm-up | AT-SPI2 over `zbus` |
| Background actions | `AXPress`, `AXSetValue`, `AXSelectedTextRange`, targeted `CGEvent` | UIA `Invoke`, `Toggle`, `Value`, `Scroll`, `SelectionItem`, `TextPattern`, `PostMessageW` | AT-SPI2 `DoAction`, `EditableText`, `Value`, `Selection`, `ScrollTo` |
| Window capture | SkyLight / `ScreenCaptureKit` | `PrintWindow(PW_RENDERFULLCONTENT)` | XComposite backing pixmap |
| Displays | `CGGetActiveDisplayList` + `NSScreen` | `PerMonitorAwareV2` + `GetDpiForMonitor` | XRandR 1.5 + EWMH `_NET_FRAME_EXTENTS` |
| Foreground lock | `flock` + `CGEventTap` `Escape` abort (Input Monitoring) | handle-bound `LockFileEx` + `WH_KEYBOARD_LL` `Escape` abort | `flock` + XTest + `Escape` abort |

## Linux Desktop Accessibility Setting

computah turns on the desktop accessibility setting (`org.a11y.Status.IsEnabled`, stored by `at-spi-bus-launcher` as GNOME's `toolkit-accessibility`) and leaves it on when it exits; it restores only `ScreenReaderEnabled`, which can start Orca. Chromium and Electron read the setting only at startup, so an app opened while it was off has no accessibility tree until it restarts, and reading it returns an error saying so. computah turns the setting on before every app it launches.

## Snapshot Pinning and Safety Floor

Every `observe` returns a `snapshot_id` and element tokens bound to the lease, generation and window bounds. Actions refuse (`stale_snapshot`, `stale_element`, `window_moved`) if the window moved or the element is gone since the agent last looked; content changes inside the window are not detected.

The fixed safety tables live in [`policy.rs`](../crates/computah/src/policy.rs). Host-app auto-deny, `--app`/`--deny-app` scoping and card scrubbing live in the MCP server (`mcp/src/host/`, `mcp/src/domain/`), so direct NDJSON or Python callers scope apps themselves. Actions that pass the safety floor run without confirmation prompts.

## macOS Permissions (TCC) and `--disclaim`

macOS charges Accessibility and Screen Recording to the responsible process. A plain `computah` binary (a local build or a release archive) is charged to the terminal or IDE that launched it. Inside your own signed `.app`, `--disclaim` (automatic from `*.app/Contents/MacOS/`, or with `COMPUTAH_DISCLAIM=1`) re-executes in place with `responsibility_spawnattrs_setdisclaim` and `POSIX_SPAWN_SETEXEC`, keeping the PID, so the grants attach to that app.

## NDJSON Protocol

Methods: `health`, `status`, `shutdown`, `displays`, `create_display`, `remove_display`, `apps`, `windows`, `start`, `stop`, `keepalive`, `settle`, `observe`, `read_text`, `act`, `preview`, `foreground`, `end_foreground`, `update_permissions`. Schemas are in [`protocol.rs`](../crates/computah/src/protocol.rs). Only `apps`, `windows`, `start`, `settle`, `observe`, `act`, `preview` and `foreground` queue on the data lane; the other methods, including `stop`, answer while a slow action runs.

On macOS, an action arms accessibility notifications and samples the target window if screen recording is already allowed. The next `observe` waits before starting both the tree walk and screenshot. A matching `settle` request (`lease_id`, optional `window_id`, `timeout_ms`) can consume the same wait without fetching a tree. Its boolean result says whether a pending wait was consumed. Always check the requested outcome separately. The usual deadline is 200 ms after delivery, extending to 1,500 ms for navigation or a dialog notification. <!-- not-a-measurement -->

`foreground` takes a cross-process OS file lock (path `COMPUTAH_FOREGROUND_LOCK`, wait `COMPUTAH_FOREGROUND_WAIT_MS`, default 2,000 ms <!-- not-a-measurement -->). A contending agent gets `foreground_busy`; if the holder dies, the kernel frees the lock. `foreground` reports control only after the target keeps the foreground across a short run of checks; if it never gets it (for example an elevated app is in front on Windows) or another window takes it back, `foreground` refuses with `foreground_busy` and does not grab focus again. On Linux, an app with no window the driver can verify is not activated; its foreground actions are checked one by one.

## macOS Shared Daemon

With `COMPUTAH_AGENT_CURSOR=1`, macOS draws a click-through cursor for each agent, in its own color, with its name while it appears and while several agents share the screen (`COMPUTAH_AGENT_NAME` sets the name). It never moves your pointer and is off by default.

Plain (non-`.app`) `computah` binaries on macOS connect to one Unix-socket daemon per user, responsible process and binary build (`computah-daemon-<uid>-<resp_pid>-<mtime>.sock` in the temp directory), spawning it with `--watch-pid <resp_pid>` if needed, so parallel agents launched by the same host app share one process for capture. The daemon detaches with stdio on `/dev/null` and exits promptly once the last client shuts down, the watched parent exits, or after 2 s idle (300 s without `--watch-pid`, overridable via `COMPUTAH_IDLE_EXIT_SECS`) <!-- not-a-measurement -->. `--no-shared-daemon` or `COMPUTAH_SHARED_DAEMON=0` runs one stdio process per client; the shared daemon is also skipped when `COMPUTAH_FOREGROUND_LOCK` is set or `COMPUTAH_IDLE_EXIT_SECS` is below 30.

## Uninstall

1. `npx computah-driver uninstall <client>` (`claude`, `claude-desktop`, `codex`, `cursor`, `opencode`, `antigravity`), or delete the `computah-driver` entry from the client's MCP config.
2. Stop any running driver: `pkill -x computah` (macOS/Linux) or `taskkill /IM computah.exe /F` (Windows).
3. Remove the native driver if you no longer need it. The CLI installs it at `~/.computah/runtime/computah` (`%USERPROFILE%\.computah\runtime\computah.exe` on Windows) by default. Set `COMPUTAH_NO_AUTO_DOWNLOAD=1` to prevent a later CLI run from downloading it again.
