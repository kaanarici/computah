"""Operate only GNOME's Remote Desktop dialog on the test session's AT-SPI bus."""
import time
import dbus
import pyatspi as spi


def tree(node):
    yield node
    for child in node:
        yield from tree(child)


def find(role, name):
    for _ in range(200):
        for app in spi.Registry.getDesktop(0):
            if app.name != "xdg-desktop-portal-gnome":
                continue
            for frame in app:
                if frame.name == "Remote Desktop":
                    for node in tree(frame):
                        if node.name == name and node.getRoleName() == role:
                            return node
        time.sleep(.05)
    raise RuntimeError(f"GNOME Remote Desktop dialog missing {role} {name}")


interaction = find("check box", "Allow Remote Interaction")
if not interaction.getState().contains(spi.STATE_CHECKED):
    assert interaction.queryAction().doAction(0)
assert find("page tab", "Application Window").queryAction().doAction(0)
item = find("list item", "ComputahFixture")
# GTK4 exposes no AT-SPI action on this list item. Navigate the dialog with
# Mutter's virtual keyboard, and only select the named, focused fixture.
bus = dbus.SessionBus()
name = "org.gnome.Mutter.RemoteDesktop"
remote = dbus.Interface(bus.get_object(name, "/org/gnome/Mutter/RemoteDesktop"), name)
seat = dbus.Interface(bus.get_object(name, remote.CreateSession()), name + ".Session")
seat.Start()


def press(keysym):
    seat.NotifyKeyboardKeysym(keysym, True)
    seat.NotifyKeyboardKeysym(keysym, False)
    time.sleep(.1)


for _ in range(12):
    if item.getState().contains(spi.STATE_FOCUSED):
        break
    press(0xff09)  # Tab
assert item.getState().contains(spi.STATE_FOCUSED)
if not item.getState().contains(spi.STATE_SELECTED):
    press(0x20)  # Space
seat.Stop()
assert interaction.getState().contains(spi.STATE_CHECKED)
assert item.getState().contains(spi.STATE_SELECTED)
assert find("push button", "Share").queryAction().doAction(0)
print("Granted remote interaction and ComputahFixture window sharing")
