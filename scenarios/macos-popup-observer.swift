import AppKit

let target = Int(CommandLine.arguments[1])!
let stop = CommandLine.arguments[2]
let app = NSApplication.shared
app.setActivationPolicy(.regular)
let screen = NSScreen.main!
var frame = screen.visibleFrame.insetBy(dx: 40, dy: 40)
frame.size.width = screen.frame.width / 2 - 40
let window = NSWindow(contentRect: frame, styleMask: [.titled], backing: .buffered, defer: false)
window.title = "Editorial draft"
let editor = NSTextView(frame: window.contentView!.bounds)
window.contentView!.addSubview(editor)
window.makeKeyAndOrderFront(nil)
window.makeFirstResponder(editor)
app.activate(ignoringOtherApps: true)
let area = CGRect(x: window.frame.minX, y: screen.frame.maxY - window.frame.maxY,
                  width: window.frame.width, height: window.frame.height)
let begun = ProcessInfo.processInfo.systemUptime
var typed = 0, samples = 0
var nextKey = 0.0
var finish: Double?
var failures = Set<String>()
let timer = Timer.scheduledTimer(withTimeInterval: 0.003, repeats: true) { timer in
    let now = ProcessInfo.processInfo.systemUptime
    if now - begun < 0.4 { return }
    if now - begun > 30 { exit(2) }
    if !window.isKeyWindow || window.firstResponder !== editor || !app.isActive { failures.insert("focus") }
    let windows = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID) as? [[String: Any]] ?? []
    guard let index = windows.firstIndex(where: { $0["kCGWindowNumber"] as? Int == window.windowNumber }) else { exit(3) }
    var overlaps = false
    for (position, record) in windows.enumerated() where record["kCGWindowOwnerPID"] as? Int == target {
        guard let bounds = record["kCGWindowBounds"] as? [String: Any],
              let rect = CGRect(dictionaryRepresentation: bounds as CFDictionary), rect.intersects(area),
              rect.width > 10, rect.height > 10 else { continue }
        overlaps = true
        if position < index { failures.insert("raised layer \(record["kCGWindowLayer"] as? Int ?? -1)") }
    }
    if !overlaps { failures.insert("no overlap") }
    if samples == 0 { print("ready"); fflush(stdout) }
    samples += 1
    if finish == nil && FileManager.default.fileExists(atPath: stop) { finish = now + 2 }
    if now >= nextKey && now < (finish ?? .infinity) - 0.65 {
        for down in [true, false] {
            CGEvent(keyboardEventSource: nil, virtualKey: 0, keyDown: down)?.post(tap: .cghidEventTap)
        }
        typed += 1
        nextKey = now + 0.1
    }
    if let finish, now >= finish {
        if editor.string != String(repeating: "a", count: typed) { failures.insert("typing") }
        print("samples", samples, "typed", typed, "received", editor.string.count, "failures", failures)
        if failures.isEmpty { print("verified") }
        fflush(stdout)
        timer.invalidate()
    }
}
app.run()
