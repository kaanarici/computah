# Multi-Monitor, Remote Machines & Agent Displays

## Multi-Monitor Placement (`displayId`)

Each display has its own origin and scale (displays above or left of the main one have negative coordinates). Pass `displayId` to `setFrame()` instead of computing offsets:

```js
const external = (await computer.listDisplays()).find((d) => !d.isMain);
const app = computer.getApp("Google Chrome");
await app.readNodes();
await app.setFrame({ displayId: external.id, width: 1200, height: 800 }); // centered in visibleBounds
await app.setFrame({ displayId: external.id, x: 40, y: 40, width: 1200, height: 800 }); // offset from its top-left
```

On macOS, `listWindows()` marks windows `minimized` or `offSpace` (on another Space).

## Agent Displays

- **macOS:** `createDisplay()` adds a session-owned `CGVirtualDisplay` to the right of your existing displays (un-mirroring it if macOS mirrored it). It is removed on `removeDisplay()`, when the client disconnects, or on exit.
  ```js
  const space = await computer.createDisplay({ width: 1920, height: 1080, hiDpi: true });
  await app.setFrame({ displayId: space.id, width: 1400, height: 900 });
  await computer.removeDisplay(space.id);
  ```
- **Linux:** start `Xvfb :99 -screen 0 1920x1080x24 -ac +extension Composite +extension RANDR` and set `DISPLAY=:99`. When computah detects Xvfb it launches apps with `GDK_BACKEND=x11`, `QT_QPA_PLATFORM=xcb`, `ELECTRON_OZONE_PLATFORM_HINT=x11` and no `WAYLAND_DISPLAY`, so they open inside Xvfb. On a private single-tenant Xvfb, `COMPUTAH_XVFB_PRIVATE=1` allows background pointer and key input.
- **Windows:** place windows on a second monitor with `setFrame({ displayId })`.

## Remote Linux over SSH

The driver speaks NDJSON over stdio, so it can run over SSH. A plain `ssh -T` shell lacks the desktop's `DISPLAY` and session D-Bus, so pass them in `--remote-bin`:

```bash
node mcp/dist/host/computer-use-mcp-cli.js \
  --helper-ssh user@my-linux-vm \
  --remote-bin 'env DISPLAY=:0 DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus /usr/local/bin/computah'
```

Adjust `:0` and UID `1000` to the target session.

## Remote macOS or Windows over HTTP

macOS and Windows input need the logged-in user's graphical session, not an SSH shell. Start the HTTP transport there; it binds `127.0.0.1`, requires the Bearer token, and rejects non-loopback `Origin` headers:

```bash
node mcp/dist/host/computer-use-mcp-cli.js --http --port 4318 --token-file ~/.computah-token
```

Then reach it with `tailscale serve --https=443 http://127.0.0.1:4318` or `ssh -N -L 4318:127.0.0.1:4318 user@remote-mac`.

The same server streams a window as MJPEG while a client is connected (at most 4 streams; more get `429`):

```bash
curl -H "Authorization: Bearer $(cat ~/.computah-token)" \
  "http://127.0.0.1:4318/preview/stream?app=Safari&fps=2&maxSide=960"
```

Frames that have not changed since the last one are skipped. Denied or paused apps get `403`.
