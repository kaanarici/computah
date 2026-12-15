import type { AppInfo } from './driver.ts';
import { stripPidSuffix } from './apps.ts';
import { normalizeAppId } from './policy.ts';

type Entry = readonly [app: string, ids: readonly string[], names: readonly string[], tip: (mod: string) => string];

const ENTRIES: readonly Entry[] = [
  ['GnuCash', ['org.gnucash.gnucash', 'gnucash', 'gnucash.exe'], ['gnucash'], (m) =>
    `GTK/Quartz canvas exposes window chrome and menus only (no register rows in AX): use screenshot() for register contents and read("menubar") / menu commands for View/Actions/File. Dismiss startup dialogs like "Tip of the Day" first. Expand account rows with Shift+ArrowRight (or double-click with { clicks: 2 }) and press Return to open a register. In registers the R column only toggles n <-> c; marking splits reconciled (y) requires Actions -> Reconcile, which opens separate dialog windows (Reconcile Information, then Reconcile) — call listWindows() and pass { windowId } for each new dialog. In the initial dialog replace Ending Balance using press("${m}+a", { windowId }), press("Backspace", { windowId }), then untargeted type(amount, { windowId }) (passing {x,y} to type() re-clicks and clears selection) and press Return (GTK OK buttons can ignore background clicks). In the Reconcile window, already-cleared (c) items open pre-ticked and Finish sets EVERY ticked item to y — untick anything you do not want reconciled so only the target items remain ticked and Difference reads 0.00 before clicking Finish. Use View -> Transaction Journal to view/edit per-split memos, press Return to commit each edit, then save the register window with press("${m}+s", { windowId }) and verify via listWindows() that the leading * cleared from the window title.`],
  ['LibreOffice', ['org.libreoffice.script', 'libreoffice', 'soffice', 'soffice.bin', 'soffice.exe', 'libreoffice-calc', 'libreoffice-writer'], ['libreoffice'], (m) =>
    `Check all sheet tabs along the bottom (including notes, controls, or summary sheets) before editing — sheet tabs are exposed as accessible controls (use find({ role: "AXRadioButton" }) on macOS or find({ text: tabName }) rather than guessing bottom-bar pixel coordinates). Jump to cells via direct cell refs or the Name Box (${m}+Shift+t, then ${m}+a before typing a cell ref like B2 and pressing Return so you replace instead of prepending) rather than ${m}+Home; press Escape first if an in-cell edit is active. Fill a whole row in one call using app.type(cellRef, "a\\tb\\tc\\n") (or click/Name Box then untargeted app.type("a\\tb\\tc\\n")); prefix text with a leading apostrophe (') when literal text should not auto-format as a date, time, or number; Backspace clears a cell immediately while Delete opens the "Delete Contents" dialog. Re-read written cells to verify, save with ${m}+s, and watch for any "Confirm File Format" dialog.`],
  ['Google Chrome / Chromium', ['com.google.chrome', 'com.google.chrome.for.testing', 'org.chromium.chromium', 'chrome.exe', 'google-chrome', 'chromium'], ['google chrome', 'chromium'], (m) => `Use app.open({ paths: [...] }) to open local files in the background without stealing focus. For web <select> dropdowns in background mode, use select(ref, option) rather than clicking the popup. Focus the address bar with ${m}+l in foreground mode or act on the "Address and search bar" ref directly.`],
  ['Safari', ['com.apple.safari'], [], (m) => `Web content lives under AXWebArea; use query filters on large pages. Focus the Smart Search field with ${m}+l in foreground mode, and prefer select(ref, option) on web dropdowns in background mode.`],
  ['Firefox', ['org.mozilla.firefox', 'firefox', 'firefox.exe'], [], (m) => `Use ${m}+l for the address bar and ${m}+f for in-page search in foreground mode. Use app.open({ paths: [...] }) for local files and select(ref, option) on dropdown controls.`],
  ['Arc', ['company.thebrowser.browser'], [], (m) => `Use ${m}+l to open the command/URL bar and ${m}+s to toggle the sidebar when needed.`],
  ['Microsoft Excel', ['com.microsoft.excel', 'excel.exe'], [], (m) => `Check all worksheet tabs before editing. Use the Name Box or ${m}+g to jump directly to a cell coordinate, Escape to cancel an in-cell edit, Tab/Return to move across/down, and ${m}+s to save.`],
  ['Microsoft Word', ['com.microsoft.word', 'winword.exe'], [], (m) => `Long documents paginate; use ${m}+f to locate headings or text and ${m}+s to save changes.`],
  ['Apple Numbers', ['com.apple.iwork.numbers'], [], (m) => `Workbooks can contain multiple sheets across the top tab bar and multiple tables per sheet; inspect all tabs before editing and save with ${m}+s.`],
  ['Apple Pages / Keynote', ['com.apple.iwork.pages', 'com.apple.iwork.keynote'], [], () => `Canvas elements and Inspector panels live in separate groups; use menubar Insert/Format commands when controls are collapsed.`],
  ['QuickBooks', ['com.intuit.quickbooks', 'qbw32.exe', 'qbw.exe'], [], (m) => `Register grids often need screenshot verification and explicit Save/Close buttons; check open sub-windows via listWindows() and save with ${m}+s.`],
  ['Mail', ['com.apple.mail', 'org.mozilla.thunderbird', 'thunderbird', 'thunderbird.exe'], ['mail', 'thunderbird'], () => `Message lists and attachment previews dynamically re-render when threads open or close: re-read refs after switching messages or dismissing attachment overlays, and use app.text(ref) or scrolling when long message bodies truncate.`],
  ['Calendar', ['com.apple.ical'], ['calendar'], () => `Event editors may open in popovers or side panels; verify date, start/end time, room/location, and status after saving and inspect listWindows() if an editor popover opens.`],
  ['Slack / Discord / Teams', ['com.tinyspeck.slackmacgap', 'com.hnc.discord', 'com.microsoft.teams2', 'slack', 'discord', 'slack.exe', 'discord.exe'], [], (m) => `Virtualized message lists only expose visible messages in AX; scroll the message pane to read older history, use ${m}+k for quick channel switching in foreground mode, and re-read refs after switching channels.`],
  ['Messages', ['com.apple.mobilesms'], [], () => `Conversation list and message transcript are separate split-view panes; confirm the selected thread title before sending.`],
  ['Zoom', ['us.zoom.xos', 'zoom.exe'], [], () => `Meeting controls auto-hide until hovered and spawn separate windows; inspect listWindows() to target the active meeting or chat window.`],
  ['VS Code / Cursor', ['com.microsoft.vscode', 'com.todesktop.230313mzl4w4u92', 'code', 'code.exe', 'cursor'], [], (m) => `Electron editor buffers are virtualized in AX; use Command Palette (${m}+Shift+p) and Quick Open (${m}+p) in foreground mode, or read/edit files directly when filesystem tools are available.`],
  ['Xcode', ['com.apple.dt.xcode'], [], (m) => `Use ${m}+Shift+o for Open Quickly and read("menubar") for Build/Test/Scheme commands instead of deep navigator walks.`],
  ['Terminal / iTerm2 / Ghostty', ['com.apple.terminal', 'com.googlecode.iterm2', 'com.mitchellh.ghostty', 'gnome-terminal', 'windowsterminal.exe'], [], () => `Terminal text exposes a single scrollback buffer; use app.text(ref) or screenshot() to inspect recent output cleanly.`],
  ['Notion / Obsidian', ['notion.id', 'md.obsidian', 'obsidian', 'notion.exe', 'obsidian.exe'], [], (m) => `Block editors re-render nodes as you type; use ${m}+k / ${m}+p for quick page switching and re-read before clicking newly created blocks.`],
  ['Apple Notes / Reminders', ['com.apple.notes', 'com.apple.reminders'], [], () => `Use the folder/list sidebar ref first, then re-read the detail pane before editing notes or toggling reminder checkboxes.`],
  ['Preview', ['com.apple.preview'], [], (m) => `PDF pages render visually; use ${m}+f to search text, screenshot() to inspect diagrams/tables, and menubar Tools/File for annotations or export.`],
  ['Finder / File Explorer', ['com.apple.finder', 'explorer.exe', 'org.gnome.nautilus'], [], (m) => `Use ${m}+Shift+g (macOS) or the location bar (Win/Linux) to jump straight to a folder path instead of clicking through nested folders.`],
  ['Photos / Music', ['com.apple.photos', 'com.apple.music'], [], () => `Media grids virtualize off-screen tiles; use the search field or sidebar collections and re-read after switching views.`],
  ['Figma / Sketch', ['com.figma.desktop', 'com.bohemiancoding.sketch3', 'figma.exe'], [], () => `The design canvas has no AX tree; use screenshot() and zoom() for canvas geometry and read("menubar") or the layers/inspector sidebars for structured actions.`],
  ['Blender / GIMP / Inkscape', ['org.blenderfoundation.blender', 'org.gimp.gimp', 'org.inkscape.inkscape', 'blender', 'gimp', 'inkscape'], [], () => `Viewport/canvas tools expose minimal AX controls; rely on screenshot() + calibrated coordinates for canvas work and read("menubar") for File/Image/Object actions.`],
];

export const isAppGuidanceEnabled = (): boolean => process.env.COMPUTAH_APP_GUIDANCE !== '0';

export function lookupAppGuidance(app: Pick<AppInfo, 'id' | 'name'>, platform: NodeJS.Platform = process.platform): { readonly app: string; readonly guidance: string } | undefined {
  if (!isAppGuidanceEnabled()) return undefined;
  const id = normalizeAppId(stripPidSuffix(app.id));
  const name = app.name.trim().toLowerCase();
  const mod = platform === 'darwin' ? 'Meta' : 'Control';
  for (const [label, ids, names, tip] of ENTRIES) {
    if (ids.some((c) => id === c || id.startsWith(`${c}.`)) || names.some((tok) => name === tok || name.includes(tok))) return { app: label, guidance: tip(mod) };
  }
  return undefined;
}
