"""Background drags beside a working user: rows, a slider and drag-and-drop in GTK 3. Chromium must be refused.

The apps log what they received. Meanwhile another app stays in front while its text is typed and the user's own pointer
moves, both through the core devices. It must keep focus, every character and its pointer. It also accepts drops, so a
drag that leaks into it is seen. Usage: drag.py [number of drags to run beside the typing, default 40]
"""
import json, os, re, subprocess as sp, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

HERE = os.path.dirname(os.path.abspath(__file__))
LOG = "/tmp/events."


def gtk(role):
    import gi
    gi.require_version("Gtk", "3.0")
    gi.require_version("Gdk", "3.0")
    from gi.repository import Gdk, Gtk
    out = open(LOG + role, "a", buffering=1)
    def log(*words): print(time.monotonic(), *words, file=out)
    text = [Gtk.TargetEntry.new("text/plain", 0, 0)]
    win = Gtk.Window(title={"target": "Drag target", "front": "Front app", "plain": "Plain cover"}[role])
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6)
    if role == "target":
        rows = Gtk.ListStore(str)
        for name in "ABCDE": rows.append([name])
        tree = Gtk.TreeView(model=rows, reorderable=True, headers_visible=False)
        tree.append_column(Gtk.TreeViewColumn("", Gtk.CellRendererText(ypad=8), text=0))
        order = lambda: log("ROWS", "".join(r[0] or "?" for r in rows))
        rows.connect("row-deleted", lambda *_: order())
        source, zone = Gtk.Button(label="Source"), Gtk.Label(label="Zone")
        card = Gtk.EventBox(); words = Gtk.Label(label="Card one"); card.add(words)
        card.drag_source_set(Gdk.ModifierType.BUTTON1_MASK, text, Gdk.DragAction.COPY)
        card.connect("drag-data-get", lambda w, c, data, *_: data.set_text(words.get_text(), -1))
        # Another program can ask the list to show different content in the same row.
        import signal; from gi.repository import GLib
        GLib.unix_signal_add(GLib.PRIORITY_HIGH, signal.SIGUSR1, lambda: words.set_text("Card two") or True)
        # A busy app: SIGUSR2 makes every turn of its loop take 40 ms longer, or ends that.
        busy = []
        def toggle():
            if busy: GLib.source_remove(busy.pop())
            else: busy.append(GLib.timeout_add(1, lambda: time.sleep(.04) or True))
            return True
        GLib.unix_signal_add(GLib.PRIORITY_HIGH, signal.SIGUSR2, toggle)
        source.drag_source_set(Gdk.ModifierType.BUTTON1_MASK, text, Gdk.DragAction.COPY)
        source.connect("drag-data-get", lambda w, c, data, *_: data.set_text("payload", -1))
        source.connect("drag-begin", lambda *_: log("BEGIN")); source.connect("drag-end", lambda *_: log("END"))
        source.connect("drag-failed", lambda w, c, r: log("FAILED", r.value_nick))
        zone.set_size_request(-1, 60)
        slider = Gtk.Scale.new_with_range(Gtk.Orientation.HORIZONTAL, 0, 100, 1)
        slider.connect("value-changed", lambda s: log("SLIDER", int(s.get_value())))
        area = Gtk.DrawingArea(); area.set_size_request(-1, 70)
        area.add_events(Gdk.EventMask.BUTTON_PRESS_MASK | Gdk.EventMask.BUTTON_RELEASE_MASK | Gdk.EventMask.BUTTON1_MOTION_MASK)
        area.connect("button-press-event", lambda w, e: log("PRESS", int(e.x), int(e.y)))
        area.connect("button-release-event", lambda w, e: log("RELEASE", int(e.x), int(e.y)))
        for name, w in (("rows", tree), ("source", source), ("card", card), ("zone", zone), ("slider", slider), ("area", area)): box.pack_start(w, name == "rows", True, 0)
        def place(*_):
            boxes = {}
            for name, w in (("rows", tree), ("source", source), ("card", card), ("zone", zone), ("slider", slider), ("area", area)):
                x, y = w.translate_coordinates(win, 0, 0); a = w.get_allocation(); boxes[name] = [x, y, a.width, a.height]
            cells = [tree.get_cell_area(Gtk.TreePath(i), tree.get_column(0)) for i in range(len(rows))]
            boxes["cells"] = [boxes["rows"][1] + c.y + c.height // 2 for c in cells]
            json.dump(boxes, open("/tmp/layout.json", "w"))
        win.connect("size-allocate", lambda *_: __import__("gi").repository.GLib.idle_add(place)); drop = zone
        win.set_default_size(420, 520)
    else:
        drop = Gtk.Entry() if role == "front" else Gtk.Label(label="cover")
        if role == "front":
            # Move text out as it comes: an entry holds at most 65,535 characters.
            typed = open("/tmp/front.text", "a", buffering=1)
            def take(entry):
                if text := entry.get_text(): typed.write(text); typed.flush(); entry.set_text("")
            drop.connect("changed", take)
            win.connect("focus-out-event", lambda *_: log("FOCUS-OUT"))
        box.pack_start(drop, True, True, 0); win.set_default_size(420, 120)
        for w in (win,):
            w.add_events(Gdk.EventMask.BUTTON_PRESS_MASK | Gdk.EventMask.BUTTON_RELEASE_MASK)
            w.connect("button-press-event", lambda w, e: log("PRESS")); w.connect("button-release-event", lambda w, e: log("RELEASE"))
        win.connect("key-press-event", lambda w, e: log("ESCAPE") if e.keyval == Gdk.KEY_Escape else None)
    drop.drag_dest_set(Gtk.DestDefaults.ALL, text, Gdk.DragAction.COPY)
    drop.connect("drag-data-received", lambda w, c, x, y, data, *_: log("DROP", data.get_text()))
    if role == "plain":
        win.set_accept_focus(False); win.set_focus_on_map(False); win.set_keep_above(True)
        moves = open(LOG + "moves", "w", buffering=1)
        win.connect("configure-event", lambda w, e: print(time.monotonic(), e.x, e.y, e.width, e.height, file=moves))
    win.add(box); win.show_all()
    win.move(*{"target": (40, 40), "front": (900, 60), "plain": (900, 500)}[role]); Gtk.main()


if sys.argv[1:2] == ["--gtk"]: gtk(sys.argv[2]); sys.exit()

HTML = b"""<!doctype html><meta charset=utf-8><title>Drag target</title><style>div,input{position:absolute;left:20px;width:300px;height:50px;background:#ccc}</style>
<div id=source draggable=true style=top:20px>Source</div><div id=zone style=top:220px>Zone</div><input id=slider type=range min=0 max=100 value=0 style=top:340px>
<script>const $=i=>document.getElementById(i),log=(...w)=>fetch('/log',{method:'POST',body:w.join(' ')});
$('source').ondragstart=e=>{e.dataTransfer.setData('text/plain','payload');log('BEGIN')};$('source').ondragend=()=>log('END');
$('zone').ondragover=e=>e.preventDefault();$('zone').ondrop=e=>{e.preventDefault();log('DROP',e.dataTransfer.getData('text/plain'))};
$('slider').oninput=e=>log('SLIDER',e.target.value);
fetch('/layout',{method:'POST',body:JSON.stringify(Object.fromEntries(['source','zone','slider'].map(i=>{const r=$(i).getBoundingClientRect();return[i,[r.x,r.y,r.width,r.height]]}).concat([['inner',[innerWidth,innerHeight]]])))});
</script>"""


class Page(BaseHTTPRequestHandler):
    def log_message(self, *_): pass
    def do_GET(self): self.send_response(200); self.send_header("Content-Type", "text/html"); self.end_headers(); self.wfile.write(HTML)
    def do_POST(self):
        body = self.rfile.read(int(self.headers["Content-Length"])).decode()
        if self.path == "/layout": open("/tmp/web-layout.json", "w").write(body)
        else:
            with open(LOG + "web", "a") as f: print(time.monotonic(), body, file=f)
        self.send_response(204); self.end_headers()


failures = 0


def check(name, ok, detail=""):
    global failures
    failures += not ok
    print(f"{'ok  ' if ok else 'FAIL'} {name}: {detail}", flush=True)


def xdo(*args): return sp.run(["xdotool", *map(str, args)], text=True, capture_output=True).stdout.strip()
def seen(role, since=0.0): return [l.split(" ", 1)[1] for l in open(LOG + role).read().splitlines() if float(l.split()[0]) >= since]
def masters(): return [l for l in sp.run(["python3", "/test/masters.py"], text=True, capture_output=True).stdout.splitlines() if "Computah" in l]
def front(): return xdo("getactivewindow", "getwindowname")
def client_id(title):
    # Mutter also gives the surrounding frame the client's title.
    for _ in range(50):
        listed = sp.check_output(["xprop", "-root", "_NET_CLIENT_LIST"], text=True)
        clients = {int(x, 16) for x in re.findall(r"0x[0-9a-f]+", listed)}
        matches = clients.intersection(map(int, xdo("search", "--name", f"^{title}$").splitlines()))
        if matches:
            xid, = matches
            return xid
        time.sleep(.1)
    raise RuntimeError(f"No managed window named {title}")
def client(title):
    """Root position and size of a window's own area, without its frame."""
    info = sp.run(["xwininfo", "-id", str(client_id(title))], text=True, capture_output=True).stdout
    return [int(next(l for l in info.splitlines() if k in l).split(":")[1]) for k in ("Absolute upper-left X", "Absolute upper-left Y", "Width:", "Height:")]
def pointer(): return tuple(int(w.split("=")[1]) for w in xdo("getmouselocation", "--shell").splitlines()[:2])


class Driver:
    def __init__(self, pids):
        self.p = sp.Popen(["/computah", "--no-shared-daemon"], stdin=sp.PIPE, stdout=sp.PIPE, stderr=sp.DEVNULL, text=True)
        for _ in range(40):
            app = next((a for a in self.rpc("apps") if a["pid"] in pids), None)
            if app: break
            time.sleep(.3)
        assert app, "target app not listed"
        self.lease = self.rpc("start", session_id="drag", target_app=app["app_id"])["lease_id"]
    def rpc(self, method, **params):
        print(json.dumps(dict(method=method, request_id=str(time.time_ns()), params=params)), file=self.p.stdin, flush=True)
        while (reply := json.loads(self.p.stdout.readline())).get("type") == "event": pass
        if not reply.get("ok"): raise RuntimeError(json.dumps(reply)[:400])
        return reply["result"]
    def drag(self, a, b, between=None):
        """Drag between two root points, optionally changing the app after the read."""
        snap = self.rpc("observe", lease_id=self.lease, disable_diffing=True)
        w = next(x for x in self.rpc("windows", lease_id=self.lease) if x["window_id"] == snap["window_id"])["bounds"]
        at = lambda p: dict(kind="point", x=p[0] - w["x"], y=p[1] - w["y"])
        if between: between()
        began = time.monotonic()
        try: r = self.rpc("act", lease_id=self.lease, snapshot_id=snap["snapshot_id"], kind={"action": "drag", "from": at(a), "to": at(b)})
        except RuntimeError as e: r = {"effect": "error", "reason": str(e)}
        self.took = time.monotonic() - began
        return r


    def drag_labels(self, a, b, between=None):
        """Drag one text label onto another by reference, optionally changing the app after the read."""
        snap = self.rpc("observe", lease_id=self.lease, disable_diffing=True)
        ref = lambda name: next({"kind": "element", **{k: e[k] for k in ("element_id", "element_token")}} for e in snap["elements"] if e.get("label") == name)
        ends = {"from": ref(a), "to": ref(b)}
        if between: between()
        try: return self.rpc("act", lease_id=self.lease, snapshot_id=snap["snapshot_id"], kind={"action": "drag", **ends})
        except RuntimeError as e: return {"effect": "error", "reason": str(e)}


def why(r): return f"{r.get('effect')} {r.get('reason') or ''}"[:230]


def tree(root):
    out = {root}
    while True:
        more = {int(l.split()[0]) for l in sp.check_output(["ps", "-eo", "pid=,ppid="], text=True).splitlines() if int(l.split()[1]) in out} - out
        if not more: return out
        out |= more


def start(*args):
    return sp.Popen(["python3", __file__, "--gtk", *args], stderr=sp.DEVNULL)


def spot(layout, name, fx=.5, fy=.5):
    x, y, w, h = layout[name]
    return round(x + w * fx), round(y + h * fy)


def cover_after(event, role, since, at, size=(420, 120)):
    """Bring the front app's window over a point once the drag has reached the app, as a user might."""
    for _ in range(600):
        if any(l.startswith(event) for l in seen(role, since)): break
        time.sleep(.005)
    time.sleep(.05)
    xdo("windowmove", cover, max(0, at[0] - size[0] // 2), max(0, at[1] - size[1] // 2), "windowraise", cover)


def uncover():
    xdo("windowsize", cover, 420, 120, "windowmove", cover, 900, 500); time.sleep(.3)


def suite(name, drv, layout, role):
    log = lambda since: seen(role, since)
    home = pointer()
    now = time.monotonic(); r = drv.drag(spot(layout, "source"), spot(layout, "zone")); time.sleep(.3)
    check(f"{name} drag and drop", "DROP payload" in log(now) and r["effect"] == "unverifiable", f"{why(r)} saw={log(now)} {drv.took:.2f}s")
    now = time.monotonic(); r = drv.drag(spot(layout, "slider", .03), spot(layout, "slider", .8)); time.sleep(.3)
    value = [int(l.split()[1]) for l in log(now) if l.startswith("SLIDER")]
    check(f"{name} slider", bool(value) and 65 <= value[-1] <= 95, f"{why(r)} ended at {value[-1:]}")
    if "rows" in layout:
        x, cells = layout["rows"][0] + 60, layout["cells"]
        now = time.monotonic(); r = drv.drag((x, cells[0]), (x, cells[2] + 8)); time.sleep(.3)
        check(f"{name} row reorder", [l for l in log(now) if l.startswith("ROWS")][-1:] in (["ROWS BACDE"], ["ROWS BCADE"]), f"{why(r)} {log(now)[-1:]}")
        now = time.monotonic(); r = drv.drag_labels("Card one", "Zone"); time.sleep(.3)
        check(f"{name} text dragged by reference", "DROP Card one" in log(now), f"{why(r)} saw={log(now)}")
        now = time.monotonic(); r = drv.drag_labels("Card one", "Zone", lambda: (os.kill(apps[0].pid, 10), time.sleep(.4))); time.sleep(.3)
        check(f"{name} reused row refused", r["effect"] == "refused" and "changed since" in why(r) and not log(now), f"{why(r)} saw={log(now)}")
        # Another window lies over the middle of both, as when apps overlap. The visible part still works.
        zx, zy, zw, zh = layout["zone"]; xdo("windowmove", cover, zx + round(zw * .4), round(layout["card"][1] - 10), "windowraise", cover); time.sleep(.3)
        now = time.monotonic(); r = drv.drag_labels("Card two", "Zone"); time.sleep(.3)
        check(f"{name} half-covered text dragged by its visible part", "DROP Card two" in log(now) and not seen("plain", now), f"{why(r)} saw={log(now)} cover={seen('plain', now)}")
        uncover()
    # The destination is covered before the drag: nothing may be sent.
    cover_after("", role, 0, spot(layout, "zone")); time.sleep(.3); now = time.monotonic()
    r = drv.drag(spot(layout, "source"), spot(layout, "zone")); time.sleep(.3)
    check(f"{name} covered destination refused", r["effect"] == "refused" and re.search(r"covers x \d+ to \d+, y \d+ to \d+ of this window", why(r)) and not log(now), f"{why(r)} saw={log(now)}")
    uncover()
    # A window arrives over the destination while the button is down: cancelled, and dropped on neither app.
    for i in range(5):
        now = time.monotonic(); other = threading.Thread(target=cover_after, args=("BEGIN", role, now, spot(layout, "zone"))); other.start()
        r = drv.drag(spot(layout, "source"), spot(layout, "zone")); other.join(); time.sleep(.5)
        drops = [l for l in log(now) if l.startswith("DROP")]; leaked = seen("plain", now)
        check(f"{name} covered mid-drag {i + 1}", r["effect"] == "partial" and not drops and not leaked and "END" in log(now), f"{why(r)} saw={log(now)} cover={leaked}")
        uncover()
    # The whole app is covered, so there is no way back to the start.
    for i in range(3):
        xdo("windowsize", cover, 700, 800, "windowmove", cover, 700, 20); time.sleep(.4)
        now = time.monotonic(); other = threading.Thread(target=cover_after, args=("BEGIN", role, now, spot(layout, "source"), (700, 800))); other.start()
        r = drv.drag(spot(layout, "source"), spot(layout, "zone")); other.join(); time.sleep(.5)
        leaked = seen("plain", now)
        check(f"{name} whole app covered mid-drag {i + 1}", r["effect"] == "partial" and not leaked and not [l for l in log(now) if l.startswith("DROP")] and "END" in log(now), f"{why(r)} saw={log(now)} cover={seen('plain', now)} moved={seen('moves', now)}")
        uncover()
    now = time.monotonic(); r = drv.drag(spot(layout, "source"), spot(layout, "zone")); time.sleep(.3)
    check(f"{name} works again after a cancel", "DROP payload" in log(now), why(r))
    check(f"{name} user untouched", front() == "Front app" and pointer() == home and not seen("front"), f"front={front()} pointer={pointer()} was={home} saw={seen('front')}")


def interrupted(name, drv, layout, role, pids):
    """End control, then kill the driver, while the button is down. Neither may drop, or leave a pointer or a stuck drag."""
    a, b, home = spot(layout, "source"), spot(layout, "zone"), pointer()
    def once_dragging(since, act):
        for _ in range(600):
            if "BEGIN" in seen(role, since): break
            time.sleep(.005)
        act()
    def run(drv, act):
        now = time.monotonic(); other = threading.Thread(target=once_dragging, args=(now, act)); other.start()
        try: drv.drag(a, b)
        except ValueError: pass  # the driver died without answering
        other.join(); time.sleep(.6); return now
    def stop(): print(json.dumps(dict(method="stop", request_id="stop", params=dict(lease_id=drv.lease))), file=drv.p.stdin, flush=True)
    now = run(drv, stop); saw = seen(role, now)
    check(f"{name} stopped mid-drag", "END" in saw and "DROP payload" not in saw and not masters(), f"saw={saw} left={masters()}")
    drv.p.kill(); drv.p.wait(); drv = Driver(pids); now = run(drv, lambda: drv.p.kill())
    drv = Driver(pids); time.sleep(.3); saw = seen(role, now)
    check(f"{name} next driver ends a dead one's drag", "END" in saw and "DROP payload" not in saw and not masters(), f"saw={saw} left={masters()}")
    now = time.monotonic(); r = drv.drag(a, b); time.sleep(.3)
    check(f"{name} drags after both", "DROP payload" in seen(role, now) and front() == "Front app" and pointer() == home and not seen("front"), f"{why(r)} front={front()} saw={seen('front')}")
    return drv


def slow_app(name, drv, layout, role, count=8):
    """The app needs far longer than usual for each event. It still gets every drop, and outlives the pointer."""
    os.kill(apps[0].pid, 12); time.sleep(.3); dropped, bad = 0, []
    for i in range(count):
        now = time.monotonic(); r = drv.drag(spot(layout, "source"), spot(layout, "zone"))
        for _ in range(60):
            if "END" in seen(role, now): break
            time.sleep(.05)
        time.sleep(.2); ok = "DROP payload" in seen(role, now); dropped += ok
        if not ok: bad.append((i, why(r), seen(role, now)))
    x, cells = layout["rows"][0] + 60, layout["cells"]
    for i in range(4): drv.drag((x, cells[0]), (x, cells[2] + 8)); time.sleep(.2)
    alive = apps[0].poll() is None
    if alive: os.kill(apps[0].pid, 12)
    check(f"{name} drags in a slow app", not bad and alive, f"{dropped}/{count} dropped, app {'alive' if alive else 'CRASHED'} {bad[:2]}")
    time.sleep(1)


def frozen_app(name, drv, layout, role):
    """The app stops altogether mid-drag. The pointer must stay until it wakes, or GTK crashes on its events."""
    a, b, now = spot(layout, "source"), spot(layout, "zone"), time.monotonic()
    r = drv.drag(a, b, lambda: os.kill(apps[0].pid, 19)); kept = masters(); took = drv.took
    os.kill(apps[0].pid, 18)
    for _ in range(100):
        if not masters(): break
        time.sleep(.1)
    time.sleep(.5); alive = apps[0].poll() is None
    check(f"{name} app frozen mid-drag", r["effect"] == "partial" and kept and not masters() and alive and "DROP payload" not in seen(role, now),
          f"{why(r)} {took:.1f}s app {'alive' if alive else 'CRASHED'} kept={len(kept)} left={masters()} saw={seen(role, now)}")
    now = time.monotonic(); r = drv.drag(a, b); time.sleep(.3)
    check(f"{name} drags once it is awake", "DROP payload" in seen(role, now), f"{why(r)} saw={seen(role, now)}")


def beside_typing(name, drv, layout, role, count):
    """Run drags while the user types without pause and moves their pointer inside their own window."""
    stop, sent, off = threading.Event(), [], []
    letters = "abcdefghijklmnopqrstuvwxyz0123456789"
    def work():
        i = 0
        while not stop.is_set():
            key = letters[i % len(letters)]; at = (950 + i * 7 % 150, 90 + i * 3 % 60)
            xdo("key", "--delay", 0, key); sent.append(key)
            xdo("mousemove", *at)
            if (got := pointer()) != at: off.append((at, got))
            i += 1
    before = open("/tmp/front.text").read()
    now, user, took, bad = time.monotonic(), threading.Thread(target=work, daemon=True), [], []
    user.start()
    for i in range(count):
        mark = time.monotonic(); r = drv.drag(spot(layout, "source"), spot(layout, "zone")); took.append(drv.took)
        for _ in range(100):
            if "DROP payload" in seen(role, mark): break
            time.sleep(.01)
        else: bad.append((i, why(r)))
    stop.set(); user.join()
    want = before + "".join(sent); took.sort()
    for _ in range(100):  # let the app finish reading what was typed
        time.sleep(.1); text = open("/tmp/front.text").read()
        if len(text) >= len(want): break
    p = lambda q: took[min(len(took) - 1, int(len(took) * q))]
    check(f"{name} {count} drags beside typing", not bad, f"{count - len(bad)}/{count} dropped, p50 {p(.5):.3f}s p95 {p(.95):.3f}s {bad[:3]}")
    check(f"{name} typing beside drags", text == want and not off and not seen("front", now), f"{len(sent)} keys, {len(text) - len(before)} received{'' if text == want else ', DIFFERENT TEXT'}; {len(off)} pointer jumps; front saw {seen('front', now)[:3]}")


count = int(sys.argv[1]) if sys.argv[1:] else 40
for role in ("target", "front", "plain", "web"): open(LOG + role, "w").close()
open("/tmp/front.text", "w").close()
server = ThreadingHTTPServer(("127.0.0.1", 0), Page); threading.Thread(target=server.serve_forever, daemon=True).start()
apps = [start("target")]; time.sleep(2)
drv = Driver({apps[0].pid})
apps += [start("plain")]; time.sleep(1); apps += [start("front")]; time.sleep(1.5)
if os.environ.get("WM") == "gnome-shell" and not front(): xdo("key", "Escape")
xdo("windowactivate", client_id("Front app")); xdo("mousemove", 1000, 100); time.sleep(.4)
assert front() == "Front app", "typing fixture must hold focus before the first drag"
open(LOG + "front", "w").close()
cover = client_id("Plain cover")
X, Y, _, _ = client("Drag target")
raw = json.load(open("/tmp/layout.json"))
layout = {k: [y + Y for y in v] if k == "cells" else [v[0] + X, v[1] + Y, *v[2:]] for k, v in raw.items()}
suite("gtk3", drv, layout, "target"); drv = interrupted("gtk3", drv, layout, "target", {apps[0].pid}); slow_app("gtk3", drv, layout, "target"); frozen_app("gtk3", drv, layout, "target"); beside_typing("gtk3", drv, layout, "target", count)
drv.p.kill(); apps[0].kill(); apps[0].wait(); time.sleep(.5)
web = sp.Popen(["chromium", "--no-sandbox", "--disable-gpu", "--user-data-dir=/tmp/chromium", "--no-first-run", "--window-position=40,40",
                "--window-size=500,560", "--force-renderer-accessibility", f"--app=http://127.0.0.1:{server.server_port}/"], stdout=sp.DEVNULL, stderr=sp.DEVNULL)
for _ in range(60):
    if os.path.exists("/tmp/web-layout.json"): break
    time.sleep(.5)
time.sleep(2); web_drv = Driver(tree(web.pid))
xdo("windowactivate", client_id("Front app")); time.sleep(.5); open(LOG + "front", "w").close()
raw = json.load(open("/tmp/web-layout.json")); (iw, ih), (X, Y, W, H) = raw.pop("inner"), client("Drag target")
layout = {k: [v[0] + X + (W - iw) / 2, v[1] + Y + H - ih, *v[2:]] for k, v in raw.items()}
home, now = pointer(), time.monotonic()
for a, b in (("source", "zone"), ("slider", "zone")):
    r = web_drv.drag(spot(layout, a), spot(layout, b)); time.sleep(.3)
    # It takes the keyboard focus from the user when a second pointer presses, and starts no drag.
    check(f"chromium {a} refused", r["effect"] == "refused" and "foreground()" in why(r) and not seen("web", now), why(r))
check("chromium user untouched", front() == "Front app" and pointer() == home and not seen("front"), f"saw={seen('front')}")
time.sleep(.5); check("no pointer left behind", not masters(), masters())
for pid in tree(web.pid): 
    try: os.kill(pid, 9)
    except ProcessLookupError: pass
for p in (*apps[1:], web_drv.p): p.kill()
print(f"{failures} failed", flush=True); sys.exit(bool(failures))
