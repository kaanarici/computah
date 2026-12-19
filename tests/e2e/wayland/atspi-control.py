"""Check the isolated fixture's GTK bridge after the Computah run."""
import pyatspi as spi


def tree(node):
    yield node
    for child in node:
        yield from tree(child)


window, = (frame for app in spi.Registry.getDesktop(0) for frame in app
           if frame.name == "ComputahFixture")
button, = (node for node in tree(window)
           if node.getRoleName() == "push button" and node.name == "Arm")
assert button.queryAction().doAction(0)
