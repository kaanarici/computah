# Bug scenarios

A bug is one directory here: a `repl.js` that drives a small fixture app (`tests/fixtures/<os>/`) and returns `{ pass, observed }`, and a `scenario.json` with the class, OS, fixture mode, expected behaviour, status, and the last recorded run (build SHA, observed, focus/cursor witness). CI runs every scenario for its OS.

```sh
tests/fixtures/macos/build.sh                      # once per fixture change (macOS)
scripts/linux-scenarios.sh run [ids...]            # Linux, inside CI's Xvfb + D-Bus + AT-SPI2 session
node scenarios/repro.mjs new <id> --fixture <mode> --class "<bug class>" --expected "<what should happen>" --script repro.js
node scenarios/repro.mjs run [ids...] [--record]   # this OS; REPRO_VERBOSE=1 prints observed + witness
node scenarios/repro.mjs list
```

`new` runs the script once and records the result: a failing run lands as `known-failing`, a passing one as `pass`. `--os <platform> --status <s>` writes a scenario for another OS without running it; that OS's CI job gives the first result.

## What CI enforces

| status | CI result | means |
|---|---|---|
| `pass` | pass | ok |
| `pass` | fail | regression, CI red |
| `known-failing` | fail | ok, the bug is still there |
| `known-failing` | pass | CI red: flip it to `pass` in the fixing PR |
| any | error | CI red: fixture, setup or runner broke |

The `scenario-guard` job (every PR and push) runs the base commit's guard, so a change cannot loosen the guard that judges it. It fails when a scenario disappears; when its `repl.js` or oracle fields (`class`, `os`, `fixture`, `expected`, witness flags) change; when a `pass` becomes `known-failing`; or when a `known-failing` id flips to `pass` without the PR title or body (on a push, the commit messages) naming it, or in the same PR as a `tests/fixtures/` change. It also keeps the safety tables in `crates/` (blocked apps, chords, menus, sensitive labels, lockers, screensavers) and the Linux lock truth table append-only, and fails if it cannot find or parse one (`scenarios/guard.test.mjs`).

## Witnesses

Every run samples the frontmost app and pointer at 50 Hz (macOS, Windows, X11); a run with no samples is an error. On Windows a foreground event hook also records every foreground change. `repro run --plant-steal` (CI, every OS) has a foreign window take the foreground mid-run in each strict-witness `pass` scenario and requires the witness to fail it. On Linux, `"stackWitness": true` follows the window stacking order (`xprop -spy`) and fails a passing run in which the fixture's windows stayed above the user's front window for more than 20 ms or at the end; `"activeWitness": true` fails one in which any other window became active. <!-- not-a-measurement -->

On macOS, `"endsInFront": true` fails a run that does not leave the user's app frontmost at the end, for an app that takes the front by itself and has to be moved back, and `"maxAwayMs"` one in which that took longer. `repro.mjs` defines the witness flags (`--strict-witness`, `--restores-front`) and the simulated user states for `--user <state>` (CI only unless `REPRO_DESKTOP=1`). Unless `--user a11y-off` is set, Linux runs turn the desktop accessibility setting on before each fixture launches. A script returns `{ setupError }` when a precondition fails, which counts as an error, not a bug result.
