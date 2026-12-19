// Live AppKit fixture for virtual_display.live.mjs. The opt-in witness types only while its own field is key.
import AppKit

let app = NSApplication.shared
let witness = CommandLine.arguments.contains("--witness")
let parent = getppid()
let previous = NSWorkspace.shared.frontmostApplication
app.setActivationPolicy(.regular)
let win = NSWindow(contentRect: NSRect(x: 150, y: 240, width: 420, height: 240),
                   styleMask: [.titled, .resizable], backing: .buffered, defer: false)
win.title = "Display Probe"
win.alphaValue = 0.02
win.ignoresMouseEvents = true
win.hasShadow = false
let field = NSTextField(frame: NSRect(x: 12, y: 70, width: 385, height: 25))
win.contentView?.addSubview(field)

func logEvent(_ line: String) { print(line); fflush(stdout) }
final class Counter: NSObject {
    var count = 0
    @objc func increment() {
        count += 1
        field.stringValue = "Count \(count)"
        logEvent("CLICK \(count)")
    }
}
let counter = Counter()
var armed = false
var lost = 0
var expected = ""

if witness {
    guard CGEventSource.secondsSinceLastEventType(.hidSystemState, eventType: .keyDown) > 2,
          CGEventSource.secondsSinceLastEventType(.hidSystemState, eventType: .leftMouseDown) > 2 else {
        fputs("Physical input active, declining witness run.\n", stderr)
        exit(2)
    }
    win.makeKeyAndOrderFront(nil)
    win.makeFirstResponder(field)
    app.activate(ignoringOtherApps: true)
    for event in [NSApplication.didResignActiveNotification, NSWindow.didResignKeyNotification] {
        NotificationCenter.default.addObserver(forName: event, object: nil, queue: .main) { _ in
            if armed { lost += 1 }
        }
    }
} else {
    let button = NSButton(title: "Increment", target: counter, action: #selector(Counter.increment))
    button.frame = NSRect(x: 12, y: 125, width: 148, height: 38)
    win.contentView?.addSubview(button)
    win.orderBack(nil)
}
Timer.scheduledTimer(withTimeInterval: 0.025, repeats: true) { _ in
    if getppid() != parent { exit(0) }
    if !armed && (!witness || (app.isActive && win.isKeyWindow && field.currentEditor() != nil)) {
        armed = true
        logEvent("READY \(win.windowNumber)")
    }
    if !witness { win.alphaValue = win.screen == NSScreen.screens.first ? 0.02 : 1 }
}
DispatchQueue.global().async {
    while let line = readLine() {
        DispatchQueue.main.async {
            if line == "KEY" && witness {
                let index = expected.count % 4
                let char = Array("asdf")[index]
                expected.append(char)
                guard lost == 0, app.isActive, win.isKeyWindow, field.currentEditor() != nil,
                      win.screen == NSScreen.screens.first,
                      NSWorkspace.shared.frontmostApplication?.processIdentifier == getpid(),
                      CGEventSource.flagsState(.hidSystemState).intersection([.maskCommand, .maskControl, .maskAlternate]).isEmpty
                else { lost += 1; return }
                // Exercise session routing. Addressing keys to our own PID would hide misdelivery.
                for down in [true, false] {
                    let event = CGEvent(keyboardEventSource: nil, virtualKey: CGKeyCode(index), keyDown: down)
                    event?.flags = []
                    var unit = char.utf16.first!
                    event?.keyboardSetUnicodeString(stringLength: 1, unicodeString: &unit)
                    event?.post(tap: .cgSessionEventTap)
                }
            } else if line == "RESULT" {
                let received = field.currentEditor()?.string ?? field.stringValue
                logEvent("RESULT \(expected.count) \(received.count) \(received == expected) \(lost)")
            }
        }
    }
    DispatchQueue.main.async {
        if witness && app.isActive { previous?.activate(options: []) }
        exit(0)
    }
}
app.run()
