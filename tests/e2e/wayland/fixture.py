import os
import gi

gi.require_version("Gdk", "3.0")
gi.require_version("Gtk", "3.0")
from gi.repository import Gdk, GLib, Gtk

GLib.set_prgname("ComputahFixture")
GLib.set_application_name("ComputahFixture")
window = Gtk.Window(title="ComputahFixture")
assert Gdk.Display.get_default().get_name() == os.environ["WAYLAND_DISPLAY"]
window.set_default_size(540, 300)
box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
button = Gtk.Button(label="Arm")
status = Gtk.Label(label="Ready")


css = Gtk.CssProvider()
css.load_from_data(b"label.received { background: #21c47b; color: black; }")
status.get_style_context().add_provider(css, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION)


def arm(*_):
    print("GTK clicked", flush=True)
    if status.get_text() == "Received F8":
        status.set_text("Pointer received")
    else:
        status.set_text("Armed")


def key(_, event):
    if event.keyval == Gdk.KEY_F8 and status.get_text() == "Armed":
        print("GTK received F8", flush=True)
        status.set_text("Received F8")
        status.get_style_context().add_class("received")
    if event.keyval == Gdk.KEY_k:
        print("GTK typed k", flush=True)
    if event.keyval == Gdk.KEY_F9:
        print("GTK received F9", flush=True)
    if event.keyval == Gdk.KEY_F10:
        decoy = Gtk.Window(title="Decoy")
        decoy.set_default_size(540, 300)
        decoy.add(Gtk.Label(label="Wrong window"))
        decoy.show_all()
        GLib.timeout_add(2000, decoy.destroy)


def pointer(_, event):
    print(f"GTK pointer {event.button} at {event.x},{event.y}", flush=True)


def move(_, event):
    print(f"GTK motion {event.x},{event.y} held={bool(event.state & Gdk.ModifierType.BUTTON1_MASK)}", flush=True)


def wheel(_, event):
    print(f"GTK scroll {event.direction}", flush=True)


window.add_events(Gdk.EventMask.POINTER_MOTION_MASK | Gdk.EventMask.SCROLL_MASK | Gdk.EventMask.BUTTON_PRESS_MASK)
window.connect("motion-notify-event", move)
window.connect("scroll-event", wheel)
button.connect("button-press-event", pointer)
button.connect("clicked", arm)
window.connect("key-press-event", key)
box.add(button)
box.pack_start(status, True, True, 0)
window.add(box)
window.show_all()
GLib.idle_add(lambda: print("READY", flush=True))
Gtk.main()
