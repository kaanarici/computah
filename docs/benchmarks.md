# CUA Driver Bench v2 Results (`claude-sonnet-5-5`)

This document records self-run [CUA Driver Bench v2](https://github.com/earakely-scale/agentenv-cua-driver-bench) evaluations of Computah across macOS, Windows, and Linux alongside published baselines from [`earakely-scale/CuaDriverBench-AgentEnv`](https://huggingface.co/datasets/earakely-scale/CuaDriverBench-AgentEnv).

## Summary (`claude-sonnet-5-5`)

| OS | Driver | Passed / 90 | FG / 50 | BG / 40 | Graded / Infra | User undisturbed (BG) | Wall time med / mean | Med turns | Cost total / med | Source |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---|
| macOS | **Computah** (`633a12b`, `v0.1.5` code, built-in app guidance) | **80 / 90** | 47 / 50 | 33 / 40 | 89 / 1 | 36 / 39 | 16.7 s / 49.8 s | 8.0 | $9.22 / $0.039 | Self-run ([receipt](../bench/receipts/cua-driver-bench/macos-633a12b-app-guidance.json)) |
| macOS | **Computah** (`fe5b959`, zero quirks) | **74 / 90** | 43 / 50 | 31 / 40 | 90 / 0 | 37 / 40 | 11.9 s / 47.9 s | 7.5 | $11.37 / $0.034 | Self-run ([receipt](../bench/receipts/cua-driver-bench/macos-fe5b959.json)) |
| macOS | **Computah** (`f5a7ac4`, zero quirks) | **73 / 90** | 44 / 50 | 29 / 40 | 90 / 0 | 36 / 40 | 14.5 s / 49.9 s | 8.0 | $11.30 / $0.036 | Self-run ([receipt](../bench/receipts/cua-driver-bench/macos-f5a7ac4.json)) |
| macOS | **Computah** (`c69d56c`, experimental general app guidance) | **74 / 90** | 45 / 50 | 29 / 40 | 89 / 1 | 34 / 40 | 15.4 s / 55.3 s | 8.0 | $10.35 / $0.034 | Self-run ([receipt](../bench/receipts/cua-driver-bench/macos-c69d56c-app-guidance.json)) |
| macOS | Aside (`1.26.1111.1046`) | 87 / 90 | 50 / 50 | 37 / 40 | 90 / 0 | 37 / 40 | 15.1 s / 43.8 s | 9.0 | $16.49 / $0.080 | [Published](https://huggingface.co/datasets/earakely-scale/CuaDriverBench-AgentEnv) |
| macOS | Cua Driver (`0.47.10`) | 66 / 90 | 43 / 50 | 23 / 40 | 90 / 0 | 36 / 40 | 21.3 s / 69.4 s | 14.0 | $42.70 / $0.190 | [Published](https://huggingface.co/datasets/earakely-scale/CuaDriverBench-AgentEnv) |
| Windows | **Computah** (`fe5b959`, zero quirks) | **62 / 90** | 43 / 50 | 19 / 40 | 88 / 2 | 24 / 40 | 19.0 s / 52.1 s | 9.0 | $10.38 / $0.041 | Self-run ([receipt](../bench/receipts/cua-driver-bench/windows-fe5b959.json)) |
| Windows | **Computah** (`5f957ba`, zero quirks, `v0.1.4` code) | **62 / 90** | 42 / 50 | 20 / 40 | 84 / 6 | 25 / 38 | 16.2 s / 42.2 s | 10.0 | n/a¹ / $0.042 | Self-run ([receipt](../bench/receipts/cua-driver-bench/windows-5f957ba.json)) |
| Windows | Cua Driver (`0.38.0`) | 46 / 90 | 35 / 50 | 11 / 40 | 90 / 0 | 11 / 40 | 22.9 s / 70.8 s | 12.0 | $59.16 / $0.345 | [Published](https://huggingface.co/datasets/earakely-scale/CuaDriverBench-AgentEnv) |
| Linux | **Computah** (`5f957ba`, zero quirks, `v0.1.4` code) | **61 / 90** | 44 / 50 | 17 / 40 | 89 / 1 | 36 / 40 | 12.2 s / 41.0 s | 9.0 | $7.66 / $0.034 | Self-run ([receipt](../bench/receipts/cua-driver-bench/linux-5f957ba.json)) |
| Linux | **Computah** (`fe5b959`, zero quirks) | **55 / 90** | 37 / 50 | 18 / 40 | 90 / 0 | 38 / 40 | 12.9 s / 34.2 s | 8.0 | $7.51 / $0.033 | Self-run ([receipt](../bench/receipts/cua-driver-bench/linux-fe5b959.json)) |
| Linux | **Computah** (`f5a7ac4`, zero quirks) | **54 / 90** | 39 / 50 | 15 / 40 | 89 / 1 | 35 / 40 | 14.1 s / 37.1 s | 9.0 | $8.68 / $0.035 | Self-run ([receipt](../bench/receipts/cua-driver-bench/linux-f5a7ac4.json)) |
| Linux | Cua Driver (`0.38.0`) | 47 / 90 | 42 / 50 | 5 / 40 | 90 / 0 | 17 / 40 | 31.4 s / 66.5 s | 19.0 | $50.17 / $0.305 | [Published](https://huggingface.co/datasets/earakely-scale/CuaDriverBench-AgentEnv) |

¹ Shard 1 of `windows-5f957ba` hit its 3.0 h VM cap at slot 28 / 30 (leaving 1 interrupted and 2 unrun `ir-04-foreground` slots and omitting per-trial cost summaries for shard 1); median cost is over the 58 trials with recorded API costs.

## Disclosures & methodology

- **Model:** All rows above use `claude-sonnet-5-5`. Opus 5.5 has not been run yet.
- **Schedule and limits:** Every Computah run executes the unmodified upstream 90-slot schedule (`evals/bench-v2-trials.txt`, `max_turns=45`, `timeout_seconds=360`) — 10 foreground families × 5 repeats (50 slots) and 8 background families × 5 repeats (40 slots). Linux and Windows runs were split into 2 and 3 non-overlapping shards of the same 90 slots, with all infra errors and unrun slots retained and counted against the 90-slot denominator.
- **Tooling and scoping:** Every Computah trial ran with `tools=driver` (`repl` only), scoped per trial to the benchmark's stock `allowed_apps`, with zero custom benchmark skills.
- **App quirks:** Earlier shipped Computah rows (`fe5b959`, `f5a7ac4`, `5f957ba`, and `v0.1.4`) use zero app-specific UI guidance. Starting in `v0.1.5` (`633a12b`), Computah includes a general built-in per-app UI guidance layer (disable with `--no-app-guidance` or `COMPUTAH_APP_GUIDANCE=0`). Both default (`80 / 90`) and zero-quirks (`74 / 90`) macOS runs are reported side by side alongside Aside's published macOS run (which also includes Aside's built-in per-app guidance table).
- **Commit vs release tag:** `633a12bbf430` is the exact `v0.1.5` runtime code immediately preceding the `v0.1.5` version bump; `5f957ba0a3a2` is the exact `v0.1.4` runtime code immediately preceding the `v0.1.4` version bump; `fe5b9592f12b` and `f5a7ac40ffcc` immediately preceded `v0.1.3`.
- **Host caveat:** Published Aside and Cua Driver runs come from November 2026 cloud hosts in `earakely-scale/CuaDriverBench-AgentEnv`. Computah macOS ran locally in a macOS 26 Lume VM on Apple Silicon; Computah Linux and Windows ran on Boat Ubuntu 24.04 `large` VMs (Windows 11 under QEMU/KVM).

## Per-family breakdown (passed / 5)

### macOS

| Family | Mode | Computah `633a12b` (`v0.1.5`) | Computah `fe5b959` (zero quirks) | Computah `c69d56c` (A/B) | Aside `1.26` | Cua `0.47.10` |
|---|---|---:|---:|---:|---:|---:|
| `cdb-g02` (Mail + Chat + Calendar + Calc) | FG | 3 / 5 | 4 / 5 | 4 / 5 (1 infra) | 5 / 5 | 3 / 5 |
| `cdb-g02` (Mail + Chat + Calendar + Calc) | BG | 5 / 5 | 4 / 5 | 3 / 5 | 5 / 5 | 2 / 5 |
| `cdb-g03` (Mail + Calc + GnuCash) | FG | 4 / 5 | 0 / 5 | 1 / 5 | 5 / 5 | 0 / 5 |
| `cdb-g03` (Mail + Calc + GnuCash) | BG | 1 / 5 (1 infra) | 0 / 5 | 2 / 5 | 4 / 5 | 0 / 5 |
| `cdb-g04` (Cases + Manual + Chrome) | FG | 5 / 5 | 5 / 5 | 5 / 5 | 5 / 5 | 5 / 5 |
| `cdb-g04` (Cases + Manual + Chrome) | BG | 5 / 5 | 2 / 5 | 3 / 5 | 3 / 5 | 4 / 5 |
| BenchLab `mb-09` (list drag reorder) | FG | 5 / 5 | 5 / 5 | 5 / 5 | 5 / 5 | 5 / 5 |
| BenchLab `mb-09` (list drag reorder) | BG | 5 / 5 | 5 / 5 | 5 / 5 | 5 / 5 | 0 / 5 |
| BenchLab `mb-10` | FG | 5 / 5 | 5 / 5 | 5 / 5 | 5 / 5 | 5 / 5 |
| BenchLab `mb-11` | FG | 5 / 5 | 5 / 5 | 5 / 5 | 5 / 5 | 5 / 5 |
| BenchLab `ir-01` | FG / BG | 5 / 5 · 4 / 5 | 5 / 5 · 5 / 5 | 5 / 5 · 3 / 5 | 5 / 5 · 5 / 5 | 5 / 5 · 4 / 5 |
| BenchLab `ir-02` | FG / BG | 5 / 5 · 3 / 5 | 5 / 5 · 5 / 5 | 5 / 5 · 5 / 5 | 5 / 5 · 5 / 5 | 5 / 5 · 3 / 5 |
| BenchLab `ir-03` | FG / BG | 5 / 5 · 5 / 5 | 5 / 5 · 5 / 5 | 5 / 5 · 3 / 5 | 5 / 5 · 5 / 5 | 5 / 5 · 5 / 5 |
| BenchLab `ir-04` | FG / BG | 5 / 5 · 5 / 5 | 4 / 5 · 5 / 5 | 5 / 5 · 5 / 5 | 5 / 5 · 5 / 5 | 5 / 5 · 5 / 5 |

### Windows & Linux

| Family | Mode | Win `fe5b959` | Win `5f957ba` | Win Cua `0.38.0` | Linux `fe5b959` | Linux `5f957ba` | Linux Cua `0.38.0` |
|---|---|---:|---:|---:|---:|---:|---:|
| `cdb-g02` (Mail + Chat + Calendar + Calc) | FG | 5 / 5 | 4 / 5 (1 infra) | 0 / 5 | 0 / 5 | 4 / 5 | 3 / 5 |
| `cdb-g02` (Mail + Chat + Calendar + Calc) | BG | 0 / 5 | 0 / 5 | 0 / 5 | 0 / 5 | 0 / 5 | 0 / 5 |
| `cdb-g03` (Mail + Calc + GnuCash) | FG | 0 / 5 (1 infra) | 3 / 5 | 0 / 5 | 0 / 5 | 0 / 5 (1 infra) | 0 / 5 |
| `cdb-g03` (Mail + Calc + GnuCash) | BG | 0 / 5 | 0 / 5 (1 infra) | 0 / 5 | 0 / 5 | 0 / 5 | 0 / 5 |
| `cdb-g04` (Cases + Manual + Chrome) | FG | 5 / 5 | 5 / 5 | 2 / 5 | 2 / 5 | 5 / 5 | 4 / 5 |
| `cdb-g04` (Cases + Manual + Chrome) | BG | 0 / 5 | 0 / 5 (1 infra) | 0 / 5 | 0 / 5 | 0 / 5 | 0 / 5 |
| BenchLab `mb-09` (list drag reorder) | FG / BG | 5 / 5 · 0 / 5 | 5 / 5 · 0 / 5 | 5 / 5 · 5 / 5 | 5 / 5 · 0 / 5 | 5 / 5 · 0 / 5 | 5 / 5 · 0 / 5 |
| BenchLab `mb-10` / `mb-11` | FG | 4 / 5 · 5 / 5 | 3 / 5 · 5 / 5 | 5 / 5 · 5 / 5 | 5 / 5 · 5 / 5 | 5 / 5 · 5 / 5 | 5 / 5 · 5 / 5 |
| BenchLab `ir-01` | FG / BG | 5 / 5 · 5 / 5 | 5 / 5 · 5 / 5 | 5 / 5 · 0 / 5 | 5 / 5 · 4 / 5 | 5 / 5 · 4 / 5 | 5 / 5 · 0 / 5 |
| BenchLab `ir-02` | FG / BG | 5 / 5 · 5 / 5 | 5 / 5 · 5 / 5 | 5 / 5 · 5 / 5 | 5 / 5 · 5 / 5 | 5 / 5 · 5 / 5 | 5 / 5 · 5 / 5 |
| BenchLab `ir-03` | FG / BG | 4 / 5 (1 infra) · 4 / 5 | 5 / 5 · 5 / 5 | 5 / 5 · 0 / 5 | 5 / 5 · 5 / 5 | 5 / 5 · 4 / 5 | 5 / 5 · 0 / 5 |
| BenchLab `ir-04` | FG / BG | 5 / 5 · 5 / 5 | 2 / 5 (3 unrun) · 5 / 5 | 3 / 5 · 1 / 5 | 5 / 5 · 4 / 5 | 5 / 5 · 4 / 5 | 5 / 5 · 0 / 5 |

## Current failure modes

- **GnuCash (`cdb-g03`):** Without app-specific UI guidance, GnuCash is 0 / 10 on macOS and Linux (`5f957ba` reached 3 / 5 on Windows FG). In `v0.1.5` (`633a12b`), general app guidance plus the macOS post-scope Z-order guard lifted macOS to **80 / 90** (`cdb-g03` FG 4 / 5, `cdb-g02` BG 5 / 5, `cdb-g04` BG 5 / 5, 83 / 89 graded task completion); remaining misses are `cdb-g03` BG (3 task misses, 1 infra) and 3 BenchLab BG focus-order slips.
- **Windows and Linux background real apps (`0 / 15`):** Windows background mode refuses system drags (`mb-09` BG), Chromium coordinate clicks, and untargeted LibreOffice Calc typing/shortcuts to avoid stealing foreground; Linux shared Xvfb similarly requires `foreground()` for Chromium pointer/keyboard actions.

## Exact pins & raw artifacts

Full trajectories, per-trial grader verdicts, metadata, and screen recordings are published at [`kaanaricioglu/computah-cua-driver-bench`](https://huggingface.co/datasets/kaanaricioglu/computah-cua-driver-bench).

| Run | OS | Commit | `computah` binary SHA-256 | Bench commit | `evals/bench-v2-trials.txt` SHA-256 | `agent-env` | VM |
|---|---|---|---|---|---|---|---|
| `macos-633a12b-app-guidance` | macOS | `633a12bbf430f415c776737debb8941111b92f3c` | `e6aed80704ba79d4…` | `f6bf21798c76` | `8834e0c4285580d3` | `0.9.1684` | Apple Silicon macOS 26 Lume VM (4 vCPU, 8 GB) |
| `macos-fe5b959` | macOS | `fe5b9592f12b5c8c3445a34002022ee59592f51b` | `9e2e6786064a59dd…` | `f6bf21798c76` | `8834e0c4285580d3` | `0.9.1684` | Apple Silicon macOS 26 Lume VM (4 vCPU, 8 GB) |
| `macos-f5a7ac4` | macOS | `f5a7ac40ffcc4cc10e5f4191385bb9fc7e2f5b55` | `1bbb6d121d5e8894…` | `f6bf21798c76` | `8834e0c4285580d3` | `0.9.1684` | Apple Silicon macOS 26 Lume VM (4 vCPU, 8 GB) |
| `macos-c69d56c-app-guidance` | macOS | `c69d56c56472b48dace9503490ed9aedb85cc930` | `1f5260f4efb758bf…` | `f6bf21798c76` | `8834e0c4285580d3` | `0.9.1684` | Apple Silicon macOS 26 Lume VM (4 vCPU, 8 GB) |
| `windows-fe5b959` | Windows | `fe5b9592f12b5c8c3445a34002022ee59592f51b` | `fb22319fc33aa0ab…` | `f6bf21798c76` | `8834e0c4285580d3` | `0.9.1684` | Boat Ubuntu 24.04 large (8 vCPU, 15 GB) + Win11 QEMU/KVM |
| `windows-5f957ba` | Windows | `5f957ba0a3a22f8aa61d87c16ceb4ced2ce22ca7` | `e2b88409acc35560…` | `f6bf21798c76` | `8834e0c4285580d3` | `0.9.1684` | Boat Ubuntu 24.04 large (8 vCPU, 15 GB) + Win11 QEMU/KVM |
| `linux-fe5b959` | Linux | `fe5b9592f12b5c8c3445a34002022ee59592f51b` | `20ede650c3e071b9…` | `f6bf21798c76` | `8834e0c4285580d3` | `0.9.1684` | Boat Ubuntu 24.04 large (8 vCPU, 15 GB, Xvfb + AT-SPI2) |
| `linux-f5a7ac4` | Linux | `f5a7ac40ffcc4cc10e5f4191385bb9fc7e2f5b55` | `375ecbec0156127c…` | `f6bf21798c76` | `8834e0c4285580d3` | `0.9.1684` | Boat Ubuntu 24.04 large (8 vCPU, 15 GB, Xvfb + AT-SPI2) |
| `linux-5f957ba` | Linux | `5f957ba0a3a22f8aa61d87c16ceb4ced2ce22ca7` | `b447a7291e701a84…` | `f6bf21798c76` | `8834e0c4285580d3` | `0.9.1684` | Boat Ubuntu 24.04 large (8 vCPU, 15 GB, Xvfb + AT-SPI2) |

## Reproducing

Run the upstream [CUA Driver Bench v2](https://github.com/earakely-scale/agentenv-cua-driver-bench) suite (`f6bf21798c76`) via `agent-env` (`0.9.1684`) with `computah` wired as the MCP driver (`tools=driver`), `model=claude-sonnet-5-5`, and the 90-slot schedule in `evals/bench-v2-trials.txt`:

```bash
git clone https://github.com/earakely-scale/agentenv-cua-driver-bench.git
cd agentenv-cua-driver-bench && git checkout f6bf21798c76
# Execute each slot in evals/bench-v2-trials.txt with max_turns=45, timeout_seconds=360,
# driver=computah, tools=driver, and the task's stock allowed_apps list.
```
