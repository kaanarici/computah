//! Background drags with a second X11 pointer, so the user's pointer, buttons and keyboard focus are never touched.
//!
//! The server gives every added pointer its own XTEST devices. With core events off, their input reaches only programs
//! that read XInput2, and does not trigger the click-to-focus grabs of window managers that use core grabs.

use std::ffi::{CString, c_int, c_uint};
use std::thread;
use std::time::{Duration, Instant};

use super::input::XTarget;
use super::x11::{Answers, XConn};
use super::xlib::{
    Window, XDevice, XI_ADD_MASTER, XI_ALL_DEVICES, XI_FLOATING, XI_MASTER_POINTER, XI_REMOVE_MASTER, XI_SLAVE_KEYBOARD,
    XI_SLAVE_POINTER, XIAddMasterInfo, XIDeviceInfo, XIHierarchyChange, XIRemoveMasterInfo,
};
use crate::platform::planner::{drag_duration_secs, smootherstep};
use crate::protocol::Rect;
use crate::receipt::{ActionEffect, RefusalCode};

const PREFIX: &str = "Computah drag ";
const XK_ESCAPE: u64 = 0xff1b;
/// Toolkits learn of a new pointer from an event and ignore input from one they have not seen.
const INTRODUCE: Duration = Duration::from_millis(80);
/// A drop is a conversation between two windows, and needs the pointer to outlive it.
const DROP_HANDSHAKE: Duration = Duration::from_millis(150);

/// Longest wait for an app to take in the press or the arrival before the drag goes on.
const CATCH_UP: Duration = Duration::from_secs(3);

/// Wait until the app has worked through the input so far. Dragging is a conversation inside the app as well: the source
/// asks the place under the pointer, which answers, each on a later turn of its loop. A release before the answer drops
/// nothing. Four turns cover it. An app that can't be asked gets the same time as one that answers at once.
fn catch_up(answers: &Answers<'_>, w: Window) -> bool {
    let by = Instant::now() + CATCH_UP;
    (0..4).all(|_| {
        thread::sleep(Duration::from_millis(15));
        answers.caught_up(w, by) != Some(false)
    })
}

fn refused(reason: impl Into<String>) -> ActionEffect {
    ActionEffect::refused(RefusalCode::BackgroundUnavailable, reason)
}

/// Only X11 window managers tested to leave focus alone when a non-core pointer presses a button.
fn keeps_focus(wm: Option<&str>) -> bool {
    wm.is_none_or(|name| matches!(name, "Openbox" | "Xfwm4" | "Mutter" | "GNOME Shell"))
}

/// Whether `pid` can be dragged with another pointer, judged by its toolkit. GTK 3 can. Chromium loads GTK 3 as well, but
/// takes the keyboard focus on the press and starts no drag. Programs that read only core events would see nothing.
fn reads_spare_pointers(pid: u32) -> bool {
    !super::atspi::read_proc_exe(pid).is_some_and(|exe| super::identity::is_chromium_or_electron_exe(&exe))
        && std::fs::read_to_string(format!("/proc/{pid}/maps")).is_ok_and(|maps| maps.contains("/libgdk-3.so"))
}

/// `Computah drag <pid namespace>.<pid>.<start time>`: enough to recognise a pointer whose driver died.
fn own_name() -> Option<String> {
    Some(format!("{PREFIX}{}", identity(std::process::id())?))
}

fn identity(pid: u32) -> Option<String> {
    let namespace = std::fs::read_link("/proc/self/ns/pid").ok()?;
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Counted from the third field, the state, because the second may hold spaces and parentheses. A zombie is gone.
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    let alive = !matches!(fields.next()?, "Z" | "X");
    let started = fields.nth(18).filter(|_| alive)?;
    let digits: String = namespace.to_str()?.chars().filter(char::is_ascii_digit).collect();
    Some(format!("{digits}.{pid}.{started}"))
}

/// Whether the pointer `name` was left behind by a driver of this PID namespace that is gone.
fn orphaned(name: &str, live: impl Fn(u32) -> Option<String>) -> bool {
    let Some(id) = name.strip_prefix(PREFIX).and_then(|n| n.strip_suffix(" pointer")) else { return false };
    let Some(pid) = id.split('.').nth(1).and_then(|p| p.parse().ok()) else { return false };
    let same_namespace = live(std::process::id()).is_some_and(|own| own.split('.').next() == id.split('.').next());
    same_namespace && live(pid).as_deref() != Some(id)
}

#[derive(Debug, Clone)]
struct Device {
    id: c_int,
    kind: c_int,
    attached_to: c_int,
    name: String,
}

fn devices(c: &XConn) -> Vec<Device> {
    c.xi_devices(XI_ALL_DEVICES, |info: &XIDeviceInfo, name| Device {
        id: info.deviceid,
        kind: info.kind,
        attached_to: info.attachment,
        name: name.to_owned(),
    })
}

/// The XTEST pointer and keyboard the server made for the pointer called `name`, and nothing else: input sent to any
/// other device would be the user's.
fn private_devices(all: &[Device], name: &str) -> Option<(c_int, c_int, c_int, c_int)> {
    let mut masters = all.iter().filter(|d| d.kind == XI_MASTER_POINTER && d.name == format!("{name} pointer"));
    let master = masters.next().filter(|_| masters.next().is_none())?;
    let only = |kind: c_int, owner: c_int, suffix: &str| {
        let mut found = all.iter().filter(|d| d.kind == kind && d.attached_to == owner);
        let device = found.next().filter(|_| found.next().is_none())?;
        (device.name == format!("{name} XTEST {suffix}")).then_some(device.id)
    };
    let keyboard = master.attached_to;
    Some((master.id, keyboard, only(XI_SLAVE_POINTER, master.id, "pointer")?, only(XI_SLAVE_KEYBOARD, keyboard, "keyboard")?))
}

struct SparePointer<'a> {
    c: &'a XConn,
    master: c_int,
    button: *mut XDevice,
    keys: *mut XDevice,
    start: (i32, i32),
    pressed: bool,
    keyboard: c_int,
    /// The window dragged in. Zero when unknown, for a pointer another driver left.
    window: Window,
}

impl<'a> SparePointer<'a> {
    fn add(c: &'a XConn, window: Window, start: (i32, i32)) -> Option<Self> {
        let name = own_name()?;
        let label = CString::new(name.as_str()).ok()?;
        let mut change = XIHierarchyChange {
            add: XIAddMasterInfo { kind: XI_ADD_MASTER, name: label.as_ptr().cast_mut(), send_core: 0, enable: 1 },
        };
        if !c.xi_change(&mut change) {
            return None;
        }
        let found = private_devices(&devices(c), &name);
        let Some((master, keyboard, pointer, keys)) = found else {
            for d in devices(c).iter().filter(|d| d.kind == XI_MASTER_POINTER && d.name == format!("{name} pointer")) {
                remove(c, d.id);
            }
            return None;
        };
        let spare = Self { c, master, keyboard, button: c.xi_open(pointer), keys: c.xi_open(keys), start, pressed: false, window };
        if spare.button.is_null() || spare.keys.is_null() || c.keycode(XK_ESCAPE) == 0 {
            return None;
        }
        thread::sleep(INTRODUCE);
        Some(spare)
    }

    fn warp(&self, (x, y): (i32, i32)) -> bool {
        self.c.xi_warp(self.master, x, y)
    }

    /// Press Escape for a drag in progress, which listens on the desktop. Our keyboard's focus is a window of ours, so
    /// without such a drag nobody gets the key.
    fn escape(&self) -> bool {
        let code = c_uint::from(self.c.keycode(XK_ESCAPE));
        let Some(sink) = self.c.xi_focus_own(self.keyboard).filter(|_| code != 0) else { return false };
        let sent = self.c.xi_key(self.keys, code, true) && self.c.xi_key(self.keys, code, false);
        thread::sleep(Duration::from_millis(60));
        self.c.xi_focus_nothing(self.keyboard);
        self.c.destroy_helper_window_raw(sink);
        sent
    }

    /// End a gesture without dropping. Escape cancels a drag and drop: the app reads it before the release that follows.
    /// Going back first undoes most other gestures. Returns whether Escape was sent.
    fn cancel(&mut self, t: &XTarget<'_>) -> bool {
        let sent = self.escape();
        {
            let _frozen = self.c.freeze();
            if self.c.drag_meets(t.xid, t.pid, self.start, true) {
                let _ = self.warp(self.start);
            }
        }
        thread::sleep(Duration::from_millis(20));
        self.release();
        sent
    }

    fn release(&mut self) {
        if self.pressed {
            let _ = self.c.xi_button(self.button, false);
            self.pressed = false;
        }
    }
}

impl Drop for SparePointer<'_> {
    fn drop(&mut self) {
        self.release();
        // GTK 3 crashes when it reads input from a pointer that is already gone, so an app that has not caught up keeps it.
        let done = self.window == 0 || catch_up(&self.c.hear_answers(), self.window);
        thread::sleep(DROP_HANDSHAKE);
        self.c.xi_close(self.button);
        self.c.xi_close(self.keys);
        if done {
            remove(self.c, self.master);
        } else {
            remove_later(self.window, self.master);
        }
    }
}

/// Take a pointer away once the frozen app it was used in answers again or closes. If this driver ends first, the next
/// one sweeps it.
fn remove_later(window: Window, master: c_int) {
    let wait = move || {
        let Some(display) = crate::StartupEnv::capture().linux.display else { return };
        let Ok(c) = XConn::open(&display, false) else { return };
        let answers = c.hear_answers();
        while !c.is_dead() {
            if c.destroyed(window) || answers.caught_up(window, Instant::now() + CATCH_UP) == Some(true) {
                let _ = catch_up(&answers, window);
                thread::sleep(DROP_HANDSHAKE);
                remove(&c, master);
                return;
            }
        }
    };
    drop(thread::Builder::new().name("computah-pointer".to_string()).spawn(wait));
}

fn remove(c: &XConn, master: c_int) {
    let mut change = XIHierarchyChange {
        remove: XIRemoveMasterInfo { kind: XI_REMOVE_MASTER, deviceid: master, return_mode: XI_FLOATING, return_pointer: 0, return_keyboard: 0 },
    };
    let _ = c.xi_change(&mut change);
}

/// One end of a drag: a point, and the element around it when the caller named one.
#[derive(Clone, Copy)]
pub(super) struct End {
    pub at: (f64, f64),
    pub area: Option<Rect>,
}

/// Two points to drag between that windows on top (`over`) leave clear. The middle of a named element is the first choice.
/// When that or the way there is covered, take another spot along it, as a user would. A given point is never moved.
pub(super) fn clear_way(from: End, to: End, over: &[Rect]) -> ((f64, f64), (f64, f64)) {
    let spots = |end: End| -> Vec<(f64, f64)> {
        let along = end.area.into_iter().flat_map(move |a| [0.25, 0.75, 0.1, 0.9].map(|f| (a.x + a.width * f, end.at.1)));
        std::iter::once(end.at).chain(along).collect()
    };
    let clear = |a: (f64, f64), b: (f64, f64)| (0..=40).all(|i| {
        let k = f64::from(i) / 40.0;
        let (x, y) = (a.0 + (b.0 - a.0) * k, a.1 + (b.1 - a.1) * k);
        !over.iter().any(|w| w.contains(x, y))
    });
    let (starts, ends) = (spots(from), spots(to));
    // The same place along both first, so a list row moves straight up or down. Then any other pair.
    starts.iter().zip(&ends)
        .chain(starts.iter().flat_map(|a| ends.iter().map(move |b| (a, b))))
        .map(|(a, b)| (*a, *b))
        .find(|(a, b)| clear(*a, *b))
        .unwrap_or((from.at, to.at))
}

/// End drags left behind by drivers that died holding one. The app is still waiting for the button, so cancel the drag
/// and release it before taking the pointer away.
pub(super) fn sweep(c: &XConn) {
    if !c.spare_pointers() {
        return;
    }
    let all = devices(c);
    for left in all.iter().filter(|d| d.kind == XI_MASTER_POINTER && orphaned(&d.name, identity)) {
        let name = left.name.strip_suffix(" pointer").unwrap_or_default();
        let Some((master, keyboard, pointer, keys)) = private_devices(&all, name) else {
            remove(c, left.id);
            continue;
        };
        let mut spare = SparePointer {
            c, master, keyboard, button: c.xi_open(pointer), keys: c.xi_open(keys), start: (0, 0), pressed: true, window: 0,
        };
        spare.escape();
        spare.release();
    }
}

/// Drag inside the target window with a pointer of our own. Refuses before any press when the path is covered. If a
/// window covers it later, the drag is cancelled instead of dropped.
pub(super) fn drag(t: &XTarget<'_>, from: (i32, i32), to: (i32, i32)) -> Result<ActionEffect, ActionEffect> {
    let c = t.conn;
    if !c.spare_pointers() {
        return Err(refused("this X server can't add a second pointer for a background drag; call foreground() and repeat it"));
    }
    if !keeps_focus(c.window_manager().as_deref()) {
        return Err(refused("a separate drag pointer isn't safe on this window manager; call foreground() and repeat it"));
    }
    if !reads_spare_pointers(t.pid) {
        return Err(refused("only GTK 3 apps can be dragged in the background here; call foreground() and repeat it"));
    }
    sweep(c);
    if own_name().is_some_and(|name| devices(c).iter().any(|d| d.kind == XI_MASTER_POINTER && d.name == format!("{name} pointer"))) {
        return Err(refused("an app has not responded since the last background drag; wait for it, or call foreground() and repeat the drag"));
    }
    let (dx, dy) = (f64::from(to.0 - from.0), f64::from(to.1 - from.1));
    let duration = Duration::from_secs_f64(drag_duration_secs(dx.hypot(dy)));
    let steps = u32::try_from(duration.as_millis() / 8).unwrap_or(40).clamp(12, 40);
    let path: Vec<(i32, i32)> = (1..=steps).map(|i| {
        let k = smootherstep(f64::from(i) / f64::from(steps));
        ((f64::from(from.0) + dx * k).round() as i32, (f64::from(from.1) + dy * k).round() as i32)
    }).collect();
    let open = |p: (i32, i32), carrying| c.window_pid(t.xid) == Some(t.pid) && c.drag_meets(t.xid, t.pid, p, carrying);
    let covered = |p: (i32, i32)| super::input::covered(t, p.0, p.1);
    if !open(from, false) {
        return Err(covered(from));
    }
    if let Some(p) = path.iter().find(|p| !open(**p, false)) {
        return Err(covered(*p));
    }
    t.fence.check()?;
    let mut spare = SparePointer::add(c, t.xid, from).ok_or_else(|| refused("couldn't add a second pointer; call foreground() and repeat the drag"))?;
    t.fence.check()?;
    {
        // Frozen: no window can slip between the check and the press.
        let _frozen = c.freeze();
        if !open(from, false) {
            return Err(covered(from));
        }
        if !spare.warp(from) || !c.xi_at(spare.master, from) || !c.xi_button(spare.button, true) {
            return Err(refused("the second pointer didn't reach the start of the drag"));
        }
        spare.pressed = true;
    }
    let answers = c.hear_answers();
    let stopped = |spare: &mut SparePointer<'_>, why: &str| {
        let reason = if spare.cancel(t) {
            format!("{why}, so it was cancelled with Escape instead of dropped. A slider or canvas may still have changed. Read again before repeating it")
        } else {
            format!("{why}, and it could not be cancelled. Read again to see where it ended")
        };
        ActionEffect::partial(1, reason).unwrap_or_else(|_| refused("drag cancelled"))
    };
    if !catch_up(&answers, t.xid) {
        return Err(stopped(&mut spare, "the app did not respond to the press"));
    }
    let mut at = from;
    for next in path {
        if t.fence.check().is_err() {
            return Err(stopped(&mut spare, "control ended during the drag"));
        }
        let moved = {
            let _frozen = c.freeze();
            open(at, true) && open(next, true) && spare.warp(next)
        };
        if !moved {
            return Err(stopped(&mut spare, "another window covered the drag path"));
        }
        at = next;
        thread::sleep(duration / steps);
    }
    if !catch_up(&answers, t.xid) {
        return Err(stopped(&mut spare, "the app was too busy to take the drop"));
    }
    let dropped = {
        let _frozen = c.freeze();
        let ready = t.fence.check().is_ok() && open(at, true) && c.xi_at(spare.master, at);
        if ready {
            spare.release();
        }
        ready
    };
    if !dropped {
        return Err(stopped(&mut spare, "the drop point changed before the release"));
    }
    Ok(ActionEffect::unverifiable(format!(
        "dragged ({}, {}) -> ({}, {}) with a separate pointer; read again to check the result", from.0, from.1, to.0, to.1
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(name: &str) -> Vec<Device> {
        let device = |id, kind, attached_to, name: String| Device { id, kind, attached_to, name };
        vec![
            device(2, XI_MASTER_POINTER, 3, "Virtual core pointer".into()),
            device(4, XI_SLAVE_POINTER, 2, "Virtual core XTEST pointer".into()),
            device(8, XI_MASTER_POINTER, 9, format!("{name} pointer")),
            device(10, XI_SLAVE_POINTER, 8, format!("{name} XTEST pointer")),
            device(11, XI_SLAVE_KEYBOARD, 9, format!("{name} XTEST keyboard")),
        ]
    }

    #[test]
    fn a_half_covered_row_is_dragged_by_its_visible_half() {
        let rect = |x, y, width, height| Rect { x, y, width, height };
        let row = |y| End { at: (400.0, y + 20.0), area: Some(rect(0.0, y, 800.0, 40.0)) };
        let point = |x, y| End { at: (x, y), area: None };
        assert_eq!(clear_way(row(100.0), row(300.0), &[]), ((400.0, 120.0), (400.0, 320.0)));
        // Covers the right half of the lower row, then a window lying only across the way there.
        for over in [rect(350.0, 280.0, 450.0, 200.0), rect(350.0, 180.0, 450.0, 50.0)] {
            assert_eq!(clear_way(row(100.0), row(300.0), &[over]), ((200.0, 120.0), (200.0, 320.0)));
        }
        // A point the caller chose stays put, and a covered one is left for the refusal to explain.
        let over = [rect(350.0, 280.0, 450.0, 200.0)];
        assert_eq!(clear_way(row(100.0), point(400.0, 320.0), &over), ((400.0, 120.0), (400.0, 320.0)));
        assert_eq!(clear_way(point(400.0, 120.0), row(300.0), &over).0, (400.0, 120.0));
        assert_eq!(clear_way(row(100.0), row(300.0), &[rect(0.0, 280.0, 800.0, 200.0)]), ((400.0, 120.0), (400.0, 320.0)));
    }

    #[test]
    fn only_this_drivers_own_test_devices_are_used() {
        let name = "Computah drag 1.2.3";
        assert_eq!(private_devices(&set(name), name), Some((8, 9, 10, 11)));
        // The user's mouse moved onto our pointer, or our device moved onto the user's.
        let mut shared = set(name);
        shared[1].attached_to = 8;
        assert_eq!(private_devices(&shared, name), None);
        let mut moved = set(name);
        moved[3].attached_to = 2;
        assert_eq!(private_devices(&moved, name), None);
        assert_eq!(private_devices(&set("Computah drag 1.2.4"), name), None);
        assert_eq!(private_devices(&[set(name), set(name)].concat(), name), None);
    }

    #[test]
    fn only_pointers_of_dead_drivers_in_this_namespace_are_removed() {
        let me = std::process::id();
        let live = |pid: u32| match pid {
            7 => Some("40.7.100".to_string()),
            p if p == me => Some(format!("40.{me}.5")),
            _ => None,
        };
        assert!(!orphaned("Computah drag 40.7.100 pointer", live));
        assert!(orphaned("Computah drag 40.7.99 pointer", live), "the PID was reused");
        assert!(orphaned("Computah drag 40.8.1 pointer", live));
        assert!(!orphaned("Computah drag 41.8.1 pointer", live), "another namespace can't be judged");
        assert!(!orphaned("Virtual core pointer", live));
        assert!(!orphaned("Computah drag nonsense pointer", live));
    }

    #[test]
    fn background_drags_need_a_tested_window_manager() {
        assert!(keeps_focus(None) && ["Openbox", "Xfwm4", "GNOME Shell", "Mutter"].into_iter().all(|wm| keeps_focus(Some(wm))));
        // KWin 6.3.6 restarted on removal of the second pointer, interrupting the user's focus.
        assert!(["KWin", "Unknown", ""].into_iter().all(|wm| !keeps_focus(Some(wm))));
    }
}
