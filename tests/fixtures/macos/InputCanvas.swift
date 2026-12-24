// Standalone AppKit input receiver for tests/e2e/input-canvas.py.
import AppKit

func log(_ message: String) {
    print(message)
    fflush(stdout)
}

final class Canvas: NSView {
    var held = Set<String>()
    var strokes = [NSBezierPath]()
    var gestures = [String]()
    override var acceptsFirstResponder: Bool { true }
    override var isFlipped: Bool { true }

    func record(_ action: String) {
        log("\(action) held=\(held.sorted().joined(separator: ","))")
        needsDisplay = true
    }
    override func keyDown(with e: NSEvent) {
        held.insert("k\(e.keyCode)")
        record("keyDown \(e.keyCode)")
    }
    override func keyUp(with e: NSEvent) {
        held.remove("k\(e.keyCode)")
        record("keyUp \(e.keyCode)")
    }
    override func flagsChanged(with e: NSEvent) {
        record("shift \(e.modifierFlags.contains(.shift))")
    }
    override func mouseDown(with e: NSEvent) {
        held.insert("b\(e.buttonNumber)")
        let stroke = NSBezierPath()
        stroke.lineWidth = 4
        stroke.lineCapStyle = .round
        stroke.move(to: convert(e.locationInWindow, from: nil))
        strokes.append(stroke)
        record("down \(e.buttonNumber)")
        if CommandLine.arguments.contains("--resize") {
            window?.setContentSize(NSSize(width: 270, height: 480))
        }
    }
    override func mouseDragged(with e: NSEvent) {
        let p = convert(e.locationInWindow, from: nil)
        strokes.last?.line(to: p)
        record("drag \(Int(p.x)) \(Int(p.y)) shift=\(e.modifierFlags.contains(.shift))")
    }
    override func mouseUp(with e: NSEvent) {
        held.remove("b\(e.buttonNumber)")
        record("up \(e.buttonNumber)")
    }
    override func rightMouseDown(with e: NSEvent) { mouseDown(with: e) }
    override func rightMouseDragged(with e: NSEvent) { mouseDragged(with: e) }
    override func rightMouseUp(with e: NSEvent) { mouseUp(with: e) }
    override func otherMouseDown(with e: NSEvent) { mouseDown(with: e) }
    override func otherMouseDragged(with e: NSEvent) { mouseDragged(with: e) }
    override func otherMouseUp(with e: NSEvent) { mouseUp(with: e) }
    func gesture(_ name: String) { gestures.append(name); record(name) }
    override func magnify(with e: NSEvent) { gesture("magnify \(e.magnification)") }
    override func rotate(with e: NSEvent) { gesture("rotate \(e.rotation)") }
    override func smartMagnify(with e: NSEvent) { gesture("smartZoom") }
    override func swipe(with e: NSEvent) { gesture("swipe \(e.deltaX) \(e.deltaY)") }

    override func draw(_ rect: NSRect) {
        NSColor.white.setFill()
        bounds.fill()
        NSColor.systemBlue.setStroke()
        for path in strokes { path.stroke() }
        let status = "Held: " + (held.isEmpty ? "none" : held.sorted().joined(separator: ", "))
        let text = status + "\n" + gestures.joined(separator: "   ")
        text.draw(at: NSPoint(x: 20, y: bounds.height - 64),
                  withAttributes: [.font: NSFont.systemFont(ofSize: 15), .foregroundColor: NSColor.black])
    }
}

let app = NSApplication.shared
if CommandLine.arguments.contains("--escape") {
    for down in [true, false] {
        CGEvent(keyboardEventSource: nil, virtualKey: 53, keyDown: down)?.post(tap: .cghidEventTap)
    }
    exit(0)
}
app.setActivationPolicy(.regular)
let window = NSWindow(contentRect: NSRect(x: 100, y: 100, width: 740, height: 480),
                      styleMask: [.titled, .closable], backing: .buffered, defer: false)
window.title = "Input canvas"
let canvas = Canvas(frame: window.contentView!.bounds)
canvas.setAccessibilityElement(true)
canvas.setAccessibilityRole(.group)
canvas.setAccessibilityLabel("Drawing canvas")
window.contentView = canvas
let secure = NSSecureTextField(frame: NSRect(x: 500, y: 20, width: 200, height: 28))
secure.placeholderString = "Password test"
canvas.addSubview(secure)
window.makeKeyAndOrderFront(nil)
window.makeFirstResponder(CommandLine.arguments.contains("--secure") ? secure : canvas)
app.activate(ignoringOtherApps: true)
Timer.scheduledTimer(withTimeInterval: 0.1, repeats: true) { _ in
    if !canvas.strokes.isEmpty && canvas.held.isEmpty {
        let key = CGEventSource.keyState(.combinedSessionState, key: 49)
        let mouse = CGEventSource.buttonState(.combinedSessionState, button: .left)
        let shift = CGEventSource.flagsState(.combinedSessionState).contains(.maskShift)
        if !key && !mouse && !shift { log("OS clear held=") }
        else { log("OS space=\(key) left=\(mouse) shift=\(shift)") }
    }
    if !secure.stringValue.isEmpty { log("FAIL secure field changed") }
}
log("ready \(window.windowNumber)")
app.run()
