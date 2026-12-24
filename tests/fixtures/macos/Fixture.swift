// Small AppKit fixture for scenarios/. Usage: ComputahFixture <modal|modal-under|popup|list|hover <page>|drag|cover|steal|form|secure|grab>
// Prints READY once its windows are on screen. Each mode reproduces one bug class. ComputahGrab, launched by bundle
// id with no arguments, runs mode grab.
import AppKit
import WebKit
import Carbon // Enable/DisableSecureEventInput

let mode = CommandLine.arguments.dropFirst().first(where: { !$0.hasPrefix("-") })
    ?? (Bundle.main.bundleIdentifier == "dev.computah.ComputahGrab" ? "grab" : "list")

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

// Prints `ready` once the window numbers in `top` head the on-screen app windows front to back, calling `raise` until
// they do. An app activating while a window comes up (ours at launch, or the cover) can leave it under another app's
// window, which would then cover what the scenario treats as uncovered.
// With `above`, the windows must head this app's on-screen windows at every layer instead.
func readyOnTop(_ top: [Int], _ ready: String, above: Bool = false, raise: @escaping () -> Void, tries: Int = 0) {
    let order = (CGWindowListCopyWindowInfo([.optionOnScreenOnly], kCGNullWindowID) as? [[String: Any]] ?? [])
        .filter { above ? ($0[kCGWindowOwnerPID as String] as? Int32) == getpid() : ($0[kCGWindowLayer as String] as? Int) == 0 }
        .compactMap { $0[kCGWindowNumber as String] as? Int }
    if order.prefix(top.count).elementsEqual(top) { print(ready); fflush(stdout); return }
    if tries == 40 { FileHandle.standardError.write("windows \(top) not on top: \(order)\n".data(using: .utf8)!); exit(3) }
    raise()
    later(0.05) { readyOnTop(top, ready, above: above, raise: raise, tries: tries + 1) }
}

// Runs `fn` after `seconds` on the main run loop, also inside `runModal` (whose mode the main queue doesn't serve).
func later(_ seconds: Double, _ fn: @escaping () -> Void) {
    let t = Timer(timeInterval: seconds, repeats: false) { _ in fn() }
    for m: RunLoop.Mode in [.common, .modalPanel] { RunLoop.main.add(t, forMode: m) }
}

func button(_ title: String, _ fn: @escaping () -> Void) -> NSButton {
    let h = Handler(fn)
    handlers.append(h)
    return NSButton(title: title, target: h, action: #selector(Handler.fire))
}

// Drag source: starts a native drag session carrying its text.
final class DragSource: NSTextField, NSDraggingSource {
    func draggingSession(_: NSDraggingSession, sourceOperationMaskFor _: NSDraggingContext) -> NSDragOperation { .copy }
    override func mouseDown(with _: NSEvent) {}
    var preview: ((String) -> Void)?
    override func mouseDragged(with event: NSEvent) {
        if let preview { preview(stringValue); return }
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
        if mode == "drag-reject" {
            stringValue = "\(prefix): 0 (rejected)"
            return false
        }
        count += 1
        let text = info.draggingPasteboard.string(forType: .string) ?? ""
        stringValue = "\(prefix): \(count) (\(text))"
        return true
    }
}

final class HoverRow: NSView {
    let extra = button("Archive message") {}
    override init(frame: NSRect) {
        super.init(frame: frame)
        setAccessibilityElement(true)
        setAccessibilityRole(.group)
        setAccessibilityLabel("Inbox row")
        let label = NSTextField(labelWithString: "Inbox row")
        label.frame = NSRect(x: 12, y: 10, width: 110, height: 22)
        addSubview(label)
        extra.frame = NSRect(x: 125, y: 6, width: 170, height: 30)
        extra.isHidden = true
        addSubview(extra)
        addTrackingArea(NSTrackingArea(rect: bounds, options: [.activeAlways, .mouseEnteredAndExited],
                                       owner: self, userInfo: nil))
    }
    required init?(coder: NSCoder) { fatalError() }
    override func mouseEntered(with event: NSEvent) { extra.isHidden = false }
    override func mouseExited(with event: NSEvent) { extra.isHidden = true }
    override func accessibilityPerformShowAlternateUI() -> Bool { extra.isHidden = false; return true }
    override func accessibilityPerformShowDefaultUI() -> Bool { extra.isHidden = true; return true }
}

let app = NSApplication.shared
app.setActivationPolicy(.regular)
// Exit when orphaned: the runner SIGKILLs us, and Foundation's Process gives the cover its own group.
let parentPid = getppid()
Timer.scheduledTimer(withTimeInterval: 0.25, repeats: true) { _ in if getppid() != parentPid { exit(0) } }
var keep: [NSWindow] = []
var closeGuard: NSWindowDelegate?

switch mode {
case "hover":
    let w = window("Hover fixture", NSRect(x: 60, y: 150, width: 420, height: 260))
    w.acceptsMouseMovedEvents = true
    let row = HoverRow(frame: NSRect(x: 10, y: 200, width: 310, height: 42))
    let info = button("Info") {}
    info.toolTip = "Messages expire in seven days"
    info.frame = NSRect(x: 12, y: 145, width: 100, height: 32)
    let web = WKWebView(frame: NSRect(x: 8, y: 10, width: 400, height: 120))
    let page = URL(fileURLWithPath: CommandLine.arguments[2])
    web.loadFileURL(page, allowingReadAccessTo: page)
    for view in [row, info, web] as [NSView] { w.contentView?.addSubview(view) }
    w.orderFrontRegardless()
    keep.append(w)
    print("READY"); fflush(stdout)

case "reliability":
    let name = ProcessInfo.processInfo.processName
    for side in ["A", "B"] {
        let w = window("Fixture \(side)", NSRect(x: side == "A" ? 120 : 500, y: 280, width: 340, height: 220))
        var count = 0
        let status = NSTextField(labelWithString: "Count 0")
        let marks = ["0", "1"].map { client in
            button("Mark \(client)") {
                count += 1
                status.stringValue = "Count \(count)"
                print("EVENT \(side) mark \(client)")
                fflush(stdout)
            }
        }
        stack([NSTextField(labelWithString: "\(name) \(side)"), status] + marks, in: w)
        NSEvent.addLocalMonitorForEvents(matching: .keyDown) { event in
            if event.window === w {
                print("EVENT \(side) key \(event.charactersIgnoringModifiers ?? "")")
                fflush(stdout)
                return nil
            }
            return event
        }
        w.makeKeyAndOrderFront(nil)
        keep.append(w)
    }
    app.activate(ignoringOtherApps: true)
    var previous = -1
    var ready = false
    Timer.scheduledTimer(withTimeInterval: 0.02, repeats: true) { _ in
        let key = app.isActive ? app.keyWindow?.windowNumber ?? 0 : 0
        if key != previous {
            print("FOCUS \(key)")
            fflush(stdout)
            previous = key
        }
        if !ready {
            if key == keep.last?.windowNumber {
                print("READY"); fflush(stdout)
                ready = true
            } else {
                keep.last?.makeKeyAndOrderFront(nil)
                app.activate(ignoringOtherApps: true)
            }
        }
    }
case "editor":
    let document = window("Fixture Draft", NSRect(x: 180, y: 180, width: 440, height: 260))
    let inspector = window("Draft Details", NSRect(x: 200, y: 400, width: 320, height: 160))
    let field = NSTextField(string: "Blue")
    field.setAccessibilityLabel("Draft")
    field.widthAnchor.constraint(equalToConstant: 280).isActive = true
    let details = Handler { DispatchQueue.main.asyncAfter(deadline: .now() + 0.25) { inspector.orderFrontRegardless() } }
    stack([field, button("Local Edit") { field.stringValue = "Gold" }, button("Inspect") { details.fire() }], in: document)
    stack([button("Done") { inspector.close() }], in: inspector)
    let bar = NSMenu()
    bar.addItem(withTitle: "Fixture", action: nil, keyEquivalent: "").submenu = NSMenu(title: "Fixture")
    let menu = NSMenu(title: "View")
    bar.addItem(withTitle: "View", action: nil, keyEquivalent: "").submenu = menu
    let mark = Handler { document.title = "Marked Draft" }
    var count = 0
    let increment = Handler { count += 1; document.title = "Count \(count)" }
    menu.addItem(withTitle: "Increment", action: #selector(Handler.fire), keyEquivalent: "k").target = increment
    handlers += [details, mark, increment]
    menu.addItem(withTitle: "Show Details", action: #selector(Handler.fire), keyEquivalent: "i").target = details
    menu.addItem(withTitle: "Mark", action: #selector(Handler.fire), keyEquivalent: "b").target = mark
    app.mainMenu = bar
    keep = [document, inspector]
    document.makeKeyAndOrderFront(nil)
    DispatchQueue.main.async { readyOnTop([document.windowNumber], "READY") { document.orderFrontRegardless() } }
case "shortcut":
    let document = window("Fixture Notes", NSRect(x: 160, y: 180, width: 450, height: 200))
    let bar = NSMenu()
    bar.addItem(withTitle: "Fixture", action: nil, keyEquivalent: "").submenu = NSMenu(title: "Fixture")
    let menu = NSMenu(title: "Notes")
    bar.addItem(withTitle: "Notes", action: nil, keyEquivalent: "").submenu = menu
    for (title, key) in [("Mark", "b"), ("Insert Tag…", "t")] {
        let handler = Handler { document.title = title }
        handlers.append(handler)
        menu.addItem(withTitle: title, action: #selector(Handler.fire), keyEquivalent: key).target = handler
    }
    app.mainMenu = bar
    keep = [document]
    document.makeKeyAndOrderFront(nil)
    DispatchQueue.main.async { readyOnTop([document.windowNumber], "READY") { document.orderFrontRegardless() } }
case "save-sheet":
    let parent = window("Fixture Document", NSRect(x: 200, y: 220, width: 640, height: 440))
    let panel = NSSavePanel()
    keep = [parent, panel]
    DispatchQueue.main.async {
        parent.makeKeyAndOrderFront(nil)
        panel.beginSheetModal(for: parent) { response in
            print(response == .cancel ? "EVENT cancelled" : "EVENT saved"); fflush(stdout)
        }
        later(0.5) { print("READY"); fflush(stdout) }
    }
case "file-panel":
    let parent = window("Fixture Document", NSRect(x: 160, y: 180, width: 450, height: 200))
    parent.makeKeyAndOrderFront(nil)
    let panel = NSOpenPanel()
    panel.title = "Fixture Open"
    panel.canChooseFiles = false
    panel.canChooseDirectories = true
    panel.directoryURL = URL(fileURLWithPath: "/tmp", isDirectory: true)
    keep = [parent, panel]
    DispatchQueue.main.async {
        app.activate(ignoringOtherApps: true)
        panel.begin { response in
            parent.title = response == .OK ? "Picked: \(panel.url?.path ?? "none")" : "Cancelled"
        }
        readyOnTop([panel.windowNumber], "READY") { panel.makeKeyAndOrderFront(nil) }
    }
case "modal", "modal-under":
    // A parent window with a counter, then an app-modal dialog over it. modal-under then stacks the parent above the
    // dialog, as an inactive app's modal window can end up: still app-modal, but no window of the app is above the parent.
    let label = NSTextField(labelWithString: "Parent clicks: 0")
    var clicks = 0
    let parent = window("Fixture Parent", NSRect(x: 200, y: 300, width: 420, height: 220))
    stack([label, button("Increment Parent") { clicks += 1; label.stringValue = "Parent clicks: \(clicks)" }], in: parent)
    parent.orderFrontRegardless()
    let dialog = window("Fixture Dialog", NSRect(x: 260, y: 340, width: 300, height: 140))
    stack([NSTextField(labelWithString: "Modal dialog"), button("Close Dialog") { app.stopModal(); dialog.close() }], in: dialog)
    keep = [parent, dialog]
    DispatchQueue.main.async {
        if mode == "modal" { print("READY"); fflush(stdout) }
        app.runModal(for: dialog)
    }
    if mode == "modal-under" { // runs inside the modal session
        later(0.1) {
            dialog.level = .normal
            readyOnTop([parent.windowNumber], "READY", above: true) { parent.orderFrontRegardless(); dialog.order(.below, relativeTo: parent.windowNumber) }
        }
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
case "refresh":
    let parent = window("Review", NSRect(x: 180, y: 220, width: 420, height: 300))
    let sheet = window("Confirm", NSRect(x: 180, y: 220, width: 300, height: 140))
    keep = [parent, sheet]
    func event(_ name: String) { print("EVENT \(name)"); fflush(stdout) }
    NSEvent.addLocalMonitorForEvents(matching: .keyDown) { e in
        event(e.window === sheet ? "sheet key" : "other key")
        return e
    }
    stack([button("Dismiss") { event("dismissed"); parent.endSheet(sheet) }], in: sheet)
    func render(_ swapped: Bool) {
        let names = swapped ? ["North", "South", "East", "West", "Copy", "Copy"] :
                              ["North", "South", "West", "East", "Copy"]
        let rows = names.map { name in
            let row = button(name) { event("clicked \(name)") }
            row.setAccessibilityIdentifier(swapped && name == "South" ? "decoy" : name)
            return row
        }
        stack(rows + [button("Refresh") { render(true); event("refreshed") },
                      button("Review") { parent.beginSheet(sheet); event("opened") }], in: parent)
    }
    render(false)
    parent.makeKeyAndOrderFront(nil)
    app.activate(ignoringOtherApps: true)
    print("READY"); fflush(stdout)
case "replacement":
    let w = window("Fixture Cart", NSRect(x: 180, y: 220, width: 420, height: 300))
    func add(_ identity: String) -> NSButton {
        button("Add") { print("EVENT \(identity)"); fflush(stdout) }
    }
    let replace = button("Replace") {
        guard let panel = keep[0].contentView as? NSStackView else { return }
        panel.arrangedSubviews[0].removeFromSuperview()
        panel.insertArrangedSubview(add("replacement"), at: 0)
        print("EVENT swapped"); fflush(stdout)
    }
    stack([add("original"), replace], in: w)
    keep = [w]
    w.orderFrontRegardless()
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
case "drag", "drag-reject", "drag-preview":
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
    if mode == "drag-preview" {
        source.preview = { text in open.stringValue = "Open drops: 0 (preview: \(text))" }
    }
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
    // The cover prints "READY <window number>" once its window is on top; ours goes right under it.
    let coverWindow = Int(String(decoding: pipe.fileHandleForReading.availableData, as: UTF8.self)
        .split(separator: " ").last?.trimmingCharacters(in: .whitespacesAndNewlines) ?? "") ?? 0
    DispatchQueue.main.async {
        readyOnTop([coverWindow, w.windowNumber], "READY") { w.order(.below, relativeTo: coverWindow) }
    }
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
    DispatchQueue.main.async { readyOnTop([w.windowNumber], "READY \(w.windowNumber)") { w.orderFrontRegardless() } }
case "advance", "queued-advance", "late-keys":
    let document = window("New entry", NSRect(x: 200, y: 300, width: 380, height: 200))
    let heading = NSTextField(string: "")
    let subtitle = NSTextField(string: "")
    heading.setAccessibilityLabel("Heading")
    subtitle.setAccessibilityLabel("Subtitle")
    for field in [heading, subtitle] { field.widthAnchor.constraint(equalToConstant: 300).isActive = true }
    stack([heading, subtitle], in: document)
    _ = NotificationCenter.default.addObserver(forName: NSControl.textDidChangeNotification, object: heading, queue: nil) { _ in
        if heading.stringValue.count == 3 { document.makeFirstResponder(subtitle) }
    }
    document.makeKeyAndOrderFront(nil)
    document.makeFirstResponder(heading)
    if mode == "late-keys" {
        // A busy Mac: the app answers at once, but each letter reaches the field 300 ms after it was typed.
        var last = Date()
        _ = NSEvent.addLocalMonitorForEvents(matching: .keyDown) { event in
            guard event.window === document else { return event }
            last = max(last, Date()).addingTimeInterval(0.3)
            DispatchQueue.main.asyncAfter(deadline: .now() + last.timeIntervalSinceNow) { document.sendEvent(event) }
            return nil
        }
    }
    if mode == "queued-advance" {
        // Simulate a toolkit that queues the last input before advancing to a new field.
        var queued = false
        _ = NSEvent.addLocalMonitorForEvents(matching: .keyDown) { event in
            guard !queued, event.window === document, heading.stringValue.count == 2 else { return event }
            queued = true
            DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(20)) {
                document.sendEvent(event)
                document.title = "Queued input delivered"
            }
            return nil
        }
    }
    keep = [document]
    print("READY"); fflush(stdout)
case "form", "slow-unicode", "wrong-text":
    // An empty "Name" field and an NSSecureTextField "Password"; the label polls the password's length, so it
    // counts text however it arrived (keys, AX value, paste).
    let w = window("Fixture Form", NSRect(x: 200, y: 300, width: 380, height: 200))
    let name = NSTextField(string: "")
    name.setAccessibilityLabel("Name")
    if mode == "slow-unicode" || mode == "wrong-text" {
        // Keep the app busy after the last key for longer than two 250 ms AX calls.
        _ = NotificationCenter.default.addObserver(forName: NSControl.textDidChangeNotification, object: name, queue: nil) { _ in
            guard let editor = name.currentEditor(), editor.string.hasSuffix("!") else { return }
            if mode == "wrong-text" {
                editor.replaceCharacters(in: NSRange(location: (editor.string as NSString).length - 1, length: 1), with: "?")
            }
            Thread.sleep(forTimeInterval: 0.65)
            print("EVENT delayed"); fflush(stdout)
        }
    }
    let password = NSSecureTextField(string: "")
    password.setAccessibilityLabel("Password")
    password.placeholderString = "Secret here"
    let length = NSTextField(labelWithString: "Password length: 0")
    for f in [name, password] { f.widthAnchor.constraint(equalToConstant: 300).isActive = true }
    stack([name, password, length], in: w)
    Timer.scheduledTimer(withTimeInterval: 0.1, repeats: true) { _ in
        length.stringValue = "Password length: \(password.stringValue.count)"
    }
    w.orderFrontRegardless()
    keep = [w]
    print("READY"); fflush(stdout)
case "dropdown":
    // An NSPopUpButton "Priority" whose selected item is mirrored into a status label.
    let w = window("Fixture Dropdown", NSRect(x: 200, y: 300, width: 360, height: 180))
    let popup = NSPopUpButton(frame: NSRect(x: 0, y: 0, width: 180, height: 28), pullsDown: false)
    popup.addItems(withTitles: ["Low", "Medium", "High"])
    popup.selectItem(withTitle: "Low")
    popup.setAccessibilityLabel("Priority")
    let status = NSTextField(labelWithString: "Priority: Low")
    stack([popup, status], in: w)
    Timer.scheduledTimer(withTimeInterval: 0.05, repeats: true) { _ in
        status.stringValue = "Priority: \(popup.titleOfSelectedItem ?? "none")"
    }
    w.orderFrontRegardless()
    keep = [w]
    print("READY"); fflush(stdout)
case "steal":
    // repro --plant-steal: a foreign app that takes the foreground mid-run (launched with `open`, so it may).
    let w = window("Repro Planted Steal", NSRect(x: 300, y: 300, width: 400, height: 200))
    w.makeKeyAndOrderFront(nil)
    app.activate(ignoringOtherApps: true)
    keep = [w]
    var tries = 0
    Timer.scheduledTimer(withTimeInterval: 0.05, repeats: true) { t in
        tries += 1
        guard app.isActive || tries > 40 else { return }
        t.invalidate()
        print(app.isActive ? "STOLE" : "NOSTEAL"); fflush(stdout)
        DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) { exit(0) }
    }
case "secure":
    // Another app holds Secure Event Input while frontmost, as a terminal or password prompt does.
    let w = window("Secure Input", NSRect(x: 640, y: 300, width: 300, height: 120))
    let label = NSTextField(labelWithString: "Secure input: on")
    stack([label], in: w)
    w.makeKeyAndOrderFront(nil)
    app.activate(ignoringOtherApps: true)
    EnableSecureEventInput()
    // Every input is refused while it is on, so it turns itself off 5 s after launch.
    DispatchQueue.main.asyncAfter(deadline: .now() + 5) { DisableSecureEventInput(); label.stringValue = "Secure input: off" }
    keep = [w]
    print("READY"); fflush(stdout)
case "accessory":
    // The user's front app is an accessory (no Dock icon), like a launcher or a dictation panel. macOS lets another
    // app activate itself over one, which it refuses while a regular app is in front.
    app.setActivationPolicy(.accessory)
    let w = window("User Panel", NSRect(x: 640, y: 120, width: 300, height: 120))
    stack([NSTextField(string: "")], in: w)
    w.makeKeyAndOrderFront(nil)
    app.activate(ignoringOtherApps: true)
    keep = [w]
    print("READY"); fflush(stdout)
case "web-form":
    // A WebKit page with three plain fields and nothing focused.
    let w = window("Fixture Web Form", NSRect(x: 200, y: 300, width: 420, height: 260))
    let web = WKWebView(frame: w.contentView!.bounds)
    web.autoresizingMask = [.width, .height]
    w.contentView!.addSubview(web)
    web.loadHTMLString("<label>Name <input></label><p><label>Email <input type=email></label><p><label>Notes <textarea></textarea></label>", baseURL: nil)
    w.orderFrontRegardless()
    keep = [w]
    Timer.scheduledTimer(withTimeInterval: 0.05, repeats: true) { t in
        guard !web.isLoading else { return }
        t.invalidate()
        print("READY"); fflush(stdout)
    }
case "two-documents":
    // Two ordinary document windows of one app, the second lying over the first.
    keep = ["Under", "Over"].enumerated().map { index, name in
        let w = window("Fixture \(name)", NSRect(x: 200 + 20 * CGFloat(index), y: 300 - 20 * CGFloat(index), width: 360, height: 240))
        let text = NSTextView(frame: NSRect(x: 0, y: 0, width: 360, height: 240))
        text.string = "\(name) text"
        text.setAccessibilityLabel(name)
        w.contentView = text
        w.orderFrontRegardless()
        return w
    }
    print("READY"); fflush(stdout)
case "close-prompt", "close-reopen":
    // Closing the window opens a save prompt and, a moment later, activates the app, as TextEdit does.
    final class Prompt: NSObject, NSWindowDelegate {
        func windowShouldClose(_ sender: NSWindow) -> Bool {
            let alert = NSAlert()
            alert.messageText = "Save changes?"
            alert.addButton(withTitle: "Save")
            alert.addButton(withTitle: "Cancel")
            alert.beginSheetModal(for: sender)
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.2) {
                guard mode == "close-reopen" else { return NSApp.activate(ignoringOtherApps: true) }
                // macOS refuses activate() over a regular front app, but not an app that has itself opened.
                _ = try? Process.run(URL(fileURLWithPath: "/usr/bin/open"), arguments: [Bundle.main.bundlePath])
            }
            return false
        }
    }
    let w = window("Fixture Unsaved", NSRect(x: 200, y: 300, width: 360, height: 200))
    closeGuard = Prompt()
    w.delegate = closeGuard
    stack([NSTextField(labelWithString: "Edited")], in: w)
    w.orderFrontRegardless()
    keep = [w]
    print("READY"); fflush(stdout)
case "tooltip":
    // A tooltip shows only after the pointer has rested on the control in the front app.
    let w = window("Fixture Tooltip", NSRect(x: 300, y: 400, width: 360, height: 200))
    let hint = button("Hint") {}
    hint.toolTip = "Tooltip 4821"
    hint.frame = NSRect(x: 130, y: 80, width: 100, height: 40)
    w.contentView = NSView()
    w.contentView?.addSubview(hint)
    w.orderFrontRegardless()
    keep = [w]
    print("READY"); fflush(stdout)
case "grab":
    // A self-activating app: for 1 s after launch it asks to be the active app, then it quits after 8 s. Launched
    // with a plain `open` it takes the foreground (39 of 40 samples on a macOS 26 Revyl Mac); background launch must not.
    let w = window("Fixture Grab", NSRect(x: 300, y: 300, width: 300, height: 120))
    stack([NSTextField(labelWithString: "Grabs focus at launch")], in: w)
    w.makeKeyAndOrderFront(nil)
    keep = [w]
    var grabs = 0
    Timer.scheduledTimer(withTimeInterval: 0.05, repeats: true) { t in
        grabs += 1
        if grabs > 20 { t.invalidate() }
        app.activate(ignoringOtherApps: true)
    }
    DispatchQueue.main.asyncAfter(deadline: .now() + 8) { exit(0) }
default:
    FileHandle.standardError.write("unknown mode \(mode)\n".data(using: .utf8)!)
    exit(2)
}
// SIGUSR1 triggers a pure Z-order-only raise (`orderFrontRegardless` without activating)
// so the trust harness `--plant-fault=raise` can verify layer-0 raise detection.
signal(SIGUSR1, SIG_IGN)
let raiseSrc = DispatchSource.makeSignalSource(signal: SIGUSR1, queue: .main)
raiseSrc.setEventHandler { keep.first?.orderFrontRegardless() }
raiseSrc.resume()
app.run()
