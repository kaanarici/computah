#!/usr/bin/env python3
"""Minimal GTK3 + AT-SPI2 test fixture for Linux live E2E tests."""

import gi

gi.require_version("Gtk", "3.0")
from gi.repository import Gtk


def main() -> None:
    window = Gtk.Window(title="CI GTK Test")
    window.set_default_size(640, 420)
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=12)
    label = Gtk.Label(label="Clicks: 0")
    button = Gtk.Button(label="Increment Counter")
    combo = Gtk.ComboBoxText()
    combo.get_accessible().set_name("Region")
    for item in ("Alpha", "Beta", "Gamma"):
        combo.append_text(item)
    combo.set_active(0)
    combo_label = Gtk.Label(label="Region: Alpha")

    def on_combo_changed(widget) -> None:
        combo_label.set_text(f"Region: {widget.get_active_text() or ''}")

    combo.connect("changed", on_combo_changed)
    entry = Gtk.TextView()
    entry.get_accessible().set_name("Notes")
    count = [0]

    def on_click(_widget) -> None:
        count[0] += 1
        label.set_text(f"Clicks: {count[0]}")

    button.connect("clicked", on_click)
    box.pack_start(label, False, False, 0)
    box.pack_start(button, False, False, 0)
    box.pack_start(combo, False, False, 0)
    box.pack_start(combo_label, False, False, 0)
    box.pack_start(entry, True, True, 0)
    window.add(box)
    window.connect("destroy", Gtk.main_quit)
    window.show_all()
    Gtk.main()


if __name__ == "__main__":
    main()
