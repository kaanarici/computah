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
   - `await computer.listApps({ installed?: boolean })` → `Array<{ id, name, running }>`
   - `const app = computer.getApp("Google Chrome")` (or `{ windowId }` to pin one window)
   - `await app.open({ paths?: string[] })` launches a closed app or opens documents in the background
   - `await app.listWindows()` → `Array<{ id, title, focused, minimized, offSpace?, bounds? }>`
2. **Inspect**:
   - `await app.read(surface?, opts?)` → AX tree string (diffed by default after the first read; pass `{ disableDiffing: true }` for full tree, `{ emit: false }` for quiet loop reads, `surface`: `"window"`, `"focused"`, `"menubar"`, `"menu"`, `"sheet"`, `"popover"`, `"alert"`)
   - `const { text, nodes, title, windowId } = await app.readNodes(surface?, opts?)` → structured full tree with `nodes` array
   - `await app.waitFor("Ready", { windowId, timeoutMs: 3000 })` → waits for text (or `state: "absent"`) and returns the matching tree with refs
   - `await app.text(ref, { from?, length? }?)` → raw multiline text up to 32 KiB with newlines preserved
   - `await app.find(matcher, surface?, opts?)` → `Array<Node>` matching string, regex, predicate, or `{ name, role, label, value, text, flag, verb }`
3. **Act in background**:
   - `await app.click(el)`, `await app.select(dropdown, "Option")`, `await app.type(input, "text")` (replaces settable fields; `{ mode: "keys" }` inserts at caret), `await app.selectText(editor, "old", { prefix, suffix })` then `await app.type(editor, "new")`, `await app.press("Meta+s")`, `await app.scroll(el, "down", 5)`, `await app.setFrame({ displayId, x, y, width, height })`.
   - Clicking an `AXMenuBarItem` opens the menu so the next `app.read()` shows the menu items directly; press `Escape` to close.
   - For custom-drawn/canvas windows with minimal AX controls, call `await app.screenshot()` to inspect visually and `click({ x, y })`, or `app.ocr()` / `app.screenshot({ ocr: true })` for pixel text.
4. **Release**: call `await computer.stop(appName)` when done.

## Background first, foreground only when needed

- Stay in background mode for clicks, typing, dropdown selection, menus, scrolling, window moves, and screenshots.
- Call `await app.foreground()` **only** when a control genuinely requires live focus (hover menus, custom canvas drags, clipboard shortcuts, or apps that ignore background events). Always release promptly with `await app.endForeground()` in `finally`. On macOS, `foreground()` blocks user keyboard/mouse until released or Escape is pressed.

## Direct CLI (without MCP)

- **MCP / QuickJS CLI (`computah-driver`)**: `computah-driver doctor`, `computah-driver eval 'return await computer.listDisplays();' --json`, `computah-driver install <client> [--apply]`.
- **Native Rust binary (`computah`)**: `computah --self-test`, `computah displays`, `computah apps`, `computah windows --json '{"pid":1234}'`.

## Safety floor

Never try to bypass refused actions. Password managers, OS authentication/lock/UAC/polkit prompts, password/OTP/CVV/seed fields, per-OS lock/switcher chords, background clipboard shortcuts, and the agent's own host app are refused by default.
