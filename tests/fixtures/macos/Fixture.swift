// Small AppKit fixture for scenarios/. Usage: ComputahFixture <modal|popup|list|drag|cover>
// Prints READY once its windows are on screen. Each mode reproduces one bug class.
import AppKit

let mode = CommandLine.arguments.dropFirst().first ?? "list"

func window(_ title: String, _ frame: NSRect) -> NSWindow {
    let w = NSWindow(contentRect: frame, styleMask: [.titled, .closable], backing: .buffered, defer: false)
    w.title = title
    w.isReleasedWhenClosed = false
    return w
}

func stack(_ views: [NSView], in w: NSWindow) {
    let s = NSStackView(views: views)
    s.orientation = .vertical
    s.alignment = .leading
    s.edgeInsets = NSEdgeInsets(top: 16, left: 16, bottom: 16, right: 16)
    w.contentView = s
}

final class Handler: NSObject {
    let fn: () -> Void
    init(_ fn: @escaping () -> Void) { self.fn = fn }
    @objc func fire() { fn() }
}
var handlers: [Handler] = []

func button(_ title: String, _ fn: @escaping () -> Void) -> NSButton {
    let h = Handler(fn)
    handlers.append(h)
    return NSButton(title: title, target: h, action: #selector(Handler.fire))
}

// Drag source: starts a native drag session carrying its text.
final class DragSource: NSTextField, NSDraggingSource {
    func draggingSession(_: NSDraggingSession, sourceOperationMaskFor _: NSDraggingContext) -> NSDragOperation { .copy }
    override func mouseDown(with _: NSEvent) {}
    override func mouseDragged(with event: NSEvent) {
        let item = NSDraggingItem(pasteboardWriter: stringValue as NSString)
        item.setDraggingFrame(bounds, contents: nil)
        beginDraggingSession(with: [item], event: event, source: self)
    }
}

// Drop target: counts drops it receives and shows the dropped text.
final class DropTarget: NSTextField {
    var prefix = "Drops"
    var count = 0
    override init(frame: NSRect) {
        super.init(frame: frame)
        registerForDraggedTypes([.string])
    }
    required init?(coder: NSCoder) { fatalError() }
    override func draggingEntered(_: NSDraggingInfo) -> NSDragOperation { .copy }
    override func performDragOperation(_ info: NSDraggingInfo) -> Bool {
        count += 1
        let text = info.draggingPasteboard.string(forType: .string) ?? ""
        stringValue = "\(prefix): \(count) (\(text))"
        return true
    }
}

let app = NSApplication.shared
app.setActivationPolicy(.regular)
// Exit when orphaned: the runner SIGKILLs us, and Foundation's Process gives the cover its own group.
let parentPid = getppid()
Timer.scheduledTimer(withTimeInterval: 0.25, repeats: true) { _ in if getppid() != parentPid { exit(0) } }
var keep: [NSWindow] = []

switch mode {
case "modal":
    // A parent window with a counter, then an app-modal dialog over it.
    let label = NSTextField(labelWithString: "Parent clicks: 0")
    var clicks = 0
    let parent = window("Fixture Parent", NSRect(x: 200, y: 300, width: 420, height: 220))
    stack([label, button("Increment Parent") { clicks += 1; label.stringValue = "Parent clicks: \(clicks)" }], in: parent)
    parent.orderFrontRegardless()
    let dialog = window("Fixture Dialog", NSRect(x: 260, y: 340, width: 300, height: 140))
    stack([NSTextField(labelWithString: "Modal dialog"), button("Close Dialog") { app.stopModal(); dialog.close() }], in: dialog)
    keep = [parent, dialog]
    DispatchQueue.main.async {
        print("READY"); fflush(stdout)
        app.runModal(for: dialog)
    }
case "popup":
    // A main window plus a borderless same-PID popup panel above it.
    let label = NSTextField(labelWithString: "Picked: none")
    let main = window("Fixture Main", NSRect(x: 200, y: 300, width: 420, height: 220))
    stack([label], in: main)
    main.orderFrontRegardless()
    let popup = NSPanel(contentRect: NSRect(x: 240, y: 320, width: 220, height: 90), styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: false)
    popup.level = .popUpMenu
    popup.isReleasedWhenClosed = false
    stack([NSTextField(labelWithString: "Popup item"), button("Pick Popup Item") { label.stringValue = "Picked: popup" }], in: popup)
    popup.orderFrontRegardless()
    keep = [main, popup]
    print("READY"); fflush(stdout)
case "list":
    // Five items whose order reverses on "Shuffle": an old handle to "Item B" must not click another item.
    let label = NSTextField(labelWithString: "Last: none")
    let w = window("Fixture List", NSRect(x: 200, y: 300, width: 360, height: 320))
    var names = ["Item A", "Item B", "Item C", "Item D", "Item E"]
    var render: () -> Void = {}
    render = {
        let items = names.map { n in button(n) { label.stringValue = "Last: \(n)" } }
        stack([label, button("Shuffle") { names.reverse(); render() }] + items, in: w)
    }
    render()
    w.orderFrontRegardless()
    keep = [w]
    print("READY"); fflush(stdout)
case "drag":
    // Drag source, an uncovered target, and a target covered by another app's window (ComputahCover).
    let w = window("Fixture Drag", NSRect(x: 200, y: 300, width: 420, height: 260))
    let source = DragSource(labelWithString: "Drag Me")
    source.setAccessibilityLabel("Drag Me")
    let target = DropTarget(frame: NSRect(x: 0, y: 0, width: 300, height: 60))
    target.isEditable = false
    target.stringValue = "Drops: 0"
    target.setAccessibilityLabel("Drop Here")
    // Uncovered control target: proves background drags work at all before the covered case counts.
    let open = DropTarget(frame: NSRect(x: 0, y: 0, width: 300, height: 30))
    open.prefix = "Open drops"
    open.isEditable = false
    open.stringValue = "Open drops: 0"
    open.setAccessibilityLabel("Open Drop")
    stack([source, open, NSView(frame: NSRect(x: 0, y: 0, width: 10, height: 80)), target], in: w)
    w.orderFrontRegardless()
    keep = [w]
    // The cover window is centred on the drop target's screen rect, whatever the display layout.
    w.contentView?.layoutSubtreeIfNeeded()
    let r = w.convertToScreen(target.convert(target.bounds, to: nil)).insetBy(dx: -40, dy: -30)
    let cover = Bundle.main.bundleURL.deletingLastPathComponent()
        .appendingPathComponent("ComputahCover.app/Contents/MacOS/ComputahCover")
    let p = Process()
    p.executableURL = cover
    p.arguments = ["cover", "\(r.origin.x)", "\(r.origin.y)", "\(r.width)", "\(r.height)"]
    let pipe = Pipe()
    p.standardOutput = pipe
    try! p.run()
    _ = pipe.fileHandleForReading.availableData // wait for the cover's READY
    print("READY"); fflush(stdout)
case "cover":
    // Sits over the Fixture Drag drop target; its rect comes from the drag fixture's arguments.
    let a = CommandLine.arguments.dropFirst(2).compactMap { Double($0) }
    let rect = a.count == 4 ? NSRect(x: a[0], y: a[1], width: a[2], height: a[3]) : NSRect(x: 180, y: 260, width: 460, height: 160)
    let target = DropTarget(frame: NSRect(x: 0, y: 0, width: 300, height: 60))
    target.prefix = "Cover drops"
    target.isEditable = false
    target.stringValue = "Cover drops: 0"
    let w = window("Fixture Cover", .zero)
    w.setFrame(rect, display: true)
    stack([target], in: w)
    w.orderFrontRegardless()
    keep = [w]
    print("READY"); fflush(stdout)
default:
    FileHandle.standardError.write("unknown mode \(mode)\n".data(using: .utf8)!)
    exit(2)
}
app.run()
