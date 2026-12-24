const assert = require('node:assert/strict');
const { execFileSync, spawn } = require('node:child_process');
const { copyFileSync, mkdtempSync, rmSync, writeFileSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { join, resolve } = require('node:path');
const { setTimeout: wait } = require('node:timers/promises');

const fixture = `
using System;
using System.Drawing;
using System.Windows.Forms;
using System.Runtime.InteropServices;

class Probe : Form {
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern IntPtr CreateWindowEx(int ex, string cls, string text, int style, int left, int top, int width, int height, IntPtr parent, IntPtr id, IntPtr instance, IntPtr param);
  [DllImport("user32.dll")] static extern IntPtr WindowFromPoint(Point pt);
  [DllImport("user32.dll")] static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] static extern uint GetClipboardSequenceNumber();
  readonly IntPtr[] native = new IntPtr[3];
  readonly int[] counts = new int[6];
  readonly string[] labels = { "left", "right", "disabled" };
  void Count(int index) { Console.WriteLine("CLICK {0}.{1}={2}", index < 3 ? "forms" : "native", labels[index%3], ++counts[index]); }
  protected override void WndProc(ref Message msg) {
    if (msg.Msg == 0x111 && msg.LParam != IntPtr.Zero && (msg.WParam.ToInt64() >> 16) == 0) {
      int index = Array.IndexOf(native, msg.LParam);
      if (index >= 0) {
        if (msg.WParam.ToInt64() != 100 + index) throw new Exception("wrong notification id");
        Count(index+3);
      }
    }
    base.WndProc(ref msg);
  }
  class Trace : NativeWindow {
    string name;
    public Trace(string label, IntPtr child) { name = label; AssignHandle(child); }
    protected override void WndProc(ref Message msg) {
      if (msg.Msg == 0x201 || msg.Msg == 0x202) Console.WriteLine("{0} {1} {2},{3}", name, msg.Msg == 0x201 ? "down" : "up", msg.LParam.ToInt32() & 65535, msg.LParam.ToInt32() >> 16);
      base.WndProc(ref msg);
    }
  }
  readonly Trace[] traces = new Trace[3];
  void Add(int index) {
    int left = 20 + index*160;
    var btn = new Button { Text="Count", Bounds=new Rectangle(left,20,120,52), Enabled=index!=2 };
    btn.MouseDown += (sender, ev) => Console.WriteLine("forms.{0} down {1},{2}", labels[index], ev.X, ev.Y);
    btn.MouseUp += (sender, ev) => Console.WriteLine("forms.{0} up {1},{2} hitSelf={3}", labels[index], ev.X, ev.Y, WindowFromPoint(btn.PointToScreen(ev.Location))==btn.Handle);
    btn.Click += delegate { Count(index); };
    Controls.Add(btn);
    if (index == 2) {
      var underneath = new Button { Text="Underneath", Bounds=btn.Bounds };
      underneath.Click += delegate { Console.WriteLine("CLICK underneath"); };
      Controls.Add(underneath);
      underneath.SendToBack();
      Shown += delegate {
        if (GetChildAtPoint(new Point(400,46)) != btn) throw new Exception("disabled button must be on top");
      };
    }
    native[index] = CreateWindowEx(0,"BUTTON","Count",0x50010000 | (index==2 ? 0x08000000 : 0),left,110,120,52,Handle,(IntPtr)(100+index),IntPtr.Zero,IntPtr.Zero);
    if (native[index]==IntPtr.Zero) throw new Exception("native button failed");
    traces[index] = new Trace("native."+labels[index],native[index]);
  }
  [STAThread] static void Main(string[] args) {
    var form = new Probe { Text=args[0], AutoScaleMode=AutoScaleMode.None, StartPosition=FormStartPosition.Manual, FormBorderStyle=FormBorderStyle.None, Bounds=new Rectangle(60,80,480,190) };
    if (args[0]=="target") {
      for (int index=0; index<3; index++) form.Add(index);
      var overlay = new Label { Text="Stop", Enabled=false, Bounds=new Rectangle(20,20,30,52) };
      form.Controls.Add(overlay);
      overlay.BringToFront();
      form.Shown += delegate {
        if (form.GetChildAtPoint(new Point(34,46)) != overlay) throw new Exception("missing overlay");
        Console.WriteLine("ready {0}", form.Handle);
      };
    } else {
      if (args[0]=="partial") form.Bounds=new Rectangle(0,80,164,190);
      var timer = new Timer { Interval=20 };
      form.Shown += delegate {
        form.Activate();
        var cursor = Cursor.Position;
        uint seq = GetClipboardSequenceNumber();
        Console.WriteLine("cover {0} active={1} cursor={2} seq={3}", form.Handle, GetForegroundWindow()==form.Handle, cursor, seq);
        foreach (int top in new[]{46,136}) foreach (int left in new[]{80,130,240,400}) Console.WriteLine("covered {0},{1}={2}",left,top,WindowFromPoint(new Point(60+left,80+top))==form.Handle);
        timer.Tick += delegate {
          if (Cursor.Position!=cursor || GetForegroundWindow()!=form.Handle || GetClipboardSequenceNumber()!=seq) {
            Console.WriteLine("DISTURBED cursor={0} seq={1} foreground={2}", Cursor.Position, GetClipboardSequenceNumber(), GetForegroundWindow()); timer.Stop();
          }
        };
        timer.Start(); Console.WriteLine("watching");
      };
      form.Deactivate += delegate { Console.WriteLine("lost focus to {0}",GetForegroundWindow()); };
      form.MouseDown += delegate { Console.WriteLine("wrong window"); };
    }
    Application.Run(form);
  }
}`;

async function run(coverage) {
  assert.equal(process.platform, 'win32');
  assert.equal(process.env.REPRO_DESKTOP, '1', 'Run only on a disposable desktop with REPRO_DESKTOP=1');
  const { createComputah } = await import('../mcp/dist/index.js');
  const cwd = mkdtempSync(join(tmpdir(), 'covered-'));
  const name = `CountProbe${process.pid}`;
  const children = [];
  const launch = async (exe, role, ready) => {
    const child = spawn(join(cwd, exe), [role], { cwd, stdio: ['ignore', 'pipe', 'inherit'] });
    children.push(child);
    let output = '';
    child.stdout.on('data', data => { output += data; });
    for (let retry = 0; retry < 100 && !output.includes(ready); retry++) await wait(50);
    assert.ok(output.includes(ready), `${role}: ${output}`);
    return () => output.trim().split(/\r?\n/);
  };
  let session;
  try {
    writeFileSync(join(cwd, 'Probe.cs'), fixture);
    execFileSync(join(process.env.WINDIR, 'Microsoft.NET/Framework64/v4.0.30319/csc.exe'),
      ['/nologo', '/target:winexe', `/out:${name}.exe`, '/r:System.Windows.Forms.dll', '/r:System.Drawing.dll', 'Probe.cs'], { cwd, stdio:'inherit' });
    copyFileSync(join(cwd, `${name}.exe`), join(cwd, 'Cover.exe'));
    const target = await launch(`${name}.exe`, 'target', 'ready');
    const cover = await launch('Cover.exe', coverage, 'watching');
    console.log(target(), cover());
    assert.match(cover()[0], /active=True/);
    const wrong = Number(cover()[0].split(' ')[1]);
    for (const top of [46, 136]) for (const left of [80, 130, 240, 400]) {
      const covered = coverage === 'full' || left === 80;
      assert.ok(cover().includes(`covered ${left},${top}=${covered ? 'True' : 'False'}`));
    }
    const checkCover = () => {
      assert.ok(children.every(child => child.exitCode === null && child.signalCode === null));
      assert.equal(cover().at(-1), 'watching', cover().join('\n'));
    };
    session = await createComputah({
      helperPath: resolve(process.env.COMPUTAH_BIN || 'target/release/computah.exe'),
      allowedApps: [name],
    });
    const evaluate = code => session.eval(`const app = computer.getApp("${name}"); return await app.${code};`);
    const snap = await evaluate('screenshot()');
    assert.ok(snap.ok, snap.text);
    const counts = new Map();
    const expected = [];
    const act = async (code, button, refusal) => {
      const before = target().length;
      const result = await evaluate(code);
      await wait(300);
      const events = target().slice(before);
      console.log(coverage, code, result.ok, result.text.split('\n')[0], events);
      checkCover();
      if (refusal) {
        assert.equal(result.ok, false, result.text);
        assert.match(result.text, refusal);
      } else if (button) {
        assert.ok(result.ok, result.text);
        counts.set(button, (counts.get(button) ?? 0) + 1);
        expected.push(`CLICK ${button}=${counts.get(button)}`);
      }
      if (!button) assert.deepEqual(events, []);
      assert.deepEqual(target().filter(line => line.startsWith('CLICK ')), expected);
      return events;
    };
    await act('click({x:34,y:46})', null, /cannot verify covered WinForms pushbutton/);
    await act('click({x:80,y:46},{clicks:2})', null, /cannot verify covered WinForms click/);
    for (const [row, top] of [['forms', 46], ['native', 136]]) {
      for (const left of coverage === 'partial' ? [80, 240, 130] : [80, 240]) {
        const button = `${row}.${left === 240 ? 'right' : 'left'}`;
        const events = await act(`click({x:${left},y:${top}})`, button);
        if (row === 'forms' && (coverage === 'full' || left === 80)) {
          assert.equal(events.length, 1, 'covered button also received pointer input');
        } else {
          assert.ok(events.includes(`${button} down ${left === 130 ? 110 : 60},26`));
        }
      }
      await act(`click({x:400,y:${top}})`, null, /disabled/);
      await act(`click({x:152,y:${top}})`);
    }
    await act('drag({x:80,y:46},{x:95,y:46})', null, /foreground/);
    await act(`click({x:80,y:46},{windowId:${wrong}})`, null, /come from a screenshot/);
    await act(`screenshot({windowId:${wrong}})`, null, /surface_identity_unproven/);
    for (const [row, top] of [['forms', 100], ['native', 190]]) {
      const click = left => `click((await app.find({role:'button',label:'Count'})).find(node=>node.bounds.x===${left} && node.bounds.y===${top}))`;
      await act(click(400), null, /disabled/);
      await act(click(80), `${row}.left`);
      await act(click(240), `${row}.right`);
    }
    await wait(500);
    checkCover();
    assert.deepEqual(target().filter(line => line.startsWith('CLICK ')), expected);
    console.log(coverage, 'verified', expected, 'cover unchanged');
  } finally {
    await session?.close();
    await Promise.all(children.map(child => new Promise(done => {
      if (child.exitCode !== null) return done();
      child.once('exit', done);
      child.kill();
    })));
    rmSync(cwd, { recursive: true, force: true, maxRetries: 5 });
  }
}

run('full').then(() => run('partial')).catch(error => { console.error(error); process.exitCode = 1; });
