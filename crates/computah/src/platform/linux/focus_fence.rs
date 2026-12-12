//! Keeps windows that a target app opens after a background action from taking the user's keyboard focus.
//!
//! A window manager focuses a new window with `XSetInputFocus` stamped with the time of the last event it read, and
//! the X server ignores a focus change stamped earlier than the last one. When an armed app creates a top-level
//! window while the focus is in another app, and whenever that window changes before it is mapped, the fence re-sets
//! the focus where it is, stamped with the server's current time (`XConn::focus_outside`): the focus does not move and
//! no focus event is sent, but the window manager's request then fails. Window managers that focus with `CurrentTime`
//! (fluxbox) are not stopped this way; there the backstop gives the focus back to the window that had it.
//!
//! The user's own focus changes win. A window created while the focus is in the app itself (the user pressed Ctrl+O
//! there) is left alone. The restamp is skipped while a key or button is held or within `QUIET` of a raw key or button
//! press, so a click the window manager is about to turn into a focus change is not refused. The backstop acts only
//! when no key or button was pressed since the window was created, and never without XInput2 to see presses.
//!
//! Some window managers also raise the window they map (xfwm4 raises a modal dialog and its parent, fluxbox any new
//! window), and none of them offers a hint that stops it. Right after the map, `lower_raised` lowers the app's windows
//! the window manager stacked above the user's: under xfwm4 they were above it for a median 0.1 ms (up to 8 ms),
//! measured. The contract (scenario linux-bg-dialog-raised-over-user) is that none stays above for more than 20 ms.
//! Fluxbox raises later and ignores the request; the backstop checks the stacking when it gives the focus back, and
//! reports the raise, not fixed. Reacting to every stacking change instead made the fence lose the focus race (9 of
//! 64 runs), so it does not.
//!
//! Not guarded: a dialog the app unmaps and shows again (no new window is created), an existing window the app
//! re-activates after the action (only `restore_x11_focus_if_stolen` during the action covers that), and windows
//! another process opens for the app, such as an xdg-desktop-portal file chooser.

use std::collections::{HashMap, VecDeque};
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::x11::{FenceEvent, WaitOutcome, XConn, new_wake_pipe, signal_wake_pipe};
use super::xlib::{PROPERTY_CHANGE_MASK, STRUCTURE_NOTIFY_MASK, SUBSTRUCTURE_NOTIFY_MASK};

/// How long after a background action the windows its app opens are kept from the focus.
const ARMED_FOR: Duration = Duration::from_secs(10);
/// How long the backstop watches a new window for the window manager focusing it.
const AUTO_FOCUS: Duration = Duration::from_millis(1500);
/// Marks a stacking notice's window key, so it is reported apart from a focus notice for the same window.
const RAISE_KEY: u64 = 1 << 63;
/// No restamp this soon after a raw key or button press.
const QUIET: Duration = Duration::from_millis(100);

/// The background action that armed the fence for an app.
#[derive(Clone)]
pub(super) struct Arm {
    session: String,
    action: String,
    until: Instant,
}

/// Focus notices waiting for their session's next receipt, each naming the action that caused it.
#[derive(Default)]
pub(super) struct Notices {
    pending: Vec<(String, String, String)>,
    /// Windows already reported, so one focus change is never reported twice.
    reported: VecDeque<u64>,
}

impl Notices {
    /// Queue `text` for `session`'s next receipt, naming `action`. A nonzero `window` is reported once.
    pub(super) fn add(&mut self, session: &str, action: &str, window: u64, text: String) {
        if window != 0 {
            if self.reported.contains(&window) {
                return;
            }
            if self.reported.len() >= 64 {
                self.reported.pop_front();
            }
            self.reported.push_back(window);
        }
        // A session that never acts again never takes its notices: keep only the newest.
        if self.pending.len() >= 64 {
            self.pending.remove(0);
        }
        self.pending.push((session.to_string(), action.to_string(), text));
    }

    /// `(action, notice)` for every notice of `session`, oldest first.
    pub(super) fn take(&mut self, session: &str) -> Vec<(String, String)> {
        let (mine, rest) = std::mem::take(&mut self.pending).into_iter().partition(|n| n.0 == session);
        self.pending = rest;
        mine.into_iter().map(|(_, action, text): (String, String, String)| (action, text)).collect()
    }
}

#[derive(Default)]
struct Shared {
    arms: HashMap<u32, Arm>,
}

impl Shared {
    fn live(&self, pid: u32) -> Option<Arm> {
        self.arms.get(&pid).filter(|a| a.until > Instant::now()).cloned()
    }
}

struct NewWindow {
    pid: u32,
    arm: Arm,
    /// The window that was active when this one was created, which the backstop gives the focus back to.
    before: Option<(u64, u32)>,
    inputs: u64,
    created: Instant,
    /// The window and the app's windows it is transient for, top first.
    ours: Vec<u64>,
    mapped: bool,
    /// The window manager stacked it above the user's window and computah asked to lower it, once.
    stacked: bool,
    handled: bool,
}

pub(super) struct FocusFence {
    shared: Arc<Mutex<Shared>>,
    alive: Arc<AtomicBool>,
    wake: OwnedFd,
    thread: Option<JoinHandle<()>>,
}

impl FocusFence {
    /// Start the fence's thread. None when it can't open its own X connection.
    pub(super) fn start(display: &str, notices: Arc<Mutex<Notices>>) -> Option<Self> {
        let (wake_read, wake) = new_wake_pipe()?;
        let shared = Arc::new(Mutex::new(Shared::default()));
        let alive = Arc::new(AtomicBool::new(true));
        let (state, running, display) = (Arc::clone(&shared), Arc::clone(&alive), display.to_string());
        let (opened, open_result) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("computah-focus-fence".to_string())
            .spawn(move || {
                let conn = XConn::open(&display, true).ok();
                opened.send(conn.is_some()).ok();
                if let Some(conn) = conn {
                    run(&conn, &wake_read, &state, &notices);
                }
                running.store(false, Ordering::Release);
            })
            .ok()?;
        let fence = Self { shared, alive, wake, thread: Some(thread) };
        open_result.recv_timeout(Duration::from_secs(5)).unwrap_or(false).then_some(fence)
    }

    pub(super) fn alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// Keep the windows `pid` opens from taking the focus for the next `ARMED_FOR`, on behalf of `action` in
    /// `session`. Returns the arm this replaces, for `restore`.
    pub(super) fn arm(&self, pid: u32, session: &str, action: &str) -> Option<Arm> {
        let arm = Arm { session: session.to_string(), action: action.to_string(), until: Instant::now() + ARMED_FOR };
        self.shared.lock().ok()?.arms.insert(pid, arm)
    }

    /// Put back the arm `arm` replaced, after the action that armed it was refused.
    pub(super) fn restore(&self, pid: u32, previous: Option<Arm>) {
        if let Ok(mut s) = self.shared.lock() {
            match previous {
                Some(a) => drop(s.arms.insert(pid, a)),
                None => drop(s.arms.remove(&pid)),
            }
        }
    }
}

impl Drop for FocusFence {
    fn drop(&mut self) {
        signal_wake_pipe(&self.wake);
        if let Some(t) = self.thread.take() {
            drop(t.join());
        }
    }
}

fn run(conn: &XConn, wake: &OwnedFd, shared: &Mutex<Shared>, notices: &Mutex<Notices>) {
    let sees_input = conn.select_raw_user_input();
    conn.select_input(conn.root(), SUBSTRUCTURE_NOTIFY_MASK | PROPERTY_CHANGE_MASK);
    conn.flush();
    let mut fresh: HashMap<u64, NewWindow> = HashMap::new();
    let (mut inputs, mut last_input) = (0u64, None::<Instant>);
    while matches!(conn.wait_readable_or_wake(wake.as_raw_fd(), 500), WaitOutcome::Readable | WaitOutcome::Timeout) {
        while let Some(event) = conn.next_fence_event() {
            let quiet = last_input.is_none_or(|t| t.elapsed() > QUIET);
            match event {
                FenceEvent::UserInput => (inputs, last_input) = (inputs + 1, Some(Instant::now())),
                FenceEvent::Created(w) => {
                    if shared.lock().map_or(true, |s| s.arms.is_empty()) {
                        continue;
                    }
                    let Some(pid) = conn.window_pid(w) else { continue };
                    let Some(arm) = shared.lock().ok().and_then(|s| s.live(pid)) else { continue };
                    if conn.focus_outside(pid, quiet) != Some(true) {
                        continue;
                    }
                    let before = conn.active_client_window().filter(|a| a.1 != pid);
                    conn.select_input(w, PROPERTY_CHANGE_MASK | STRUCTURE_NOTIFY_MASK);
                    let created = Instant::now();
                    let ours = vec![w];
                    let window = NewWindow { pid, arm, before, inputs, created, ours, mapped: false, stacked: false, handled: false };
                    fresh.insert(w, window);
                }
                FenceEvent::Touched(w) | FenceEvent::Mapped(w) => {
                    if let Some(f) = fresh.get_mut(&w).filter(|f| !f.mapped && f.inputs == inputs) {
                        f.mapped = matches!(event, FenceEvent::Mapped(_));
                        // Lower first: every round trip before it is time the window spends above the user's.
                        let lowered = if f.mapped { lower_raised(conn, f) } else { None };
                        conn.focus_outside(f.pid, quiet);
                        if !f.mapped {
                            f.ours = app_stack(conn, w, f.pid);
                        }
                        // The window manager can map it before the fence selects its events: no MapNotify then.
                        let lowered = match lowered {
                            None if !f.mapped && conn.geometry(w).is_some_and(|g| g.viewable) => {
                                f.mapped = true;
                                lower_raised(conn, f)
                            }
                            l => l,
                        };
                        if let Some(at) = lowered {
                            report_below(conn, w, f, at, notices);
                        }
                    }
                }
                FenceEvent::Gone(w) => drop(fresh.remove(&w)),
                FenceEvent::ActiveChanged if sees_input && !fresh.is_empty() => {
                    if let Some((w, pid)) = conn.active_client_window()
                        && let Some(f) = fresh.get_mut(&w).filter(|f| f.pid == pid && !f.handled && f.inputs == inputs)
                    {
                        f.handled = true;
                        let text = give_back(conn, w, pid, f.before);
                        if let Ok(mut n) = notices.lock() {
                            n.add(&f.arm.session, &f.arm.action, w, text);
                        }
                        // A window manager that focused it may also have raised it after the map (fluxbox).
                        if !f.stacked
                            && let Some(at) = lower_raised(conn, f)
                        {
                            report_below(conn, w, f, at, notices);
                        }
                    }
                }
                FenceEvent::ActiveChanged | FenceEvent::Other => {}
            }
        }
        fresh.retain(|_, f| f.created.elapsed() < AUTO_FOCUS);
        if let Ok(mut s) = shared.lock() {
            s.arms.retain(|_, a| a.until > Instant::now());
        }
    }
}

/// The window manager focused the app's new window `w` with no key or button pressed since it was created: give the
/// focus back to `before`, the window active when `w` was created, if it still exists and has the same owner.
fn give_back(conn: &XConn, w: u64, pid: u32, before: Option<(u64, u32)>) -> String {
    let opened = format!(
        "the app opened window {w} (\"{}\") and the window manager gave it the keyboard focus",
        conn.title(w)
    );
    let Some((prev, prev_pid)) = before else {
        return format!("{opened}; no other window was active before it, so computah left the focus there");
    };
    if conn.window_pid(prev) != Some(prev_pid) || !conn.geometry(prev).is_some_and(|g| g.viewable) {
        return format!("{opened}; window {prev}, which had the focus, is gone, so computah left the focus there");
    }
    let started = Instant::now();
    conn.request_active(prev);
    if !conn.has_wm() {
        conn.set_focus(prev);
    }
    conn.flush();
    let back = (0..40).any(|_| {
        thread::sleep(Duration::from_millis(5));
        conn.active_client_window().is_some_and(|(a, _)| a == prev) && conn.focus_outside(pid, false) == Some(true)
    });
    if back {
        format!("{opened}; computah gave the focus back to window {prev} after {} ms", started.elapsed().as_millis())
    } else {
        format!("{opened}; computah asked to give the focus back to window {prev}, but it had not moved after 200 ms")
    }
}

/// `w` and the windows of `pid` it is transient for, `w` first.
fn app_stack(conn: &XConn, w: u64, pid: u32) -> Vec<u64> {
    let mut ours = vec![w];
    while let Some(parent) = ours.last().and_then(|&c| conn.transient_for(c)).filter(|&p| conn.window_pid(p) == Some(pid))
    {
        if ours.contains(&parent) || ours.len() > 4 {
            break;
        }
        ours.push(parent);
    }
    ours
}

/// Which of `ours` the window manager stacks above `user`.
fn over(conn: &XConn, ours: &[u64], user: u64) -> Vec<u64> {
    let s = conn.stacking();
    s.iter().position(|&x| x == user).map_or_else(Vec::new, |i| ours.iter().copied().filter(|o| s[i..].contains(o)).collect())
}

/// Some window managers raise a window they map, and xfwm4 raises a modal dialog's parent with it, with no hint that
/// stops it. If the window manager stacked the new window or the app's windows it is transient for above the window
/// that was active when it was created, ask it to lower them, parents first (a lowered transient lands just above its
/// parent), once. Returns when it asked.
fn lower_raised(conn: &XConn, f: &mut NewWindow) -> Option<Instant> {
    let at = Instant::now();
    let user = f.before?.0;
    if f.ours.len() == 1 {
        f.ours = app_stack(conn, f.ours[0], f.pid);
    }
    let raised = over(conn, &f.ours, user);
    if raised.is_empty() {
        return None;
    }
    for &x in f.ours.iter().rev().filter(|x| raised.contains(x)) {
        conn.lower(x);
    }
    conn.flush();
    f.stacked = true;
    Some(at)
}

/// Wait up to 200 ms for `lower_raised` to take, and leave a notice of what happened.
fn report_below(conn: &XConn, w: u64, f: &NewWindow, at: Instant, notices: &Mutex<Notices>) {
    let Some((user, _)) = f.before else { return };
    let below = over(conn, &f.ours, user).is_empty()
        || (0..40).any(|_| {
            thread::sleep(Duration::from_millis(5));
            over(conn, &f.ours, user).is_empty()
        });
    let what = format!("the window manager stacked the app's new window {w} (\"{}\") above the user's window", conn.title(w));
    let text = if below {
        format!("{what}; computah lowered it below again within {} ms", at.elapsed().as_millis().max(1))
    } else {
        format!("{what}; computah asked to lower it, but it was still above after 200 ms")
    };
    if let Ok(mut n) = notices.lock() {
        n.add(&f.arm.session, &f.arm.action, w | RAISE_KEY, text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_guard_that_cannot_open_its_display_does_not_start() {
        assert!(FocusFence::start(":7391", Arc::default()).is_none());
    }

    #[test]
    fn pending_notices_keep_only_the_newest_64() {
        let mut n = Notices::default();
        for i in 0..70 {
            n.add("gone", "a", 0, format!("n{i}"));
        }
        let kept = n.take("gone");
        assert_eq!((kept.len(), kept[0].1.as_str()), (64, "n6"));
    }
}
