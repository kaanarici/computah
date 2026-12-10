---
name: computah-driver
description: A computer use driver for native desktop apps (`computah` binary + `computah-driver` MCP/CLI). Rust core, background-first desktop and browser automation on macOS, Windows, and Linux (X11) via MCP `repl`. Use when inspecting, clicking, typing, scrolling, moving windows across monitors, or automating native apps and browsers without stealing focus.
---

# computah-driver

A computer use driver for native desktop apps. Rust core, background-first, with a built-in safety floor. macOS first; Windows and Linux (X11) supported. Control native desktop apps, plus browser and Electron windows through their accessibility tree, mostly in the background. Some controls need `app.foreground()`. Chromium-based browsers are the tested browser path.

## Core loop (MCP `repl`)

One QuickJS `repl` tool exposes a single frozen global: `computer` (256 MB memory, 100k interrupt budget, 300 s wall-clock timeout, 128 KiB return text cap, 1 MB persistent `store()`). Batch reads and actions into short async scripts.

1. **Discover (structured arrays)**:
   - `await computer.listDisplays()` → `Array<{ id, bounds, visibleBounds, scale, isMain }>`
   - `await computer.listApps()` → `Array<{ id, name, running }>`
   - `const app = computer.getApp("Google Chrome")`
   - `await app.listWindows()` → `Array<{ id, title, focused, minimized, offSpace?, bounds? }>`
2. **Inspect**:
   - `await app.read(surface?, opts?)` → formatted AX tree string (`surface`: `"window"`, `"focused"`, `"menubar"`, `"menu"`, `"sheet"`, `"popover"`, `"alert"`)
   - `const { text, nodes, title, windowId } = await app.readNodes(surface?, opts?)` → structured object with `nodes` array
   - `await app.text(ref, { from?, length? }?)` → raw multiline text up to 32 KiB with newlines preserved (for long editors, docs, emails, or logs)
   - `await app.find(matcher, surface?, opts?)` → `Array<Node>` matching string, regex, predicate, or `{ role, label, value, text, flag, verb }`
3. **Act in background**: `await app.click(el)`, `await app.select(dropdown, "Option")`, `await app.type(input, "text")` (replaces the full value on settable fields; pass `{ mode: "keys" }` to insert at the caret), `await app.selectText(editor, "old", { prefix, suffix })` then `await app.type(editor, "new")`, `await app.scroll(el, "down", 5)`, `await app.setFrame({ displayId, x, y, width, height })`. On macOS, Save/Open panels work with `app.read()` or `app.read("sheet")`.
4. **Verify**: read back the changed state or call `await app.screenshot()` (window-scoped and occlusion-proof).
5. **Release**: always call `await computer.stop(appName)` when done.

## Background first, foreground only when needed

- Stay in background mode for clicks, typing, scrolling, menus, window moves, and screenshots.
- Call `await app.foreground()` **only** when a control genuinely requires live focus (hover menus, custom canvas drags, clipboard shortcuts, or apps that ignore background key events). If another agent holds foreground, retry once after `foreground_busy` and release promptly with `await app.endForeground()` / `await computer.stop()`. On macOS, `foreground()` blocks the user's keyboard and mouse until you call `endForeground()` or the user presses Escape. Keep it short and always release it.
- When an app is already running with 0 windows (common on macOS), `await app.open()` returns its `menubar` — click `File -> New` / `File -> New Window` in the background.

## Direct CLI (without MCP)

- **MCP / QuickJS CLI (`computah-driver`)**: `computah-driver doctor`, `computah-driver eval 'return await computer.listDisplays();' --json`, `computah-driver install <client> [--apply]`.
- **Native Rust binary (`computah`)**:
  ```bash
  computah --self-test
  computah displays
  computah apps
  computah windows --json '{"pid":1234}'
  ```
  For multi-step sessions over stdio NDJSON, spawn `computah` with no arguments and send `{"request_id":"1","method":"...","params":{}}` lines.

## Safety floor

Never try to bypass refused actions. Password managers, OS authentication/lock/UAC/polkit prompts, password/OTP/CVV/seed fields, per-OS lock/switcher chords, background clipboard shortcuts, and the agent's own host app are refused by default.
