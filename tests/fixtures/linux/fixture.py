#!/usr/bin/env python3
"""GTK3 fixture for scenarios/. Usage: fixture.py <insert|list|modal|dialog-later|coords|recreate|form|screensaver|screensaver-hang>.
Prints READY once shown."""

import os
import signal
import sys

import gi

gi.require_version("Gtk", "3.0")
from gi.repository import GLib  # noqa: E402

APP = sys.argv[2] if sys.argv[1:2] == ["reliability"] and len(sys.argv) > 2 else "ComputahFixture"
GLib.set_prgname(APP)
GLib.set_application_name(APP)
from gi.repository import Gtk  # noqa: E402

MODE = sys.argv[1] if len(sys.argv) > 1 else "list"
PARENT = os.getppid()
MAIN_WINDOW = [None]


def window(title, quit_on_close=True):
    w = Gtk.Window(title=title)
    MAIN_WINDOW[0] = w
    w.set_default_size(420, 300)
    if quit_on_close:
        w.connect("destroy", Gtk.main_quit)
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8)
    w.add(box)
    return w, box


def ready():
    print("READY", flush=True)
    return False


def orphan_check():
    if os.getppid() != PARENT:
        Gtk.main_quit()
    return True


if MODE == "reliability":
    def paired_window(side):
        w, box = window("Fixture " + side)
        count = Gtk.Label(label="Count 0")
        box.add(Gtk.Label(label=f"{APP} {side}"))
        box.add(count)
        total = 0

        def mark(_, client):
            nonlocal total
            total += 1
            count.set_text(f"Count {total}")
            print(f"EVENT {side} mark {client}", flush=True)

        for client in ("0", "1"):
            button = Gtk.Button(label=f"Mark {client}")
            button.connect("clicked", mark, client)
            box.add(button)
        w.connect("key-press-event", lambda _, e: print(f"EVENT {side} key {e.string}", flush=True) or True)
        w.show_all()
        return w

    pair = [paired_window(side) for side in ("A", "B")]
elif MODE == "insert":
    # An entry whose text was set programmatically while another widget holds focus.
    w, box = window("Fixture Insert")
    other = Gtk.Entry()
    other.get_accessible().set_name("Other")
    target = Gtk.Entry()
    target.get_accessible().set_name("Target")
    box.pack_start(other, False, False, 0)
    box.pack_start(target, False, False, 0)
    w.show_all()
    target.set_text("hello")
    other.grab_focus()
elif MODE == "settle":
    w, box = window("Queue")
    run = Gtk.Button(label="Fetch")
    box.add(run)
    rows = [Gtk.Label(label="Pending") for _ in range(6)]
    for row in rows:
        box.add(row)

    def open_review():
        dialog = Gtk.Dialog(title="Review", transient_for=w, modal=True)
        dialog.get_content_area().add(Gtk.Label(label="Confirm Review"))
        dialog.add_button("Close", Gtk.ResponseType.CLOSE)
        dialog.show_all()
        print("DIALOG", flush=True)

    def show_row(i):
        rows[i].set_text(f"Record {i + 1}")
        print(rows[i].get_text(), flush=True)

    def tick():
        w.set_title(f"Change {GLib.get_monotonic_time()}")
        print("TICK", flush=True)
        return True

    def fetch(_button):
        print("CLICK", flush=True)
        rows[0].set_text("Loading")
        if sys.argv[2] == "dialog":
            GLib.timeout_add(420, open_review)
        elif sys.argv[2] == "list":
            for i in range(6):
                GLib.timeout_add(240 + 85 * i, show_row, i)
        else:
            GLib.timeout_add(40, tick)

    run.connect("clicked", fetch)
    w.show_all()
elif MODE == "watch":
    w, box = window("Watch Document")
    canvas = Gtk.DrawingArea()
    canvas.connect("draw", lambda _widget, cr: paint(cr))
    blue = False

    def paint(cr):
        color = (0.1, 0.3, 0.9) if blue else (0.9, 0.7, 0.2)
        cr.set_source_rgb(*color)
        cr.paint()

    box.pack_start(canvas, True, True, 0)
    w.move(100, 100)
    w.show_all()
    witness = Gtk.Window(title="Bystander")
    witness.move(650, 100)
    witness.show_all()
    witness.present()

    def mark(name):
        print(name, flush=True)

    witness.connect("notify::is-active", lambda win, _: None if win.is_active() else mark("lost"))
    w.connect("notify::is-active", lambda win, _: mark("focused") if win.is_active() else None)

    def command(*_):
        global blue, dialog
        cmd = sys.stdin.readline().strip()
        if not cmd:
            Gtk.main_quit()
            return False
        mark(cmd)
        if cmd == "check":
            mark("active" if witness.is_active() else "inactive")
        elif cmd == "frame":
            blue = True
            canvas.queue_draw()
        elif cmd == "other":
            witness.set_title("Other Document")
        elif cmd == "restore":
            w.set_title("Watch Document")
        elif cmd == "title":
            w.set_title("Revised Document")
        elif cmd == "bounds":
            w.move(145, 130)
            w.resize(460, 340)
        elif cmd == "focus":
            w.present()
        elif cmd == "modal":
            dialog = Gtk.Dialog(title="Review", transient_for=w, modal=True)
            dialog.show_all()
        elif cmd == "dismiss":
            dialog.destroy()
        elif cmd == "closed":
            w.destroy()
        return True

    GLib.io_add_watch(sys.stdin, GLib.IO_IN | GLib.IO_HUP, command)
elif MODE == "list":
    # Five items whose order reverses on "Shuffle".
    w, box = window("Fixture List")
    last = Gtk.Label(label="Last: none")
    names = ["Item A", "Item B", "Item C", "Item D", "Item E"]
    items = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=4)

    def render():
        for child in items.get_children():
            items.remove(child)
        for n in names:
            b = Gtk.Button(label=n)
            b.connect("clicked", lambda _b, n=n: last.set_text(f"Last: {n}"))
            items.pack_start(b, False, False, 0)
        items.show_all()

    shuffle = Gtk.Button(label="Shuffle")
    shuffle.connect("clicked", lambda _b: (names.reverse(), render()))
    box.pack_start(last, False, False, 0)
    box.pack_start(shuffle, False, False, 0)
    box.pack_start(items, False, False, 0)
    render()
    w.show_all()
elif MODE == "modal":
    # A parent with a counter, then a modal dialog over it.
    w, box = window("Fixture Parent")
    label = Gtk.Label(label="Parent clicks: 0")
    clicks = [0]
    inc = Gtk.Button(label="Increment Parent")

    def bump(_b):
        clicks[0] += 1
        label.set_text(f"Parent clicks: {clicks[0]}")

    inc.connect("clicked", bump)
    box.pack_start(label, False, False, 0)
    box.pack_start(inc, False, False, 0)
    w.show_all()
    dialog = Gtk.Dialog(title="Fixture Dialog", transient_for=w, modal=True)
    dialog.get_content_area().pack_start(Gtk.Label(label="Modal dialog"), False, False, 0)
    dialog.add_button("Close Dialog", Gtk.ResponseType.CLOSE)
    dialog.connect("response", lambda d, _r: d.destroy())
    dialog.show_all()
elif MODE == "dialog-later":
    # A button that opens a modal dialog 200 ms after it is clicked, as an app does once a save or a permission
    # check returns.
    w, box = window("Fixture Opener")

    def open_dialog():
        dialog = Gtk.Dialog(title="Fixture Later Dialog", transient_for=w, modal=True)
        dialog.set_default_size(320, 200)  # room for a click away from its button
        dialog.get_content_area().pack_start(Gtk.Label(label="Opened later"), False, False, 0)
        dialog.add_button("Close Dialog", Gtk.ResponseType.CLOSE)
        dialog.connect("response", lambda d, _r: d.destroy())
        dialog.show_all()
        return False

    opener = Gtk.Button(label="Open Dialog")
    opener.connect("clicked", lambda _b: GLib.timeout_add(200, open_dialog))
    box.pack_start(opener, False, False, 0)
    # Ctrl+O, pressed by the user in this window, opens the same dialog.
    keys = Gtk.AccelGroup()
    keys.connect(*Gtk.accelerator_parse("<Control>o"), 0, lambda *_a: GLib.timeout_add(200, open_dialog) and True)
    w.add_accel_group(keys)
    w.show_all()
elif MODE == "coords":
    # Top half: a button (has an AT-SPI action). Bottom half: a canvas with no accessible action.
    w, box = window("Fixture Coords")
    box.set_homogeneous(True)
    big = [0]
    button = Gtk.Button(label="Big clicks: 0")

    def on_big(b):
        big[0] += 1
        b.set_label(f"Big clicks: {big[0]}")

    button.connect("clicked", on_big)
    canvas_label = Gtk.Label(label="Canvas clicks: 0")
    canvas = Gtk.EventBox()
    canvas.add(canvas_label)
    hits = [0]

    def on_canvas(_w, _e):
        hits[0] += 1
        canvas_label.set_text(f"Canvas clicks: {hits[0]}")

    canvas.connect("button-press-event", on_canvas)
    box.pack_start(button, True, True, 0)
    box.pack_start(canvas, True, True, 0)
    w.show_all()
elif MODE == "recreate":
    # "Recreate Window" destroys the window and opens an identical one; the count survives.
    clicks = [0]

    def build():
        w, box = window("Fixture Recreate", quit_on_close=False)
        count = Gtk.Button(label=f"Count: {clicks[0]}")

        def on_count(b):
            clicks[0] += 1
            b.set_label(f"Count: {clicks[0]}")

        def on_recreate(_b):
            w.destroy()
            GLib.timeout_add(200, lambda: build() and False)

        count.connect("clicked", on_count)
        again = Gtk.Button(label="Recreate Window")
        again.connect("clicked", on_recreate)
        box.pack_start(count, False, False, 0)
        box.pack_start(again, False, False, 0)
        w.show_all()

    build()
elif MODE == "form":
    # An empty "Name" entry and a hidden-text "Password" entry (ROLE_PASSWORD_TEXT); the label counts its characters.
    w, box = window("Fixture Form")
    name = Gtk.Entry()
    name.get_accessible().set_name("Name")
    password = Gtk.Entry(visibility=False)
    password.get_accessible().set_name("Password")
    length = Gtk.Label(label="Password length: 0")
    password.connect("changed", lambda e: length.set_text(f"Password length: {len(e.get_text())}"))
    for wid in (name, password, length):
        box.pack_start(wid, False, False, 0)
    w.show_all()
elif MODE in ("screensaver", "screensaver-hang"):
    # Owns the GNOME and freedesktop ScreenSaver names on the session bus; GetActive answers false. "Lock Screen"
    # makes it answer true for 4 s, or in screensaver-hang, stop answering at all, like a wedged locker.
    from gi.repository import Gio  # noqa: E402

    XML = (
        "<node><interface name='{0}'><method name='GetActive'><arg type='b' direction='out'/></method>"
        "</interface></node>"
    )
    active = [False]

    def on_call(_conn, _sender, _path, _iface, method, _params, invocation):
        if method != "GetActive":
            invocation.return_dbus_error("org.freedesktop.DBus.Error.UnknownMethod", method)
        elif not (active[0] and MODE == "screensaver-hang"):
            invocation.return_value(GLib.Variant("(b)", (active[0],)))

    def own(bus, path):
        info = Gio.DBusNodeInfo.new_for_xml(XML.format(bus)).interfaces[0]

        def acquired(conn, _name):
            conn.register_object(path, info, on_call, None, None)

        Gio.bus_own_name(Gio.BusType.SESSION, bus, Gio.BusNameOwnerFlags.NONE, acquired, None, None)

    own("org.gnome.ScreenSaver", "/org/gnome/ScreenSaver")
    own("org.freedesktop.ScreenSaver", "/org/freedesktop/ScreenSaver")
    w, box = window("Fixture Screensaver")
    count = Gtk.Button(label="Count: 0")
    clicks = [0]

    def on_count(b):
        clicks[0] += 1
        b.set_label(f"Count: {clicks[0]}")

    def on_lock(_b):
        active[0] = True
        if MODE == "screensaver":
            GLib.timeout_add(4000, lambda: active.__setitem__(0, False) or False)

    count.connect("clicked", on_count)
    lock = Gtk.Button(label="Lock Screen")
    lock.connect("clicked", on_lock)
    box.pack_start(count, False, False, 0)
    box.pack_start(lock, False, False, 0)
    w.show_all()
else:
    sys.exit(f"unknown mode {MODE}")

def on_usr1():
    w = MAIN_WINDOW[0]
    if w is not None:
        w.set_keep_above(True)
    return True


GLib.unix_signal_add(GLib.PRIORITY_DEFAULT, signal.SIGUSR1, on_usr1)
GLib.timeout_add(250, orphan_check)
GLib.timeout_add(300, ready)
Gtk.main()
