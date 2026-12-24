//! Foreground Quartz batches. Releases must never refocus a window or re-enter AX.
#![allow(unsafe_code, reason = "CoreGraphics input events")]
use super::{
    ffi::*,
    input::{MouseTarget, build_mouse_event, mouse_button_codes, next_mouse_event_number},
    keyboard, verify,
};
use crate::input_batch::{self, Event, Release};
use crate::{
    ActionContext, ActionEffect, DeliveryMode, InputEvent, MouseButton, RefusalCode,
    ScrollDirection,
};

fn invalid() -> ActionEffect {
    ActionEffect::refused(RefusalCode::InvalidAction, "unsupported Quartz input event")
}

fn gesture(op: InputEvent, p: (f64, f64), phase: i64) -> Result<CfRef, ActionEffect> {
    // Quartz gesture fields (also used by WebKit's CoreGraphicsTestSPI).
    let (kind, field, value) = match op {
        InputEvent::Magnify { amount } => (8, 113, amount),
        InputEvent::Rotate { degrees } => (5, 114, degrees),
        InputEvent::SmartZoom => (22, 0, 0.),
        InputEvent::Swipe { direction } => (
            16,
            115,
            match direction {
                ScrollDirection::Up => 1.,
                ScrollDirection::Down => 2.,
                ScrollDirection::Left => 4.,
                ScrollDirection::Right => 8.,
            },
        ),
        _ => return Err(invalid()),
    };
    // SAFETY: CGEventCreate returns an owned reference. All setters operate on it before posting.
    unsafe {
        let e = CfRef::from_owned(CGEventCreate(std::ptr::null_mut()).cast_const())
            .ok_or_else(invalid)?;
        let raw = e.as_mut_ptr();
        CGEventSetType(raw, 29);
        CGEventSetLocation(raw, CGPoint { x: p.0, y: p.1 });
        CGEventSetFlags(raw, 256);
        CGEventSetIntegerValueField(
            raw,
            K_CG_EVENT_SOURCE_USER_DATA,
            COMPUTAH_SYNTHETIC_EVENT_MAGIC,
        );
        CGEventSetIntegerValueField(
            raw,
            K_CG_EVENT_SOURCE_UNIX_PROCESS_ID,
            i64::from(std::process::id()),
        );
        CGEventSetIntegerValueField(raw, 110, kind);
        CGEventSetIntegerValueField(raw, 132, phase);
        if field == 115 {
            CGEventSetIntegerValueField(raw, field, value as i64);
        } else if field != 0 {
            CGEventSetDoubleValueField(raw, field, if phase == 2 { value } else { 0. });
        }
        Ok(e)
    }
}

pub(super) fn execute(ctx: &ActionContext<'_>, events: &[InputEvent]) -> ActionEffect {
    let pid = ctx.lease.app.pid;
    let window_id = ctx.snapshot.window_id;
    let win_bounds = ctx.snapshot.window_bounds;
    let mode = DeliveryMode::Foreground;
    let target = MouseTarget {
        pid,
        window_id,
        win_bounds,
        mode,
    };
    let mut keys = vec![];
    let mut held = None;
    let mut number = None;
    let mut last = None;
    input_batch::run(ctx, events, |guard, ev| {
        let flags = keyboard::modifiers_to_cg_flags(&keys);
        let check = |p| {
            verify::check_mouse_target(pid, window_id, p, false)?;
            super::ax::check_live_point_target(pid, window_id, p, mode)
        };
        match ev {
            Event::Key(key, down) => {
                let code = match key.as_str() {
                    "shift" => 56,
                    "ctrl" => 59,
                    "alt" => 58,
                    "cmd" => 55,
                    _ => keyboard::macos_virtual_keycode(&key).ok_or_else(invalid)?,
                };
                if down {
                    if super::cf_helpers::query_session_security() != (false, false) {
                        return Err(ActionEffect::refused(RefusalCode::SecureInput, "session locked or secure input active"));
                    }
                    verify::recheck_keyboard_recipient(pid, window_id, false, None)?;
                    keys.push(key);
                } else {
                    keys.retain(|k| k != &key);
                }
                let (press, release) = keyboard::build_keyboard_event_pair(
                    code,
                    keyboard::modifiers_to_cg_flags(&keys),
                    None,
                )?;
                guard.change(Release::Key(code), down, || {
                    target.post_raw(if down { &press } else { &release })
                })
            }
            Event::Move(p) => {
                verify::check_mouse_target(pid, window_id, p, false)?;
                let (kind, b) = match held {
                    None => (K_CG_EVENT_MOUSE_MOVED, 0),
                    Some(MouseButton::Left) => (K_CG_EVENT_LEFT_MOUSE_DRAGGED, 0),
                    Some(MouseButton::Right) => (7, 1),
                    Some(MouseButton::Middle) => (27, 2),
                };
                let delta = last
                    .replace(p)
                    .map(|(x, y)| ((p.0 - x).round() as i64, (p.1 - y).round() as i64));
                let e = build_mouse_event(
                    window_id,
                    win_bounds,
                    kind,
                    b,
                    p,
                    i64::from(held.is_some()),
                    flags | 0x100, // kCGEventFlagMaskNonCoalesced
                    number,
                    delta,
                    mode,
                )?;
                guard.check()?;
                target.post_raw(&e)
            }
            Event::Button(button, down, p) => {
                if down {
                    check(p)?;
                    number = Some(next_mouse_event_number());
                }
                // Let AppKit consume the final drag before another stroke moves the cursor.
                if !down {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                let (press, release, b) = mouse_button_codes(button);
                let e = build_mouse_event(
                    window_id,
                    win_bounds,
                    if down { press } else { release },
                    b,
                    p,
                    1,
                    flags,
                    number,
                    None,
                    mode,
                )?;
                guard.change(Release::Button(button), down, || target.post_raw(&e))?;
                held = down.then_some(button);
                if !down {
                    number = None;
                }
                Ok(())
            }
            Event::Gesture(op, p) => {
                check(p)?;
                if matches!(op, InputEvent::Magnify { .. } | InputEvent::Rotate { .. }) {
                    let begin = gesture(op.clone(), p, 1)?;
                    let change = gesture(op.clone(), p, 2)?;
                    let end = gesture(op, p, 4)?;
                    guard.check()?;
                    target.post_raw(&begin)?;
                    let sent = guard.check().and_then(|()| target.post_raw(&change));
                    target.post_raw(&end)?;
                    sent
                } else {
                    let event = gesture(op, p, 0)?;
                    guard.check()?;
                    target.post_raw(&event)
                }
            }
        }
    })
    .unwrap_or_else(|e| e)
}

pub(crate) fn emergency_release(r: Release) {
    // SAFETY: Only up events are created. The cursor snapshot and up event are owned until posted.
    unsafe {
        let event = match r {
            Release::Key(code) => CGEventCreateKeyboardEvent(std::ptr::null_mut(), code, 0),
            Release::Button(button) => {
                let Some(cursor) =
                    CfRef::from_owned(CGEventCreate(std::ptr::null_mut()).cast_const())
                else {
                    return;
                };
                let (_, up, b) = mouse_button_codes(button);
                CGEventCreateMouseEvent(
                    std::ptr::null_mut(),
                    up,
                    CGEventGetLocation(cursor.as_mut_ptr()),
                    b,
                )
            }
        };
        if let Some(e) = CfRef::from_owned(event.cast_const()) {
            CGEventSetFlags(event, 0);
            CGEventSetIntegerValueField(
                event,
                K_CG_EVENT_SOURCE_USER_DATA,
                COMPUTAH_SYNTHETIC_EVENT_MAGIC,
            );
            // The foreground HID tap may itself be suspended. Post cleanup ups at the session stage.
            CGEventPost(1, e.as_mut_ptr());
        }
    }
}
