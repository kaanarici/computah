<div align="center">

# computah (`computah-driver`)

**A computer use driver for native desktop apps. Rust core, background-first, with a built-in safety floor. macOS first; Windows and Linux (X11) supported.**

[![Status: Alpha](https://img.shields.io/badge/Status-Alpha-yellow.svg)](#quickstart)
[![CI](https://github.com/kaanarici/computah/actions/workflows/ci.yml/badge.svg)](https://github.com/kaanarici/computah/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.89%2B-orange.svg)](Cargo.toml)
[![Node](https://img.shields.io/badge/Node.js-22.19%2B-green.svg)](mcp/package.json)
[![Platforms](https://img.shields.io/badge/Platforms-macOS%20%7C%20Windows%20%7C%20Linux%20(X11)-lightgrey.svg)](#platforms)

[Quickstart](#quickstart) · [Benchmarks](#benchmarks) · [Latency](#measured-latency) · [Platforms](#platforms) · [Safety](#safety-floor) · [Docs](#documentation)

</div>

---

> **Alpha (`0.1.7`):** APIs, wire schemas and defaults may change. macOS binaries are unsigned and not notarized. macOS `arm64` is the primary tested platform.

`computah` lets AI agents read accessibility trees, click, type, scroll, select text, arrange windows across monitors, and capture window screenshots even when other windows cover them. Most actions run in the background without moving your pointer or changing your active window; some apps and controls need focus (see [Background limits](#background-limits)).

It has two parts: the native Rust driver `computah` (2.6 MB on macOS arm64, 2.2 MB on Windows x64, 4.7 MB on Linux x64) and `computah-driver`, a bundled Node MCP server and CLI that runs agent scripts in a snapshot-restored QuickJS `repl` sandbox.

### What's new in 0.1.7

![Computah 0.1.7: Windows screenshots 1.6× faster, clicks 1.2× faster](docs/releases/0.1.7.png)

Measured release over release; each image's data is next to it in [`docs/releases`](docs/releases). Full notes: [v0.1.7](https://github.com/kaanarici/computah/releases/tag/v0.1.7).

---

## Quickstart

### 1. Install and check permissions

With **Node.js 22.19+** and `tar` available, run this from an unlocked desktop session. In Windows PowerShell, use `npx.cmd` in place of `npx` throughout.

```bash
npx computah-driver doctor
```

If the CLI can't find a native driver, it downloads the archive for your OS and Node architecture (arm64 or x64) from the matching GitHub release. It checks the archive's SHA-256 against the release's `SHA256SUMS.txt` before extracting `computah` (`computah.exe` on Windows) into `~/.computah/runtime`. It reuses an existing driver, including one on `PATH`. Set `COMPUTAH_BIN` to an absolute path to use a specific binary.

- **macOS 15+** — Follow the links printed by `doctor` to grant **Accessibility** and **Screen Recording** in System Settings → Privacy & Security. Grant them to the launching terminal, IDE or agent host. A different host may need its own grants. **Input Monitoring** is optional and lets you press Escape to release the foreground lock.
- **Linux** — Run `doctor` on X11 before opening Chromium or Electron apps. It enables desktop accessibility and leaves it on. Restart apps opened while it was off. Wayland is unsupported.
- **Windows 11** — Run `npx.cmd computah-driver doctor` in PowerShell. The installer uses Windows `tar` to unpack the ZIP.

Check the driver version, permissions and displays in the output. Fix any failures and rerun `doctor` until it prints `Ready.`

### 2. Run a first action

Each one opens the OS's text editor, types two lines in the background, and prints what the editor now holds.

**macOS** (TextEdit):

```bash
npx computah-driver eval 'const a = computer.getApp("TextEdit"); await a.open(); const [ed] = await a.find({ role: "textarea" }); await a.type(ed, "Hello from computah\nSecond line"); return await a.text(ed);'
```

**Linux** (gedit; install it with `sudo apt-get install -y gedit` if it is missing):

```bash
npx computah-driver eval 'const a = computer.getApp("gedit"); await a.open(); const [ed] = await a.find({ role: "text" }); await a.type(ed, "Hello from computah\nSecond line"); return await a.text(ed);'
```

**Windows** (Notepad):

```powershell
npx.cmd computah-driver eval "const a = computer.getApp('Notepad'); await a.open(); const [ed] = await a.find({ role: 'document' }); await a.type(ed, 'Hello from computah\nSecond line'); return await a.text(ed);"
```

### 3. Connect your agent

Use `install` to print the MCP config for `claude`, `claude-desktop`, `codex`, `cursor`, `opencode` or `antigravity`. It pins the path of the driver it finds. Add `--apply` to write the config for clients other than Claude Code.

```bash
npx computah-driver install claude
npx computah-driver install cursor --apply
npx computah-driver uninstall cursor
```

`install claude` prints a `claude mcp add` command for a new registration. For an existing one, update its package version in place.

**To upgrade**, close the client and run `npx computah-driver@latest install-runtime`. This downloads and verifies a fresh copy in the runtime directory even if a driver exists, then prints its path. If you set `COMPUTAH_BIN`, update that binary or point it at the new path.

Run `npx computah-driver@latest doctor`, then `npx computah-driver@latest install <client> --apply` for clients that support it. This keeps your app restrictions and card scrubbing. Passing `--app` replaces the allowlist. Restart the client after updating.

Give your agent [SKILL.md](SKILL.md) as its operating guide. `computah-driver --help` lists every flag; the main ones are `--app <name>` (allowlist an app; repeatable), `--deny-app <name>`, `--allow-host-app`, `--scrub-cards`, `--no-app-guidance`, and `--http --port <n> --token-file <path>`.

### Offline installation

Transfer the matching [0.1.7 release archive](https://github.com/kaanarici/computah/releases/tag/v0.1.7) and [SHA256SUMS.txt](https://github.com/kaanarici/computah/releases/download/v0.1.7/SHA256SUMS.txt) with the CLI and its dependencies. Choose `computah-{darwin,linux}-{arm64,x64}.tar.gz` or `computah-win32-{arm64,x64}.zip`. Verify the archive's SHA-256 against its entry, then extract the executable into `~/.computah/runtime` or extract it elsewhere and set `COMPUTAH_BIN` to its absolute path. Set `COMPUTAH_NO_AUTO_DOWNLOAD=1` and run the locally installed `computah-driver doctor` to check setup.

### Build from source

Requires **Rust 1.89+** as well. `computah-driver` finds a release build in the checkout:

```bash
git clone https://github.com/kaanarici/computah.git && cd computah
cargo build --release
(cd mcp && npm install && npm run build)
node mcp/dist/host/computer-use-mcp-cli.js doctor
```

### Use from code

Run `npx computah-driver doctor` first. The Node API uses an installed driver and does not download one.

```mjs
import { createComputah } from "computah-driver"; // npm install computah-driver

const cu = await createComputah();
const res = await cu.eval(`return await computer.listDisplays();`);
console.log(res.text);
await cu.close();
```

Python talks to the native driver directly: see [sdk/python/README.md](sdk/python/README.md).

---

## Benchmarks

[CUA Driver Bench v2](https://github.com/earakely-scale/agentenv-cua-driver-bench) on `claude-sonnet-5-5`. Computah rows are self-run; the others are the benchmark's [published runs](https://huggingface.co/datasets/earakely-scale/CuaDriverBench-AgentEnv).

| OS | Driver | Passed / 90 (`FG/BG`) | Infra errors | User undisturbed (BG) | Med turns | Med cost | Source |
|---|---|---:|---:|---:|---:|---:|---|
| macOS | **Computah** `633a12b` (`v0.1.5` code) | **80** (`47/33`) | 1 | 36/39 | 8 | $0.039 | [receipt](bench/receipts/cua-driver-bench/macos-633a12b-app-guidance.json) |
| macOS | Aside `1.26.1111.1046` | 87 (`50/37`) | 0 | 37/40 | 9 | $0.080 | published |
| macOS | Cua Driver `0.47.10` | 66 (`43/23`) | 0 | 36/40 | 14 | $0.190 | published |
| Windows | **Computah** `5f957ba` (`v0.1.4` code) | **62** (`42/20`) | 6 | 25/38 | 10 | $0.042 | [receipt](bench/receipts/cua-driver-bench/windows-5f957ba.json) |
| Windows | Cua Driver `0.38.0` | 46 (`35/11`) | 0 | 11/40 | 12 | $0.345 | published |
| Linux | **Computah** `5f957ba` (`v0.1.4` code) | **61** (`44/17`) | 1 | 36/40 | 9 | $0.034 | [receipt](bench/receipts/cua-driver-bench/linux-5f957ba.json) |
| Linux | Cua Driver `0.38.0` | 47 (`42/5`) | 0 | 17/40 | 19 | $0.305 | published |

Computah runs use the upstream 90-slot schedule (bench `f6bf21798c76`, agent-env `0.9.1684`, `max_turns=45`, `timeout_seconds=360`); the agent gets only computah's `repl` tool, scoped per trial to the task's stock `allowed_apps`, and infra errors count against the 90. From `v0.1.5`, computah appends per-app usage notes to the first read of 26 app groups, including GnuCash, LibreOffice and Chrome, which the benchmark's multi-app tasks use (`--no-app-guidance` turns them off). The macOS row has them; the Windows and Linux rows predate them. Aside's published run includes Aside's built-in per-app guidance. Per-family results, earlier runs and failure modes are in [docs/benchmarks.md](docs/benchmarks.md); trajectories, grader output and recordings are at [`kaanaricioglu/computah-cua-driver-bench`](https://huggingface.co/datasets/kaanaricioglu/computah-cua-driver-bench).

---

## Measured Latency

Generated from the receipts in [`bench/receipts/`](bench/receipts/) by `node bench/claims.mjs --write`; CI fails if the table and receipts disagree or another doc states a latency number without a receipt. Receipts come from idle dedicated machines (a Revyl M5 Pro Mac VM, Boat Linux and Windows VMs) and carry the commit, raw samples, and the verdict of a 50 Hz focus-and-pointer witness. MCP numbers are full JSON-RPC round trips; the background click is timed until a fresh accessibility read shows its effect.

<!-- perf:begin (generated by node bench/claims.mjs --write; do not edit) -->
| Operation | Path | Linux p50 / p95 | macOS p50 / p95 | Windows p50 / p95 |
|---|---|---:|---:|---:|
| `displays` | native | 0.09 / 0.14 ms | 0.31 / 0.75 ms | 0.62 / 1.11 ms |
| `apps` (with code identity) | native | 1.93 / 2.35 ms | 0.48 / 0.67 ms | 1.71 / 2.29 ms |
| `windows` (with bounds) | native | 2.79 / 3.55 ms | 0.8 / 1.08 ms | 2.14 / 2.79 ms |
| `observe` (accessibility tree) | native | 6.06 / 7.19 ms | 6.44 / 8.95 ms | 143.21 / 179.88 ms |
| `observe` + window screenshot | native | 7.08 / 8.1 ms | 8.17 / 10.5 ms | 175.51 / 240.83 ms |
| `listDisplays()` | MCP `repl` | 9.7 / 10.63 ms | 6.8 / 7.75 ms | 30.45 / 48.86 ms |
| `readNodes()` | MCP `repl` | 19.67 / 25.73 ms | 15.08 / 18.04 ms | 171.56 / 211.93 ms |
| `screenshot()` | MCP `repl` | 20.35 / 22.53 ms | 16.25 / 20.58 ms | 226.56 / 269.43 ms |
| Background click, verified by a fresh read | MCP `repl` | 64.66 / 69.63 ms | 37.31 / 43.58 ms | 426.99 / 557.14 ms |
| MCP server cold `initialize` | MCP | 177.19 / 189.34 ms | 141.64 / 151.23 ms | 4735.3 / 5012.25 ms |
| Workflow: Calculator `137 * 29 + 42`, verified | MCP `repl` | — | 186.8 / 242.6 ms | — |
| Workflow: TextEdit type + surgical replace, verified | MCP `repl` | — | 1516.8 / 1563.2 ms | — |
| Workflow: refuse 3 sensitive apps | MCP `repl` | — | 55.2 / 63.1 ms | — |

- Linux: [`bench/receipts/linux.json`](bench/receipts/linux.json) — `boat-linux-large` (AMD EPYC, 8 cores, 6.8.0-117-generic), commit `a689d30`, 2026-12-10, target GTK fixture (tests/e2e/linux-gtk-app.py), n=60 per operation (6 interleaved rounds × 10; initialize n=6; workflows n=0), witness `linux-50hz` pass (0 focus steals, 0 pointer moves).
- macOS: [`bench/receipts/macos.json`](bench/receipts/macos.json) — `revyl-m5-pro` (Apple M5 Pro (Virtual), 11 cores, 25.6.0), commit `a689d30`, 2026-12-10, target Calculator, n=60 per operation (6 interleaved rounds × 10; initialize n=6; workflows n=18), witness `darwin-50hz` pass (0 focus steals, 0 pointer moves).
- Windows: [`bench/receipts/windows.json`](bench/receipts/windows.json) — `boat-win11-large` (AMD EPYC, 4 cores, 10.0.26200), commit `cb9c5f9`, 2026-12-11, target WinForms fixture (tests/fixtures/windows, list mode), n=60 per operation (6 interleaved rounds × 10; initialize n=6; workflows n=0), witness `win32-50hz` pass (0 focus steals, 0 pointer moves).
<!-- perf:end -->

To compare a change against `main`, see [bench/README.md](bench/README.md).

---

## Platforms

macOS 15+, Windows 11, and Linux on X11 or Xvfb; per-OS backends are in [docs/driver.md](docs/driver.md).

### Background limits

When an app needs focus, the agent calls `app.foreground()`, which takes a cross-process OS lock that the kernel frees if the holder dies. On macOS it blocks the user's keyboard and mouse until `endForeground()` or a physical `Escape` (with Input Monitoring granted).

- **macOS:** AX actions, targeted events, window moves and window screenshots run in the background. Hover menus, custom canvas drags, clipboard shortcuts, and apps that ignore background events need `app.foreground()`.
- **Windows:** `observe`, `PrintWindow` and `SetFrame` leave focus and the cursor alone, but some WinUI 3, UWP and Chromium UIA providers activate their window on `Invoke` or `SetValue`. Drags need `foreground()`: a system drag can drop into whatever window is under the real cursor. Background drag works only inside one Win32 control that opts in with `SetPropW(hwnd, L"Computah.LocalDragOnly.v1", (HANDLE)1)`; set it only on a control that handles the whole gesture itself and never starts system drag-and-drop.
- **Linux:** AT-SPI2 actions run in the background; pointer and keyboard input need `foreground()` unless `COMPUTAH_XVFB_PRIVATE=1` marks a private single-tenant Xvfb display. Wayland is not supported: capture and input refuse.

CI runs on macOS, Windows and Linux (Xvfb + AT-SPI2): clippy, Rust, MCP and Python tests, live OS tests (including two-process foreground-lock crash takeover on Linux and Windows), the [bug scenarios](scenarios/README.md) on fixture apps, and a randomized 3-OS property and live model-based trust harness with planted-fault self-checks.

---

## Safety Floor

The fixed block lists are enforced in the Rust driver ([`policy.rs`](crates/computah/src/policy.rs), which holds the full tables). Host-app auto-deny, `--app`/`--deny-app` scoping and card scrubbing are enforced by the `computah-driver` MCP server only; if you call the driver directly (Python SDK or raw NDJSON), scope apps yourself.

| Protection | Behavior |
|---|---|
| **Blocked apps** | Password managers, OS authentication, elevation, login, lock and passphrase prompts (for example `SecurityAgent`, `consent.exe`, `LogonUI`, polkit agents, `ssh-askpass`), and computah itself. Add more with `--deny-app` or `COMPUTAH_DENY_APPS`. |
| **Host app** | `computah-driver` refuses the agent's own host app or launching terminal, found from its parent process chain (or a per-OS list of known agent hosts when detached). `--allow-host-app` opts out. |
| **Sensitive fields** | Password, PIN, one-time code, CVV, card number, recovery phrase and secret/API key fields (by label in several languages, and by secure AX role) read as `(secret, hidden)` and refuse input. |
| **Key chords and menus** | Per-OS lock, logout, quit-all, app-switcher, run-dialog and Trash chords, and the matching menu items, are refused. Clipboard copy/cut/paste chords and menu items are refused in background mode. |
| **Card scrubbing** (opt-in) | `--scrub-cards` redacts Luhn-valid 12–19 digit card numbers in AX text and pauses screenshots and `/preview/stream` for 10 minutes after a read finds one. Pixels are not OCR'd. |
| **Snapshot pinning** | Actions refuse if the window moved or the target element is gone since the agent's last read. Content changes inside the window are not detected. |
| **Scope** | The QuickJS VM has no filesystem, network or shell. By default every other app is reachable without prompts; use `--app` for an allowlist. |

---

## Documentation

| Document | Contents |
|---|---|
| [SKILL.md](SKILL.md) | Agent operating guide and `computer` API |
| [docs/benchmarks.md](docs/benchmarks.md) | All CUA Driver Bench v2 runs, per-family tables, failure modes |
| [docs/driver.md](docs/driver.md) | Architecture, NDJSON protocol, macOS permissions and shared daemon, uninstall |
| [docs/remote-and-spaces.md](docs/remote-and-spaces.md) | Multi-monitor placement, virtual displays, remote driving |
| [sdk/python/README.md](sdk/python/README.md) | Python SDK |

---

## Development

```bash
cargo clippy --all-targets -- -D warnings && cargo test
cd mcp && npm run typecheck && npm run build && npm test
cd sdk/python && COMPUTAH_BIN=../../target/release/computah python3 -m unittest discover -v
```

## License

MIT — see [LICENSE](LICENSE).
