import AppKit

let app = NSApplication.shared
app.setActivationPolicy(.regular)

final class Actions: NSObject {
    @objc func increment() {
        clicks += 1
        counter.stringValue = "Count: \(clicks)"
    }

    @objc func dismiss() {
        app.stopModal()
        inner.close()
    }
}

let actions = Actions()
let counter = NSTextField(labelWithString: "Count: 0")
var clicks = 0

func dialog(_ title: String, left: CGFloat, views: [NSView]) -> NSWindow {
    let window = NSWindow(contentRect: NSRect(x: left, y: 300, width: 280, height: 140),
                          styleMask: .titled, backing: .buffered, defer: false)
    window.title = title
    window.isReleasedWhenClosed = false
    window.contentView = NSStackView(views: views)
    return window
}

let increment = NSButton(title: "Increment", target: actions, action: #selector(Actions.increment))
let dismiss = NSButton(title: "Dismiss", target: actions, action: #selector(Actions.dismiss))
let outer = dialog("Outer", left: 120, views: [counter, increment])
let inner = dialog("Inner", left: 460, views: [dismiss])

func insideModal(_ run: @escaping () -> Void) {
    RunLoop.main.add(Timer(timeInterval: 0.1, repeats: false) { _ in run() }, forMode: .modalPanel)
}

DispatchQueue.main.async {
    insideModal {
        insideModal {
            if CommandLine.arguments.contains("under") {
                inner.level = .normal
                outer.orderFrontRegardless()
                inner.order(.below, relativeTo: outer.windowNumber)
            }
            print("READY")
            fflush(stdout)
        }
        app.runModal(for: inner)
    }
    app.runModal(for: outer)
}
app.run()
