# Regression Benchmark Suite

Measures real-OS latency, reliability, and background-isolation invariants across both the native Rust driver (`lumen-computer`) and the full MCP QuickJS `repl` stack.

## Suites

- **`bench/primitives.mjs`**: Measures p50/p95 latency (`n=10`, after 2 warmups) for native and MCP primitives (`displays`, `apps`, `windows`, `observe`, `screenshot`, `click_bg`). Asserts **zero focus steals** and **zero pointer movement** on every background iteration via an independent OS witness.
- **`bench/workflows.mjs`**: Runs end-to-end everyday workflows over MCP `repl` with **independent ground-truth verification** (never trusting the driver's own action receipt alone):
  1. `calculator_bg_arithmetic`: open Calculator by display name, compute `137 * 29 + 42`, independently verify `4,015`, clear back to `0`.
  2. `textedit_bg_surgical_replace`: open TextEdit by display name, type multiline Unicode + emoji, surgically replace only the second occurrence via `selectText` + `type`, independently verify readback, close cleanly.
  3. `safety_floor_refusals`: verify System Settings and Keychain Access are refused without launching.
- **`bench/compare.mjs`**: Compares two saved JSON runs and exits non-zero if any median regresses by **>1.20×** (above a 2 ms noise floor), any workflow flips from PASS to FAIL, or any focus-steal / cursor-move invariant fails.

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
