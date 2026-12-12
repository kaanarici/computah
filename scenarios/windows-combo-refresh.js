const assert = require('node:assert/strict');
const { execFileSync, spawn } = require('node:child_process');
const { copyFileSync, mkdtempSync, rmSync, writeFileSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { join, resolve } = require('node:path');
const { setTimeout: wait } = require('node:timers/promises');

const fixture = `
using System;
using System.Windows.Forms;

class Palette {
  [STAThread] static void Main(string[] args) {
    var form = new Form { Text = args[0] };
    if (args[0] == "cover") {
      form.Shown += delegate { form.Activate(); };
      form.Activated += delegate { Console.WriteLine("front"); };
      form.Deactivate += delegate { Console.WriteLine("lost focus"); };
    } else {
      var panel = new FlowLayoutPanel { Dock = DockStyle.Fill, FlowDirection = FlowDirection.TopDown };
      form.Controls.Add(panel);
      var reload = new Button { Text = "Reload" };
      panel.Controls.Add(reload);
      foreach (string label in new[] { "Ink", "Paper", "Locked", "Wash", "Glaze" }) {
        var box = new ComboBox { AccessibleName = label, Enabled = label != "Locked" };
        if (label != "Wash") box.DropDownStyle = ComboBoxStyle.DropDownList;
        box.Items.AddRange(new object[] { "Black", label == "Wash" ? "Sky   Blue" : "Blue" });
        box.SelectedIndex = 0;
        box.DropDown += delegate { Console.WriteLine("opened " + label); };
        box.GotFocus += delegate { Console.WriteLine("focus " + label); };
        panel.Controls.Add(box);
        if (label == "Ink") {
          var saved = box.SelectedItem;
          box.SelectionChangeCommitted += delegate { saved = box.SelectedItem; Console.WriteLine("commit " + saved); };
          box.SelectedIndexChanged += delegate { Console.WriteLine("change " + box.SelectedItem); };
          reload.Click += delegate { box.SelectedItem = saved; Console.WriteLine("reloaded " + box.SelectedItem); };
        } else if (label == "Wash") {
          box.SelectionChangeCommitted += delegate { Console.WriteLine("wash " + box.SelectedItem); };
        } else if (label == "Paper" || label == "Glaze") {
          EventHandler refresh = delegate {
            if (box.Text != "Blue") return;
            box.Items.Clear();
            box.Items.AddRange(new object[] { "Black", "Ivory" });
            box.SelectedIndex = 1;
            Console.WriteLine(label + " rebound " + box.Text);
            box.SelectedIndexChanged += delegate { Console.WriteLine("stale change " + label); };
          };
          if (label == "Paper") box.SelectedIndexChanged += refresh;
          else box.SelectionChangeCommitted += refresh;
        }
      }
      form.Shown += delegate { form.Activate(); Console.WriteLine("ready"); };
    }
    Application.Run(form);
  }
}`;

async function run() {
  assert.equal(process.platform, 'win32');
  assert.equal(process.env.REPRO_DESKTOP, '1', 'Run on a disposable desktop with REPRO_DESKTOP=1');
  const { createComputah } = await import('../mcp/dist/index.js');
  const cwd = mkdtempSync(join(tmpdir(), 'combo-'));
  const name = `Palette${process.pid}`;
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
    writeFileSync(join(cwd, 'Palette.cs'), fixture);
    execFileSync(join(process.env.WINDIR, 'Microsoft.NET/Framework64/v4.0.30319/csc.exe'),
      ['/nologo', '/target:winexe', `/out:${name}.exe`, '/r:System.Windows.Forms.dll', '/r:System.Drawing.dll', 'Palette.cs'], { cwd });
    copyFileSync(join(cwd, `${name}.exe`), join(cwd, 'Cover.exe'));
    const target = await launch(`${name}.exe`, 'palette', 'ready');
    const cover = await launch('Cover.exe', 'cover', 'front');
    session = await createComputah({ helperPath: resolve(process.env.COMPUTAH_BIN || 'target/release/computah.exe'), allowedApps: [name] });
    const evaluate = async code => {
      const result = await session.eval(`const app = computer.getApp("${name}");
        const find = async (label, role = 'combo_box') => (await app.find({label, role}))[0];
        return await app.${code};`);
      console.log(code, result.ok, result.text.split('\n')[0]);
      return result;
    };
    const missing = await evaluate(`select(await find('Ink'), 'Orange')`);
    const disabled = await evaluate(`select(await find('Locked'), 'Blue')`);
    const choose = await evaluate(`select(await find('Ink'), 'Blue')`);
    const repeat = await evaluate(`select(await find('Ink'), 'Blue')`);
    const reload = await evaluate(`click(await find('Reload', 'button'))`);
    const wash = await evaluate(`select(await find('Wash'), 'sky blue')`);
    const rebound = await evaluate(`select(await find('Paper'), 'Blue')`);
    const interrupted = await evaluate(`select(await find('Glaze'), 'Blue')`);
    const expand = await evaluate(`expand(await find('Paper'))`);
    const arrow = await evaluate(`click(await find('Open', 'button'))`);
    await wait(300);
    console.log({ target: target(), cover: cover() });
    for (const result of [choose, repeat, reload, wash]) assert.ok(result.ok, result.text);
    assert.deepEqual(target(), ['ready', 'commit Blue', 'change Blue', 'reloaded Blue', 'wash Sky   Blue',
      'Paper rebound Ivory', 'Glaze rebound Ivory']);
    assert.deepEqual(cover(), ['front']);
    for (const result of [missing, disabled, rebound, interrupted, expand, arrow]) assert.equal(result.ok, false, result.text);
    assert.match(missing.text, /not found/i);
    assert.match(disabled.text, /cannot select|disabled/i);
    for (const result of [rebound, interrupted]) assert.match(result.text, /suspected_noop/);
    for (const result of [expand, arrow]) assert.match(result.text, /select\(/);
    assert.ok(children.every(child => child.exitCode === null));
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

run().catch(error => { console.error(error); process.exitCode = 1; });
