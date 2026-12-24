//! macOS pixel-unit scroll wheel and window-targeted drag with a guaranteed button release.

#![allow(unsafe_code, reason = "isolated macOS CoreGraphics scroll-wheel FFI")]

use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use crate::platform::planner::{WindowOverlayRecord, drag_duration_secs, smootherstep};
use crate::protocol::{DeliveryMode, ElementSummary, ScrollDirection};
use crate::receipt::{ActionEffect, ReadbackEvidence, RefusalCode};

use super::ax::{check_live_point_target, copy_ax_string, element_window_id};
use super::ax_actions::{classify_scroll_readback, read_scroll_metric};
use super::capture::query_above_window_records;
use super::cf_helpers::optional_spis;
use super::fence::check_fence;
use super::ffi::{
    CGEventCreateScrollWheelEvent2, CGEventSetFlags, CGEventSetIntegerValueField, CGEventSetLocation, CGPoint, CfRef,
    K_CG_EVENT_LEFT_MOUSE_DOWN, K_CG_EVENT_LEFT_MOUSE_DRAGGED, K_CG_EVENT_LEFT_MOUSE_UP, K_CG_EVENT_MOUSE_MOVED,
    COMPUTAH_SYNTHETIC_EVENT_MAGIC, K_CG_EVENT_SOURCE_UNIX_PROCESS_ID, K_CG_EVENT_SOURCE_USER_DATA,
    K_CG_MOUSE_BUTTON_LEFT, K_CG_SCROLL_EVENT_UNIT_PIXEL,
};
use super::focus::BackgroundFocusScope;
use super::paste::drag_pasteboard_change_count;
use super::input::{
    MouseTarget, PressedButton, background_scope, create_synthetic_event_source, next_mouse_event_number,
    stamp_background_routing,
};
use super::verify::ensure_foreground_mouse_target;

const DRAG_POST_PRESS_SETTLE: Duration = Duration::from_millis(40);
const DRAG_PRE_RELEASE_PAUSE: Duration = Duration::from_millis(45);
/// How long a busy app may take to turn the first drag event into a native session.
const DRAG_SESSION_START_MAX: Duration = Duration::from_millis(400);
const DRAG_POST_RELEASE_BG_SETTLE_MAX: Duration = Duration::from_millis(600);
const DRAG_READBACK_MAX: Duration = Duration::from_millis(300);
const DRAG_POST_RELEASE_BG_TICK: Duration = Duration::from_millis(10);
const DRAG_HYSTERESIS_BREAKOUT_PT: f64 = 6.0;
const DRAG_IMAGE_LAYER: i32 = 500;
const DRAG_SESSION_BUDGET: Duration = Duration::from_millis(700);
const DRAG_SESSION_TICK: Duration = Duration::from_millis(12);
const DRAG_SESSION_SETTLE: Duration = Duration::from_millis(250);

fn target_has_drag_image(target: &MouseTarget) -> bool {
    u32::try_from(target.window_id).ok().is_some_and(|wid| {
        query_above_window_records(wid).iter().any(|w| w.owner_pid == target.pid && w.layer == DRAG_IMAGE_LAYER)
    })
}

/// True when another app's layer-0 window above `target.window_id` covers `point`. Native
/// drag-and-drop resolves the drop by screen position, so such a window would receive the drop.
fn drop_point_covered_by_other_app(target: &MouseTarget, point: (f64, f64)) -> bool {
    u32::try_from(target.window_id).ok().is_some_and(|wid| {
        covers_point_from_other_app(&query_above_window_records(wid), target.pid, point)
    })
}

#[must_use]
fn covers_point_from_other_app(above: &[WindowOverlayRecord], target_pid: u32, point: (f64, f64)) -> bool {
    above.iter().any(|w| w.owner_pid != target_pid && w.layer == 0 && w.bounds.contains(point.0, point.1))
}

fn hold_native_drop(
    target: &MouseTarget,
    pressed: &mut PressedButton<'_>,
    destination: (f64, f64),
    event_number: i64,
    last_self_input: &Mutex<Option<Instant>>,
) -> Result<bool, ActionEffect> {
    // Each drag event lets AppKit's drag loop run, and the session drops on one of them. The drag image outlives
    // the session by a few frames, and a drag event the source gets after its session ended starts a second
    // session, dropping twice. So after each event, wait for the image to go before sending another.
    let deadline = Instant::now() + DRAG_SESSION_BUDGET;
    loop {
        move_drag(target, pressed, destination, event_number, last_self_input)?;
        let settle = (Instant::now() + DRAG_SESSION_SETTLE).min(deadline);
        while Instant::now() < settle {
            thread::sleep(DRAG_SESSION_TICK);
            if !target_has_drag_image(target) {
                return Ok(true);
            }
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
    }
}

const SCROLL_MAX_PX_PER_TICK: i32 = 240;
const SCROLL_MAX_TICKS: usize = 16;
const SCROLL_TICK_SETTLE: Duration = Duration::from_millis(8);

/// Pixel delta for one scroll request: `amount` steps of a tenth of the window extent along the
/// scroll axis (clamped to `16..=120 px` per step), so the distance tracks the visible viewport.
#[must_use]
pub(super) fn scroll_pixel_delta(direction: ScrollDirection, amount: f64, window_w: f64, window_h: f64) -> (i32, i32) {
    let vertical = matches!(direction, ScrollDirection::Up | ScrollDirection::Down);
    let extent = if vertical { window_h } else { window_w };
    let step = (extent / 10.0).clamp(16.0, 120.0);
    let px = (amount.clamp(0.1, 50.0) * step).round() as i32;
    match direction {
        ScrollDirection::Up => (px, 0),
        ScrollDirection::Down => (-px, 0),
        ScrollDirection::Left => (0, px),
        ScrollDirection::Right => (0, -px),
    }
}

/// Split a large pixel scroll delta into bounded ticks (`<= 240 px`, `<= 16` ticks) so toolkits
/// that clamp or drop huge single-event wheel deltas (LibreOffice VCL, GTK3, Qt) scroll reliably.
#[must_use]
pub(super) fn scroll_pixel_chunks(w1: i32, w2: i32) -> Vec<(i32, i32)> {
    let mag = w1.abs().max(w2.abs());
    if mag <= SCROLL_MAX_PX_PER_TICK {
        return vec![(w1, w2)];
    }
    let ticks = ((mag + SCROLL_MAX_PX_PER_TICK - 1) / SCROLL_MAX_PX_PER_TICK).clamp(1, SCROLL_MAX_TICKS as i32);
    let mut out = Vec::with_capacity(ticks as usize);
    let mut rem1 = w1;
    let mut rem2 = w2;
    for i in 0..ticks {
        let left = ticks - i;
        let step1 = rem1 / left;
        let step2 = rem2 / left;
        out.push((step1, step2));
        rem1 -= step1;
        rem2 -= step2;
    }
    out
}

fn build_scroll_event(pt: (f64, f64), w1: i32, w2: i32) -> Result<CfRef, ActionEffect> {
    // SAFETY: Allocates a pixel-unit scroll wheel CGEvent from an isolated synthetic source and
    // unconditionally stamps zero modifier flags so physical keys cannot turn scroll into zoom.
    unsafe {
        let src = create_synthetic_event_source()
            .ok_or_else(|| ActionEffect::refused(RefusalCode::PermissionDenied, "CGEventSourceCreate failed"))?;
        let ev = CfRef::from_owned(
            CGEventCreateScrollWheelEvent2(src.as_mut_ptr(), K_CG_SCROLL_EVENT_UNIT_PIXEL, 2, w1, w2, 0).cast_const(),
        )
        .ok_or_else(|| ActionEffect::refused(RefusalCode::InvalidAction, "CGEventCreateScrollWheelEvent2 failed"))?;
        CGEventSetFlags(ev.as_mut_ptr(), 0);
        CGEventSetIntegerValueField(ev.as_mut_ptr(), K_CG_EVENT_SOURCE_UNIX_PROCESS_ID, i64::from(std::process::id()));
        CGEventSetIntegerValueField(ev.as_mut_ptr(), K_CG_EVENT_SOURCE_USER_DATA, COMPUTAH_SYNTHETIC_EVENT_MAGIC);
        CGEventSetLocation(ev.as_mut_ptr(), CGPoint { x: pt.0, y: pt.1 });
        Ok(ev)
    }
}

pub(super) fn post_scroll_event(
    target: &MouseTarget,
    pt: (f64, f64),
    direction: ScrollDirection,
    amount: f64,
    last_self_input: &Mutex<Option<Instant>>,
    readback_target: Option<(&CfRef, &ElementSummary)>,
) -> ActionEffect {
    if target.mode == DeliveryMode::Background {
        if optional_spis().cg_event_set_window_location.is_none() {
            return ActionEffect::refused(
                RefusalCode::BackgroundUnavailable,
                "background scroll routing SPI unavailable; refusing silent focus steal",
            );
        }
    } else if let Err(eff) = ensure_foreground_mouse_target(target.pid, target.window_id, pt) {
        return eff;
    }
    let _scope = match background_scope(target.mode, target.pid, target.window_id, false) {
        Ok(scope) => scope,
        Err(eff) => return eff,
    };
    if let Err(eff) = check_live_point_target(target.pid, target.window_id, pt, target.mode) {
        return eff;
    }
    let before_scroll = readback_target.and_then(|(el, _)| read_scroll_metric(el.as_ptr(), direction));

    // Prime pointer to scroll point + 12 ms settle so background scroll views target the point accurately.
    if let Err(eff) = target.post(K_CG_EVENT_MOUSE_MOVED, K_CG_MOUSE_BUTTON_LEFT, pt, 0, 0, None, last_self_input) {
        return eff;
    }
    thread::sleep(Duration::from_millis(12));

    let (w1, w2) = scroll_pixel_delta(direction, amount, target.win_bounds.width, target.win_bounds.height);
    let chunks = scroll_pixel_chunks(w1, w2);
    for (idx, (cw1, cw2)) in chunks.iter().copied().enumerate() {
        let ev = match build_scroll_event(pt, cw1, cw2) {
            Ok(ev) => ev,
            Err(eff) => return eff,
        };
        if target.mode == DeliveryMode::Background {
            stamp_background_routing(&ev, target.window_id, target.win_bounds, pt);
        } else if let Err(eff) = ensure_foreground_mouse_target(target.pid, target.window_id, pt) {
            return eff;
        }
        if let Err(eff) = check_fence() {
            return eff;
        }
        if let Err(eff) = target.post_raw(&ev) {
            return eff;
        }
        if idx + 1 < chunks.len() {
            thread::sleep(SCROLL_TICK_SETTLE);
        }
    }
    if let Ok(mut guard) = last_self_input.lock() {
        *guard = Some(Instant::now());
    }
    if let Some((el, summary)) = readback_target {
        thread::sleep(Duration::from_millis(20));
        let after_scroll = read_scroll_metric(el.as_ptr(), direction);
        return classify_scroll_readback(summary.element_id, before_scroll, after_scroll);
    }
    ActionEffect::unverifiable("scroll wheel event delivered")
}

fn unconfirmed_drop(reason: &str) -> ActionEffect {
    ActionEffect::Unverifiable {
        reason: format!("Drop unconfirmed: {reason}. Check the destination before retrying"),
        delivery_uncertain: true,
    }
}

/// Background drag targets a destination directly. Foreground drag follows a smooth path.
/// A revoked fence stops the steps; only the button release is still sent.
pub(super) fn perform_drag(
    target: &MouseTarget,
    from: (f64, f64),
    to: (f64, f64),
    last_self_input: &Mutex<Option<Instant>>,
    elements: Option<(&CfRef, &CfRef, u32)>,
) -> ActionEffect {
    if target.mode == DeliveryMode::Background && optional_spis().cg_event_set_window_location.is_none() {
        return ActionEffect::refused(
            RefusalCode::BackgroundUnavailable,
            "background drag requires CGEventSetWindowLocation SPI",
        );
    }
    if let Err(eff) = check_live_point_target(target.pid, target.window_id, from, target.mode) {
        return eff;
    }
    if let Err(eff) = check_live_point_target(target.pid, target.window_id, to, target.mode) {
        return eff;
    }
    let watch_native_drag = target.mode == DeliveryMode::Background;
    let scope = if watch_native_drag {
        match BackgroundFocusScope::enter_drag(target.pid, target.window_id) {
            Ok(scope) => Some(scope),
            Err(eff) => return eff,
        }
    } else {
        None
    };
    let _z_guard = scope.as_ref().and_then(BackgroundFocusScope::start_popup_z_order_guard);
    // Only a fresh transfer into this destination can confirm a drop. A dismissed drag
    // image, a successful post, and unrelated destination changes also occur on rejection.
    let readback = elements.and_then(|(source, destination, id)| {
        let payload = copy_ax_string(source.as_ptr(), "AXValue")?;
        let before = copy_ax_string(destination.as_ptr(), "AXValue")?;
        (!payload.trim().is_empty() && !before.contains(&payload)).then_some((destination, id, payload))
    });
    if watch_native_drag && drop_point_covered_by_other_app(target, to) {
        return ActionEffect::refused(
            RefusalCode::CoveredTarget,
            "drop point is covered by another window; native drag-and-drop resolves drops on screen — use \
             foreground() or move the window",
        );
    }
    if target_has_drag_image(target) {
        return ActionEffect::refused(
            RefusalCode::BackgroundUnavailable,
            "the target already has an active native drag",
        );
    }
    let left = K_CG_MOUSE_BUTTON_LEFT;
    if let Err(eff) = target.post(K_CG_EVENT_MOUSE_MOVED, left, from, 0, 0, None, last_self_input) {
        return eff;
    }
    thread::sleep(Duration::from_millis(12));

    let drags_before = drag_pasteboard_change_count();
    let ev_num = next_mouse_event_number();
    if let Err(eff) = target.post(K_CG_EVENT_LEFT_MOUSE_DOWN, left, from, 1, 0, Some(ev_num), last_self_input) {
        return eff;
    }
    let mut pressed = PressedButton::new(target, K_CG_EVENT_LEFT_MOUSE_UP, left, ev_num, from);
    thread::sleep(DRAG_POST_PRESS_SETTLE);

    let motion = if watch_native_drag {
        background_drag_motion(target, &mut pressed, to, ev_num, last_self_input)
    } else {
        foreground_drag_motion(target, &mut pressed, to, ev_num, last_self_input).map(|()| target_has_drag_image(target))
    };

    // A revoked or failed motion still releases the button, without reactivating the window.
    let observed_session = match motion {
        Ok(observed) => observed || drag_pasteboard_change_count() != drags_before,
        Err(effect @ ActionEffect::Unverifiable { delivery_uncertain: true, .. }) => return effect,
        Err(_) => return unconfirmed_drop("drag interrupted after mouse-down"),
    };
    if pressed.release(1, 0, last_self_input).is_err() {
        return unconfirmed_drop("drag interrupted after mouse-down");
    }
    if watch_native_drag || observed_session {
        // Keep the focus guard alive after mouse-up until AppKit's drag-session teardown is done:
        // the drag image is gone and WindowServer has handed key focus back to the user's app.
        let deadline = Instant::now() + DRAG_POST_RELEASE_BG_SETTLE_MAX;
        while check_fence().is_ok() && Instant::now() < deadline {
            thread::sleep(DRAG_POST_RELEASE_BG_TICK);
            let user_focus_pending = scope.as_ref().is_some_and(BackgroundFocusScope::user_focus_pending);
            if !user_focus_pending && !target_has_drag_image(target) {
                break;
            }
        }
    }
    if !observed_session || target_has_drag_image(target) {
        return unconfirmed_drop("could not verify a completed native drag session");
    }
    if let Some((destination, element_id, payload)) = readback
        && check_fence().is_ok()
        && element_window_id(destination.as_ptr()) == Some(target.window_id)
        && let Some(value) = poll_transfer(destination, &payload)
    {
        return ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
            element_id,
            observed_value: value,
            expected_value: Some(payload),
        });
    }
    unconfirmed_drop("the destination did not confirm receipt of the dragged content")
}

/// The destination's value once it shows `payload` as a whole word; an app may update it a moment after the drop.
fn poll_transfer(destination: &CfRef, payload: &str) -> Option<String> {
    let deadline = Instant::now() + DRAG_READBACK_MAX;
    loop {
        let value = copy_ax_string(destination.as_ptr(), "AXValue");
        // A substring of another word (or a changing number) is not a transfer.
        if let Some(value) = value.filter(|value| {
            value.match_indices(payload).any(|(at, _)| {
                !value[..at].ends_with(char::is_alphanumeric)
                    && !value[at + payload.len()..].starts_with(char::is_alphanumeric)
            })
        }) {
            return Some(value);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(DRAG_POST_RELEASE_BG_TICK);
    }
}

fn move_drag(
    target: &MouseTarget,
    pressed: &mut PressedButton<'_>,
    point: (f64, f64),
    event_number: i64,
    last_self_input: &Mutex<Option<Instant>>,
) -> Result<(), ActionEffect> {
    // A window can move over the destination during mouse-down or AppKit's drag loop.
    if target.mode == DeliveryMode::Background && drop_point_covered_by_other_app(target, point) {
        return Err(unconfirmed_drop("another window covered the destination"));
    }
    let delta = ((point.0 - pressed.at.0).round() as i64, (point.1 - pressed.at.1).round() as i64);
    target.post_with_delta(
        K_CG_EVENT_LEFT_MOUSE_DRAGGED,
        K_CG_MOUSE_BUTTON_LEFT,
        point,
        0,
        0,
        Some(event_number),
        Some(delta),
        last_self_input,
    )?;
    pressed.at = point;
    Ok(())
}

fn background_drag_motion(
    target: &MouseTarget,
    pressed: &mut PressedButton<'_>,
    destination: (f64, f64),
    event_number: i64,
    last_self_input: &Mutex<Option<Instant>>,
) -> Result<bool, ActionEffect> {
    let drags_before = drag_pasteboard_change_count();
    // AppKit can finish a background drag at its first tracked point without processing the
    // remaining moves. Make that point the requested destination, never an intermediate one.
    move_drag(target, pressed, destination, event_number, last_self_input)?;
    // A preview can echo the payload without a drag, so look for the native session itself: its image, or the drag
    // pasteboard it wrote, which still proves a session that came and went between two looks. A busy app can need
    // far longer than the pause to start one, and a release before that drops nothing.
    let started = Instant::now();
    let mut session_at = None;
    loop {
        thread::sleep(DRAG_POST_RELEASE_BG_TICK);
        if target_has_drag_image(target) {
            break;
        }
        if session_at.is_none() && drag_pasteboard_change_count() != drags_before {
            session_at = Some(Instant::now());
        }
        match session_at {
            Some(at) if at.elapsed() >= DRAG_PRE_RELEASE_PAUSE * 2 => return Ok(true),
            None if started.elapsed() >= DRAG_SESSION_START_MAX => return Ok(false),
            _ => {}
        }
    }
    hold_native_drop(target, pressed, destination, event_number, last_self_input)
}

fn foreground_drag_motion(
    target: &MouseTarget,
    pressed: &mut PressedButton<'_>,
    destination: (f64, f64),
    event_number: i64,
    last_self_input: &Mutex<Option<Instant>>,
) -> Result<(), ActionEffect> {
    let from = pressed.at;
    let (dx, dy) = (destination.0 - from.0, destination.1 - from.1);
    let dist = dx.hypot(dy);
    let duration_secs = drag_duration_secs(dist);
    let steps = ((duration_secs * 120.0).round() as usize).clamp(6, 24);
    let step_delay = Duration::from_secs_f64((duration_secs / steps as f64).min(0.012));

    if dist >= DRAG_HYSTERESIS_BREAKOUT_PT + 2.0 {
        let ratio = DRAG_HYSTERESIS_BREAKOUT_PT / dist;
        move_drag(target, pressed, (from.0 + dx * ratio, from.1 + dy * ratio), event_number, last_self_input)?;
        thread::sleep(Duration::from_millis(12));
    }

    let start = pressed.at;
    for i in 1..=steps {
        let s = smootherstep(i as f64 / steps as f64);
        let point = (start.0 + (destination.0 - start.0) * s, start.1 + (destination.1 - start.1) * s);
        move_drag(target, pressed, point, event_number, last_self_input)?;
        thread::sleep(step_delay);
    }
    thread::sleep(DRAG_PRE_RELEASE_PAUSE);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::fence::FenceScope;
    use super::super::input::take_native_post_locations;
    use std::sync::Mutex;

    use super::{K_CG_EVENT_LEFT_MOUSE_UP, K_CG_MOUSE_BUTTON_LEFT, MouseTarget, PressedButton, background_drag_motion};
    use crate::driver::RevocationFence;
    use crate::protocol::{DeliveryMode, Rect};

    #[test]
    fn scroll_events_explicitly_stamp_zero_modifier_flags() -> Result<(), String> {
        use super::super::ffi::CGEventRef;
        use super::build_scroll_event;

        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGEventGetFlags(event: CGEventRef) -> u64;
        }

        let ev = build_scroll_event((50.0, 60.0), -24, 0).map_err(|e| format!("{e:?}"))?;
        // SAFETY: `ev` is a live owned CGEventRef.
        assert_eq!(unsafe { CGEventGetFlags(ev.as_mut_ptr()) }, 0);
        Ok(())
    }

    #[test]
    fn background_drag_never_uses_an_intermediate_drop_point() {
        let fence = RevocationFence::new();
        let _scope = FenceScope::install(&fence);
        let target = MouseTarget {
            pid: 0x7fff_fff0,
            window_id: 0,
            win_bounds: Rect { x: 100.0, y: 40.0, width: 400.0, height: 300.0 },
            mode: DeliveryMode::Background,
        };
        drop(take_native_post_locations());
        let mut pressed =
            PressedButton::new(&target, K_CG_EVENT_LEFT_MOUSE_UP, K_CG_MOUSE_BUTTON_LEFT, 7, (115.0, 55.0));
        // Far off every display, so no real window on the test machine covers the drop point.
        let endpoint = (-30_000.0, -30_000.0);
        let last_input = Mutex::new(None);
        assert!(matches!(background_drag_motion(&target, &mut pressed, endpoint, 7, &last_input), Ok(false)));
        assert_eq!(take_native_post_locations(), vec![endpoint]);
        fence.revoke();
        drop(pressed);
        assert_eq!(take_native_post_locations(), vec![endpoint]);
    }

    #[test]
    fn drop_point_cover_check_ignores_own_and_non_standard_windows() {
        use super::{WindowOverlayRecord, covers_point_from_other_app};
        let rec = |owner_pid: u32, layer: i32| WindowOverlayRecord {
            window_id: 9,
            owner_pid,
            layer,
            bounds: Rect { x: 100.0, y: 100.0, width: 200.0, height: 200.0 },
        };
        assert!(covers_point_from_other_app(&[rec(2, 0)], 1, (150.0, 150.0)));
        assert!(!covers_point_from_other_app(&[rec(2, 0)], 1, (50.0, 150.0)));
        assert!(!covers_point_from_other_app(&[rec(1, 0)], 1, (150.0, 150.0)));
        assert!(!covers_point_from_other_app(&[rec(2, 25), rec(2, 500)], 1, (150.0, 150.0)));
        assert!(!covers_point_from_other_app(&[], 1, (150.0, 150.0)));
    }

    #[test]
    fn scroll_pixel_chunks_splits_large_deltas_without_losing_magnitude() {
        use super::scroll_pixel_chunks;

        assert_eq!(scroll_pixel_chunks(0, -180), vec![(0, -180)]);
        let right = scroll_pixel_chunks(0, -1770);
        assert!(right.len() > 1 && right.len() <= 16);
        assert_eq!(right.iter().map(|&(_, x)| x).sum::<i32>(), -1770);
        assert!(right.iter().all(|&(y, x)| y == 0 && x < 0 && x.abs() <= 240));

        let huge = scroll_pixel_chunks(0, -5000);
        assert_eq!(huge.len(), 16);
        assert_eq!(huge.iter().map(|&(_, x)| x).sum::<i32>(), -5000);
    }
}
