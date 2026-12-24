//! Keeps windows that a target app opens after a background action from taking the user's keyboard focus.
//!
//! A window manager focuses a new window with `XSetInputFocus` stamped with the time of the last event it read, and
//! the X server ignores a focus change stamped earlier than the last one. When an armed app creates a top-level
//! window while the focus is in another app, and whenever that window changes before it is mapped, the fence re-sets
//! the focus where it is, stamped with the server's current time (`XConn::focus_outside`): the focus does not move and
//! no focus event is sent, but the window manager's request then fails. Window managers that focus with `CurrentTime`
//! (fluxbox) are not stopped this way; there the backstop gives the focus back to the window that had it. Under xfwm4
//! the restamp still loses about 1 time in 30: xfwm4 holds a server grab while it maps the window, so a window it maps
//! before the fence's first restamp, or in the same millisecond, takes the focus until the backstop gives it back.
//!
//! The user's own focus changes win. A window created while the focus is in the app itself (the user pressed Ctrl+O
//! there) is left alone, unless the app only got the focus after the action began and without the user's input. Clicks, modified shortcuts and keyboard grabs on the root suppress restamps for `QUIET`
//! and cancel the backstop for windows already created. A grab catches window manager bindings even when the user
//! already released the modifier or the binding has none. Held buttons and shortcut modifiers also block restamps.
//! Plain typing does not count. The backstop requires XInput2.
//!
//! Some window managers also raise the window they map (xfwm4 raises a modal dialog and its parent, fluxbox any new
//! window), and none of them offers a hint that stops it. Right after the map, `lower_raised` restacks the app's
//! windows the map put above the user's just below the user's window. The pre-action order distinguishes parents
//! raised before the fence sees the creation from windows already above the user. The contract (scenario
//! linux-bg-dialog-raised-over-user) is that none stays above for more than 20 ms. Fluxbox raises later and ignores
//! the request; the backstop checks the stacking when it gives the focus back, and reports the raise, not fixed.
//! Reacting to every stacking change instead made the fence lose the focus race (9 of 64 runs), so it does not.
//! Neither the give-back nor the restack blocks the fence: each is checked on later turns of its loop, for `SETTLE`.
//!
//! Not guarded: a dialog the app unmaps and shows again (no new window is created), an existing window the app
//! re-activates after the action (only `restore_x11_focus_if_stolen` during the action covers that), and windows
//! another process opens for the app, such as an xdg-desktop-portal file chooser.

use std::collections::{HashMap, VecDeque};
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::x11::{FenceEvent, WaitOutcome, XConn, new_wake_pipe, signal_wake_pipe};
use super::xlib::{FOCUS_CHANGE_MASK, PROPERTY_CHANGE_MASK, STRUCTURE_NOTIFY_MASK, SUBSTRUCTURE_NOTIFY_MASK};

/// How long after a background action the windows its app opens are kept from the focus.
const ARMED_FOR: Duration = Duration::from_secs(10);
/// How long the backstop watches a new window for the window manager focusing it.
const AUTO_FOCUS: Duration = Duration::from_millis(1500);
/// Marks a stacking notice's window key, so it is reported apart from a focus notice for the same window.
const RAISE_KEY: u64 = 1 << 63;
/// No restamp this soon after a click or shortcut key press.
const QUIET: Duration = Duration::from_millis(100);
/// How long a give-back or restack has to take before its notice says it did not.
const SETTLE: Duration = Duration::from_millis(200);
/// How long after a background action an existing window of the armed app is prevented from stealing focus.
const DELAYED_STEAL_WINDOW: Duration = Duration::from_millis(250);

/// The background action that armed the fence for an app.
#[derive(Clone)]
pub(super) struct Arm {
    session: String,
    action: String,
    until: Instant,
    prior: (u64, u32),
    inputs: u64,
    below: Vec<u64>,
    recheck: Option<Instant>,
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
        // A session that never acts again never takes its notices: keep only its newest.
        if self.pending.iter().filter(|n| n.0 == session).count() >= 64
            && let Some(oldest) = self.pending.iter().position(|n| n.0 == session)
        {
            self.pending.remove(oldest);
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

impl Arm {
    /// On a busy machine the window manager can map and focus the app's new window before the fence hears of its
    /// creation. The focus is then already in the app, but the user did not put it there: another app was active when
    /// the action began, and there has been no click or shortcut since.
    fn taken_by_new_window(&self, pid: u32, active: Option<(u64, u32)>, inputs: u64) -> bool {
        self.prior.0 != 0 && self.prior.1 != pid && self.inputs == inputs && active.is_some_and(|a| a.1 == pid)
    }

    fn exclude_map_raise(&self, w: u64, user: (u64, u32), inputs: u64, above: &mut Vec<u64>) -> bool {
        // xfwm4 can finish mapping the dialog and raising its parents before we handle CreateNotify.
        // Only undo a parent raise proven by the pre-action order for the same uninterrupted user.
        if !above.contains(&w) {
            return false;
        }
        let uninterrupted = self.prior == user && self.inputs == inputs;
        above.retain(|&x| x != w && !(uninterrupted && self.below.contains(&x)));
        true
    }
}

type Shared = HashMap<u32, Arm>;

struct NewWindow {
    pid: u32,
    arm: Arm,
    /// The window that was active when this one was created, which the backstop gives the focus back to.
    before: Option<(u64, u32)>,
    /// The windows stacked above `before` when this one was created: the map did not put them there.
    above: Vec<u64>,
    inputs: u64,
    created: Instant,
    /// The window and the app's windows it is transient for, top first.
    ours: Vec<u64>,
    mapped: bool,
    /// The window manager stacked it above the user's window and computah asked to restack it, once.
    stacked: bool,
    handled: bool,
    /// A give-back in flight: the window given the focus, when, and what the notice says happened before it.
    back: Option<(u64, Instant, String)>,
    /// A restack in flight, since when.
    below: Option<Instant>,
}

impl NewWindow {
    fn settling(&self) -> bool {
        self.back.is_some() || self.below.is_some()
    }
}

pub(super) struct FocusFence {
    shared: Arc<Mutex<Shared>>,
    alive: Arc<AtomicBool>,
    inputs: Arc<AtomicU64>,
    wake: OwnedFd,
    thread: Option<JoinHandle<()>>,
}

impl FocusFence {
    /// Start the fence's thread. None when it can't open its own X connection.
    pub(super) fn start(display: &str, notices: Arc<Mutex<Notices>>) -> Option<Self> {
        let (wake_read, wake) = new_wake_pipe()?;
        let shared = Arc::new(Mutex::new(Shared::default()));
        let alive = Arc::new(AtomicBool::new(true));
        let inputs = Arc::new(AtomicU64::new(0));
        let (state, running, shared_inputs, display) =
            (Arc::clone(&shared), Arc::clone(&alive), Arc::clone(&inputs), display.to_string());
        let (opened, open_result) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("computah-focus-fence".to_string())
            .spawn(move || {
                let conn = XConn::open(&display, true).ok();
                opened.send(conn.is_some()).ok();
                if let Some(conn) = conn {
                    run(&conn, &wake_read, &state, &shared_inputs, &notices);
                }
                running.store(false, Ordering::Release);
            })
            .ok()?;
        let fence = Self { shared, alive, inputs, wake, thread: Some(thread) };
        open_result.recv_timeout(Duration::from_secs(5)).unwrap_or(false).then_some(fence)
    }

    pub(super) fn alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// Keep the windows `pid` opens from taking the focus for the next `ARMED_FOR`, on behalf of `action` in
    /// `session`. Returns the arm this replaces, for `restore`.
    pub(super) fn arm(&self, pid: u32, session: &str, action: &str, prior: (u64, u32), mut stack: Vec<u64>) -> Option<Arm> {
        let now = Instant::now();
        stack.truncate(stack.iter().position(|&w| w == prior.0).unwrap_or(0));
        let arm = Arm {
            session: session.to_string(), action: action.to_string(), until: now + ARMED_FOR,
            prior, inputs: self.inputs.load(Ordering::Acquire), below: stack, recheck: Some(now + DELAYED_STEAL_WINDOW),
        };
        self.shared.lock().ok()?.insert(pid, arm)
    }

    /// Extend the same guard after dispatch without sampling a stack the action may already have changed.
    pub(super) fn renew(&self, pid: u32, session: &str, action: &str) {
        if let Ok(mut arms) = self.shared.lock()
            && let Some(arm) = arms.get_mut(&pid).filter(|a| a.session == session && a.action == action)
        {
            let now = Instant::now();
            arm.until = now + ARMED_FOR;
            arm.recheck = Some(now + DELAYED_STEAL_WINDOW);
        }
    }

    /// Put back the arm `arm` replaced, after the action that armed it was refused.
    pub(super) fn restore(&self, pid: u32, previous: Option<Arm>) {
        if let Ok(mut s) = self.shared.lock() {
            match previous {
                Some(arm) => drop(s.insert(pid, arm)),
                None => drop(s.remove(&pid)),
            }
        }
    }

    /// Disarm `pid` when foreground control intentionally activates it.
    pub(super) fn disarm(&self, pid: u32) {
        if let Ok(mut s) = self.shared.lock() {
            s.remove(&pid);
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

fn run(conn: &XConn, wake: &OwnedFd, shared: &Mutex<Shared>, shared_inputs: &AtomicU64, notices: &Mutex<Notices>) {
    let sees_input = conn.select_raw_user_input();
    conn.select_input(conn.root(), SUBSTRUCTURE_NOTIFY_MASK | PROPERTY_CHANGE_MASK | FOCUS_CHANGE_MASK);
    conn.flush();
    let mut fresh: HashMap<u64, NewWindow> = HashMap::new();
    let (mut inputs, mut last_input) = (0u64, None::<Instant>);
    let mut wait = 500;
    while matches!(conn.wait_readable_or_wake(wake.as_raw_fd(), wait), WaitOutcome::Readable | WaitOutcome::Timeout) {
        while let Some(event) = conn.next_fence_event() {
            let quiet = last_input.is_none_or(|t| t.elapsed() > QUIET);
            match event {
                FenceEvent::UserInput => {
                    inputs += 1;
                    shared_inputs.store(inputs, Ordering::Release);
                    last_input = Some(Instant::now());
                }
                FenceEvent::Created(w) => {
                    if shared.lock().map_or(true, |arms| arms.is_empty()) {
                        continue;
                    }
                    let Some(pid) = conn.window_pid(w) else { continue };
                    let candidate = shared.lock().ok().and_then(|arms| arms.get(&pid).cloned());
                    let Some(arm) = candidate.filter(|arm| arm.until > Instant::now()) else { continue };
                    let outside = conn.focus_outside(pid, quiet);
                    let active = conn.active_client_window();
                    let took = outside == Some(false) && arm.taken_by_new_window(pid, active, inputs);
                    if outside != Some(true) && !took {
                        continue;
                    }
                    let before = if took { Some(arm.prior) } else { active.filter(|a| a.1 != pid) };
                    conn.select_input(w, PROPERTY_CHANGE_MASK | STRUCTURE_NOTIFY_MASK);
                    let mut above = before.map_or_else(Vec::new, |(user, _)| stacked_over(conn, user));
                    let mapped = before.is_some_and(|user| arm.exclude_map_raise(w, user, inputs, &mut above));
                    let (created, ours) = (Instant::now(), vec![w]);
                    let (stacked, handled, back, below) = (false, took, None, None);
                    let mut window = NewWindow { pid, arm, before, above, inputs, created, ours, mapped, stacked, handled, back, below };
                    if took {
                        give_back(conn, w, &mut window, notices);
                    }
                    if mapped {
                        lower_raised(conn, &mut window);
                    }
                    fresh.insert(w, window);
                }
                FenceEvent::Touched(w) | FenceEvent::Mapped(w) => {
                    if let Some(f) = fresh.get_mut(&w).filter(|f| !f.mapped && f.inputs == inputs) {
                        f.mapped = matches!(event, FenceEvent::Mapped(_));
                        // Restack first: every round trip before it is time the window spends above the user's.
                        if f.mapped {
                            lower_raised(conn, f);
                        }
                        conn.focus_outside(f.pid, quiet);
                        // The window manager can map it before the fence selects its events: no MapNotify then.
                        if !f.mapped {
                            f.ours = app_stack(conn, w, f.pid);
                            if conn.geometry(w).is_some_and(|g| g.viewable) {
                                f.mapped = true;
                                lower_raised(conn, f);
                            }
                        }
                    }
                }
                FenceEvent::Gone(w) => {
                    if let Some(mut f) = fresh.remove(&w) {
                        settle(conn, w, &mut f, notices, true);
                    }
                }
                FenceEvent::ActiveChanged if sees_input => {
                    if let Some((w, pid)) = conn.active_client_window() {
                        if let Some(f) = fresh.get_mut(&w).filter(|f| f.pid == pid && !f.handled && f.inputs == inputs) {
                            f.handled = true;
                            give_back(conn, w, f, notices);
                            // A window manager that focused it may also have raised it after the map (fluxbox).
                            if !f.stacked {
                                lower_raised(conn, f);
                            }
                        } else if quiet {
                            let stolen = shared.lock().ok().and_then(|mut arms| {
                                let arm = arms.get_mut(&pid)?;
                                let (prior_xid, prior_pid) = arm.prior;
                                if Instant::now() <= arm.recheck? && arm.inputs == inputs {
                                    arm.recheck = None;
                                    Some((arm.session.clone(), arm.action.clone(), prior_xid, prior_pid))
                                } else {
                                    None
                                }
                            });
                            if let Some((session, action, prior_xid, prior_pid)) = stolen {
                                restore_delayed_steal(conn, w, prior_xid, prior_pid, &session, &action, notices);
                            }
                        }
                    }
                }
                FenceEvent::ActiveChanged | FenceEvent::Other => {}
            }
        }
        for (&w, f) in &mut fresh {
            settle(conn, w, f, notices, false);
        }
        fresh.retain(|_, f| f.created.elapsed() < AUTO_FOCUS || f.settling());
        wait = if fresh.values().any(NewWindow::settling) { 5 } else { 500 };
        if let Ok(mut s) = shared.lock() {
            s.retain(|_, arm| arm.until > Instant::now());
        }
    }
}

fn notify(notices: &Mutex<Notices>, f: &NewWindow, key: u64, text: String) {
    if let Ok(mut n) = notices.lock() {
        n.add(&f.arm.session, &f.arm.action, key, text);
    }
}

fn restore_delayed_steal(
    conn: &XConn,
    thief: u64,
    prior_xid: u64,
    prior_pid: u32,
    session: &str,
    action: &str,
    notices: &Mutex<Notices>,
) {
    let took = "the app took the keyboard focus right after this background action";
    let text = if conn.window_pid(prior_xid) != Some(prior_pid) || !conn.geometry(prior_xid).is_some_and(|g| g.viewable) {
        format!("{took}; window {prior_xid}, which had it, is gone")
    } else {
        conn.request_active(prior_xid);
        if !conn.has_wm() {
            conn.set_focus(prior_xid);
        }
        conn.flush();
        format!("{took}; computah gave it back to window {prior_xid}")
    };
    if let Ok(mut n) = notices.lock() {
        n.add(session, action, thief, text);
    }
}

/// The window manager focused the app's new window `w` with no click or shortcut key since it was created: give the
/// focus back to the window active when `w` was created, if it still exists and has the same owner. `settle` checks
/// that it moved.
fn give_back(conn: &XConn, w: u64, f: &mut NewWindow, notices: &Mutex<Notices>) {
    let opened = format!(
        "the app opened window {w} (\"{}\") and the window manager gave it the keyboard focus",
        conn.title(w)
    );
    let Some((prev, prev_pid)) = f.before else {
        let text = format!("{opened}; no other window was active before it, so computah left the focus there");
        return notify(notices, f, w, text);
    };
    if conn.window_pid(prev) != Some(prev_pid) || !conn.geometry(prev).is_some_and(|g| g.viewable) {
        let text = format!("{opened}; window {prev}, which had the focus, is gone, so computah left the focus there");
        return notify(notices, f, w, text);
    }
    let started = Instant::now();
    conn.request_active(prev);
    if !conn.has_wm() {
        conn.set_focus(prev);
    }
    conn.flush();
    f.back = Some((prev, started, opened));
}

/// Leave the notice for a give-back or restack in flight once it took, or once it has not after `SETTLE`, or now
/// when `last` (its window is gone).
fn settle(conn: &XConn, w: u64, f: &mut NewWindow, notices: &Mutex<Notices>, last: bool) {
    let late = |at: Instant| if last { "by the time the window closed".to_string() } else { format!("after {} ms", at.elapsed().as_millis()) };
    if let Some((prev, at, opened)) = f.back.take() {
        let back = conn.active_client_window().is_some_and(|(a, _)| a == prev) && conn.focus_outside(f.pid, false) == Some(true);
        if back {
            let text = format!("{opened}; computah gave the focus back to window {prev} after {} ms", at.elapsed().as_millis());
            notify(notices, f, w, text);
        } else if last || at.elapsed() >= SETTLE {
            let text = format!("{opened}; computah asked to give the focus back to window {prev}, but it had not moved {}", late(at));
            notify(notices, f, w, text);
        } else {
            f.back = Some((prev, at, opened));
        }
    }
    let (Some(at), Some((user, _))) = (f.below, f.before) else { return };
    let below = raised(conn, f, user).is_empty();
    if below || last || at.elapsed() >= SETTLE {
        f.below = None;
        let what = format!("the window manager stacked the app's new window {w} (\"{}\") above the user's window", conn.title(w));
        let text = if below {
            format!("{what}; computah put it back below within {} ms", at.elapsed().as_millis().max(1))
        } else {
            format!("{what}; computah asked to put it below, but it was still above {}", late(at))
        };
        notify(notices, f, w | RAISE_KEY, text);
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

/// The windows the window manager stacks above `user`.
fn stacked_over(conn: &XConn, user: u64) -> Vec<u64> {
    let s = conn.stacking();
    s.iter().position(|&x| x == user).map_or_else(Vec::new, |i| s[i + 1..].to_vec())
}

/// Which of `f.ours` the window manager stacks above `user` that were not above it when `f` was created.
fn raised(conn: &XConn, f: &NewWindow, user: u64) -> Vec<u64> {
    stacked_over(conn, user).into_iter().filter(|o| f.ours.contains(o) && !f.above.contains(o)).collect()
}

/// Some window managers raise a window they map, and xfwm4 raises a modal dialog's parent with it, with no hint that
/// stops it. If the map put the new window or the app's windows it is transient for above the window that was active
/// when it was created, ask the window manager to stack them just below that window, parents first (so the new
/// window ends up right below it, above its parents), once. `settle` checks that they went.
fn lower_raised(conn: &XConn, f: &mut NewWindow) {
    let at = Instant::now();
    let Some((user, _)) = f.before else { return };
    if f.ours.len() == 1 {
        f.ours = app_stack(conn, f.ours[0], f.pid);
    }
    let raised = raised(conn, f, user);
    if raised.is_empty() {
        return;
    }
    for &x in f.ours.iter().rev().filter(|x| raised.contains(x)) {
        conn.stack_below(x, user);
    }
    conn.flush();
    (f.stacked, f.below) = (true, Some(at));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_create_exempts_only_windows_that_were_already_above_the_user() {
        let user = (10, 11);
        let arm = Arm {
            session: String::new(), action: String::new(), until: Instant::now(),
            prior: user, inputs: 7, below: vec![20], recheck: None,
        };
        // 20 is the parent, 21 the new dialog, 22 an existing window that was already above.
        let exempt = |active, inputs| {
            let mut above = vec![20, 21, 22];
            assert!(arm.exclude_map_raise(21, active, inputs, &mut above));
            above
        };
        assert_eq!(exempt(user, 7), [22]);
        assert_eq!(exempt(user, 8), [20, 22]);
        assert_eq!(exempt((10, 12), 7), [20, 22]);
        let mut early = vec![20, 22];
        assert!(!arm.exclude_map_raise(21, user, 7, &mut early));
        assert_eq!(early, [20, 22]);
    }

    #[test]
    fn focus_already_in_the_app_is_a_theft_only_when_the_user_did_nothing() {
        let arm = |prior| Arm {
            session: String::new(), action: String::new(), until: Instant::now(), prior, inputs: 7, below: vec![], recheck: None,
        };
        let (user, app) = (arm((10, 11)), 20);
        assert!(user.taken_by_new_window(app, Some((21, app)), 7));
        assert!(!user.taken_by_new_window(app, Some((21, app)), 8), "the user clicked or pressed a shortcut");
        assert!(!user.taken_by_new_window(app, Some((10, 11)), 7), "the user's window is still active");
        assert!(!arm((22, app)).taken_by_new_window(app, Some((21, app)), 7), "the user was in the app already");
        assert!(!arm((0, 0)).taken_by_new_window(app, Some((21, app)), 7), "nothing to give the focus back to");
    }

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
        n.add("live", "b", 0, "mine".to_string());
        let kept = n.take("gone");
        assert_eq!((kept.len(), kept[0].1.as_str()), (64, "n6"));
        // The cap is per session: another session's flood does not push this one's out.
        for i in 0..70 {
            n.add("gone", "a", 0, format!("n{i}"));
        }
        assert_eq!(n.take("live"), vec![("b".to_string(), "mine".to_string())]);
    }
}
