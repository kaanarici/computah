"""Operate the KDE 5 chooser only inside the spawned headless test session."""
import os
from pathlib import Path
import time

import dbus
import dbus.service
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib

DBusGMainLoop(set_as_default=True)
bus = dbus.SessionBus()
daemon = dbus.Interface(bus.get_object("org.freedesktop.DBus", "/org/freedesktop/DBus"), "org.freedesktop.DBus")
kwin = bus.get_name_owner("org.kde.KWin")
if daemon.GetConnectionUnixProcessID(kwin) != int(os.environ["TEST_KWIN_PID"]):
    raise RuntimeError("Refusing to operate another compositor")
backend = daemon.GetConnectionUnixProcessID("org.freedesktop.impl.portal.desktop.kde")
fixture = int(os.environ["TEST_GTK_PID"])
portal = bus.get_object("org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop")
rd = dbus.Interface(portal, "org.freedesktop.portal.RemoteDesktop")
cast = dbus.Interface(portal, "org.freedesktop.portal.ScreenCast")
loop = GLib.MainLoop()


def response(status, result, path=None):
    global session, node
    assert status == 0
    if path.endswith("/create"):
        session = dbus.ObjectPath(result["session_handle"])
        rd.SelectDevices(session, {"types": dbus.UInt32(3), "handle_token": "devices"})
    elif path.endswith("/devices"):
        cast.SelectSources(session, {"types": dbus.UInt32(1), "handle_token": "sources"})
    elif path.endswith("/sources"):
        rd.Start(session, "", {"handle_token": "start"})
    elif path.endswith("/start"):
        node = result["streams"][0][0]
        loop.quit()


# Independent test seat. Only operate the verified chooser.
bus.add_signal_receiver(response, signal_name="Response", dbus_interface="org.freedesktop.portal.Request",
                        bus_name="org.freedesktop.portal.Desktop", path_keyword="path")
rd.CreateSession({"session_handle_token": "test", "handle_token": "create"})
loop.run()


class Dialog(dbus.service.Object):
    @dbus.service.method("org.computah.Test", in_signature="s", sender_keyword="sender")
    def Ready(self, rect, sender=None):
        if sender == kwin:
            self.rect = list(map(int, rect.split(",")))
            loop.quit()


dialog = Dialog(bus, "/test")
script = Path(os.environ["HOME"]) / "chooser.js"
script.write_text(f"""
function check() {{
    const w = workspace.activeClient;
    if (!w || w.pid !== {backend} || !w.caption.startsWith("Screen Sharing")) return;
    const windows = workspace.clientList().filter(c => c.pid !== {backend});
    if (windows.length !== 1 || windows[0].pid !== {fixture} || windows[0].caption !== "ComputahFixture") return;
    const r = w.bufferGeometry;
    callDBus("{bus.get_unique_name()}", "/test", "org.computah.Test", "Ready", [r.x, r.y, r.width, r.height].join(","));
}}
workspace.clientActivated.connect(check);
check();
""")
scripts = dbus.Interface(bus.get_object(kwin, "/Scripting", introspect=False), "org.kde.kwin.Scripting")
index = scripts.loadScript(str(script), "test_chooser", signature="ss")
try:
    dbus.Interface(bus.get_object(kwin, f"/{index}"), "org.kde.kwin.Script").run()
    print("Seat ready", flush=True)
    loop.run()
    x, y, w, h = dialog.rect
    time.sleep(1)
    rd.NotifyPointerMotionAbsolute(session, {}, node, x + w // 4, y + h // 3)
    time.sleep(.15)
    rd.NotifyPointerButton(session, {}, 272, 1)
    time.sleep(.05)
    rd.NotifyPointerButton(session, {}, 272, 0)
    time.sleep(.15)
    rd.NotifyKeyboardKeysym(session, {}, 0xff0d, 1)
    rd.NotifyKeyboardKeysym(session, {}, 0xff0d, 0)
    time.sleep(.6)
finally:
    scripts.unloadScript("test_chooser")
print("Selected the only fixture in the KDE chooser", flush=True)
