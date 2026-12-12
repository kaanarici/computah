# Bug scenarios

A bug is one directory here: a `repl.js` that drives a small fixture app (`tests/fixtures/<os>/`) and
returns `{ pass, observed }`, plus a `scenario.json` with the class, OS, fixture mode, expected
behaviour, status and the last recorded run (build SHA, OS, observed, focus/cursor witness). CI runs
every scenario for its OS on real apps; no prose relay is needed.

```sh
tests/fixtures/macos/build.sh                      # once per fixture change (macOS)
scripts/linux-scenarios.sh run [ids...]            # Linux: the same, inside CI's Xvfb + D-Bus + AT-SPI2 session
node scenarios/repro.mjs new <id> --fixture <mode> --class "<bug class>" --expected "<what should happen>" --script repro.js
node scenarios/repro.mjs run [ids...] [--record]   # this OS; REPRO_VERBOSE=1 prints observed + witness
node scenarios/repro.mjs list
```

`new` runs the script once on this machine and records the result: a failing run lands as
`known-failing`, a passing one as `pass` (a regression test). `--os <platform> --status <s>` writes a
scenario for another OS without running it; that OS's CI job gives the first result.

## Contract CI enforces

| status | CI result | means |
|---|---|---|
| `pass` | pass | ok |
| `pass` | fail | regression, CI red |
| `known-failing` | fail | ok, the bug is still there |
| `known-failing` | pass | CI red: flip it to `pass` in the fixing PR |
| any | error | CI red: fixture, setup or runner broke |

The guard (`repro guard`, CI job `scenario-guard`, on every PR and push) also fails when a scenario vanishes, its
`repl.js` or oracle fields (`class`, `os`, `fixture`, `expected`, witness flags) change, a `pass`
becomes `known-failing`, or a `known-failing` id flips to `pass` without the PR title or body naming
the id, or in the same PR as a `tests/fixtures/` change. So a fix PR names the id, flips its status,
and CI must turn that scenario green with everything else still holding. On a push, the pushed commit
messages stand in for the PR text. The same guard keeps the safety tables append-only: removing an entry from
the blocked-app, chord, menu, sensitive-label, locker or screensaver tables (`crates/`), or a `locked` case from
the Linux lock truth table test, fails it. Each table is checked in its own file, and a listed table the guard can't
find or parse is a failure too (`scenarios/guard.test.mjs`). The base's guard runs, so a change cannot loosen its own judge.

Every run samples the frontmost app and pointer at 50 Hz (macOS, Windows, X11); a run that takes no
samples is an error, never a pass. On Windows a foreground event hook also records every foreground
change, so a flash shorter than a sample still fails a strict-witness run. `repro run --plant-steal` (CI, every OS) opens a foreign window
that takes the foreground mid-run in each strict-witness `pass` scenario and requires the witness to fail it.
On Linux, `"stackWitness": true` in `scenario.json` also follows every change of the window manager's stacking order
(`xprop -spy`), records each time the fixture's windows were stacked above the user's front window and for how long,
and fails a passing run in which they stayed above for more than 20 ms, or were still above at the end. <!-- not-a-measurement -->
`"activeWitness": true` follows `_NET_ACTIVE_WINDOW` the same way and fails a passing run in which any window other
than the user's front window became active, however briefly (the 50 Hz sampler can miss a flash of a few ms).

Flags: `--strict-witness` fails a passing run that stole focus or moved the pointer;
`--restores-front` requires the frontmost app to be the same before and after (and errors if the
scenario never took frontmost); `--user finder-no-windows` closes every Finder window and activates
Finder after the fixture is up; `--user a11y-off` turns the Linux desktop accessibility setting off before
the fixture launches, like a machine where computah never ran; `--user x11-no-locker` runs the fixture on an X
server that is not Xvfb, with no screen locker, like a plain Xorg desktop; `--user other-app-front` keeps another
Windows app's window in front for the whole run, like a user working in it; `--user elevated-app-front` makes that app
elevated and runs the fixture and computah unelevated, so the OS won't hand them the foreground; `--user focus-thief` runs
an X11 client that takes the keyboard focus straight back whenever it loses it; `--user xfwm4-user-types` runs xfwm4
with the user typing into their own window (XTest, about 8 keys a second) for the whole run (all CI only unless
`REPRO_DESKTOP=1`).
Otherwise Linux runs turn that setting on before each fixture launches, so no scenario depends on what ran before it. A script returns `{ setupError }` when a
precondition fails, which counts as an error rather than a bug result.
