# Multi-Monitor, Remote Devices & Isolated Desktops

`computah` keeps the native driver lean (~2 MB single binary) and composes with standard OS and networking primitives instead of shipping a VM hypervisor, kernel display driver, or cloud relay.

## Multi-Monitor Placement (`displayId`)

Every monitor has its own origin and scale factor (for example, external displays above or left of a Retina MacBook use negative coordinates). Rather than hand-computing offsets, pass `displayId` directly to `setFrame()`:

```js
const displays = await computer.listDisplays();
const external = displays.find((d) => !d.isMain);
const app = computer.getApp("Google Chrome");
await app.readNodes();
// Centers a 1200x800 window on the external display's visibleBounds:
await app.setFrame({ displayId: external.id, width: 1200, height: 800 });
// Or offset relative to that display's top-left visible corner:
await app.setFrame({ displayId: external.id, x: 40, y: 40, width: 1200, height: 800 });
```

On macOS, `listWindows()` returns structured objects including `minimized` and `offSpace` flags (distinguishing minimized windows from windows on another Space), and multiple parallel `computah` agents tag their synthetic events with a shared marker so sibling agents never interrupt each other or steal user focus.

## Driving Remote Machines & VMs

### 1. Remote Linux VM / Headless Box over SSH (Zero Daemon)

Because `computah` speaks bounded NDJSON over stdio, you can drive any Linux box or VM over SSH. Plain `ssh -T` shells do not inherit the desktop session's `DISPLAY` or session D-Bus (`DBUS_SESSION_BUS_ADDRESS` / `AT_SPI_BUS_ADDRESS`), so pass them via `env` in `--remote-bin`:

```bash
node mcp/dist/host/computer-use-mcp-cli.js \
  --helper-ssh user@my-linux-vm \
  --remote-bin 'env DISPLAY=:0 DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus /usr/local/bin/computah'
```

*(Adjust `:0` and UID `1000` to match the target X11/Xvfb display and user session.)*

### 2. Remote Interactive macOS / Windows Machine (Tailscale Serve or SSH Port Forward)

macOS GUI sessions (WindowServer/TCC) and Windows interactive desktops (`Winsta0\Default`) require running inside the logged-in user's graphical session rather than a plain SSH subshell.

Start `computah-driver` in strictly loopback HTTP MCP mode inside the target machine's GUI session:

```bash
# On the remote Mac or Windows PC (binds 127.0.0.1 only, Bearer-authenticated + Origin-checked):
node mcp/dist/host/computer-use-mcp-cli.js --http --port 4318 --token-file ~/.computah-token
```

*(When `--token-file` is passed, the secret token is never echoed back to stdout.)*

Then expose it privately to your own devices with **Tailscale Serve** (automatic WireGuard + TLS + Tailnet ACLs) or an SSH tunnel:

```bash
# Option A: Tailscale Serve
tailscale serve --https=443 http://127.0.0.1:4318

# Option B: SSH local port forward
ssh -N -L 4318:127.0.0.1:4318 user@remote-mac
```

### 3. Idle-Free Live Preview (`GET /preview/stream`)

When running in `--http` mode, the loopback HTTP server exposes an opt-in MJPEG stream for viewing a window remotely over Tailscale Serve or `ssh -L`:

```bash
curl -H "Authorization: Bearer $(cat ~/.computah-token)" \
  "http://127.0.0.1:4318/preview/stream?app=Safari&fps=2&maxSide=960"
```

- **Zero idle CPU:** no frames are captured unless a client is actively connected. Disconnecting halts polling immediately.
- **Bounded concurrency:** capped at 4 concurrent preview streams per server (extra streams receive `429 Too Many Requests`), with 2 s app-resolution caching.
- **Frame-hash deduplication:** the native `preview` RPC returns a 64-bit FNV-1a `frame_hash` and accepts `if_changed_hash`, returning `unchanged: true` with 0 image bytes and adaptive backoff when the screen is static.
- **Same safety boundary:** strictly `127.0.0.1`, Bearer auth, loopback `Origin` check (`403` on cross-origin requests), returns `403` JSON for denied/paused apps, and refuses capture when locked or revoked.

## Isolated Agent Desktops Today

- **Linux:** Launch an isolated `Xvfb :99 -screen 0 1920x1080x24 -ac +extension Composite +extension RANDR` display with `DISPLAY=:99`. `computah` automatically detects Xvfb and pins launched apps to X11 (`GDK_BACKEND=x11`, `QT_QPA_PLATFORM=xcb`, `ELECTRON_OZONE_PLATFORM_HINT=x11`, unsetting `WAYLAND_DISPLAY`) so they never escape onto a host Wayland desktop. For a private single-tenant headless Xvfb container where no human shares the display, set `COMPUTAH_XVFB_PRIVATE=1` to enable background pointer/key delivery without requiring `foreground()`.
- **macOS:** Point agents at a secondary physical display via `setFrame({ displayId })`, OR create an opt-in session-owned virtual display via `CGVirtualDisplay` (placed by macOS in extended display space — automatically un-mirrored and placed to the right of existing monitors if mirroring was active — and torn down cleanly on `removeDisplay()`, client disconnect, or exit):
  ```js
  const space = await computer.createDisplay({ width: 1920, height: 1080, hiDpi: true });
  await app.setFrame({ displayId: space.id, width: 1400, height: 900 });
  // ... work on the isolated display ...
  await computer.removeDisplay(space.id);
  ```
  Multiple parallel CLI helpers spawned by the same host app transparently share a per-user, per-responsible-PID Unix socket daemon (`--serve-socket`) so `ScreenCaptureKit` / `replayd` never wedges concurrent agents.
- **Windows:** Point agents at a secondary monitor via `setFrame({ displayId })`.
