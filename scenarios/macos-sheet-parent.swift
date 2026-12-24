// Build: swiftc macos-sheet-parent.swift, put it in an app bundle with the id test.sheetbox, start it, then run macos-sheet-parent.js.
import AppKit
// Two fields and a button that asks a question on a sheet. The sheet covers neither field.
let app = NSApplication.shared; app.setActivationPolicy(.regular)
let win = NSWindow(contentRect: NSRect(x: 200, y: 200, width: 700, height: 560), styleMask: [.titled, .closable], backing: .buffered, defer: false); win.title = "Sheet parent"
for (i, name) in ["Name", "Status"].enumerated() { let f = NSTextField(string: "old"); f.frame = NSRect(x: 20, y: 20 + i * 40, width: 200, height: 24); f.setAccessibilityLabel(name); win.contentView!.addSubview(f) }
final class Asker: NSObject { @objc func ask() { let a = NSAlert(); a.messageText = "Save the changes?"; a.addButton(withTitle: "Save"); a.addButton(withTitle: "Cancel"); a.beginSheetModal(for: win) } }
let asker = Asker(), ask = NSButton(title: "Ask", target: asker, action: #selector(Asker.ask)); ask.frame = NSRect(x: 560, y: 20, width: 100, height: 30); win.contentView!.addSubview(ask)
win.makeKeyAndOrderFront(nil); app.run()
