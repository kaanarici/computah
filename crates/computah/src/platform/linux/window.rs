//! EWMH/ICCCM window operations on a proven X11 client window, each confirmed by live read-back.

use std::thread;
use std::time::{Duration, Instant};

use super::x11::XConn;
use crate::driver::RevocationFence;
use crate::protocol::{Rect, WindowOperation};
use crate::receipt::{ActionEffect, ReadbackEvidence, RefusalCode};

const SETTLE_DEADLINE: Duration = Duration::from_millis(800);
const SETTLE_POLL: Duration = Duration::from_millis(20);
const MAX_SIDE: f64 = 32_767.0;

fn changed(window_id: u64, state: impl Into<String>) -> ActionEffect {
    ActionEffect::confirmed_one(ReadbackEvidence::WindowStateChanged { window_id, state: state.into() })
}

fn send(fence: &RevocationFence, ok: impl FnOnce() -> bool) -> Result<(), ActionEffect> {
    fence.check()?;
    if ok() {
        Ok(())
    } else {
        Err(ActionEffect::refused(RefusalCode::BackgroundUnavailable, "the X server rejected the window request"))
    }
}

fn settle(conn: &XConn, done: impl Fn(&XConn) -> bool) -> bool {
    let deadline = Instant::now() + SETTLE_DEADLINE;
    loop {
        conn.sync();
        if done(conn) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(SETTLE_POLL);
    }
}

fn viewable(conn: &XConn, xid: u64) -> bool {
    conn.geometry(xid).is_some_and(|g| g.viewable)
}

/// Requested frame as `(x, y, width, height)` root pixels, or `None` when out of range.
#[must_use]
pub fn frame_request(bounds: Rect) -> Option<(i32, i32, u32, u32)> {
    let ok = |v: f64, lo: f64| v.is_finite() && (lo..=MAX_SIDE).contains(&v);
    (ok(bounds.x, -MAX_SIDE) && ok(bounds.y, -MAX_SIDE) && ok(bounds.width, 1.0) && ok(bounds.height, 1.0)).then(|| {
        (bounds.x.round() as i32, bounds.y.round() as i32, bounds.width.round() as u32, bounds.height.round() as u32)
    })
}

/// Execute `op` on `xid` (owned by `pid`) and report the read-back state as `window_id`.
pub(super) fn window_op(
    conn: &XConn,
    xid: u64,
    pid: u32,
    window_id: u64,
    op: &WindowOperation,
    fence: &RevocationFence,
) -> ActionEffect {
    if conn.window_pid(xid) != Some(pid) {
        return ActionEffect::refused(
            RefusalCode::SurfaceIdentityUnproven,
            format!("X11 window {xid:#x} is not owned by pid {pid} (_NET_WM_PID)"),
        );
    }
    let Some(before) = conn.geometry(xid) else {
        return ActionEffect::refused(RefusalCode::WindowMoved, format!("X11 window {xid:#x} no longer exists"));
    };
    let wm = conn.has_wm();
    let result = match op {
        WindowOperation::Raise => raise(conn, xid, window_id, wm, before.viewable, fence),
        WindowOperation::Minimize => {
            if conn.minimized(xid) {
                return changed(window_id, "minimized");
            }
            send(fence, || conn.iconify(xid)).map(|()| {
                if settle(conn, |c| c.minimized(xid) || !viewable(c, xid)) {
                    changed(window_id, "minimized")
                } else if wm {
                    ActionEffect::suspected_noop("the window manager ignored the ICCCM iconify request")
                } else {
                    ActionEffect::suspected_noop("no window manager is running to honor the ICCCM iconify request")
                }
            })
        }
        WindowOperation::Restore => {
            if before.viewable && !conn.minimized(xid) {
                return changed(window_id, "restored");
            }
            send(fence, || {
                let top = conn.top_level(xid).unwrap_or(xid);
                conn.map(xid) && if wm { conn.request_active(xid) } else { conn.raise(top) }
            })
            .map(|()| {
                if settle(conn, |c| viewable(c, xid) && !c.minimized(xid)) {
                    changed(window_id, "restored")
                } else {
                    ActionEffect::suspected_noop("window did not become viewable after restore")
                }
            })
        }
        WindowOperation::Hide => {
            if !before.viewable {
                return changed(window_id, "hidden");
            }
            send(fence, || conn.unmap(xid)).map(|()| {
                if settle(conn, |c| !viewable(c, xid)) {
                    changed(window_id, "hidden")
                } else {
                    ActionEffect::suspected_noop("window stayed mapped after XUnmapWindow")
                }
            })
        }
        WindowOperation::Show => {
            if before.viewable {
                return changed(window_id, "shown");
            }
            send(fence, || conn.map(xid)).map(|()| {
                if settle(conn, |c| viewable(c, xid)) {
                    changed(window_id, "shown")
                } else {
                    ActionEffect::suspected_noop("window did not become viewable after XMapWindow")
                }
            })
        }
        WindowOperation::SetFrame { bounds } => set_frame(conn, xid, window_id, before.bounds, *bounds, fence),
    };
    match result {
        Ok(eff) | Err(eff) => eff,
    }
}

fn raise(
    conn: &XConn,
    xid: u64,
    window_id: u64,
    wm: bool,
    is_viewable: bool,
    fence: &RevocationFence,
) -> Result<ActionEffect, ActionEffect> {
    if !is_viewable {
        return Err(ActionEffect::refused(
            RefusalCode::BackgroundUnavailable,
            "window is not mapped; use restore or show before raise",
        ));
    }
    let on_top = |c: &XConn| c.is_topmost(xid);
    if on_top(conn) {
        return Ok(changed(window_id, "raised"));
    }
    send(fence, || {
        let top = conn.top_level(xid).unwrap_or(xid);
        (!wm || conn.request_active(xid)) && conn.raise(top)
    })?;
    Ok(if settle(conn, on_top) {
        changed(window_id, "raised")
    } else {
        ActionEffect::suspected_noop("window is still stacked below another window after raise")
    })
}

fn set_frame(
    conn: &XConn,
    xid: u64,
    window_id: u64,
    before: Rect,
    requested: Rect,
    fence: &RevocationFence,
) -> Result<ActionEffect, ActionEffect> {
    let (x, y, w, h) = frame_request(requested).ok_or_else(|| {
        ActionEffect::refused(RefusalCode::InvalidAction, format!("set_frame bounds {requested:?} are out of range"))
    })?;
    let target = Rect { x: f64::from(x), y: f64::from(y), width: f64::from(w), height: f64::from(h) };
    let label = format!("frame {x},{y} {w}x{h}");
    let matches = |c: &XConn| {
        let Some(g) = c.geometry(xid) else {
            return false;
        };
        if !g.bounds.moved_beyond(&target, 1.0) {
            return true;
        }
        if let Some((left, top)) = c.frame_extents_origin(xid) {
            let reparented = Rect {
                x: f64::from(x) + f64::from(left),
                y: f64::from(y) + f64::from(top),
                width: f64::from(w),
                height: f64::from(h),
            };
            return !g.bounds.moved_beyond(&reparented, 1.0);
        }
        false
    };
    if matches(conn) {
        return Ok(changed(window_id, label));
    }
    send(fence, || conn.move_resize(xid, x, y, w, h))?;
    if settle(conn, matches) {
        return Ok(changed(window_id, label));
    }
    let after = conn.geometry(xid).map(|g| g.bounds).unwrap_or(before);
    Ok(if after.moved_beyond(&before, 1.0) {
        ActionEffect::unverifiable(format!("window manager placed the window at {after:?} instead of {label}"))
    } else {
        ActionEffect::suspected_noop("window geometry did not change after XMoveResizeWindow")
    })
}
