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

static class Fixture {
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

    [STAThread]
    static int Main(string[] args) {
        string mode = args.Length > 0 ? args[0] : "list";
        Application.EnableVisualStyles();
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
