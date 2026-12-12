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

class CropWindow {
  static void Compare(string name, Rectangle rect) {
    using (var full = new Bitmap("full.png"))
    using (var crop = new Bitmap(name + ".png")) {
      if (full.Size != new Size(480, 300) || crop.Size != rect.Size)
        throw new Exception(name + " expected: " + rect.Size + " actual: " + crop.Size + " reference: " + full.Size);
      if (full.GetPixel(45, 60) != Color.FromArgb(255, 215, 0) || full.GetPixel(130, 90) != Color.FromArgb(0, 128, 128))
        throw new Exception("Missing painted reference colors");
      for (int row = 0; row < rect.Height; row++)
        for (int col = 0; col < rect.Width; col++)
          if (crop.GetPixel(col, row) != full.GetPixel(rect.X + col, rect.Y + row))
            throw new Exception(name + " pixel mismatch at " + col + "," + row);
      Console.WriteLine(name + ": " + rect.Width * rect.Height + " matching pixels");
    }
  }

  [STAThread] static void Main(string[] args) {
    if (args[0] == "compare") {
      try {
        Compare("first", new Rectangle(31, 48, 155, 82));
        Compare("zoom", new Rectangle(78, 70, 130, 74));
        Compare("clipped", new Rectangle(0, 54, 117, 95));
      } catch (Exception error) {
        Console.Error.WriteLine(error.Message);
        Environment.ExitCode = 1;
      }
      return;
    }
    var front = args[0] == "front";
    var form = new Form { Text = args[0], StartPosition = FormStartPosition.Manual,
      FormBorderStyle = FormBorderStyle.None, Bounds = new Rectangle(60, 80, 480, 300),
      BackColor = front ? Color.DarkBlue : Color.Gold };
    if (front) {
      form.Size = new Size(280, 175);
      form.Deactivate += delegate { Console.WriteLine("lost focus"); };
      form.Activated += delegate { Console.WriteLine("foreground"); };
    } else {
      form.Paint += (sender, ev) => ev.Graphics.FillRectangle(Brushes.Teal, 104, 77, 174, 86);
      var button = new Button { Text = "Count", Bounds = new Rectangle(345, 200, 90, 52) };
      button.MouseDown += (sender, ev) => Console.WriteLine("down {0},{1}", ev.X, ev.Y);
      button.MouseUp += (sender, ev) => Console.WriteLine("up {0},{1}", ev.X, ev.Y);
      button.Click += delegate { Console.WriteLine("clicked"); };
      form.Controls.Add(button);
      form.Shown += delegate { Console.WriteLine("ready"); };
    }
    Application.Run(form);
  }
}`;

async function run() {
  assert.equal(process.platform, 'win32');
  assert.equal(process.env.REPRO_DESKTOP, '1', 'Run on a disposable desktop with REPRO_DESKTOP=1');
  const { createComputah } = await import('../mcp/dist/index.js');
  const cwd = mkdtempSync(join(tmpdir(), 'win-crop-'));
  const name = `CropTarget${process.pid}`;
  const children = [];
  const launch = async (exe, role, ready) => {
    const child = spawn(join(cwd, exe), [role], { cwd, windowsHide: true, stdio: ['ignore', 'pipe', 'inherit'] });
    children.push(child);
    let events = '';
    child.stdout.on('data', data => { events += data; });
    for (let retry = 0; retry < 100 && !events.includes(ready); retry++) await wait(50);
    assert.ok(events.includes(ready), `${role} did not signal ${ready}: ${events}`);
    return () => events.trim().split(/\s*\r?\n/);
  };
  let session;
  try {
    writeFileSync(join(cwd, 'Window.cs'), fixture);
    execFileSync(join(process.env.WINDIR, 'Microsoft.NET/Framework64/v4.0.30319/csc.exe'),
      ['/nologo', `/out:${name}.exe`, '/r:System.Drawing.dll', '/r:System.Windows.Forms.dll', 'Window.cs'], { cwd });
    copyFileSync(join(cwd, `${name}.exe`), join(cwd, 'Cover.exe'));
    const target = await launch(`${name}.exe`, 'target', 'ready');
    const cover = await launch('Cover.exe', 'front', 'foreground');
    session = await createComputah({ helperPath: resolve(process.env.COMPUTAH_BIN || 'target/release/computah.exe'), allowedApps: [name] });
    const evaluate = code => session.eval(`return await computer.getApp("${name}").${code};`);
    const capture = async (label, code) => {
      const result = await evaluate(code);
      assert.ok(result.ok, result.text);
      assert.equal(result.images.length, 1);
      assert.equal(result.images[0].mimeType, 'image/png');
      const png = Buffer.from(result.images[0].data, 'base64');
      console.log(label, result.text.split('\n')[0], 'PNG:', png.readUInt32BE(16), png.readUInt32BE(20));
      writeFileSync(join(cwd, `${label}.png`), png);
      return result.text;
    };
    const first = await capture('first', 'screenshot({region:{x:31,y:48,width:155,height:82}})');
    const clickOutsideCrop = async () => {
      const click = await evaluate('click({x:390,y:226})');
      assert.ok(click.ok, click.text);
      await wait(300);
    };
    await clickOutsideCrop();
    const zoom = await capture('zoom', 'zoom({x:78,y:70,width:130,height:74})');
    await clickOutsideCrop();
    const clipped = await capture('clipped', 'screenshot({region:{x:-24,y:54,width:141,height:95}})');
    const outside = await evaluate('screenshot({region:{x:520,y:30,width:60,height:40}})');
    console.log('outside', outside.text.split('\n')[0], 'images:', outside.images.length);
    await capture('full', 'screenshot()');
    console.log({ target: target(), cover: cover() });
    const delivered = ['down 45,26', 'clicked', 'up 45,26'];
    assert.deepEqual(target(), ['ready', ...delivered, ...delivered]);
    assert.deepEqual(cover(), ['foreground']);
    assert.ok(children.every(child => child.exitCode === null));
    execFileSync(join(cwd, `${name}.exe`), ['compare'], { cwd, stdio: 'inherit', timeout: 10000 });
    assert.ok(first.includes('crop [31, 48, 155×82]'));
    assert.ok(zoom.includes('crop [78, 70, 130×74]'));
    assert.ok(clipped.includes('crop [0, 54, 117×95]'));
    assert.equal(outside.ok, false);
    assert.equal(outside.images.length, 0);
    assert.match(outside.text, /invalid_coordinate/);
  } finally {
    await Promise.all(children.map(child => new Promise(done => {
      if (child.exitCode !== null) return done();
      child.once('exit', done);
      child.kill();
    })));
    await session?.close();
    rmSync(cwd, { recursive: true, force: true, maxRetries: 5 });
  }
}

run().catch(error => { console.error(error); process.exitCode = 1; });
