"""Browser pop-ups on Linux through the MCP `repl` tool, judged by what the page itself got back."""
import json, os, subprocess as sp, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

got, failures = [], 0
HTML = b"""<!doctype html><title>Popups</title><body><script>
const tell = v => fetch('/', {method: 'POST', body: JSON.stringify(v)});
for (const [name, run] of Object.entries({
  Notice: () => { alert('Saved'); return 'seen'; }, Remove: () => confirm('Really delete?'), Ask: () => prompt('Your name?'),
  Pair: () => [confirm('First?'), confirm('Second?')]})) {
  const b = document.createElement('button'); b.textContent = name; b.onclick = () => tell([name, run()]); document.body.append(b);
}</script>"""
ELECTRON = "/opt/electron/node_modules/electron/dist/electron"  # carries the Node the MCP server needs


class Page(BaseHTTPRequestHandler):
    def log_message(self, *_): pass
    def do_GET(self):
        self.send_response(200); self.send_header("Content-Type", "text/html"); self.end_headers(); self.wfile.write(HTML)
    def do_POST(self):
        got.append(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
        self.send_response(204); self.end_headers()


def check(name, ok, detail=""):
    global failures
    failures += not ok
    print(f"{'ok  ' if ok else 'FAIL'} dialog {name}: {detail}", flush=True)


class Agent:
    def __init__(self):
        self.p = sp.Popen([ELECTRON, "--no-warnings", "/repo/mcp/dist/host/computer-use-mcp-cli.js"], stdin=sp.PIPE, stdout=sp.PIPE, text=True,
                          env=dict(os.environ, ELECTRON_RUN_AS_NODE="1", COMPUTAH_BIN="/computah", COMPUTAH_NO_AUTO_DOWNLOAD="1"),
                          stderr=open("/tmp/mcp.log", "w"))
        self.n = 0
        self.rpc("initialize", protocolVersion="2025-06-18", capabilities={}, clientInfo=dict(name="dialog", version="1"))
        print(json.dumps(dict(jsonrpc="2.0", method="notifications/initialized")), file=self.p.stdin, flush=True)
    def rpc(self, method, **params):
        self.n += 1
        print(json.dumps(dict(jsonrpc="2.0", id=self.n, method=method, params=params)), file=self.p.stdin, flush=True)
        while (m := json.loads(self.p.stdout.readline())).get("id") != self.n: pass
        return m["result"]
    def repl(self, code):
        r = self.rpc("tools/call", name="repl", arguments=dict(code=f'const app = computer.getApp("chromium");\n{code}'))
        text = "\n".join(c.get("text", "") for c in r["content"])
        if os.environ.get("SHOW"): print(f"--- {code}\n{text[:1500]}", flush=True)
        return text


server = ThreadingHTTPServer(("127.0.0.1", 0), Page)
threading.Thread(target=server.serve_forever, daemon=True).start()
agent = Agent(); agent.repl("return await computer.listApps()"); time.sleep(1)  # it turns desktop accessibility on, which Chromium reads once
sp.Popen(["chromium", "--no-sandbox", "--disable-gpu", "--user-data-dir=/tmp/chromium", "--no-first-run", "--disable-background-networking",
          "--force-renderer-accessibility", f"--app=http://127.0.0.1:{server.server_port}/"], stdout=sp.DEVNULL, stderr=sp.DEVNULL)
for _ in range(60):
    if "Remove" in agent.repl("return await app.read()"): break
    time.sleep(.5)


def answer(button, call, want, note="", says=""):
    del got[:]
    text = agent.repl(f'const b = (await app.find({{ label: "{button}" }})).find(n => /button/.test(n.role)); await app.click(b);\n'
                      f"const seen = await app.dialog(); const r = {call}; return JSON.stringify([seen, r]);")
    for _ in range(20):
        if got: break
        time.sleep(.1)
    check(f"{button} {call} {note}".strip(), got == [[button, want]] and '"closed":true' in text and says in text and (note or '"next"' not in text), f"page got {got}; {text[:330]}")
    after = agent.repl(f'return (await app.find({{ label: "{button}" }})).length')
    check(f"{button}: the next read is the page", after.strip()[:1] in "123456789", after[:120])


for _ in range(2):  # a pop-up answered the instant it opens, twice over
    answer("Notice", 'await app.dialog("accept")', "seen", says="Saved")
    answer("Remove", 'await app.dialog("accept")', True, says="Really delete?")
    answer("Remove", 'await app.dialog("dismiss")', False, says="Really delete?")
    if os.environ.get("COMPUTAH_XVFB_PRIVATE") == "1": answer("Ask", 'await app.dialog("accept", "Deniz Ş")', "Deniz Ş", says="Your name?")
    else: answer("Ask", '[await app.dialog("accept", "Deniz").then(() => "typed", () => "typing refused"), await app.dialog("dismiss")]', None, says="typing refused")
answer("Pair", '[await app.dialog("accept"), await app.dialog("dismiss")]', [True, False], "one answer each", says="First?")
with open("/tmp/note.html", "w") as f: f.write("<!doctype html><title>Opened note</title>Note 7315")
text = agent.repl('await app.open({ paths: ["/tmp/note.html"] }); await app.wait(2500);\n'
                  'const w = (await app.listWindows()).find(w => /Opened note/.test(w.title)); return w ? (await app.read("window", { windowId: w.id })).includes("Note 7315") : "missing";')
check("a file opens in the running browser, not in a new profile", text.strip().startswith("true") and not os.path.exists(os.path.expanduser("~/.config/chromium/Local State")), text[:330])
print(f"{failures} failed")
sys.exit(bool(failures))
