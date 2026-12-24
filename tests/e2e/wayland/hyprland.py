"""Exercise the native NDJSON driver against the isolated GTK fixture."""
import base64
import io
import json
import os
import subprocess
import sys
import time
from PIL import Image

driver = subprocess.Popen([os.environ["COMPUTAH_BIN"]], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)


def call(method, **params):
    driver.stdin.write(json.dumps(dict(request_id=method, method=method, params=params)) + "\n")
    driver.stdin.flush()
    while True:
        reply = json.loads(driver.stdout.readline())
        if reply.get("request_id") == method:
            assert reply["ok"], reply
            return reply["result"]


def read(image=False):
    return call("observe", lease_id=lease, disable_diffing=True, include_screenshot=image)


def act(view, action, **args):
    result = call("act", lease_id=lease, snapshot_id=view["snapshot_id"], kind=dict(action=action, **args))
    print(action, str(result)[:420], flush=True)
    assert result["delivery_mode"] == "background"
    assert result["effect"] in ("confirmed", "unverifiable")
    if action == "window_op":
        assert result["effect"] == "confirmed"
    time.sleep(.4)


def client():
    windows = json.loads(subprocess.check_output(["hyprctl", "-j", "clients"]))
    target, = [w for w in windows if w["pid"] == app["pid"]]
    return target


app, = [a for a in call("apps") if a["name"] == "ComputahFixture"]
lease = call("start", session_id="hypr", target_app=app["app_id"])["lease_id"]
view = read()
for operation, expected in [("maximize", 1), ("restore", 0)]:
    act(view, "window_op", operation={"op": operation})
    assert client()["fullscreen"] == expected, client()
    view = read()

# Give the seat to an unrelated app before exercising all background routes.
decoy = subprocess.Popen([sys.executable, "-c", """
import gi
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk
win = Gtk.Window(title="Unrelated")
win.connect("key-press-event", lambda *_: print("wrong recipient", flush=True))
win.show_all()
Gtk.main()
"""], stdout=subprocess.PIPE)
def active():
    return json.loads(subprocess.check_output(["hyprctl", "-j", "activewindow"]))["pid"]
for _ in range(100):
    if active() == decoy.pid:
        break
    time.sleep(.2)
assert active() == decoy.pid
view = read()
print(view["bounds"], view["tree_markdown"], flush=True)
button, = [e for e in view["elements"] if e["label"] == "Arm"]
act(view, "click", target=dict(kind="element", element_id=button["element_id"], element_token=button["element_token"]),
    button="left", click_count=1, modifiers=[])
view = read()
assert "Armed" in view["tree_markdown"]
assert active() == decoy.pid
act(view, "press_key", chord="F8")
view = read()
assert "Received F8" in view["tree_markdown"], view["tree_markdown"]
shot = read(True)["screenshot"]
image = Image.open(io.BytesIO(base64.b64decode(shot["data_url"].split(",")[1]))).convert("RGB")
green = sum(count for count, rgb in image.getcolors(image.width * image.height) if rgb == (33, 196, 123))
print("Verified PNG", image.size, green, flush=True)
assert green > 50000
assert active() == decoy.pid
decoy.terminate()
assert not decoy.communicate()[0], "unrelated window received a key"
driver.stdin.close()
print("Background app received F8 and retained green pixels. Unrelated app kept focus.")
