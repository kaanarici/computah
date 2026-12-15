# Benchmarks

## Latency receipts

- **`primitives.mjs`** times native and MCP primitives (`displays`, `apps`, `windows`, `observe`, `screenshot`, `listDisplays`, `readNodes`) and a background click timed until a fresh accessibility read shows its effect. A 50 Hz witness samples the frontmost window and pointer during every sample (on Windows also foreground hooks); it self-tests first, and the run fails if the target is frontmost or anything moved.
- **`workflows.mjs`** runs macOS end-to-end workflows (Calculator arithmetic, TextEdit replace, safety refusals), each checked by a fresh read.
- **`paired.mjs`** compares base and candidate on one machine: interleaved rounds (default 6 × n=10 per side), waiting for the 1-minute load to drop under `max(1.5, cores / 4)` before every side, plus `workflows.mjs --repeat 3` per side on macOS. It writes one sealed receipt.
- **`claims.mjs`** verifies every receipt in `bench/receipts/` (hash, a named perf machine rather than `local`, commit exists, clean tree, idle, witness and workflows passed, p50/p95 recomputed from raw samples, n ≥ 25 per primitive), regenerates the README table, and fails on any other time number in tracked Markdown. A line stating a setting rather than a measurement opts out with `<!-- not-a-measurement -->`.

A metric regresses when the pooled candidate p50 is over 1.20 × base p50, more than 2 ms slower, and slower in at least 5 of 6 rounds; any candidate witness or workflow failure also fails. `PERF_MAX_RATIO` and `PERF_MIN_DELTA_MS` override the thresholds. <!-- not-a-measurement -->

```bash
scripts/perf.sh revyl                  # macOS on a Revyl M5 Pro: HEAD vs main, exit 1 on regression
scripts/perf.sh boat                   # Linux on a Boat VM (Xvfb + openbox + AT-SPI2 + GTK fixture)
scripts/perf.sh boat-win               # Windows 11 (QEMU/KVM) on a Boat VM, WinForms fixture
scripts/perf.sh revyl --base main --cand main --publish   # refresh bench/receipts/macos.json
node bench/claims.mjs                  # check; --write regenerates the README table
node bench/lib.mjs --self-test         # witness self-test
```

`scripts/perf.sh` ships `git archive` trees of both commits and this checkout's `bench/` to the machine, builds both, runs `paired.mjs`, and copies the receipt to `bench/results/` (git-ignored). Laptop runs of `primitives.mjs` are stamped `machine.kind: local`, which `claims.mjs` rejects.

## CUA Driver Bench v2 (`bench/run/run.py`)

```bash
bench/run/run.py --os linux   --commit HEAD --model claude-sonnet-5-5 --key-file KEY cdb-g02-foreground
bench/run/run.py --os windows --commit HEAD --model claude-sonnet-5-5 --key-file KEY ir-01-r1-background
bench/run/run.py --os macos   --commit HEAD --model claude-sonnet-5-5 --key-file KEY ir-01-r1-background
```

Linux and Windows run on a fresh Boat `large` VM (Windows 11 from the `win11-base` snapshot under the VM's KVM). macOS runs on this Mac in the bench's macOS 26 Lume VM; it needs `lume`, the local OCI registry on `127.0.0.1:5000`, about 25 GiB free, and no other Lume VM running.

On the host, `remote.sh` builds the commit, stages it as the `computah` driver in the bench pinned by `lock.env` (bench `f6bf21798c76`, agent-env `0.9.1684`), runs the stock `probe`, then each named task one at a time with its stock task file. Each trial gets `--set envs/<env>.driver=computah` and `--set envs/<env>.tools=driver`, so the agent sees only computah's `repl`, and the driver gets `--app` for each app the task's `macos-aside-<task>` twin lists in `driver_settings.allowed_apps` (a trial without a twin is not run; the probe runs unscoped).

The host's `out/` (per-trial command, exit code and `agent-env -v` log; trajectories, grader output, snapshots and recordings) is copied to `bench/results/<utc>-<os>-<sha>/` after the API key is removed and before the VM is deleted. `report.py` writes `summary.md`/`summary.json` and per-trial folders recording the scope, the apps the agent saw, and either a grade or `infra_error` with its cause; `meta.json` and `out/host.json` record the commit, model, pins, VM, toolchain and binary SHA-256.
