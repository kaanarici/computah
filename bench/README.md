# Regression Benchmark Suite

Measures real-OS latency, reliability, and background-isolation invariants across both the native Rust driver (`computah`) and the full MCP QuickJS `repl` stack.

## Published numbers come only from receipts

- **`bench/primitives.mjs`**: one side-run. Native and MCP primitives (`displays`, `apps`, `windows`, `observe`, `screenshot`, `listDisplays`, `readNodes`, MCP `screenshot`) plus `mcp.click_verified`: a background click timed until a fresh accessibility read shows its effect (Calculator digit/clear on macOS, the GTK fixture counter on Linux). Every sample runs under a 50 Hz witness: frontmost app + pointer on macOS (AppKit/CoreGraphics), `_NET_ACTIVE_WINDOW` pid + pointer on Linux X11, `GetForegroundWindow` plus corroborated foreground hooks + pointer on Windows (a "Last:" label on the WinForms list fixture is the click effect). The witness self-tests first, and the run fails if the target app is frontmost (a steal would be invisible) or anything moved. Output is a sealed receipt: machine, commit, raw samples, p50/p95, load before/after, witness verdict.
- **`bench/workflows.mjs`**: end-to-end macOS workflows (Calculator arithmetic, TextEdit surgical replace, safety-floor refusals), each verified by a fresh read.
- **`bench/paired.mjs`**: base vs candidate on one machine with one harness. Runs interleaved AB/BA rounds (default 6 rounds × n=10 per side), waits for an idle machine (1-minute load under a quarter of the cores) before every side-run, adds `workflows.mjs --repeat 3` per side-run on macOS, pools raw samples, and writes one sealed receipt.
- **`bench/claims.mjs`**: the gate. Verifies every receipt in `bench/receipts/` (hash, perf machine not `local`, commit exists, clean tree, idle, witness pass, workflows pass, p50/p95 recompute from raw samples, n ≥ 25 per primitive), regenerates the README table from them, and fails on any other time number in tracked Markdown. Lines stating a setting rather than a measurement opt out with `<!-- not-a-measurement -->`.

## Regression rule (paired)

A metric regresses when **all three** hold: pooled candidate p50 > 1.20 × base p50, the difference is > 2 ms, and the candidate is slower in ≥ 5 of 6 interleaved rounds. Any candidate witness failure or failed workflow also fails. Override thresholds with `PERF_MAX_RATIO` / `PERF_MIN_DELTA_MS`. <!-- not-a-measurement -->

## Usage

```bash
scripts/perf.sh revyl                  # macOS on a Revyl M5 Pro: HEAD vs main, exit 1 on regression
scripts/perf.sh boat                   # Linux on a Boat VM (Xvfb + openbox + AT-SPI2 + GTK fixture)
scripts/perf.sh boat-win               # Windows 11 (dockur QEMU/KVM) on a Boat VM from the win11-base snapshot, WinForms fixture
scripts/perf.sh revyl --base main --cand main --publish   # refresh bench/receipts/macos.json + README
node bench/claims.mjs                  # check; --write regenerates the README table
node bench/lib.mjs --self-test         # witness self-test
```

`scripts/perf.sh` ships `git archive` trees of both commits plus this checkout's `bench/` to the machine, builds both (`scripts/perf-remote.sh`), runs `paired.mjs`, and pulls the receipt into `bench/results/` (git-ignored). Laptop runs of `primitives.mjs` are fine for triage but are stamped `machine.kind: local` and can never be published.

## External Benchmark Integration (`agentenv-cua-driver-bench`)

To run `computah` against Scale's CUA Driver Bench v2 (`earakely-scale/agentenv-cua-driver-bench`, tested at commit `f6bf217` with `agentenv-framework==0.9.1677`):

- Expose ONLY the `repl` MCP tool (disable built-in `computer_*` pixel tools) and scope each task's `allowed_apps` to the task's target app.
- Run the Gate 3 conformance probe first (`probe`), then the unmodified 90-trial schedule (`max_turns=45`, `timeout_seconds=360`) with no custom benchmark skills.
- When publishing results, report them transparently as **self-run** alongside the exact model ID, harness commit, OS/VM setup, foreground vs. background pass rates, zero-disturbance (`user_undisturbed`) rates, latency, and API token/dollar cost.

### One command: `bench/run/run.py`

```bash
bench/run/run.py --os linux   --commit HEAD --model claude-sonnet-5-5 --key-file KEY cdb-g02-foreground
bench/run/run.py --os windows --commit HEAD --model claude-sonnet-5-5 --key-file KEY ir-01-r1-background
bench/run/run.py --os macos   --commit HEAD --model claude-sonnet-5-5 --key-file KEY ir-01-r1-background
```

Linux and Windows start a fresh Boat `large` VM (Windows: from the `win11-base` snapshot, Windows 11 under the VM's KVM); macOS runs on this Mac, where agent-env boots the bench's macOS 26 VM in Lume (it needs `lume`, the local OCI registry on `127.0.0.1:5000`, about 25 GiB free, and no other Lume VM running, so only one VM runs at a time). It ships `git archive <commit>` and `bench/run/` to that host (macOS: `~/.cache/computah-bench/macos`, whose bench checkout and venv persist) and runs `remote.sh` there detached: build computah and `mcp/` from the commit (Windows: `x86_64-pc-windows-gnu`), stage them as the `computah` driver (`bench/run/driver/`, its `mcp.json` printed by the built server) in the bench pinned by `bench/run/lock.env`, run the stock `probe` task, then each named task with its **unmodified** task file, the driver scoped to that task's target apps: before each trial `remote.sh` stages `allowed_apps.json` beside the driver, which passes each app to computah as `--app`. The target apps are the ones the bench itself names for the task, in its `macos-aside-<task>` twin's `driver_settings.allowed_apps` (every stock trial has one; a trial without one isn't run). The probe checks the driver, not an app, and runs unscoped. The driver comes in through `agent-env run --set envs/<env>.driver=computah`, and trials also get `--set envs/<env>.tools=driver`, so the agent sees only computah's `repl`. Trials run one at a time; tasks take the bench's names without the `windows-` prefix.

Whatever happens, the VM's `out/` (each trial's command, exit and full `agent-env -v` log; `collect.py`'s `instances.json` and `objects.tgz`, holding every object those instances name: trajectory, grader stdout/stderr and `result.json`, snapshot, recording) is copied into `bench/results/<utc>-<os>-<sha>/` before the VM is deleted, the key is removed from the VM first, and `report.py` writes `summary.md`/`summary.json` and `trials/NN-<task>/`. Each trial records the `allowed_apps` it ran with (`allowed_apps.json`, and a column in `summary.md`), the apps its tool results listed (`apps_seen`), and any of those outside the scope (`apps_outside_scope`, which should be empty). Each trial is either a real grade (`passed`/`failed`, with the grader's per-check results) or **`infra_error` with its cause**: no instance, an agent turn that ended in a harness error (timeouts, transfer failures), a grade step that never ran, or a grader that wrote no reward. An `infra_error` is never counted as a 0. `meta.json` records the commit, model, harness commit (`+dirty` when `bench/run/` had local changes), bench and agent-env pins, and the VM; `out/host.json` the image, toolchain and computah binary sha256.

Difference from earlier hand-built runs: no task file is generated or edited; the scope rides in the staged driver instead of `driver_settings`.
