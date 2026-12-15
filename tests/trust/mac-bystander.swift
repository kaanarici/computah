import AppKit
import CoreGraphics
import Foundation

guard CommandLine.arguments.count >= 2, let fixturePid = Int32(CommandLine.arguments[1]) else {
    fputs("usage: mac-bystander <fixture-pid>\n", stderr)
    exit(2)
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
let field = NSTextField(string: "bystander")
field.frame = NSRect(x: 20, y: 90, width: 380, height: 26)
window.contentView?.addSubview(field)
window.makeKeyAndOrderFront(nil)
window.makeFirstResponder(field)
app.activate(ignoringOtherApps: true)

let parentPid = getppid()
var armed = false
var samples = 0
var raisedSamples = 0
var focusLossSamples = 0
var readyTries = 0

func layer0AboveBystander(_ myWid: Int, _ targetPid: Int32) -> Bool {
    guard let list = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID) as? [[String: Any]] else {
        return false
    }
    for entry in list {
        if (entry[kCGWindowLayer as String] as? Int ?? -1) != 0 { continue }
        let wid = entry[kCGWindowNumber as String] as? Int ?? 0
        if wid == myWid { return false }
        let owner = entry[kCGWindowOwnerPID as String] as? Int32 ?? -1
        if owner == targetPid { return true }
    }
    return false
}

func emitSummaryAndExit() -> Never {
    let stole = focusLossSamples > 0
    print("SUMMARY {\"samples\":\(samples),\"raisedMs\":\(raisedSamples * 10),\"focusStole\":\(stole)}")
    fflush(stdout)
    exit(0)
}

DispatchQueue.global(qos: .utility).async {
    while let line = readLine() {
        if line.trimmingCharacters(in: .whitespacesAndNewlines) == "STOP" {
            DispatchQueue.main.async { emitSummaryAndExit() }
            return
        }
    }
    DispatchQueue.main.async { emitSummaryAndExit() }
}

Timer.scheduledTimer(withTimeInterval: 0.01, repeats: true) { _ in
    if getppid() != parentPid { exit(0) }
    if !armed {
        readyTries += 1
        let isAbove = !layer0AboveBystander(window.windowNumber, fixturePid)
        if app.isActive && window.isKeyWindow && isAbove {
            armed = true
            print("READY \(getpid()) \(window.windowNumber)")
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
    samples += 1
    if !app.isActive || !window.isKeyWindow {
        focusLossSamples += 1
    }
    if layer0AboveBystander(window.windowNumber, fixturePid) {
        raisedSamples += 1
    }
}

app.run()
