"""Menu commands that open a dialog, in the background on Linux, while the user is in another app's window.

Judged by what X says about the user's focus and by whether the app can still be read and its dialog closed.
"""
import json, os, subprocess as sp, sys, time

GTK_APP = '''
import gi, sys
gi.require_version("Gtk", "3.0")
from gi.repository import GLib, Gtk
name = sys.argv[1]; GLib.set_prgname(name); GLib.set_application_name(name)
win = Gtk.Window(title=name); win.set_default_size(420, 260); box = Gtk.Box(orientation=1); win.add(box)
if name == "user": box.add(Gtk.Entry())
def ask(_, wait):
    d = Gtk.Dialog(title="Asked", transient_for=win, modal=True); d.add_button("Cancel", 1); d.set_default_size(260, 120)
    if wait: d.show_all(); d.run(); d.destroy()
    else: d.connect("response", lambda d, _r: d.destroy()); d.show_all()
bar, top, menu = Gtk.MenuBar(), Gtk.MenuItem(label="File"), Gtk.Menu(); top.set_submenu(menu); bar.add(top); box.add(bar)
for label, wait in (("Run…", True), ("Show…", False)):
    item = Gtk.MenuItem(label=label); item.connect("activate", ask, wait); menu.add(item)
win.connect("destroy", Gtk.main_quit); win.show_all(); Gtk.main()
'''
failures = 0


def check(name, ok, detail):
    global failures
    failures += not ok
    print(f"{'ok  ' if ok else 'FAIL'} menu {name}: {detail}", flush=True)


class Agent:
    def __init__(self):
        self.p = sp.Popen(["node", "--no-warnings", "/repo/mcp/dist/host/computer-use-mcp-cli.js"], stdin=sp.PIPE, stdout=sp.PIPE, text=True,
                          env=dict(os.environ, COMPUTAH_BIN="/computah", COMPUTAH_NO_AUTO_DOWNLOAD="1"), stderr=open("/tmp/mcp.log", "w"))
        self.n = 0
        self.rpc("initialize", protocolVersion="2025-06-18", capabilities={}, clientInfo=dict(name="menu", version="1"))
        print(json.dumps(dict(jsonrpc="2.0", method="notifications/initialized")), file=self.p.stdin, flush=True)
    def rpc(self, method, **params):
        self.n += 1
        print(json.dumps(dict(jsonrpc="2.0", id=self.n, method=method, params=params)), file=self.p.stdin, flush=True)
        while (m := json.loads(self.p.stdout.readline())).get("id") != self.n: pass
        return m["result"]
    def repl(self, code):
        text = "\n".join(c.get("text", "") for c in self.rpc("tools/call", name="repl", arguments=dict(code=code))["content"])
        if os.environ.get("SHOW"): print(f"--- {code}\n{text[:1500]}", flush=True)
        return text


def focus():
    return sp.run(["xdotool", "getwindowfocus", "getwindowname"], capture_output=True, text=True).stdout.strip()


COMMAND = """const app = computer.getApp(%s);
const main = (await app.listWindows()).find(w => /%s/.test(w.title));
const item = %s;
const byRef = async () => app.click((await app.readNodes("menubar", { windowId: main.id })).nodes.find(n => (n.name ?? n.label) === item).ref);
const said = await (%s ? byRef() : app.invokeMenu(["File", item], { windowId: main.id })).then(() => "opened", e => e.message.split("\\n")[0]);
await app.wait(1200);
const dialog = (await app.listWindows()).find(w => w.id !== main.id);
let read = null, closed = null;
if (dialog) {
  read = await app.read({ windowId: dialog.id }).then(t => /Cancel/.test(t) ? "readable" : t.slice(0, 200), e => e.message.split("\\n")[0]);
  const [cancel] = await app.find({ label: "Cancel" }, { windowId: dialog.id });
  if (cancel) await app.click(cancel);
  await app.wait(800);
  closed = !(await app.listWindows()).some(w => w.id === dialog.id);
}
return JSON.stringify({ said, dialog: dialog?.title ?? null, read, closed });"""

open("/tmp/app.py", "w").write(GTK_APP)
agent = Agent(); agent.repl("return await computer.listApps()"); time.sleep(1)
start = lambda *cmd: sp.Popen(cmd, stdout=sp.DEVNULL, stderr=sp.DEVNULL)
cases = [("gtk", "waits", ("python3", "/tmp/app.py", "menuapp"), "menuapp", "menuapp", "Run…"),
         ("gtk", "shows", ("python3", "/tmp/app.py", "menuapp"), "menuapp", "menuapp", "Show…"),
         ("calc", "open", ("soffice", "--calc", "--norestore", "--nologo"), "libreoffice", "Calc", "Open..."),
         ("calc", "open by ref", ("soffice", "--calc", "--norestore", "--nologo"), "libreoffice", "Calc", "Open...")]
for kind, name, cmd, app, title, item in cases:
    p = start(*cmd); time.sleep(12 if kind == "calc" else 2)
    user = start("python3", "/tmp/app.py", "user"); time.sleep(1.5)
    sp.run("xdotool search --name '^user$' windowactivate --sync", shell=True); time.sleep(.5)
    before = focus()
    watch = sp.Popen(["xprop", "-root", "-spy", "_NET_ACTIVE_WINDOW"], stdout=sp.PIPE, text=True)
    out = agent.repl(COMMAND % (json.dumps(app), title, json.dumps(item, ensure_ascii=False), json.dumps(name.endswith("ref"))))
    watch.terminate(); moves = watch.stdout.read().count("\n") - 1
    try: seen = json.loads(out.splitlines()[0])  # the first reply also carries tips for the app
    except ValueError: seen = dict(said=out)
    # A GTK app that waits for its dialog answers nothing meanwhile, and nothing tells the two kinds apart beforehand.
    done = "foreground()" in seen["said"] and not seen.get("dialog") if kind == "gtk" else \
        seen["said"] == "opened" and seen.get("read") == "readable" and seen.get("closed") is True
    check(f"{kind} {name}", done and before == focus() == "user", f"{json.dumps(seen)}, focus {before} -> {focus()}, active window changed {moves} times")
    p.kill(); user.kill(); sp.run(["pkill", "-9", "soffice"]); time.sleep(1)
sys.exit(failures > 0)
