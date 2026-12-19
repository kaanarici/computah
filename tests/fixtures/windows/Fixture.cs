// WinForms fixture for scenarios/. Usage: ComputahFixture.exe <modal|list|combo|richedit>. Prints READY once shown.
// Build: tests/fixtures/windows/build.ps1 (csc.exe from .NET Framework 4, present on every Windows).
using System;
using System.Diagnostics;
using System.Drawing;
using System.Runtime.InteropServices;
using System.Windows.Forms;

// A bare RichEdit 4.1+ control (msftedit.dll), the editor Notepad is built on. WinForms answers
// WM_GETOBJECT with its own accessible object; handing it to RichEdit keeps RichEdit's own UIA provider,
// whose value ends each paragraph with a bare \r.
class RichEdit50 : Control {
    [DllImport("kernel32", CharSet = CharSet.Unicode)] static extern IntPtr LoadLibrary(string name);
    static RichEdit50() { LoadLibrary("msftedit.dll"); }
    protected override CreateParams CreateParams {
        get {
            var cp = base.CreateParams;
            cp.ClassName = "RICHEDIT50W";
            cp.Style |= 0x0004 | 0x0040 | 0x1000 | 0x00200000; // ES_MULTILINE | ES_AUTOVSCROLL | ES_WANTRETURN | WS_VSCROLL
            return cp;
        }
    }
    protected override void WndProc(ref Message m) {
        if (m.Msg == 0x003D) { DefWndProc(ref m); return; } // WM_GETOBJECT
        base.WndProc(ref m);
    }
}

class NativeOptions : Panel {
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    static extern IntPtr CreateWindowEx(int ex, string cls, string text, int style, int left, int top,
        int width, int height, IntPtr parent, IntPtr id, IntPtr instance, IntPtr data);
    [DllImport("user32.dll")] static extern IntPtr SendMessage(IntPtr window, int msg, IntPtr wp, IntPtr lp);
    IntPtr preview, policy;
    static int State(IntPtr box) { return (int)SendMessage(box, 0xf0, IntPtr.Zero, IntPtr.Zero); }
    public string States { get { return String.Format("{0}{1}", State(preview), State(policy)); } }
    protected override void OnHandleCreated(EventArgs evt) {
        base.OnHandleCreated(evt);
        preview = CreateWindowEx(0, "Button", "Preview", 0x50010003, 0, 0, 130, 26, Handle, (IntPtr)1, IntPtr.Zero, IntPtr.Zero);
        policy = CreateWindowEx(0, "Button", "Policy", 0x50010002, 140, 0, 130, 26, Handle, (IntPtr)2, IntPtr.Zero, IntPtr.Zero);
    }
    protected override void WndProc(ref Message msg) {
        if (msg.Msg == 0x111 && (msg.LParam == preview || msg.LParam == policy)) OnClick(EventArgs.Empty);
        base.WndProc(ref msg);
    }
}

static class Fixture {
    [DllImport("user32.dll")] static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] static extern void keybd_event(byte key, byte scan, uint flags, UIntPtr extra);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern bool SetProp(IntPtr window, string property, IntPtr value);
    static Form Window(string title) {
        var f = new Form { Text = title, Width = 420, Height = 320, StartPosition = FormStartPosition.Manual, Location = new Point(200, 200) };
        return f;
    }

    static FlowLayoutPanel Stack(Form f) {
        var p = new FlowLayoutPanel { Dock = DockStyle.Fill, FlowDirection = FlowDirection.TopDown, WrapContents = false };
        f.Controls.Add(p);
        return p;
    }

    static Button Btn(string text, EventHandler onClick) {
        var b = new Button { Text = text, AutoSize = true };
        b.Click += onClick;
        return b;
    }

    static void Ready(Form f) {
        f.Shown += (s, e) => { Console.WriteLine("READY"); Console.Out.Flush(); };
    }

    [DllImport("kernel32.dll")] static extern IntPtr OpenThread(uint access, bool inherit, int id);
    [DllImport("kernel32.dll")] static extern int GetThreadDescription(IntPtr thread, out IntPtr name);
    [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr handle);
    [DllImport("kernel32.dll")] static extern IntPtr LocalFree(IntPtr ptr);

    static void Stats(int pid) {
        using (var process = Process.GetProcessById(pid)) {
            Console.WriteLine(process.TotalProcessorTime.Ticks);
            foreach (ProcessThread thread in process.Threads) {
                var handle = OpenThread(0x0800, false, thread.Id);
                if (handle == IntPtr.Zero) continue; // A short-lived capture thread may have exited.
                IntPtr name;
                if (GetThreadDescription(handle, out name) >= 0) {
                    Console.WriteLine(Marshal.PtrToStringUni(name));
                    LocalFree(name);
                }
                CloseHandle(handle);
            }
        }
    }

    static void Mark(string name) {
        Console.WriteLine(name);
        Console.Out.Flush();
    }

    static void Watch() {
        var doc = Window("Watch Document");
        doc.BackColor = Color.Goldenrod;
        doc.Controls.Add(new Label { Text = "Original", AutoSize = true });
        var witness = Window("Bystander");
        witness.Location = new Point(650, 100);
        witness.Deactivate += (s, e) => Mark("lost");
        doc.Activated += (s, e) => Mark("focused");
        Form dialog = null;
        doc.Shown += (s, e) => {
            witness.Show();
            witness.Activate();
            Mark("READY");
            new System.Threading.Thread(() => {
                for (;;) {
                    var cmd = Console.ReadLine();
                    if (cmd == null) return;
                    doc.BeginInvoke(new Action(() => {
                        Mark(cmd);
                        switch (cmd) {
                            case "check": Mark(Form.ActiveForm == witness ? "active" : "inactive"); break;
                            case "frame": doc.BackColor = Color.RoyalBlue; doc.Refresh(); break;
                            case "other": witness.Text = "Other Document"; break;
                            case "restore": doc.Text = "Watch Document"; break;
                            case "title": doc.Text = "Revised Document"; break;
                            case "bounds": doc.SetBounds(245, 230, 460, 340); break;
                            case "focus": doc.Activate(); break;
                            case "modal":
                                dialog = Window("Review");
                                dialog.ShowDialog(doc);
                                dialog.Dispose();
                                break;
                            case "dismiss": dialog.Close(); break;
                            case "hide": doc.Hide(); break;
                            case "closing":
                                doc.Hide();
                                System.Threading.Thread.Sleep(35); // Widen the hide-to-destroy interval.
                                doc.Close();
                                break;
                            case "closed": doc.Close(); break;
                        }
                    }));
                }
            }) { IsBackground = true }.Start();
        };
        Application.Run(doc);
    }

    [STAThread]
    static int Main(string[] args) {
        string mode = args.Length > 0 ? args[0] : "list";
        if (mode == "stats") { Stats(int.Parse(args[1])); return 0; }
        Application.EnableVisualStyles();
        if (mode == "settle") {
            var f = Window("Queue");
            var panel = Stack(f);
            var rows = new Label[6];
            var timer = new System.Windows.Forms.Timer();
            int n = 0;
            panel.Controls.Add(Btn("Fetch", (sender, e) => {
                Console.WriteLine("CLICK");
                rows[0].Text = "Loading";
                timer.Interval = args[1] == "dialog" ? 420 : args[1] == "list" ? 240 : 40;
                timer.Start();
            }));
            for (int i = 0; i < rows.Length; i++) {
                rows[i] = new Label { Text = "Pending", AutoSize = true };
                panel.Controls.Add(rows[i]);
            }
            timer.Tick += (sender, e) => {
                if (args[1] == "dialog") {
                    timer.Stop();
                    var dialog = Window("Review");
                    Stack(dialog).Controls.Add(new Label { Text = "Confirm Review", AutoSize = true });
                    dialog.Shown += (s, ev) => Console.WriteLine("DIALOG");
                    dialog.ShowDialog(f);
                } else if (args[1] == "list") {
                    timer.Interval = 85;
                    rows[n].Text = "Record " + (n + 1);
                    Console.WriteLine(rows[n].Text);
                    if (++n == rows.Length) timer.Stop();
                } else {
                    f.Text = "Change " + (++n);
                    Console.WriteLine("TICK");
                }
            };
            Ready(f);
            Application.Run(f);
            return 0;
        }
        if (mode == "watch") { Watch(); return 0; }
        if (mode == "reliability") {
            var name = Process.GetCurrentProcess().ProcessName;
            var pair = new Form[2];
            foreach (var side in new[] { "A", "B" }) {
                var form = Window("Fixture " + side);
                pair[side == "A" ? 0 : 1] = form;
                var panel = Stack(form);
                var status = new Label { Text = "Count 0", AutoSize = true };
                panel.Controls.Add(new Label { Text = name + " " + side, AutoSize = true });
                panel.Controls.Add(status);
                int count = 0;
                foreach (var id in new[] { "0", "1" }) {
                    string client = id;
                    panel.Controls.Add(Btn("Mark " + client, (s, e) => {
                        status.Text = "Count " + (++count);
                        Console.WriteLine("EVENT " + side + " mark " + client);
                    }));
                }
                form.KeyPreview = true;
                form.KeyPress += (s, e) => { Console.WriteLine("EVENT " + side + " key " + e.KeyChar); e.Handled = true; };
            }
            pair[0].Show();
            Ready(pair[1]);
            Application.Run(pair[1]);
            return 0;
        }
        if (mode == "modal") {
            // A parent with a counter, then a modal dialog (ShowDialog disables the parent).
            var parent = Window("Fixture Parent");
            var p = Stack(parent);
            var label = new Label { Text = "Parent clicks: 0", AutoSize = true };
            int clicks = 0;
            p.Controls.Add(label);
            p.Controls.Add(Btn("Increment Parent", (s, e) => { clicks++; label.Text = "Parent clicks: " + clicks; }));
            parent.Shown += (s, e) => {
                var dialog = Window("Fixture Dialog");
                dialog.Location = new Point(260, 260);
                dialog.Width = 300; dialog.Height = 160;
                var d = Stack(dialog);
                d.Controls.Add(new Label { Text = "Modal dialog", AutoSize = true });
                d.Controls.Add(Btn("Close Dialog", (s2, e2) => dialog.Close()));
                Ready(dialog);
                dialog.ShowDialog(parent);
            };
            Application.Run(parent);
            return 0;
        }
        if (mode == "list") {
            // Five items whose order reverses on "Shuffle".
            var f = Window("Fixture List");
            var p = Stack(f);
            var last = new Label { Text = "Last: none", AutoSize = true };
            var names = new[] { "Item A", "Item B", "Item C", "Item D", "Item E" };
            var items = new FlowLayoutPanel { FlowDirection = FlowDirection.TopDown, AutoSize = true, WrapContents = false };
            Action render = null;
            render = () => {
                items.Controls.Clear();
                foreach (var n in names) {
                    var name = n;
                    items.Controls.Add(Btn(name, (s, e) => last.Text = "Last: " + name));
                }
            };
            p.Controls.Add(last);
            p.Controls.Add(Btn("Shuffle", (s, e) => { Array.Reverse(names); render(); }));
            p.Controls.Add(items);
            render();
            Ready(f);
            Application.Run(f);
            return 0;
        }
        if (mode == "ole") {
            var form = Window("Fixture OLE");
            var list = new ListBox { Dock = DockStyle.Fill, AccessibleName = "Routes" };
            for (int index = 0; index < 15; index++) list.Items.Add("Route " + index);
            form.Controls.Add(list);
            var sink = Window("Outside target");
            sink.FormBorderStyle = FormBorderStyle.None;
            sink.TopMost = true;
            sink.AllowDrop = true;
            int downs = 0, starts = 0, enters = 0, drops = 0;
            Action report = () => sink.Text = String.Format("Outside target: down {0} start {1} enter {2} drop {3}", downs, starts, enters, drops);
            report();
            sink.DragEnter += (sender, evt) => { enters++; evt.Effect = DragDropEffects.Copy; report(); };
            sink.DragDrop += (sender, evt) => { drops++; evt.Effect = DragDropEffects.Copy; report(); };
            Point? origin = null;
            list.MouseDown += (sender, mouse) => { downs++; origin = mouse.Location; report(); };
            list.MouseUp += (sender, mouse) => origin = null;
            list.MouseMove += (sender, mouse) => {
                if (!origin.HasValue || Math.Abs(mouse.X - origin.Value.X) < SystemInformation.DragSize.Width) return;
                origin = null;
                starts++;
                report();
                list.DoDragDrop("test route", DragDropEffects.Copy);
            };
            form.Shown += (sender, evt) => {
                sink.Bounds = new Rectangle(Cursor.Position.X - 140, Cursor.Position.Y - 90, 280, 180);
                sink.Show();
                sink.Activate();
                Console.WriteLine("READY"); Console.Out.Flush();
            };
            Application.Run(form);
            return 0;
        }
        if (mode == "drag") {
            var form = Window("Fixture Drag");
            var pad = new Label { Dock = DockStyle.Fill, Text = "Drops: 0" };
            int drops = 0, activations = 0;
            bool held = false, crossed = false;
            pad.MouseDown += (sender, mouse) => { held = mouse.Button == MouseButtons.Left && mouse.X < 100; crossed = false; };
            pad.MouseMove += (sender, mouse) => { if (held && mouse.X > 120 && mouse.X < 220) crossed = true; };
            pad.MouseUp += (sender, mouse) => {
                if (held && crossed && mouse.Button == MouseButtons.Left && mouse.X > 240) drops++;
                held = false;
                pad.Text = "Drops: " + drops + " Activations: " + activations;
            };
            form.Controls.Add(pad);
            if (!SetProp(pad.Handle, "Computah.LocalDragOnly.v1", new IntPtr(1))) throw new InvalidOperationException();
            var cover = Window("User window");
            form.Shown += (sender, argsShown) => {
                cover.Show();
                cover.Activate();
                form.Activated += (owner, activation) => { activations++; pad.Text = "Activated"; };
                Console.WriteLine("READY"); Console.Out.Flush();
            };
            Application.Run(form);
            return 0;
        }
        if (mode == "checks") {
            var form = Window("Fixture Preferences");
            var panel = Stack(form);
            var alerts = new CheckBox { Text = "Alerts" };
            var sync = new CheckBox { Text = "Sync", FlatStyle = FlatStyle.System, AutoCheck = false };
            var managed = new CheckBox { Text = "Managed", FlatStyle = FlatStyle.System, AutoCheck = false };
            var native = new NativeOptions { Width = 300, Height = 30 };
            var status = new Label { AutoSize = true };
            panel.Controls.AddRange(new Control[] { new TextBox(), alerts, sync, managed, native, status });
            int clicks = 0, moves = 0;
            Action report = () => status.Text = String.Format("Settings: {0}{1}{2}{3} clicks {4} focus {5}",
                alerts.Checked ? 1 : 0, sync.Checked ? 1 : 0, managed.Checked ? 1 : 0, native.States, clicks, moves);
            var save = new Timer { Interval = 100 };
            save.Tick += (sender, evt) => { save.Stop(); sync.Checked = !sync.Checked; report(); };
            sync.Click += (sender, evt) => save.Start();
            var user = Window("Fixture Work");
            user.Controls.Add(new TextBox());
            form.Shown += (sender, evt) => {
                user.Show();
                user.Activate();
                form.Activated += (src, change) => { moves++; report(); };
                foreach (var box in new Control[] { alerts, sync, managed, native }) {
                    box.GotFocus += (src, change) => { moves++; report(); };
                    box.Click += (src, change) => { clicks++; report(); };
                }
                report();
                // Show/Activate can return before Windows gives the work window focus.
                // Stop all activation attempts before the first agent action.
                var setup = new Timer { Interval = 50 };
                int attempts = 0;
                setup.Tick += (src, tick) => {
                    if (GetForegroundWindow() == user.Handle) {
                        setup.Stop();
                        Console.WriteLine("WORK " + user.Handle.ToInt64());
                        Console.WriteLine("READY"); Console.Out.Flush();
                    } else if (++attempts > 80) {
                        Console.Error.WriteLine("Fixture Work did not take foreground");
                        Environment.Exit(3);
                    } else {
                        // Same unassigned key release as the Windows bystander.
                        keybd_event(0xE8, 0, 2, UIntPtr.Zero);
                        user.Activate();
                    }
                };
                setup.Start();
            };
            Application.Run(form);
            return 0;
        }
        if (mode == "combo") {
            // An editable combo box in a window the user is not in, and the user's window in front.
            // "Focus moves" counts every activation of the combo window and every focus on the combo
            // after READY; a background write must leave it at 0.
            var f = Window("Fixture Combo");
            var p = Stack(f);
            int moves = 0;
            bool armed = false;
            var movesLabel = new Label { Text = "Focus moves: 0", AutoSize = true };
            var seen = new Label { Text = "Team text: Design", AutoSize = true };
            Action moved = () => { if (armed) { moves++; movesLabel.Text = "Focus moves: " + moves; } };
            var first = new TextBox { Name = "Notes", AccessibleName = "Notes", Width = 200 };
            var combo = new ComboBox { DropDownStyle = ComboBoxStyle.DropDown, AccessibleName = "Team", Width = 200 };
            combo.Items.AddRange(new object[] { "Design", "Research", "Sales" });
            combo.Text = "Design";
            combo.TextChanged += (s, e) => seen.Text = "Team text: " + combo.Text;
            combo.GotFocus += (s, e) => moved();
            f.Activated += (s, e) => moved();
            p.Controls.Add(first);
            p.Controls.Add(new Label { Text = "Team", AutoSize = true });
            p.Controls.Add(combo);
            p.Controls.Add(seen);
            var route = new ComboBox { DropDownStyle = ComboBoxStyle.DropDownList, AccessibleName = "Route", Width = 200 };
            route.Items.AddRange(new object[] { "Trail", "Canal", "Ridge" });
            route.SelectedIndex = 0;
            var picked = new Label { Text = "Route chosen: Trail", AutoSize = true };
            route.SelectedIndexChanged += (sender, evt) => picked.Text = "Route chosen: " + route.SelectedItem;
            route.GotFocus += (sender, evt) => moved();
            route.DropDown += (sender, evt) => moved();
            p.Controls.Add(new Label { Text = "Route", AutoSize = true });
            p.Controls.Add(route);
            p.Controls.Add(picked);
            p.Controls.Add(movesLabel);
            var user = Window("Fixture User");
            user.Location = new Point(700, 200);
            var u = Stack(user);
            u.Controls.Add(new TextBox { AccessibleName = "User typing", Width = 200 });
            f.Shown += (s, e) => {
                user.Show();
                user.Activate();
                var t = new Timer { Interval = 300 };
                t.Tick += (s2, e2) => { t.Stop(); armed = true; Console.WriteLine("READY"); Console.Out.Flush(); };
                t.Start();
            };
            Application.Run(f);
            return 0;
        }
        if (mode == "richedit") {
            var f = Window("Fixture RichEdit");
            Stack(f).Controls.Add(new RichEdit50 { Width = 380, Height = 200 });
            Ready(f);
            Application.Run(f);
            return 0;
        }
        Console.Error.WriteLine("unknown mode " + mode);
        return 2;
    }
}
