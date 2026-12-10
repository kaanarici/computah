# Regression Benchmark Suite

Measures real-OS latency, reliability, and background-isolation invariants across both the native Rust driver (`computah`) and the full MCP QuickJS `repl` stack.

## Suites

- **`bench/primitives.mjs`**: Measures p50/p95 latency (default `n=10`, `--n 25` for README runs, after 2 warmups) for native and MCP primitives (`displays`, `apps`, `windows`, `observe`, `screenshot`, `click_bg`) and records host metadata (`chip`, OS version/release, load average, git SHA). On macOS, a separate Python/AppKit/CoreGraphics witness continuously samples frontmost app and cursor position at **50 Hz** throughout each step (catching transient focus flickers, not just before/after); fails on any focus steal (and on cursor movement when `--strict-cursor` is passed for unattended runs). Verify the witness itself with `node bench/lib.mjs --self-test`.
- **`bench/workflows.mjs`**: Runs end-to-end everyday workflows over MCP `repl` (supports `--repeat <k>`, default `1`) and verifies outcomes with a fresh post-action `readNodes()` pass (never trusting an action receipt alone):
  1. `calculator_bg_arithmetic`: open Calculator by display name, compute `137 * 29 + 42`, verify `4,015` on a fresh read, clear back to `0`.
  2. `textedit_bg_surgical_replace`: open TextEdit by display name, type multiline Unicode + emoji, surgically replace only the second occurrence via `selectText` + `type`, verify on a fresh read, close cleanly.
  3. `safety_floor_refusals`: verify Passwords and Keychain Access are refused without launching.
- **`bench/compare.mjs`**: Compares two saved JSON runs and exits non-zero if any baseline metric/workflow is missing from the candidate, any median regresses by **>1.20×** (above a 2 ms noise floor), any workflow flips from PASS to FAIL, or any recorded invariant fails.

## Usage

```bash
# Build native release binary + compiled MCP JS first
cargo build --release
(cd mcp && npm run build)

# Capture baseline
node bench/primitives.mjs --out bench/results/baseline-primitives.json
node bench/workflows.mjs  --out bench/results/baseline-workflows.json

# Compare candidate against baseline
node bench/primitives.mjs --out bench/results/candidate-primitives.json
node bench/compare.mjs bench/results/baseline-primitives.json bench/results/candidate-primitives.json
```

## External Benchmark Integration (`agentenv-cua-driver-bench`)

To run `computah` against Scale's CUA Driver Bench v2 (`earakely-scale/agentenv-cua-driver-bench`, tested at commit `f6bf217` with `agentenv-framework==0.9.1677`):

- Expose ONLY the `repl` MCP tool (disable built-in `computer_*` pixel tools) and scope each task's `allowed_apps` to the task's target app.
- Run the Gate 3 conformance probe first (`probe`), then the unmodified 90-trial schedule (`max_turns=45`, `timeout_seconds=360`) with no custom benchmark skills.
- When publishing results, report them transparently as **self-run** alongside the exact model ID, harness commit, OS/VM setup, foreground vs. background pass rates, zero-disturbance (`user_undisturbed`) rates, latency, and API token/dollar cost.
