"""An agent's spreadsheet job on Linux through the MCP `repl` tool, checked in the saved file by a fresh LibreOffice.

Find both sheets, write several scripts into each, save an .xlsx through its format dialog, close, reopen and compare.
"""
import json, os, subprocess as sp, sys, time
import uno
from com.sun.star.beans import PropertyValue
from com.sun.star.connection import NoConnectException

HOME, BOOK = os.path.expanduser("~"), os.path.expanduser("~/Ledger.xlsx")
SEED = {"Rules": {"A1": "Rule", "A2": "Write names exactly"}, "Entries": {"A1": "Name", "B1": "Note", "A2": "keep"}}
ROWS = [["Işık Çağrı", "naïve ß"], ["日本語", "中文 𠮷"], ["عَرَبِيّ", "עִבְרִית"], ["👩🏽‍💻", "'=1+1"]]
failures = 0


def check(name, ok, detail=""):
    global failures
    failures += not ok
    print(f"{'ok  ' if ok else 'FAIL'} calc {name}: {detail}", flush=True)


class Office:
    def __init__(self, tag, *args):
        profile = f"{HOME}/{tag}"; os.makedirs(f"{profile}/user")
        open(f"{profile}/user/registrymodifications.xcu", "w").write('<oor:items xmlns:oor="http://openoffice.org/2001/registry">'
            '<item oor:path="/org.openoffice.Office.Common/Misc"><prop oor:name="ShowTipOfTheDay" oor:op="fuse"><value>false</value></prop></item></oor:items>')
        self.p = sp.Popen(["libreoffice", f"-env:UserInstallation=file://{profile}", "--norestore", "--nofirststartwizard", "--calc",
                           f"--accept=pipe,name={tag};urp;StarOffice.ComponentContext", *args], stdout=sp.DEVNULL, stderr=sp.DEVNULL)
        local = uno.getComponentContext(); find = local.ServiceManager.createInstanceWithContext("com.sun.star.bridge.UnoUrlResolver", local)
        for _ in range(150):
            try: ctx = find.resolve(f"uno:pipe,name={tag};urp;StarOffice.ComponentContext"); break
            except NoConnectException: time.sleep(.2)
        self.desktop = ctx.ServiceManager.createInstanceWithContext("com.sun.star.frame.Desktop", ctx)
    def quit(self):
        try: self.desktop.terminate()
        except Exception: pass
        self.p.wait(timeout=30)


def cells(book, sheet, addresses): return {a: book.Sheets[sheet].getCellRangeByName(a).String for a in addresses}


class Agent:
    def __init__(self):
        self.p = sp.Popen(["node", "--no-warnings", "/repo/mcp/src/host/computer-use-mcp-cli.ts"], stdin=sp.PIPE, stdout=sp.PIPE, text=True,
                          env=dict(os.environ, COMPUTAH_BIN="/computah", COMPUTAH_NO_AUTO_DOWNLOAD="1"), stderr=open("/tmp/mcp.log", "w"))
        self.n = 0
        self.rpc("initialize", protocolVersion="2025-06-18", capabilities={}, clientInfo=dict(name="calc", version="1"))
        print(json.dumps(dict(jsonrpc="2.0", method="notifications/initialized")), file=self.p.stdin, flush=True)
    def rpc(self, method, **params):
        self.n += 1
        print(json.dumps(dict(jsonrpc="2.0", id=self.n, method=method, params=params)), file=self.p.stdin, flush=True)
        while (m := json.loads(self.p.stdout.readline())).get("id") != self.n: pass
        if "error" in m: raise RuntimeError(m["error"])
        return m["result"]
    def repl(self, code):
        r = self.rpc("tools/call", name="repl", arguments=dict(code=f'const app = computer.getApp("libreoffice");\n{code}'))
        text = "\n".join(c.get("text", "") for c in r["content"])
        if os.environ.get("SHOW"): print(f"--- {code}\n{text[:2500]}", flush=True)
        return text


maker = Office("maker", "--headless")
book = maker.desktop.loadComponentFromURL("private:factory/scalc", "_blank", 0, ())
book.Sheets[0].Name = "Rules"; book.Sheets.insertNewByName("Entries", 1)
for sheet, content in SEED.items():
    for address, value in content.items(): book.Sheets[sheet].getCellRangeByName(address).String = value
book.storeToURL(f"file://{BOOK}", (PropertyValue("FilterName", 0, "Calc MS Excel 2007 XML", 0),)); book.close(True); maker.quit()

office = Office("live", BOOK); time.sleep(4)
live = next(iter([c for c in office.desktop.Components]))
agent = Agent()
# LibreOffice greets a new profile with a tabbed dialog. Its tabs are not worksheets.
greeting = agent.repl("return await app.read();")
check("a dialog's tabs are not called sheets", "page tab" in greeting and "Sheets:" not in greeting, greeting[:260])
agent.repl('await app.foreground(); try { await app.press("Escape"); } finally { await app.endForeground(); }'); time.sleep(1)
first = agent.repl("const [w] = (await app.listWindows()).filter(w => /Ledger/.test(w.title)); return await app.read({ windowId: w.id });")
check("read names both sheets", "Rules" in first and "Entries" in first and "(active)" in first, next((l for l in first.splitlines() if "active" in l.lower()), first[:200]))
moved = agent.repl('const [tab] = await app.find({ text: "Entries" }); await app.click(tab); return await app.read();')
check("switches sheet in the background", live.CurrentController.ActiveSheet.Name == "Entries", f"now {live.CurrentController.ActiveSheet.Name}: {next((l for l in moved.splitlines() if 'active' in l.lower()), moved[:200])}")
block = lambda rows: json.dumps("".join("\t".join(r) + "\n" for r in rows))
wrote = agent.repl(f'''await app.foreground();
try {{ const [cell] = await app.find({{ label: "A3" }}); await app.click(cell); return await app.type({block(ROWS)}); }} finally {{ await app.endForeground(); }}''')
grid = [f"{c}{r}" for r in range(3, 7) for c in "AB"]; want = dict(zip(grid, [v.lstrip("'") for row in ROWS for v in row]))
got = cells(live, "Entries", grid); check("writes four scripts into rows", got == want, f"{wrote[:200]!r} {got if got != want else ''}")
rules = agent.repl('''const [tab] = await app.find({ text: "Rules" }); await app.click(tab); await app.foreground();
try { const [cell] = await app.find({ label: "A3" }); return await app.type(cell, "Überprüft ✓", { mode: "value" }); } finally { await app.endForeground(); }''')
got = cells(live, "Rules", ["A2", "A3"]); check("edits the other sheet only", got == {"A2": SEED["Rules"]["A2"], "A3": "Überprüft ✓"} and cells(live, "Entries", ["A3"]) == {"A3": ROWS[0][0]}, f"{rules[:200]!r} {got}")
asked = agent.repl('await app.foreground(); try { await app.press("Control+s"); await app.wait(1500); return JSON.stringify(await app.listWindows()) + await app.read(); } finally { await app.endForeground(); }')
check("sees the format question", "Use the default ODF file format" in asked, asked[asked.find("@"):][:700])
kept = agent.repl('const [keep] = await app.find(n => n.role.includes("button") && /Excel/.test(n.label)); await app.click(keep); await app.wait(2500); const [w] = (await app.listWindows()).filter(w => /Ledger/.test(w.title)); return await app.read({ windowId: w.id });')
check("answers it and saves", not live.isModified(), kept[:200])
agent.p.kill(); live.setModified(False); live.close(True); office.quit()
again = Office("fresh", "--headless"); book = again.desktop.loadComponentFromURL(f"file://{BOOK}", "_blank", 0, ())
saved = {s: cells(book, s, a) for s, a in (("Entries", ["A1", "B1", "A2", *grid]), ("Rules", ["A1", "A2", "A3"]))}
expect = {"Entries": {**SEED["Entries"], **want}, "Rules": {**SEED["Rules"], "A3": "Überprüft ✓"}}
check("a fresh LibreOffice reads back both sheets", saved == expect, "" if saved == expect else f"{saved}")
book.close(True); again.quit()
print(f"{failures} failed"); sys.exit(bool(failures))
