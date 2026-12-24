"""Types into real Linux web fields and compares the driver's receipt with what the page itself reports.

The page posts its own field values to a loopback server, so a wrong receipt cannot vouch for itself. A second app
stays in front with its own entry: it must keep focus during background input and must never receive a character.
"""
import json, os, subprocess as sp, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPTS = "İıŞğçü ßÄö é ^´ e\u0301 📦👩🏽‍💻𠮷 العربية عَرَبِيّ עִבְרִית 中文 日本語"
MORE = "終📦"
FIELDS = {"Language field": "one", "Notes field": "notes", "Rich field": "rich", "Rewriting field": "rewrite",
          "Jumping field": "jump", "Decoy field": "decoy", "Secret box": "secret"}

if sys.argv[1:2] == ["--webkit"]:
    import gi
    gi.require_version("Gtk", "3.0"); gi.require_version("WebKit2", "4.1")
    from gi.repository import Gtk, WebKit2
    win, view = Gtk.Window(title="Language Check"), WebKit2.WebView()
    win.set_default_size(700, 560); win.add(view); view.load_uri(sys.argv[2]); win.show_all(); Gtk.main(); sys.exit()
if sys.argv[1:2] == ["--front"]:
    import gi
    gi.require_version("Gtk", "3.0")
    from gi.repository import Gtk
    win, entry = Gtk.Window(title="Front app"), Gtk.Entry()
    entry.connect("changed", lambda e: open("/tmp/front.text", "w").write(e.get_text()))
    win.set_default_size(300, 80); win.add(entry); win.show_all(); win.move(1000, 700); Gtk.main(); sys.exit()

state, lock = {}, threading.Lock()


class Page(BaseHTTPRequestHandler):
    def log_message(self, *_): pass
    def do_GET(self):
        body = open(f"{HERE}/page.html", "rb").read()
        self.send_response(200); self.send_header("Content-Type", "text/html"); self.end_headers(); self.wfile.write(body)
    def do_POST(self):
        with lock: state.update(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
        self.send_response(204); self.end_headers()


server = ThreadingHTTPServer(("127.0.0.1", 0), Page)
threading.Thread(target=server.serve_forever, daemon=True).start()
PAGE = f"http://127.0.0.1:{server.server_port}/"
ENGINES = {
    "webkit": ["python3", __file__, "--webkit", PAGE],
    "chromium": ["chromium", "--no-sandbox", "--disable-gpu", "--user-data-dir=/tmp/chromium", "--no-first-run",
                 "--disable-background-networking", "--force-renderer-accessibility", f"--app={PAGE}"],
    "electron": ["/opt/electron/node_modules/electron/dist/electron", "--no-sandbox", "--disable-gpu",
                 "--force-renderer-accessibility", f"{HERE}/electron.cjs"],
}
failures = 0
PRIVATE = os.environ.get("COMPUTAH_XVFB_PRIVATE") == "1"


def check(engine, name, ok, detail):
    global failures
    failures += not ok
    print(f"{'ok  ' if ok else 'FAIL'} {engine} {name}: {detail}", flush=True)


def front(): return sp.run(["xdotool", "getactivewindow", "getwindowname"], text=True, capture_output=True).stdout.strip()
def raw(field): time.sleep(.3); return state.get(FIELDS[field], "").replace("\u00a0", " ")


def interrupt():
    """Bring the other app forward once the page has received the first characters."""
    for _ in range(400):
        if state.get("one"): break
        time.sleep(.01)
    sp.run(["xdotool", "search", "--name", "^Front app$", "windowactivate"], capture_output=True)


class Driver:
    def __init__(self):
        self.p = sp.Popen(["/computah", "--no-shared-daemon"], stdin=sp.PIPE, stdout=sp.PIPE, stderr=sp.DEVNULL, text=True)
    def rpc(self, method, **params):
        print(json.dumps(dict(method=method, request_id=str(time.time_ns()), params=params)), file=self.p.stdin, flush=True)
        reply = json.loads(self.p.stdout.readline())
        while reply.get("type") == "event": reply = json.loads(self.p.stdout.readline())
        if not reply.get("ok"): raise RuntimeError(json.dumps(reply, ensure_ascii=False)[:400])
        return reply["result"]
    def attach(self, pids):
        for _ in range(40):
            app = next((a for a in self.rpc("apps") if a["pid"] in pids), None)
            if app:
                self.lease = self.rpc("start", session_id="check", target_app=app["app_id"])["lease_id"]
                return
            time.sleep(.5)
        raise RuntimeError(f"app not listed: {self.rpc('apps')}")
    def observe(self): return self.rpc("observe", lease_id=self.lease, disable_diffing=True)
    def field(self, label):
        for _ in range(20):
            snap = self.observe()
            node = next((e for e in snap["elements"] if e.get("label") == label), None)
            if node:
                self.window = snap["window_id"]
                return snap["snapshot_id"], node
            time.sleep(.5)
        raise RuntimeError(f"{label} not in tree:\n{snap.get('tree_markdown')}")
    def act(self, label, **kind):
        snap, node = self.field(label)
        target = {k: node[k] for k in ("element_id", "element_token")}
        try: return self.rpc("act", lease_id=self.lease, snapshot_id=snap, kind=dict(kind, target=target))
        except RuntimeError as e: return {"effect": "error", "reason": str(e)}
    def untargeted(self, text):
        snap = self.observe()["snapshot_id"]
        try: return self.rpc("act", lease_id=self.lease, snapshot_id=snap, kind=dict(action="type_text", text=text, newline_mode="enter"))
        except RuntimeError as e: return {"effect": "error", "reason": str(e)}
    def read(self, label):
        snap, node = self.field(label)
        try: return self.rpc("read_text", lease_id=self.lease, snapshot_id=snap, target={k: node[k] for k in ("element_id", "element_token")})["text"]
        except RuntimeError as e: return f"<{e}>"


def tree_pids(root):
    out = {root}
    while True:
        more = {int(l.split()[0]) for l in sp.check_output(["ps", "-eo", "pid=,ppid="], text=True).splitlines() if int(l.split()[1]) in out} - out
        if not more: return out
        out |= more


def why(r): return f"{r.get('effect')} {r.get('reason') or ''}".strip()


def run(engine):
    state.clear()
    open("/tmp/front.text", "w").close()
    env = dict(os.environ, PAGE=PAGE)
    target = sp.Popen(ENGINES[engine], env=env, stdout=sp.DEVNULL, stderr=open(f"/tmp/{engine}.log", "w"))
    drv = Driver()
    cover = None
    try:
        for _ in range(60):
            if state: break
            time.sleep(.5)
        assert state, f"page never loaded: {open(f'/tmp/{engine}.log').read()[-600:]}"
        time.sleep(1)
        drv.attach(tree_pids(target.pid))
        drv.field("Language field")
        cover = sp.Popen(["python3", __file__, "--front"], stderr=sp.DEVNULL)
        for _ in range(40):
            if front() == "Front app": break
            time.sleep(.25)
        assert front() == "Front app", front()
        for mode in ("background", "foreground"):
            typed = mode == "foreground" or PRIVATE
            for label in ("Language field", "Notes field", "Rich field"):
                if mode == "foreground": drv.rpc("foreground", lease_id=drv.lease, reason="typing", duration_ms=8000)
                before = raw(label)
                for step, want, kind in (("replace", (SCRIPTS,), dict(action="set_value", value=SCRIPTS)),
                                         ("insert", (SCRIPTS + MORE, MORE + SCRIPTS), dict(action="type_text", text=MORE, newline_mode="enter"))):
                    r = drv.act(label, **kind)
                    page, seen = raw(label), drv.read(label)
                    # Neither engine offers AT-SPI EditableText, so on a shared desktop background text must be refused untouched.
                    ok = r["effect"] == "confirmed" and page == seen and page in want if typed else r["effect"] == "refused" and page == before
                    check(engine, f"{mode} {step} {label}", ok, f"{why(r)} page={page!r} read={seen!r}")
                if not typed: check(engine, f"front app kept focus after {label}", front() == "Front app", front())
            for label in ("Rewriting field", "Jumping field"):
                if mode == "foreground": drv.rpc("foreground", lease_id=drv.lease, reason="typing", duration_ms=8000)
                for kind in (dict(action="type_text", text="abc", newline_mode="enter"), dict(action="set_value", value="abc")):
                    held = raw("Decoy field")
                    r = drv.act(label, **kind)
                    page, decoy = raw(label), raw("Decoy field")
                    check(engine, f"{mode} {kind['action']} no false success {label}", (r["effect"] != "confirmed" or page == "abc") and decoy == held, f"{why(r)} page={page!r} decoy={decoy!r}")
            r = drv.act("Secret box", action="type_text", text="hunter2", newline_mode="enter")
            check(engine, f"{mode} password refused", r["effect"] == "refused" and raw("Secret box") == "", why(r))
            snap, node = drv.field("Secret box")
            b, w = node["bounds"], next(x for x in drv.rpc("windows", lease_id=drv.lease) if x["window_id"] == drv.window)["bounds"]
            point = dict(kind="point", x=b["x"] - w["x"] + b["width"] / 2, y=b["y"] - w["y"] + b["height"] / 2)
            try: r = drv.rpc("act", lease_id=drv.lease, snapshot_id=snap, kind=dict(action="click", target=point, button="left", click_count=1, modifiers=[]))
            except RuntimeError as e: r = {"effect": "error", "reason": str(e)}
            check(engine, f"{mode} password point", r["effect"] == "refused" and "password" in why(r) or mode == "foreground", f"{why(r)} active={state.get('active')}")
            r = drv.untargeted("hunter2")
            check(engine, f"{mode} no typing into a focused password", raw("Secret box") == "" and r["effect"] != "confirmed", f"{why(r)} active={state.get('active')}")
            if mode == "foreground":
                drv.rpc("foreground", lease_id=drv.lease, reason="typing", duration_ms=8000)
                drv.act("Language field", action="set_value", value="")
                other = threading.Thread(target=interrupt)
                other.start()
                r = drv.act("Language field", action="type_text", text="long text " * 200, newline_mode="enter")
                other.join()
                typed = len(raw("Language field"))
                # Interrupted or not (an engine may report its first character late), the receipt must match the page.
                ok = typed == 2000 if r["effect"] == "confirmed" else r["effect"] == "partial" and 0 < typed < 2000
                check(engine, "another app takes focus while typing", ok, f"{why(r)} typed={typed}")
                try: drv.rpc("end_foreground", lease_id=drv.lease)
                except RuntimeError as e: print("note", e)
        text = open("/tmp/front.text").read()
        check(engine, "no text reached the front app", text == "", repr(text))
    except (AssertionError, RuntimeError) as e:
        check(engine, "run", False, str(e)[:1500])
    finally:
        for pid in tree_pids(target.pid) - {target.pid}:
            try: os.kill(pid, 9)
            except ProcessLookupError: pass
        for p in (drv.p, cover, target):
            if p: p.kill(); p.wait()


for engine in sys.argv[1:] or ENGINES: run(engine)
print(f"{failures} failed", flush=True)
sys.exit(bool(failures))
