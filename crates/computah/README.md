# `computah`

The native computer use driver. It calls the macOS, Windows and Linux (X11 and supported Wayland compositors) accessibility, window, capture and input APIs and serves a bounded NDJSON protocol on stdio or a Unix socket (`--serve-socket`), plus one-shot CLI methods.

- **`SurfaceDriver` (`src/driver.rs`)**: the platform trait, implemented by `MacOsDriver`, `WindowsDriver` and `LinuxDriver`.
- **`ComputerEngine` (`src/engine/`)**: app leases, snapshot pinning and element tokens, revocation, and the safety floor from `src/policy.rs`.
- **`NdjsonServer` (`src/server.rs`)**: 1 MiB request lines, with a data lane for slow work and a control lane so `stop` does not queue behind it.
- **Foreground lease (`src/platform/foreground_lease.rs`)**: an OS file lock (`flock` on Unix, `LockFileEx` on Windows) that serializes foreground control across agent processes; the kernel releases it if the holder dies.

```json
{"request_id":"1","method":"displays","params":{}}
{"type":"result","request_id":"1","ok":true,"result":[...]}
```

The method list is in [docs/driver.md](../../docs/driver.md); schemas are in `src/protocol.rs`. Environment variables are read once at startup in `StartupEnv::capture` (`src/platform/mod.rs`).

```bash
computah --self-test
computah displays
computah apps
computah --disclaim   # macOS: re-exec so TCC grants attach to the enclosing signed .app
```
