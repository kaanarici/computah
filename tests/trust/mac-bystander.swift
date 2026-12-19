import AppKit
import CoreGraphics
import Foundation

guard CommandLine.arguments.count >= 2, let fixturePid = Int32(CommandLine.arguments[1]) else {
    fputs("usage: mac-bystander <fixture-pid>\n", stderr)
    exit(2)
}

if CommandLine.arguments.dropFirst(2).first == "--untagged-key" {
    guard NSWorkspace.shared.frontmostApplication?.processIdentifier == fixturePid else { exit(3) }
    for down in [true, false] {
        guard let key = CGEvent(keyboardEventSource: nil, virtualKey: 0, keyDown: down) else { exit(4) }
        key.flags = []
        key.post(tap: .cghidEventTap)
    }
    exit(0)
}

let app = NSApplication.shared
app.setActivationPolicy(.regular)
let window = NSWindow(
    contentRect: NSRect(x: 520, y: 340, width: 420, height: 220),
    styleMask: [.titled, .closable],
    backing: .buffered,
    defer: false
)
window.title = "Trust Bystander"
let field = NSTextField(string: "")
field.frame = NSRect(x: 20, y: 90, width: 380, height: 26)
window.contentView?.addSubview(field)
window.makeKeyAndOrderFront(nil)
window.makeFirstResponder(field)
app.activate(ignoringOtherApps: true)

let parentPid = getppid()
let lock = NSLock()
var armed = false
var stopping = false
var validSamples = 0
var failedSamples = 0
var sawBoth = false
var maxRaisedMs = 0.0
var resignActiveCount = 0
var resignKeyCount = 0
var pollLossCount = 0
var readyTries = 0

enum SampleResult {
    case failed
    case ok(above: Bool, sawBystander: Bool, sawTarget: Bool)
}

func sampleLayer0(_ myWid: Int, _ targetPid: Int32) -> SampleResult {
    guard let list = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID) as? [[String: Any]] else {
        return .failed
    }
    var sawBystander = false
    var sawTarget = false
    var targetAbove = false
    for entry in list {
        if (entry[kCGWindowLayer as String] as? Int ?? -1) != 0 { continue }
        let wid = entry[kCGWindowNumber as String] as? Int ?? 0
        let owner = entry[kCGWindowOwnerPID as String] as? Int32 ?? -1
        if wid == myWid {
            sawBystander = true
            if sawTarget { targetAbove = true }
        } else if owner == targetPid {
            sawTarget = true
        }
    }
    return .ok(above: targetAbove, sawBystander: sawBystander, sawTarget: sawTarget)
}

// Event-driven focus-loss detection catches even sub-millisecond steals between timer ticks.
NotificationCenter.default.addObserver(forName: NSApplication.didResignActiveNotification, object: app, queue: .main) { _ in
    lock.lock()
    if armed && !stopping { resignActiveCount += 1 }
    lock.unlock()
}
NotificationCenter.default.addObserver(forName: NSWindow.didResignKeyNotification, object: window, queue: .main) { _ in
    lock.lock()
    if armed && !stopping { resignKeyCount += 1 }
    lock.unlock()
}

@MainActor func emitSummaryAndExit() -> Never {
    lock.lock()
    stopping = true
    let sValid = validSamples
    let sFailed = failedSamples
    let sBoth = sawBoth
    let sRaised = (maxRaisedMs * 10.0).rounded() / 10.0
    let sRa = resignActiveCount
    let sRk = resignKeyCount
    let sPl = pollLossCount
    let sStole = (sRa + sRk + sPl) > 0
    lock.unlock()
    let typed = field.currentEditor()?.string ?? field.stringValue
    let json = String(decoding: try! JSONEncoder().encode(typed), as: UTF8.self)
    print("SUMMARY {\"typed\":\(json),\"samples\":\(sValid),\"validSamples\":\(sValid),\"failedSamples\":\(sFailed),\"sawBoth\":\(sBoth),\"raisedMs\":\(sRaised),\"focusStole\":\(sStole),\"resignActive\":\(sRa),\"resignKey\":\(sRk),\"pollLoss\":\(sPl)}")
    fflush(stdout)
    exit(0)
}

// Dedicated 1 ms Z-order sampler thread so 7 ms dropdown raises cannot slip between ticks.
func startSampler(_ myWid: Int) {
    DispatchQueue.global(qos: .userInteractive).async {
        var firstAboveNs: UInt64? = nil
        var lastAboveNs: UInt64 = 0
        while true {
            if getppid() != parentPid { exit(0) }
            lock.lock()
            let stopNow = stopping
            lock.unlock()
            if stopNow { break }
            let nowNs = DispatchTime.now().uptimeNanoseconds
            switch sampleLayer0(myWid, fixturePid) {
            case .failed:
                lock.lock()
                failedSamples += 1
                lock.unlock()
            case let .ok(above, seenB, seenT):
                lock.lock()
                validSamples += 1
                if seenB && seenT { sawBoth = true }
                if above {
                    if firstAboveNs == nil { firstAboveNs = nowNs }
                    lastAboveNs = nowNs
                    let durMs = Double(lastAboveNs - (firstAboveNs ?? nowNs)) / 1_000_000.0 + 1.0
                    if durMs > maxRaisedMs { maxRaisedMs = durMs }
                } else if let startNs = firstAboveNs {
                    let durMs = Double(lastAboveNs - startNs) / 1_000_000.0 + 1.0
                    if durMs > maxRaisedMs { maxRaisedMs = durMs }
                    firstAboveNs = nil
                }
                lock.unlock()
            }
            usleep(1000)
        }
    }
}

DispatchQueue.global(qos: .utility).async {
    while let line = readLine() {
        if line.hasPrefix("KEY "), let key = line.last, let code = "asdf".firstIndex(of: key) {
            DispatchQueue.main.async {
                // Exercise normal keyboard routing only while our own field has focus.
                guard app.isActive, window.isKeyWindow, field.currentEditor() != nil else { return }
                for down in [true, false] {
                    let event = CGEvent(keyboardEventSource: nil, virtualKey: CGKeyCode(code.utf16Offset(in: "asdf")), keyDown: down)
                    event?.flags = []
                    var unit = key.utf16.first!
                    event?.keyboardSetUnicodeString(stringLength: 1, unicodeString: &unit)
                    event?.post(tap: .cgSessionEventTap)
                }
            }
        } else if line.trimmingCharacters(in: .whitespacesAndNewlines) == "STOP" {
            DispatchQueue.main.async { emitSummaryAndExit() }
            return
        }
    }
    DispatchQueue.main.async { emitSummaryAndExit() }
}

Timer.scheduledTimer(withTimeInterval: 0.01, repeats: true) { _ in
    if getppid() != parentPid { exit(0) }
    lock.lock()
    let isArmed = armed
    let isStopping = stopping
    lock.unlock()
    if isStopping { return }
    if !isArmed {
        readyTries += 1
        let check = sampleLayer0(window.windowNumber, fixturePid)
        let okAbove: Bool
        switch check {
        case let .ok(above, seenB, _): okAbove = !above && seenB
        case .failed: okAbove = false
        }
        if app.isActive && window.isKeyWindow && okAbove {
            let wid = window.windowNumber
            lock.lock()
            armed = true
            lock.unlock()
            startSampler(wid)
            print("READY \(getpid()) \(wid)")
            fflush(stdout)
            return
        }
        if readyTries > 300 {
            fputs("bystander failed to become frontmost above fixture\n", stderr)
            exit(3)
        }
        window.makeKeyAndOrderFront(nil)
        app.activate(ignoringOtherApps: true)
        return
    }
    if !app.isActive || !window.isKeyWindow {
        lock.lock()
        pollLossCount += 1
        lock.unlock()
    }
}

app.run()
