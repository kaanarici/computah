# CUA Driver Bench v2 Results (`claude-sonnet-5-5`)

Self-run [CUA Driver Bench v2](https://github.com/earakely-scale/agentenv-cua-driver-bench) runs of Computah beside the benchmark's published November 2026 runs from [`earakely-scale/CuaDriverBench-AgentEnv`](https://huggingface.co/datasets/earakely-scale/CuaDriverBench-AgentEnv). Each Computah run has a receipt in [`bench/receipts/cua-driver-bench/`](../bench/receipts/cua-driver-bench/) with its commit, binary SHA-256, bench and agent-env pins, VM, and every slot's verdict. Trajectories, grader output and recordings are at [`kaanaricioglu/computah-cua-driver-bench`](https://huggingface.co/datasets/kaanaricioglu/computah-cua-driver-bench).

## Summary

| OS | Driver | Passed / 90 | FG / 50 | BG / 40 | Graded / Infra | User undisturbed (BG) | Wall time med / mean | Med turns | Cost total / med | Source |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---|
| macOS | **Computah** (`633a12b`, `v0.1.5` code, app guidance) | **80/90** | 47/50 | 33/40 | 89/1 | 36/39 | 16.7 s / 49.8 s | 8.0 | $9.22 / $0.039 | [receipt](../bench/receipts/cua-driver-bench/macos-633a12b-app-guidance.json) |
| macOS | **Computah** (`fe5b959`) | **74/90** | 43/50 | 31/40 | 90/0 | 37/40 | 11.9 s / 47.9 s | 7.5 | $11.37 / $0.034 | [receipt](../bench/receipts/cua-driver-bench/macos-fe5b959.json) |
| macOS | **Computah** (`f5a7ac4`) | **73/90** | 44/50 | 29/40 | 90/0 | 36/40 | 14.5 s / 49.9 s | 8.0 | $11.30 / $0.036 | [receipt](../bench/receipts/cua-driver-bench/macos-f5a7ac4.json) |
| macOS | **Computah** (`c69d56c`, app guidance draft) | **74/90** | 45/50 | 29/40 | 89/1 | 34/40 | 15.4 s / 55.3 s | 8.0 | $10.35 / $0.034 | [receipt](../bench/receipts/cua-driver-bench/macos-c69d56c-app-guidance.json) |
| macOS | Aside (`1.26.1111.1046`) | 87/90 | 50/50 | 37/40 | 90/0 | 37/40 | 15.1 s / 43.8 s | 9.0 | $16.51 / $0.080 | [Published](https://huggingface.co/datasets/earakely-scale/CuaDriverBench-AgentEnv) |
| macOS | Cua Driver (`0.47.10`) | 66/90 | 43/50 | 23/40 | 90/0 | 36/40 | 21.3 s / 69.4 s | 14.0 | $42.71 / $0.190 | [Published](https://huggingface.co/datasets/earakely-scale/CuaDriverBench-AgentEnv) |
| Windows | **Computah** (`fe5b959`) | **62/90** | 43/50 | 19/40 | 88/2 | 24/40 | 19.0 s / 52.1 s | 9.0 | $10.38 / $0.041 | [receipt](../bench/receipts/cua-driver-bench/windows-fe5b959.json) |
| Windows | **Computah** (`5f957ba`, `v0.1.4` code) | **62/90** | 42/50 | 20/40 | 84/6 | 25/38 | 16.2 s / 42.2 s | 10.0 | n/a¹ / $0.042 | [receipt](../bench/receipts/cua-driver-bench/windows-5f957ba.json) |
| Windows | Cua Driver (`0.38.0`) | 46/90 | 35/50 | 11/40 | 90/0 | 11/40 | 22.9 s / 70.8 s | 12.0 | $59.16 / $0.345 | [Published](https://huggingface.co/datasets/earakely-scale/CuaDriverBench-AgentEnv) |
| Linux | **Computah** (`5f957ba`, `v0.1.4` code) | **61/90** | 44/50 | 17/40 | 89/1 | 36/40 | 12.2 s / 41.0 s | 9.0 | $7.66 / $0.034 | [receipt](../bench/receipts/cua-driver-bench/linux-5f957ba.json) |
| Linux | **Computah** (`fe5b959`) | **55/90** | 37/50 | 18/40 | 90/0 | 38/40 | 12.9 s / 34.2 s | 8.0 | $7.51 / $0.033 | [receipt](../bench/receipts/cua-driver-bench/linux-fe5b959.json) |
| Linux | **Computah** (`f5a7ac4`) | **54/90** | 39/50 | 15/40 | 89/1 | 35/40 | 14.1 s / 37.1 s | 9.0 | $8.68 / $0.035 | [receipt](../bench/receipts/cua-driver-bench/linux-f5a7ac4.json) |
| Linux | Cua Driver (`0.38.0`) | 47/90 | 42/50 | 5/40 | 90/0 | 17/40 | 31.4 s / 66.5 s | 19.0 | $50.14 / $0.305 | [Published](https://huggingface.co/datasets/earakely-scale/CuaDriverBench-AgentEnv) |

¹ Shard 1 of `windows-5f957ba` stopped at its 3-hour VM limit at slot 28 of 30: one `ir-04` FG slot was interrupted, two never ran, and the shard's per-trial costs were not recorded. The median is over the 58 trials with a cost.

## Method

- **Schedule:** the upstream 90-slot schedule (`evals/bench-v2-trials.txt` at `f6bf21798c76`, agent-env `0.9.1684`), `max_turns=45`, `timeout_seconds=360`: 10 foreground and 8 background families, 5 slots each. Linux and Windows runs split the slots across 2 and 3 VMs. Infra errors and unrun slots count against the 90.
- **Agent:** computah's `repl` tool only (`tools=driver`), scoped per trial to the task's stock `allowed_apps`.
- **App guidance:** `633a12b` appends per-app usage notes to the first read of 26 app groups, including GnuCash (a step-by-step reconcile procedure), LibreOffice and Chrome, which the multi-app tasks use. `c69d56c` is an earlier draft of that layer on an unreleased branch (`297ee29` plus the layer). The other runs have no guidance layer. Aside's published run includes Aside's built-in per-app guidance.
- **Commits:** `633a12b` is the `v0.1.5` runtime code (the release commit changes only versions, docs and this receipt); `5f957ba` is the `v0.1.4` runtime code; `fe5b959` and `f5a7ac4` are earlier commits on the way to `v0.1.3`.
- **Hosts:** Computah macOS ran in a macOS 26 Lume VM (4 vCPU, 8 GB) on Apple Silicon; Linux and Windows ran on Boat Ubuntu 24.04 `large` VMs (8 vCPU, 15 GB; Windows 11 under QEMU/KVM).

## Per-family breakdown (passed/5)

Multi-app families: `cdb-g02` (Mail + Chat + Calendar + Calc), `cdb-g03` (Mail + Calc + GnuCash), `cdb-g04` (Cases + Manual + Chrome). The others are BenchLab families; `mb-09` is a list drag reorder.

### macOS

| Family | Mode | Computah `633a12b` | Computah `fe5b959` | Computah `c69d56c` | Aside `1.26` | Cua `0.47.10` |
|---|---|---:|---:|---:|---:|---:|
| `cdb-g02` | FG | 3/5 | 4/5 | 4/5 (1 infra) | 5/5 | 3/5 |
| `cdb-g02` | BG | 5/5 | 4/5 | 3/5 | 5/5 | 2/5 |
| `cdb-g03` | FG | 4/5 | 0/5 | 1/5 | 5/5 | 0/5 |
| `cdb-g03` | BG | 1/5 (1 infra) | 0/5 | 2/5 | 4/5 | 0/5 |
| `cdb-g04` | FG | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 |
| `cdb-g04` | BG | 5/5 | 2/5 | 3/5 | 3/5 | 4/5 |
| `mb-09` | FG | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 |
| `mb-09` | BG | 5/5 | 5/5 | 5/5 | 5/5 | 0/5 |
| `mb-10` | FG | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 |
| `mb-11` | FG | 5/5 | 5/5 | 5/5 | 5/5 | 5/5 |
| `ir-01` | FG/BG | 5/5 · 4/5 | 5/5 · 5/5 | 5/5 · 3/5 | 5/5 · 5/5 | 5/5 · 4/5 |
| `ir-02` | FG/BG | 5/5 · 3/5 | 5/5 · 5/5 | 5/5 · 5/5 | 5/5 · 5/5 | 5/5 · 3/5 |
| `ir-03` | FG/BG | 5/5 · 5/5 | 5/5 · 5/5 | 5/5 · 3/5 | 5/5 · 5/5 | 5/5 · 5/5 |
| `ir-04` | FG/BG | 5/5 · 5/5 | 4/5 · 5/5 | 5/5 · 5/5 | 5/5 · 5/5 | 5/5 · 5/5 |

### Windows & Linux

| Family | Mode | Win `fe5b959` | Win `5f957ba` | Win Cua `0.38.0` | Linux `fe5b959` | Linux `5f957ba` | Linux Cua `0.38.0` |
|---|---|---:|---:|---:|---:|---:|---:|
| `cdb-g02` | FG | 5/5 | 4/5 (1 infra) | 0/5 | 0/5 | 4/5 | 3/5 |
| `cdb-g02` | BG | 0/5 | 0/5 | 0/5 | 0/5 | 0/5 | 0/5 |
| `cdb-g03` | FG | 0/5 (1 infra) | 3/5 | 0/5 | 0/5 | 0/5 (1 infra) | 0/5 |
| `cdb-g03` | BG | 0/5 | 0/5 (1 infra) | 0/5 | 0/5 | 0/5 | 0/5 |
| `cdb-g04` | FG | 5/5 | 5/5 | 2/5 | 2/5 | 5/5 | 4/5 |
| `cdb-g04` | BG | 0/5 | 0/5 (1 infra) | 0/5 | 0/5 | 0/5 | 0/5 |
| `mb-09` | FG/BG | 5/5 · 0/5 | 5/5 · 0/5 | 5/5 · 5/5 | 5/5 · 0/5 | 5/5 · 0/5 | 5/5 · 0/5 |
| `mb-10` / `mb-11` | FG | 4/5 · 5/5 | 3/5 · 5/5 | 5/5 · 5/5 | 5/5 · 5/5 | 5/5 · 5/5 | 5/5 · 5/5 |
| `ir-01` | FG/BG | 5/5 · 5/5 | 5/5 · 5/5 | 5/5 · 0/5 | 5/5 · 4/5 | 5/5 · 4/5 | 5/5 · 0/5 |
| `ir-02` | FG/BG | 5/5 · 5/5 | 5/5 · 5/5 | 5/5 · 5/5 | 5/5 · 5/5 | 5/5 · 5/5 | 5/5 · 5/5 |
| `ir-03` | FG/BG | 4/5 (1 infra) · 4/5 | 5/5 · 5/5 | 5/5 · 0/5 | 5/5 · 5/5 | 5/5 · 4/5 | 5/5 · 0/5 |
| `ir-04` | FG/BG | 5/5 · 5/5 | 2/5 (1 interrupted, 2 unrun) · 5/5 | 3/5 · 1/5 | 5/5 · 4/5 | 5/5 · 4/5 | 5/5 · 0/5 |

## Changes between macOS runs

`633a12b` scored 80 / 90 against 74 / 90 for `fe5b959`. Between the two commits are the `v0.1.3` and `v0.1.4` fixes, a macOS guard against windows jumping in Z-order after a scope change or `open -g`, and the app guidance layer; no run isolates any one of them. `c69d56c` (the guidance draft on `297ee29`, without the Z-order guard) scored 74 / 90.

## Failure modes

- **macOS `633a12b`:** 9 graded misses and 1 infra error: `cdb-g02` FG (2), `cdb-g03` FG (1), `cdb-g03` BG (3, plus the infra error), and 3 BenchLab BG slots (`ir-01` once, `ir-02` twice) that failed the user-undisturbed check.
- **GnuCash (`cdb-g03`) without guidance:** 0 / 10 in every macOS and Linux run; on Windows FG it is 3 / 5 at `5f957ba` and 0 / 5 at `fe5b959`.
- **Windows and Linux background:** the multi-app families (`cdb-g02`/`g03`/`g04` BG) are 0 / 15 and `mb-09` BG is 0 / 5 in every run. In background mode the Windows driver refuses drags across child windows, Chromium drags and coordinate clicks, and typing without a target element; on a shared Xvfb display, Linux pointer and keyboard input need `foreground()`.

## Reproducing

[bench/README.md](../bench/README.md) describes `bench/run/run.py`, which runs named trials of the pinned bench with computah as the driver.
