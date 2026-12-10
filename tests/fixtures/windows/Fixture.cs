// WinForms fixture for scenarios/. Usage: ComputahFixture.exe <modal|list>. Prints READY once shown.
// Build: tests/fixtures/windows/build.ps1 (csc.exe from .NET Framework 4, present on every Windows).
using System;
using System.Diagnostics;
using System.Drawing;
using System.Windows.Forms;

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
        Console.Error.WriteLine("unknown mode " + mode);
        return 2;
    }
}
