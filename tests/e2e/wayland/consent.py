"""Operate only GNOME's Remote Desktop dialog on the test session's AT-SPI bus."""
import time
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
monitor = find("toggle button", "MetaVendor")
if not monitor.getState().contains(spi.STATE_PRESSED):
    assert monitor.queryAction().doAction(0)
time.sleep(.4)
assert interaction.getState().contains(spi.STATE_CHECKED)
assert monitor.getState().contains(spi.STATE_PRESSED)
assert find("push button", "Share").queryAction().doAction(0)
print("Granted remote interaction and virtual monitor sharing")
