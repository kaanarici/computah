# Live Wayland checks

Use a disposable, unprivileged Linux session with a fresh home, runtime directory and D-Bus. Never share desktop sockets with the host. The portal helpers operate **only the spawned test compositor** and grant access to the GTK fixture. The Hyprland test locks its disposable seat at the end.

| Tested compositor | Driver operations and independent evidence |
| --- | --- |
| Hyprland 0.57.2 with Lua | Native driver calls maximized and restored the active client. With another process focused, the fixture logged a click and F8, the other process recorded no key, and the 453×598 PNG contained 255,036 exact green pixels. The base driver reported locked on the unlocked seat. The new driver followed the real lock transition and refused observation while locked. |
| GNOME Shell 46 | The REPL activated Arm via AT-SPI, sent F8 and typed k through RemoteDesktop. GTK logged all three. A separate driver capture decoded 143,204 green pixels in a 592×389 PNG. Wrong window ID, raw pointer and maximize were refused. |
| Plasma 5.27 | The REPL maximized and restored, activated Arm, sent F8, typed k, clicked, hovered, scrolled and dragged. GTK recorded the exact click and motion with button held. A separate 540×300 capture had 143,086 green pixels. A same-process decoy and the stale original both failed capture. |
| Sway 1.9 | No passive unlock proof. Computah refused observation, input and capture. An independent AT-SPI click reached GTK after those checks, ruling out a broken accessibility bridge. |

### Background drag isolation

In separate virtual Wayland sessions with GNOME Shell 48.7 and KWin 6.3.6, a fullscreen GTK 3 window reported one seat. Two Mutter RemoteDesktop sessions and, separately, two KWin EIS connections sent relative motion. On each desktop the second sender moved the first sender's pointer by (43, 21). Reversing the first sender's previous move left that offset in place until the second sender reversed its move too. Computah therefore refuses background drags on both desktops. These checks used compositor input directly and did not exercise portal consent.

### Lock and session checks

In separate disposable GNOME and Plasma sessions, the desktop screensaver service and the driver's self-test both reported unlocked before locking and locked afterward. On these two desktops the GTK window was active during the AT-SPI actions. Only Hyprland was checked with a different process holding focus. The Hyprland run used the Python driver test and separate seat setup and lock steps inside the guest. The shell wrapper combines those steps for reuse.

For GNOME and Plasma build the MCP bundle and set `COMPUTAH_BIN` to the Linux binary. Set `PORTAL_TEST` and `KWIN_TEST` to the Linux unit test executable from `cargo test --lib --no-run`. Use Node 22 or newer. Run the appropriate script from the checkout in a new session with `dbus-run-session -- bash tests/e2e/wayland/<script>`.

* `session.sh` uses GNOME Shell, GDM, logind and the GNOME portal. The system bus and GDM must already be running. Select the test fixture as the only application window.
* `desktops.sh` uses `XDG_CURRENT_DESKTOP=KDE` or `sway` and the matching portal backend. Plasma uses Qt Wayland, the KDE PipeWire QML module and `QT_QUICK_BACKEND=software` on a virtual output.
* Both need PipeWire, WirePlumber, GStreamer with pipewiresrc, GTK 3 introspection, AT-SPI, jq, Python D-Bus, pyatspi and Pillow.
* `hyprland.sh` uses the native driver, GTK 3, Pillow, jq, grim 1.5, swaylock and a disposable DRM seat. A plain container without a render node was insufficient. The live check used a local QEMU guest inside Colima with virtio-gpu, a virtual keyboard and mouse, seatd and software rendering. Allow time for shader compilation before testing. These results cover the GTK fixture, not other toolkits or physical display scanout.
