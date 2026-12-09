# `lumen-computer`

Native OS computer-use driver for macOS, Windows, and Linux. Exposes a bounded, line-delimited NDJSON RPC protocol over stdio (plus one-shot CLI methods and `--self-test`).

## Architecture

- **`SurfaceDriver` (`src/driver.rs`)**: unified platform trait implemented by `MacOsDriver`, `WindowsDriver`, and `LinuxDriver`.
- **`ComputerEngine` (`src/engine/`)**: app lease lifecycle, snapshot pinning & element tokens, revocation fences, write-ahead journal, and safety-floor validation (password/OTP/payment fields, blocked apps, destructive/background-clipboard chords).
- **`NdjsonServer` (`src/server.rs`)**: 1 MiB bounded NDJSON framing with a reserved control lane (`stop`, `end_foreground`, `health`, `status`) so stop requests never queue behind data-plane work.
- **Cross-agent foreground lease (`src/platform/foreground_lease.rs`)**: zero-`unsafe` OS kernel file lock (`flock` on Unix, handle-bound `LockFileEx` on Windows) that serializes foreground takeovers across separate agent processes and auto-releases immediately on crash (`SIGKILL` / `TerminateProcess`).

## Wire Protocol (NDJSON over stdio)

Requests are single-line JSON objects:

```json
{"request_id":"1","method":"displays","params":{}}
```

Responses are single-line JSON objects (`type: "result"` or async `type: "event"`):

```json
{"type":"result","request_id":"1","ok":true,"result":[...]}
```

Supported methods: `health`, `status`, `displays`, `apps`, `windows`, `start`, `stop`, `keepalive`, `observe`, `act`, `preview`, `foreground`, `end_foreground`, `update_permissions`, `shutdown`.

## Environment Variables

Read once at startup (`StartupEnv::capture` in `src/platform/mod.rs`):

- `LUMEN_COMPUTER_JOURNAL_DIR`: override write-ahead journal directory.
- `LUMEN_COMPUTER_FOREGROUND_LOCK`: override cross-agent foreground lockfile path.
- `LUMEN_COMPUTER_FOREGROUND_WAIT_MS`: max wait (ms) for another agent's foreground lease before returning `foreground_busy` (default `500`).
- `LUMEN_COMPUTER_IDLE_EXIT_SECS`: optional idle auto-exit timeout in seconds.

## CLI

```bash
lumen-computer --self-test
lumen-computer displays
lumen-computer apps
lumen-computer --disclaim   # macOS TCC self-disclaim re-exec (for signed .app bundles)
```
