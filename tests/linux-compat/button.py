"""Report a real widget activation independently of the driver's response."""
import sys

def clicked(*_):
    print("activated", flush=True)

toolkit = sys.argv[1]
if toolkit == "qt":
    from PyQt6.QtWidgets import QApplication, QPushButton, QVBoxLayout, QWidget
    app = QApplication([])
    window = QWidget()
    window.setWindowTitle("Compatibility")
    layout = QVBoxLayout(window)
    button = QPushButton("Activate probe")
    button.clicked.connect(clicked)
    layout.addWidget(button)
    window.resize(400, 240)
    window.show()
    app.exec()
else:
    import gi
    gi.require_version("Gtk", toolkit[-1] + ".0")
    from gi.repository import GLib, Gtk
    window = Gtk.Window(title="Compatibility")
    window.set_default_size(400, 240)
    button = Gtk.Button(label="Activate probe")
    button.connect("clicked", clicked)
    if toolkit == "gtk4":
        window.set_child(button)
        window.present()
    else:
        window.add(button)
        window.show_all()
    GLib.MainLoop().run()
