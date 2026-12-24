"""An app with no launcher is closed by the agent and opened again: same program, arguments, folder and environment, and
the user in another window keeps the focus and stays on top. Judged by the app's own record of each start."""
import json, os, re, subprocess as sp, sys, time
os.makedirs("/tmp/My App", exist_ok=True)
open("/tmp/My App/viewer.py", "w").write('''
import json, os, sys, gi
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk, GLib
GLib.set_prgname("report-viewer"); GLib.set_application_name("report-viewer")
open("/tmp/starts", "a").write(json.dumps([sys.argv[1:], os.getcwd(), os.environ.get("REPORT_PORT")]) + "\\n")
w = Gtk.Window(title="Report Viewer"); w.set_default_size(500, 400); w.move(200, 150); b = Gtk.Button(label="Refresh"); w.add(b)
w.connect("destroy", Gtk.main_quit); w.show_all(); Gtk.main()''')
user = '''
import gi
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk
w = Gtk.Window(title="User notes"); w.set_default_size(700, 500); w.move(150, 100); w.add(Gtk.Entry()); w.show_all(); w.present(); Gtk.main()'''
app = sp.Popen(["python3", "/tmp/My App/viewer.py", "--report", "a b"], cwd="/tmp/My App", env=dict(os.environ, REPORT_PORT="4184"))
time.sleep(3); sp.Popen(["python3", "-c", user]); time.sleep(3)
xp = lambda *a: sp.run(["xprop", "-root", *a], capture_output=True, text=True).stdout
name = lambda w: sp.run(["xprop", "-id", w, "_NET_WM_NAME"], capture_output=True, text=True).stdout
top = lambda: name(ids(xp("_NET_CLIENT_LIST_STACKING"))[-1])
ids = lambda text: re.findall("0x[0-9a-f]+", text) or ["0x0"]
active = lambda: name(ids(xp("_NET_ACTIVE_WINDOW"))[0])
for _ in range(20):
    sp.run("xdotool search --name '^User notes$' windowactivate", shell=True); time.sleep(.4)
    if "User notes" in active(): break
assert "User notes" in active(), active()
js = '''const a = computer.getApp("report-viewer"); const out = [];
const t = async (n, f) => { try { out.push(n + ": " + String(await f()).slice(0, 160)) } catch (e) { out.push(n + " ERR " + e.message.slice(0, 220)) } };
await t("quit", () => a.quit()); await computer.wait(700); await t("open", () => a.open()); await t("windows", async () => JSON.stringify((await a.listWindows()).map(w => w.title)));
await t("button", async () => (await a.find({ label: "Refresh" })).length); return out.join("\\n");'''
open("/tmp/r.js", "w").write(js)
bad = {"active": 0, "top": 0, "n": 0}
node = "/opt/electron/node_modules/electron/dist/electron"  # carries the Node the MCP server needs
run = sp.Popen([node, "--no-warnings", "/repo/mcp/dist/host/computer-use-mcp-cli.js", "eval", "--helper", "/computah", "-f", "/tmp/r.js"], stdout=sp.PIPE,
               stderr=sp.STDOUT, text=True, env=dict(os.environ, ELECTRON_RUN_AS_NODE="1", COMPUTAH_NO_AUTO_DOWNLOAD="1"))
while run.poll() is None:
    bad["n"] += 1; bad["active"] += "User notes" not in active(); bad["top"] += "User notes" not in top(); time.sleep(.05)
print("\n".join(l[:260] for l in run.stdout.read().splitlines() if ":" in l)[:1500])
starts = [json.loads(l) for l in open("/tmp/starts")]
failures = 0
for what, ok, detail in [("comes back the way it was started", len(starts) == 2 and starts[0] == starts[1], starts),
                         ("leaves the user's focus alone", bad["n"] > 10 and not bad["active"], bad), ("stays below the user's window", bad["n"] > 10 and bad["top"] <= 1, bad)]:
    failures += not ok
    print(f"{'ok  ' if ok else 'FAIL'} reopen {what}: {detail}", flush=True)
sys.exit(bool(failures))
