# computah

**The native computer use driver. Fast. Cross-platform. Built in Rust.**

Agents read accessibility trees, click/type/scroll/select text, move windows across multiple monitors, and capture occlusion-proof screenshots **in the background without stealing your active window or moving your mouse**. When an app genuinely needs focus (hovers, custom drags, clipboard shortcuts), agents acquire a crash-proof OS foreground lease (`flock` / `LockFileEx`) with hardware `Escape` abort.

## Quickstart (Install from Repo)

Requires **Node.js 24+** and **Rust 1.89+** (prebuilt release binaries are configured in `.github/workflows/release.yml`).

```bash
git clone https://github.com/kaanaricioglu/computah.git && cd computah
cargo build --release
(cd mcp && npm install && npm run build)
```

### Verify permissions & displays

```bash
node mcp/dist/host/computer-use-mcp-cli.js doctor
```

On macOS, `doctor` checks Accessibility, Screen Recording, Input Monitoring (optional), displays, and live app discovery, and prints direct System Settings deep links for any missing permission.

### Connect your agent client

Print or apply client config with `install`:

```bash
# Claude Code (one-liner)
node mcp/dist/host/computer-use-mcp-cli.js install claude

# Codex (~/.codex/config.toml), Cursor (~/.cursor/mcp.json), or OpenCode
node mcp/dist/host/computer-use-mcp-cli.js install codex
node mcp/dist/host/computer-use-mcp-cli.js install cursor --apply
node mcp/dist/host/computer-use-mcp-cli.js install opencode --apply
```

Scope a session to specific apps with repeatable `--app`:

```bash
node mcp/dist/host/computer-use-mcp-cli.js --app Notes --app Calculator
```

Give your agent [SKILL.md](SKILL.md) as its operating guide.

## How It Works

The MCP server exposes a single `repl` tool backed by an isolated **QuickJS** VM (256 MB memory cap, no `require`/`process`/`fetch`/filesystem/shell) whose only API is the frozen `computer` global:

```js
const te = computer.getApp("TextEdit");
await te.open();
const { nodes } = await te.readNodes();
const editor = nodes.find((n) => n.role === "text_area");
await te.type(editor, "Alpha beta gamma\nSecond line: beta delta");
await te.selectText(editor, "beta", { prefix: "line: ", suffix: " delta" });
await te.type(editor, "OMEGA"); // automatically uses keys mode to replace only the selection
```

See [SKILL.md](SKILL.md) for the agent-facing quick reference and [docs/driver.md](docs/driver.md) for the full cross-OS architecture, wire protocol, and macOS `--disclaim` TCC model.

## Measured Latency (macOS Apple Silicon, Release Build)

Measured via `node bench/primitives.mjs --n 20` (after 2 warmups, 0 focus steals, 0 cursor moves across 50 Hz witness):

| Operation | Native Driver (p50) | Full MCP `repl` (p50) |
|---|---:|---:|
| `displays` (3 monitors) | 0.16–0.20 ms | 5.4–7.6 ms |
| `apps` (with code identity) | 1.3–1.6 ms | — |
| `windows` (with bounds) | 2.8–5.5 ms | — |
| `observe` / `readNodes` (Calculator) | 9.6–11.4 ms (min 8.4 ms) | 17.8–20.0 ms |
| `screenshot` (window-scoped) | 10.0–16.3 ms (min 7.9 ms) | 16.4–19.4 ms |
| Background `read` + `click` | — | 25.9–28.9 ms |
| MCP server cold `initialize` | — | 112–132 ms |

Run the regression benchmark suite locally:

```bash
node bench/primitives.mjs --out bench/results/baseline-primitives.json
node bench/workflows.mjs  --out bench/results/baseline-workflows.json
node bench/compare.mjs bench/results/baseline-primitives.json bench/results/candidate-primitives.json
```

## Cross-Platform Support & Real-OS Verification

| OS | Background AX | Background Input | Occlusion-Proof Capture | Multi-Monitor & DPI | Cross-Agent Foreground Lease |
|---|---|---|---|---|---|
| **macOS 15+** | AXUIElement (batched + Chromium AX) | AX actions + targeted `CGEvent` | SkyLight / `ScreenCaptureKit` | Active displays + `Size->Pos` commit settle | `flock` + `CGEventTap` Escape abort |
| **Windows 10 1903+ / 11** | UI Automation (`CUIAutomation8` cache + cold Chromium warm-up) | UIA patterns (`Invoke`/`Toggle`/`Value`/`Scroll`/`TextPattern`) + legacy `PostMessageW` | `PrintWindow(PW_RENDERFULLCONTENT)` | `PerMonitorAwareV2` + `GetDpiForMonitor` | Handle-bound `LockFileEx` + `WH_KEYBOARD_LL` Escape abort |
| **Linux (X11 / Xvfb)** | AT-SPI2 over `zbus` (multi-PID disambiguation + unresponsive-peer backoff) | AT-SPI2 actions + `EditableText` (`SelectText` / surgical replace) + `Value` scrollbar / `ScrollTo` | XComposite backing pixmap | XRandR 1.5 monitors + EWMH (`_NET_FRAME_EXTENTS`) | `flock` + XTest + Escape abort |

All verification below was **self-run by the authors** on real OS environments (not independently audited):

- **macOS (Apple Silicon):** `bench/primitives.mjs` + `bench/workflows.mjs` pass 100% (`3/3` workflows, 50 Hz AppKit/CoreGraphics witness recording **0 focus steals and 0 cursor moves** across 147 continuous samples), alongside live 3-monitor Chrome/TextEdit/Calculator tests and post-`setFrame` immediate background clicks.
- **Linux (Ubuntu 24.04 X11):**
  - Official `earakely-scale/agentenv-cua-driver-bench` (`f6bf217`, deterministic zero-model runs): passed Gate 3 conformance (`probe: 1`, 25.3 s) and **all 7 official `grade.py`-verified BenchLab modes** — `IR-01` (`grade: 1`, 3.3 s), `IR-02` (`grade: 1` in both fg and bg — bg achieved **8/8 `user_undisturbed` criteria `true`**, `background_completion: true`, 3.1 s), `IR-03` (`grade: 1`), `IR-04` (`grade: 1`), `MB-09` drag reorder (`grade: 1`, 4.0 s), `MB-10` hover reveal (`grade: 1`, 2.4 s), and `MB-11` tooltip dwell (`grade: 1`, 3.6 s). *(Note: on Xfce/xfwm4, BenchLab's own modal dialogs in `IR-01`/`IR-03`/`IR-04` self-activate under xfwm4 as documented upstream; `task=1.0`, `gui_only=true`, `pointer=true`, `clipboard=true` all pass.)*
  - Official real-app background probes (`CDB-s02`, `CDB-s03`, `CDB-s04` with `bench-sentinel` armed): **100% pass and 0 sentinel disturbance** across all three suites (`active=true`, `key=true`, `clip=1`, `mouse=[960,540]`, `above_n=0`) — `CDB-s02` (**4/4**, 1,445 ms total: LibreOffice Calc `soffice.bin` 292 nodes in 360 ms + occlusion-proof `1180×780` screenshot in 419 ms, plus `Copperfield Mail`, `Signal Quay Chat`, and `Daymark Calendar` in 175–192 ms each), `CDB-s03` (**3/3**, 1,575 ms total: `GnuCash` 53 untruncated nodes + `1150×800` screenshot in 414 ms, `soffice.bin` 292 nodes + `1180×780` screenshot in 938 ms, `Ledger Lantern Mail` in 178 ms), and `CDB-s04` (`Margin Lantern Manual`, `Rillwatch Cases`, `BenchChromium` in 814 ms).
  - Real-app multi-toolkit occluded suites behind a fullscreen `#ff0000` occluder (**0 red occluder pixels**, **0 focus steals**):
    - Google Chrome (`1050×880` clean capture, auto-enabled `org.a11y.Status`, X11 window preferred over invisible AT-SPI2 popups), GTK3 `galculator`, GTK3 `mousepad`, and Qt5 `featherpad` (UTF-16 surrogate-pair emoji `selectText` -> `DELTA`).
    - **Real Electron 33** (launched with zero accessibility flags): auto-enabled `org.a11y.Status`, full DOM (`26` nodes), background click + `setFrame` -> immediate post-`setFrame` click without re-reading (`Clicks: 2`), `680×460` `red=0` capture, and explicit fail-closed hint on missing web `EditableText`.
    - **4-app cross-app occluded matrix** (`1,075 ms` total, **4/4 `red=0` PNGs**): PyQt6 Ops Dashboard (UTF-16 emoji surgical replacement via `CharacterCount`-clamped `GetText`, checkbox toggle, `setFrame` -> immediate click) + GTK3 `galculator` + GTK3 `mousepad` + LibreOffice Calc (`291` nodes).
  - **Pure Wayland (`weston --backend=headless`, `DISPLAY` unset, zero X11):** live AT-SPI2 discovery (`53` nodes) and background GTK3 arithmetic (`7 × 6 = 42`), while window capture fails closed honestly (`surface_identity_unproven`) rather than faking cropped desktop pixels.
  - Occluded LibreOffice Calc first-capture verified pixel-by-pixel on both `xfwm4 --compositor=off` (452 ms, 0 occluder pixels) and `--compositor=on` (456 ms, 0 occluder pixels), while a `SIGSTOP`-frozen occluded window still fails closed with `covered_target`. Measured Linux MCP `repl` p50 latencies (0 focus steals): `displays` 17.5 ms, occluded GTK3 `readNodes` 69.8 ms / `screenshot` 102.6 ms / `click` 71.3 ms, occluded Calc `readNodes` 308 ms / `screenshot` 383.5 ms.
  - Occluded GTK3 background `SelectText` (11 ms) -> surgical Unicode/newline `type_text` (6 ms) -> background AT-SPI2 `Scroll` on pane (24 ms) and inner row (23 ms) all confirmed with **0 focus steals**, plus occluded Google Chrome SPA torture (**5/5 pass**, 35/35 nested links, 82 KB XComposite PNG in 159 ms) and dual-monitor GTK3 torture (**11/11 pass**, `flock` `SIGKILL` crash takeover).
- **Windows 11 24H2 (QEMU/KVM):**
  - Full MCP QuickJS `repl` + native driver suite: `native.displays` `0.2 ms`, `native.apps` `0.9 ms`, **`mcp.displays` `13.9 ms` p50 (`min 9.4 ms`)**, warm UWP Calculator `readNodes` `61 ms` p50 (`min 51 ms`), background `137 × 29 + 42 = 4,015` in `848 ms`, occlusion-proof `PrintWindow` captures verified pixel-by-pixel behind a fullscreen `#ff0000` occluder (`red=0` on UWP Calculator `816×641` in `95 ms` and Edge `1050×732`), live post-`setFrame` immediate clicks without re-reading (`7 × 6 = 42`), WinUI 3 Notepad Unicode `selectText` (background `type` fails closed honestly after `selectText` when `keys` mode requires foreground), and `SystemSettings` safety-floor refusal.
  - 3-toolkit occluded torture (**13/13 pass**): cold Edge (35/35 nested SPA links + open Shadow DOM + `<iframe>` + `<dialog>`), UWP Calculator, dual-window Notepad Unicode isolation, `SetFrame` + `window_moved` fail-closed, and 2-process `LockFileEx` crash takeover. *(Honest caveat: Windows `observe`, `PrintWindow`, and `SetFrame` are focus- and cursor-silent, while WinUI 3/UWP/Chromium UIA providers may self-activate on `Invoke`/`SetValue` — see [docs/driver.md](docs/driver.md).)*
- **Formal proofs & fuzzing:** Four pure security/core kernels (`point_in_rect`, `window_moved`, `luhn_valid`, `collapse_id_ranges`) formally checked with Verus (`102 verified, 0 errors`, mutant-tested), plus 8,000+ deterministic property and stateful `ComputerEngine` fuzz trials in [property_fuzz.rs](crates/computah/tests/property_fuzz.rs).
- **Full LLM agent benchmarks:** End-to-end LLM schedules (`agentenv-cua-driver-bench`, 90-trial macOS & Linux) are documented in [bench/README.md](bench/README.md) and will be added here only once complete, unmodified standalone runs finish with raw logs and exact model/cost breakdowns.

## Safety Floor & Threat Model

- **Always blocked apps**: Password managers (`1Password`, `Bitwarden`, `Keychain Access`, `Passwords`, `KeePassXC`, `LastPass`, `Dashlane`, `Proton Pass`, `gnome-keyring`, etc.), OS security settings (`System Settings`, `SystemSettings.exe`, `consent.exe`, `SecurityAgent`, `AuthorizationHost`, etc.), and `computah` itself.
- **Always blocked fields**: Password, passcode, PIN, OTP/verification code, CVV, credit card, and secret/API key inputs are redacted (`(secret, hidden)`) and refused for input.
- **Payment card scrubbing**: Luhn-valid 12–19 digit payment card numbers observed in text are redacted (`[redacted card]`) and pause screenshots for 10 minutes.
- **Blocked key chords**: Destructive OS/session shortcuts (`cmd+q`, `cmd+tab`, `cmd+space`, `alt+f4`, `ctrl+alt+delete`, etc.) are always blocked. Clipboard shortcuts (`cmd+c`/`cmd+x`/`cmd+v` on all platforms, plus `ctrl+c`/`ctrl+x`/`ctrl+v` on Windows and Linux; `ctrl+c` stays allowed on macOS) are blocked in background mode so your clipboard is never disturbed.
- **Snapshot pinning**: Every element ref and screenshot coordinate is pinned to `(lease_id, snapshot_id, generation, window_bounds)` and fails closed if the window moves or changes underneath.
- **Direct execution in scope**: In standalone MCP mode, actions inside allowed apps that pass the safety floor execute directly without interactive confirmation prompts. Use `--app <name>` to restrict sessions to only the apps you want an agent to touch.

## Development & Tests

```bash
# Rust checks & tests
cargo clippy --all-targets -- -D warnings
cargo test

# MCP checks, build & tests
cd mcp
npm run typecheck
npm run build
npm test
```

## License

MIT — see [LICENSE](LICENSE).
