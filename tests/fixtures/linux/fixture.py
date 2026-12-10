#!/usr/bin/env python3
"""GTK3 fixture for scenarios/. Usage: fixture.py <insert|list|modal|coords|recreate>. Prints READY once shown."""

import os
import sys

import gi

gi.require_version("Gtk", "3.0")
from gi.repository import GLib  # noqa: E402

GLib.set_prgname("ComputahFixture")
GLib.set_application_name("ComputahFixture")
from gi.repository import Gtk  # noqa: E402

MODE = sys.argv[1] if len(sys.argv) > 1 else "list"
PARENT = os.getppid()


def window(title, quit_on_close=True):
    w = Gtk.Window(title=title)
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


if MODE == "insert":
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
else:
    sys.exit(f"unknown mode {MODE}")

GLib.timeout_add(250, orphan_check)
GLib.timeout_add(300, ready)
Gtk.main()
