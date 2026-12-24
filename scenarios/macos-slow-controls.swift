// Build: swiftc macos-slow-controls.swift, put it in an app bundle with the id test.slowbox, start it, then run macos-slow-controls.js.
import AppKit
// slow: a checkbox that shows its press after argv[1] ms, one that never changes, and a text field to paste into. Prints every press.
let delay = Double(CommandLine.arguments.dropFirst().first ?? "400")! / 1000
final class Box: NSButton {
  var works = true
  func toggle(_ how: String) { print(title, how); fflush(stdout); if works { DispatchQueue.main.asyncAfter(deadline: .now() + delay) { self.state = self.state == .on ? .off : .on } } }
  override func accessibilityPerformPress() -> Bool { toggle("ax"); return true }
  override func mouseDown(with e: NSEvent) { toggle("mouse") }
}
let app = NSApplication.shared; app.setActivationPolicy(.regular)
let win = NSWindow(contentRect: NSRect(x: 200, y: 300, width: 420, height: 200), styleMask: [.titled, .closable], backing: .buffered, defer: false); win.title = "Slow controls"
for (i, name) in ["Slow box", "Dead box"].enumerated() { let b = Box(checkboxWithTitle: name, target: nil, action: nil); b.frame = NSRect(x: 20, y: 150 - i * 40, width: 200, height: 24); b.works = i == 0; win.contentView!.addSubview(b) }
let f = NSTextField(string: "old text"); f.frame = NSRect(x: 20, y: 40, width: 360, height: 24); win.contentView!.addSubview(f)
let g = NSTextField(string: ""); g.frame = NSRect(x: 20, y: 8, width: 360, height: 24); g.placeholderString = "empty"; win.contentView!.addSubview(g)
let bar = NSMenu(), appItem = NSMenuItem(), editItem = NSMenuItem(); bar.addItem(appItem); bar.addItem(editItem); appItem.submenu = NSMenu()
let edit = NSMenu(title: "Edit"); edit.addItem(withTitle: "Paste", action: #selector(NSText.paste(_:)), keyEquivalent: "v"); edit.addItem(withTitle: "Select All", action: #selector(NSText.selectAll(_:)), keyEquivalent: "a"); editItem.submenu = edit; app.mainMenu = bar
win.makeKeyAndOrderFront(nil); app.activate(ignoringOtherApps: true); app.run()
