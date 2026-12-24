// The user's key window for focus_tap.rs `queued_key_survives_focus_tap_teardown`: types a letter into its own field
// for each `KEY` line, and at `RESULT` prints how many it sent, how many arrived, whether they match, and focus losses.
import AppKit

let app = NSApplication.shared
let parent = getppid()
let previous = NSWorkspace.shared.frontmostApplication
app.setActivationPolicy(.regular)
let win = NSWindow(contentRect: NSRect(x: 150, y: 240, width: 420, height: 240),
                   styleMask: [.titled, .resizable], backing: .buffered, defer: false)
let field = NSTextField(frame: NSRect(x: 12, y: 70, width: 385, height: 25))
win.contentView?.addSubview(field)
var armed = false
var lost = 0
var expected = ""
func say(_ line: String) { print(line); fflush(stdout) }

win.makeKeyAndOrderFront(nil)
win.makeFirstResponder(field)
app.activate(ignoringOtherApps: true)
for event in [NSApplication.didResignActiveNotification, NSWindow.didResignKeyNotification] {
    NotificationCenter.default.addObserver(forName: event, object: nil, queue: .main) { _ in if armed { lost += 1 } }
}
func focused() -> Bool { app.isActive && win.isKeyWindow && field.currentEditor() != nil }
Timer.scheduledTimer(withTimeInterval: 0.025, repeats: true) { _ in
    if getppid() != parent { exit(0) }
    if !armed && focused() { armed = true; say("READY \(win.windowNumber)") }
}
func typeNext() {
    let index = expected.count % 4
    let char = Array("asdf")[index]
    expected.append(char)
    guard lost == 0, focused() else { lost += 1; return }
    // Session routing on purpose: keys addressed to our own PID would hide a misdelivery.
    for down in [true, false] {
        let event = CGEvent(keyboardEventSource: nil, virtualKey: CGKeyCode(index), keyDown: down)
        event?.flags = []
        var unit = char.utf16.first!
        event?.keyboardSetUnicodeString(stringLength: 1, unicodeString: &unit)
        event?.post(tap: .cgSessionEventTap)
    }
}
DispatchQueue.global().async {
    while let line = readLine() {
        DispatchQueue.main.async {
            if line == "KEY" { typeNext() } else if line == "RESULT" {
                let received = field.currentEditor()?.string ?? field.stringValue
                say("RESULT \(expected.count) \(received.count) \(received == expected) \(lost)")
            }
        }
    }
    DispatchQueue.main.async {
        if app.isActive { previous?.activate(options: []) }
        exit(0)
    }
}
app.run()
