import os
import time
import dbus


def test_keyboard():
    bus = dbus.SessionBus()
    name = "org.gnome.Mutter.RemoteDesktop"
    daemon = bus.get_object("org.freedesktop.DBus", "/org/freedesktop/DBus")
    pid = daemon.GetConnectionUnixProcessID(name, dbus_interface="org.freedesktop.DBus")
    if pid != int(os.environ["TEST_SHELL_PID"]):
        raise RuntimeError("Refusing to operate another compositor")
    remote = dbus.Interface(bus.get_object(name, "/org/gnome/Mutter/RemoteDesktop"), name)
    seat = dbus.Interface(bus.get_object(name, remote.CreateSession()), name + ".Session")
    seat.Start()
    return seat


if __name__ == "__main__":
    seat = test_keyboard()
    seat.NotifyKeyboardKeysym(0xff1b, True)
    seat.NotifyKeyboardKeysym(0xff1b, False)
    time.sleep(.5)
    print("READY", flush=True)
    time.sleep(120)
