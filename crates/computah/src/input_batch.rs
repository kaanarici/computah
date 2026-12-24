//! An input batch owns all its downs. Compile the entire trace before posting anything.
use crate::lease::LeaseViolation;
use crate::policy::{normalize_key_chord, refused_key_chord_in_mode};
use crate::{
    ActionContext, ActionEffect, DeliveryMode, LeaseManager, MouseButton, RefusalCode,
    SnapshotRecord,
};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

type Point = (f64, f64);
const LIMIT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Control {
    x: f64,
    y: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", deny_unknown_fields)]
pub enum InputEvent {
    MouseMove {
        x: f64,
        y: f64,
        #[serde(default)]
        ms: u32,
        #[serde(default)]
        control: Option<Control>,
    },
    MouseMoveBy {
        dx: f64,
        dy: f64,
        #[serde(default)]
        ms: u32,
    },
    MouseDown {
        #[serde(default)]
        button: MouseButton,
    },
    MouseUp {
        #[serde(default)]
        button: MouseButton,
    },
    KeyDown {
        key: String,
    },
    KeyUp {
        key: String,
    },
    Wait {
        ms: u32,
    },
    Magnify {
        amount: f64,
    },
    Rotate {
        degrees: f64,
    },
    SmartZoom,
    Swipe {
        direction: crate::ScrollDirection,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Event {
    Move(Point),
    Button(MouseButton, bool, Point),
    Key(String, bool),
    #[cfg(target_os = "macos")]
    Gesture(InputEvent, Point),
}

fn invalid(reason: impl Into<String>) -> LeaseViolation {
    LeaseViolation::new(RefusalCode::InvalidAction, reason)
}

pub(crate) fn compile(
    events: &[InputEvent],
    mut map: impl FnMut(Point) -> Result<Point, LeaseViolation>,
) -> Result<Vec<(u32, Event)>, LeaseViolation> {
    if !(1..=512).contains(&events.len()) {
        return Err(invalid("input requires 1–512 events"));
    }
    let mut frames = Vec::new();
    let mut at = 0u32;
    let mut pos: Option<Point> = None;
    let mut button = None;
    let mut keys: Vec<String> = Vec::new();
    let missing = || invalid("start pointer input with an absolute mouseMove");
    let modifier = |s: &str| matches!(s, "shift" | "ctrl" | "alt" | "cmd");
    for ev in events {
        use InputEvent::*;
        let ms = length(ev);
        if ms > 4000 - at {
            return Err(invalid("input duration exceeds 4000 ms"));
        }
        match ev {
            MouseMove { .. } | MouseMoveBy { .. } => {
                let (end, control) = if let MouseMove { x, y, control, .. } = ev {
                    ((*x, *y), *control)
                } else if let MouseMoveBy { dx, dy, .. } = ev {
                    let (x, y) = pos.ok_or_else(missing)?;
                    ((x + dx, y + dy), None)
                } else {
                    unreachable!()
                };
                if pos.is_none() && (ms > 0 || control.is_some()) {
                    return Err(missing());
                }
                let (x, y) = pos.unwrap_or(end);
                if let Some(c) = control {
                    map((c.x, c.y))?;
                }
                let count = ms.div_ceil(12).max(if control.is_some() { 16 } else { 1 });
                for i in 1..=count {
                    let t = f64::from(i) / f64::from(count);
                    let lerp = |a, b| a + (b - a) * t;
                    let axis = |a, b, c| lerp(lerp(a, c), lerp(c, b));
                    let point = match control {
                        Some(c) => (axis(x, end.0, c.x), axis(y, end.1, c.y)),
                        None => (lerp(x, end.0), lerp(y, end.1)),
                    };
                    frames.push((at + ms * i / count, Event::Move(map(point)?)));
                }
                pos = Some(end);
            }
            MouseDown { button: b } | MouseUp { button: b } => {
                let down = matches!(ev, MouseDown { .. });
                if button != (!down).then_some(*b) {
                    return Err(invalid("duplicate mouseDown or unmatched mouseUp"));
                }
                button = down.then_some(*b);
                frames.push((at, Event::Button(*b, down, map(pos.ok_or_else(missing)?)?)));
            }
            KeyDown { key } | KeyUp { key } => {
                let down = matches!(ev, KeyDown { .. });
                let k = key.to_ascii_lowercase();
                if !(modifier(&k)
                    || ((k.len() == 1 && k.as_bytes()[0].is_ascii_alphanumeric())
                        || matches!(k.as_str(), "space" | "left" | "right" | "up" | "down"))
                        && normalize_key_chord(&k).as_deref() == Ok(k.as_str()))
                {
                    return Err(invalid(
                        "use a single letter, digit, arrow, space, shift, ctrl, alt or cmd",
                    ));
                }
                if down {
                    if keys.contains(&k)
                        || keys.len() >= 8
                        || modifier(&k) && keys.iter().any(|v| !modifier(v))
                    {
                        return Err(invalid(
                            "press modifiers first and hold at most eight distinct keys",
                        ));
                    }
                    if !modifier(&k) {
                        let chord = keys
                            .iter()
                            .filter(|s| modifier(s))
                            .chain([&k])
                            .cloned()
                            .collect::<Vec<_>>()
                            .join("+");
                        #[cfg(target_os = "windows")]
                        if let Some(reason) = crate::platform::windows::refused_windows_chord(
                            &chord,
                            DeliveryMode::Foreground,
                        ) {
                            return Err(LeaseViolation::new(RefusalCode::BlockedKeyChord, reason));
                        }
                        if let Some(reason) =
                            refused_key_chord_in_mode(&chord, DeliveryMode::Foreground)
                        {
                            return Err(LeaseViolation::new(RefusalCode::BlockedKeyChord, reason));
                        }
                    }
                    keys.push(k.clone());
                } else {
                    let index = keys
                        .iter()
                        .position(|s| s == &k)
                        .ok_or_else(|| invalid("unmatched keyUp"))?;
                    keys.remove(index);
                }
                frames.push((at, Event::Key(k, down)));
            }
            Wait { .. } => {}
            Magnify { .. } | Rotate { .. } | SmartZoom | Swipe { .. } => {
                #[cfg(not(target_os = "macos"))]
                return Err(invalid("trackpad gestures require macOS"));
                #[cfg(target_os = "macos")]
                {
                    if button.is_some()
                        || !keys.is_empty()
                        || matches!(ev,Magnify{amount} if !(-1.0..=10.0).contains(amount))
                        || matches!(ev,Rotate{degrees} if !(-360.0..=360.0).contains(degrees))
                    {
                        return Err(invalid(
                            "release holds before gestures and check gesture range",
                        ));
                    }
                    frames.push((
                        at,
                        Event::Gesture(ev.clone(), map(pos.ok_or_else(missing)?)?),
                    ));
                }
            }
        }
        at += ms;
        if frames.len() > 2048 {
            return Err(invalid("too many interpolated points"));
        }
    }
    if frames.is_empty() {
        return Err(invalid("empty input"));
    }
    if let Some(b) = button {
        frames.push((at, Event::Button(b, false, map(pos.ok_or_else(missing)?)?)));
    }
    for k in keys.into_iter().rev() {
        frames.push((at, Event::Key(k, false)));
    }
    Ok(frames)
}

pub(crate) fn plan(
    snapshot: &SnapshotRecord,
    events: &[InputEvent],
) -> Result<Vec<(u32, Event)>, LeaseViolation> {
    compile(events, |(x, y)| {
        LeaseManager::map_screenshot_point(snapshot, x, y)
    })
}

// The independent process only knows how to post ups. Acknowledge each change
// before a down or after an up. EOF (including SIGKILL) and timeout both drain it.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) enum Release {
    Key(u16),
    Button(MouseButton),
}

pub(crate) struct Guard<'a> {
    child: Child,
    held: Vec<Release>,
    fence: &'a crate::RevocationFence,
    deadline: Instant,
}

fn length(event: &InputEvent) -> u32 {
    use InputEvent::{MouseMove, MouseMoveBy, Wait};
    match event {
        MouseMove { ms, .. } | MouseMoveBy { ms, .. } | Wait { ms } => *ms,
        _ => 0,
    }
}

fn failed() -> ActionEffect {
    ActionEffect::refused(
        RefusalCode::InvalidAction,
        "input deadline or release guard failure; check the app before retrying",
    )
}

impl Guard<'_> {
    pub fn check(&self) -> Result<(), ActionEffect> {
        self.fence.check()?;
        if Instant::now() >= self.deadline {
            return Err(failed());
        }
        Ok(())
    }
    pub fn change(
        &mut self,
        r: Release,
        down: bool,
        post: impl FnOnce() -> Result<(), ActionEffect>,
    ) -> Result<(), ActionEffect> {
        if down {
            self.held.push(r);
            self.sync()?;
            self.check()?;
            post()
        } else {
            post()?;
            self.held.retain(|k| *k != r);
            self.sync()
        }
    }
    fn sync(&mut self) -> Result<(), ActionEffect> {
        let pipe = self.child.stdin.as_mut().ok_or_else(failed)?;
        serde_json::to_writer(&mut *pipe, &self.held).map_err(|_| failed())?;
        pipe.write_all(b"\n").map_err(|_| failed())?;
        self.child
            .stdout
            .as_mut()
            .ok_or_else(failed)?
            .read_exact(&mut [0])
            .map_err(|_| failed())
    }
}
impl Drop for Guard<'_> {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        drop(self.child.wait());
    }
}

pub(crate) fn run(
    ctx: &ActionContext<'_>,
    events: &[InputEvent],
    mut dispatch: impl FnMut(&mut Guard<'_>, Event) -> Result<(), ActionEffect>,
) -> Result<ActionEffect, ActionEffect> {
    if ctx.delivery_mode != DeliveryMode::Foreground || ctx.fence.foreground_id().is_none() {
        return Err(failed());
    }
    static ACTIVE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _exclusive = ACTIVE.try_lock().map_err(|_| failed())?;
    let frames = plan(ctx.snapshot, events).map_err(|v| ActionEffect::refused(v.code, v.reason))?;
    let deadline = Instant::now() + LIMIT - Duration::from_millis(100);
    let child = Command::new(std::env::current_exe().map_err(|_| failed())?)
        .arg("--release-on-exit")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| failed())?;
    let mut guard = Guard {
        child,
        held: vec![],
        fence: ctx.fence,
        deadline,
    };
    guard.sync()?;
    let start = Instant::now();
    // A wait after the last event counts too: a tooltip needs the pointer to rest.
    let end = (events.iter().map(length).sum(), None);
    for (ms, event) in frames.into_iter().map(|(ms, event)| (ms, Some(event))).chain([end]) {
        let due = start + Duration::from_millis(ms.into());
        loop {
            guard.check()?;
            let remaining = due.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            std::thread::sleep(remaining.min(Duration::from_millis(5)));
        }
        if let Some(event) = event {
            dispatch(&mut guard, event)?;
        }
    }
    Ok(ActionEffect::unverifiable(
        "input batch posted and released; check the application",
    ))
}

pub fn release_on_exit() {
    use std::io::BufRead;
    let (tx, rx) = std::sync::mpsc::sync_channel(0);
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            let Ok(held) = serde_json::from_str::<Vec<Release>>(&line) else {
                break;
            };
            if held.len() > 9 || tx.send(held).is_err() {
                break;
            }
        }
    });
    let deadline = Instant::now() + LIMIT;
    let mut held = vec![];
    while let Ok(update) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        held = update;
        if std::io::stdout()
            .write_all(b"\n")
            .and_then(|_| std::io::stdout().flush())
            .is_err()
        {
            break;
        }
    }
    for r in held.into_iter().rev() {
        #[cfg(target_os = "macos")]
        crate::platform::macos::emergency_release(r);
        #[cfg(target_os = "windows")]
        crate::platform::windows::emergency_release(r);
        #[cfg(target_os = "linux")]
        crate::platform::linux::emergency_release(r);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use InputEvent::*;
    use MouseButton::*;

    fn start() -> InputEvent {
        MouseMove {
            x: 10.,
            y: 20.,
            control: None,
            ms: 0,
        }
    }
    fn press(key: &str) -> InputEvent {
        KeyDown { key: key.into() }
    }

    #[test]
    fn trace_samples_curve_and_closes_unpaired_holds() -> Result<(), String> {
        let trace = compile(
            &[
                press("Shift"),
                press("space"),
                start(),
                MouseDown { button: Right },
                MouseMove {
                    x: 30.,
                    y: 20.,
                    control: Some(Control { x: 20., y: 0. }),
                    ms: 192,
                },
                MouseMoveBy {
                    dx: -5.,
                    dy: 10.,
                    ms: 12,
                },
                Wait { ms: 200 },
            ],
            |(x, y)| Ok((x / 2. - 100., y / 2.)),
        )
        .map_err(|e| e.reason)?;
        assert!(trace.contains(&(96, Event::Move((-90., 5.)))));
        assert!(trace.ends_with(&[
            (204, Event::Move((-87.5, 15.))),
            (404, Event::Button(Right, false, (-87.5, 15.))),
            (404, Event::Key("space".into(), false)),
            (404, Event::Key("shift".into(), false))
        ]));
        Ok(())
    }

    #[test]
    fn refuses_unbounded_or_ambiguous_input_before_dispatch() {
        for trace in [
            vec![press("space"), Wait { ms: 4000 }, Wait { ms: 1 }],
            vec![press("a"), Wait { ms: u32::MAX }],
            vec![press("a"), press("A")],
            vec![press("q"), press("cmd")],
            vec![press("ctrl+q")],
            vec![
                start(),
                MouseDown { button: Left },
                MouseUp { button: Middle },
            ],
            vec![MouseMoveBy {
                dx: 20.,
                dy: 10.,
                ms: 0,
            }],
            vec![start(); 513],
        ] {
            assert!(compile(&trace, Ok).is_err(), "{trace:?}");
        }
        assert!(
            matches!(compile(&[press("cmd"),press("space")],Ok),Err(e) if e.code==RefusalCode::BlockedKeyChord)
        );
    }

    #[test]
    fn relative_motion_cannot_escape_snapshot() {
        let trace = [
            start(),
            MouseDown { button: Left },
            MouseMoveBy {
                dx: -20.,
                dy: 0.,
                ms: 200,
            },
        ];
        assert!(
            compile(&trace, |p| if p.0 < 0. {
                Err(invalid("outside"))
            } else {
                Ok(p)
            })
            .is_err()
        );
    }

    #[test]
    fn input_wire_rejects_ignored_fields() {
        assert!(serde_json::from_str::<InputEvent>(r#"{"op":"mouseDown","x":42,"y":12}"#).is_err());
        assert!(
            serde_json::from_str::<InputEvent>(r#"{"op":"keyDown","key":"a","ms":999999}"#)
                .is_err()
        );
    }
}
