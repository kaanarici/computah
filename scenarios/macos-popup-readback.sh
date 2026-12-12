#!/usr/bin/env bash
set -euo pipefail
[[ ${REPRO_DESKTOP:-} == 1 ]] || { echo 'Use a disposable Mac desktop' >&2; exit 2; }
cd "$(dirname "$0")/.."
work=$(mktemp -d)
trap 'if [[ -n ${fixture:-} ]]; then kill "$fixture" || true; fi; rm -rf "$work"' EXIT
swiftc -o "$work/StockPicker" - <<'SWIFT'
import AppKit
let app = NSApplication.shared
app.setActivationPolicy(.regular)
let window = NSWindow(contentRect: NSRect(x: 320, y: 380, width: 430, height: 230), styleMask: [.titled, .closable], backing: .buffered, defer: false)
window.title = "Paper stock"
let options = NSPopUpButton(frame: NSRect(x: 20, y: 130, width: 270, height: 32), pullsDown: false)
options.setAccessibilityLabel("Stock")
options.addItems(withTitles: ["Kraft", "Pearl", "Linen", "Oat", "Slate"])
options.item(at: 4)?.title = "Oat"
final class Handler: NSObject {
    @objc func selected(_ source: NSPopUpButton) {
        let item = source.indexOfSelectedItem
        if item == 1 { source.selectItem(at: 2) }
        print(item, source.indexOfSelectedItem)
        fflush(stdout)
    }
}
let handler = Handler()
options.target = handler
options.action = #selector(Handler.selected(_:))
window.contentView!.addSubview(options)
window.makeKeyAndOrderFront(nil)
DispatchQueue.main.async { print("ready"); fflush(stdout) }
app.run()
SWIFT
"$work/StockPicker" > "$work/events" &
fixture=$!
for attempt in {1..50}; do grep -q ready "$work/events" && break; sleep .1; done
grep -q ready "$work/events"
node mcp/dist/host/computer-use-mcp-cli.js eval --json <<'JS' | jq -er '.text' | tee "$work/result"
const app = computer.getApp('StockPicker');
const choose = async value => {
  const [button] = await app.find({ role: 'AXPopUpButton' });
  return app.select(button, value).then(() => 'success', error => error.message.split('\n')[0]);
};
const redirect = await choose('Pearl');
const normal = await choose('Kraft');
const duplicate = await choose('Oat');
const recovery = await choose('Linen');
if (!/suspected_noop.*Linen/.test(redirect) || normal !== 'success' || !/Multiple options/.test(duplicate) || recovery !== 'success') {
  throw Error(JSON.stringify({redirect,normal,duplicate,recovery}));
}
return 'verified';
JS
grep -qx verified "$work/result"
diff -u <(printf 'ready\n1 2\n0 0\n2 2\n') "$work/events"
