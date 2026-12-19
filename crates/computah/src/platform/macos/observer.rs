//! Event-driven per-PID `AXObserver` settle engine for macOS.

#![allow(unsafe_code, reason = "isolated macOS Accessibility AXObserver & CFRunLoop FFI")]

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::driver::DriverError;
use crate::protocol::WindowChange;
use crate::receipt::RefusalCode;
use crate::server::WindowSignals;
use super::ax_filters::{copy_ax_bool_or_int, copy_ax_string, copy_ax_ui_element, set_ax_timeout_secs};
use super::cf_helpers::{ax_window_id, cf_string, cf_string_to_rust};
use super::fence::check_fence;
use super::ffi::{
    AXObserverAddNotification, AXObserverCreate, AXObserverGetRunLoopSource, AXObserverRef,
    AXObserverRemoveNotification, AXUIElementCopyAttributeValue, AXUIElementCreateApplication, AXUIElementRef,
    AXUIElementSetMessagingTimeout, CFRunLoopAddSource, CFRunLoopGetCurrent, CFRunLoopRemoveSource,
    CFRunLoopRunInMode, CFRunLoopStop, CFStringRef, CfRef, K_AX_ERROR_SUCCESS, kCFRunLoopDefaultMode,
};

const AX_NOTIFICATIONS: &[&str] = &[
    "AXWindowCreated", "AXFocusedWindowChanged", "AXFocusedUIElementChanged", "AXValueChanged",
    "AXSelectedChildrenChanged", "AXSelectedChildrenMoved", "AXSelectedRowsChanged", "AXSelectedCellsChanged",
    "AXRowCountChanged", "AXSelectedTextChanged", "AXLayoutChanged", "AXMoved", "AXResized", "AXTitleChanged",
    "AXUIElementDestroyed", "AXMenuOpened", "AXMenuClosed",
];

const SHARING_PILL_NAME: &str = "WindowSharingSessionButton";
const STARTUP_WAIT: Duration = Duration::from_millis(250);
const POLL_SLICE_MS: u64 = 20;
const RECENT_INPUT_WINDOW_MS: u64 = 2_000;
const INITIAL_CHANGE_WAIT_MS: u64 = 200;
const QUIET_NORMAL_MS: u64 = 150;
const QUIET_NAV_MS: u64 = 300;
const MAX_SETTLE_NORMAL_MS: u64 = 1_000;
const MAX_SETTLE_NAV_MS: u64 = 1_500;

fn monotonic_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    u64::try_from(START.get_or_init(Instant::now).elapsed().as_millis()).unwrap_or(u64::MAX - 1).saturating_add(1)
}

#[derive(Default)]
struct ObserverState {
    changed_at_ms: AtomicU64,
    invalidated_at_ms: AtomicU64,
    input_began_at_ms: AtomicU64,
    input_ended_at_ms: AtomicU64,
    input_was_nav: AtomicBool,
    pending_settle: AtomicBool,
    menu_open: AtomicBool,
    attach_failed: AtomicBool,
}

impl ObserverState {
    fn record_notification(&self, name: &str, now_ms: u64) {
        self.changed_at_ms.store(now_ms, Ordering::Release);
        match name {
            "AXMenuOpened" => {
                self.menu_open.store(true, Ordering::Release);
                self.invalidated_at_ms.store(now_ms, Ordering::Release);
            }
            "AXMenuClosed" => {
                self.menu_open.store(false, Ordering::Release);
                self.invalidated_at_ms.store(now_ms, Ordering::Release);
            }
            "AXWindowCreated" | "AXFocusedWindowChanged" | "AXLayoutChanged" | "AXRowCountChanged"
            | "AXUIElementDestroyed" => {
                self.invalidated_at_ms.store(now_ms, Ordering::Release);
            }
            _ => {}
        }
    }

    fn snapshot(&self) -> SettleSnapshot {
        SettleSnapshot {
            pending_settle: self.pending_settle.load(Ordering::Acquire),
            input_began_at_ms: self.input_began_at_ms.load(Ordering::Acquire),
            input_ended_at_ms: self.input_ended_at_ms.load(Ordering::Acquire),
            input_was_nav: self.input_was_nav.load(Ordering::Acquire),
            changed_at_ms: self.changed_at_ms.load(Ordering::Acquire),
            invalidated_at_ms: self.invalidated_at_ms.load(Ordering::Acquire),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SettleSnapshot {
    pending_settle: bool,
    input_began_at_ms: u64,
    input_ended_at_ms: u64,
    input_was_nav: bool,
    changed_at_ms: u64,
    invalidated_at_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettleStep {
    Done,
    Wait(Duration),
}

fn evaluate_settle(snap: SettleSnapshot, now_ms: u64) -> SettleStep {
    if !snap.pending_settle || snap.input_began_at_ms == 0 {
        return SettleStep::Done;
    }
    let ref_ms = snap.input_ended_at_ms.max(snap.input_began_at_ms);
    let since_input = now_ms.saturating_sub(ref_ms);
    let cap_ms = if snap.input_was_nav { MAX_SETTLE_NAV_MS } else { MAX_SETTLE_NORMAL_MS };
    if since_input > RECENT_INPUT_WINDOW_MS || since_input >= cap_ms {
        return SettleStep::Done;
    }
    if snap.changed_at_ms < snap.input_began_at_ms {
        if since_input >= INITIAL_CHANGE_WAIT_MS {
            return SettleStep::Done;
        }
        let rem = INITIAL_CHANGE_WAIT_MS.saturating_sub(since_input).min(cap_ms - since_input);
        return SettleStep::Wait(Duration::from_millis(rem.clamp(1, POLL_SLICE_MS)));
    }
    let quiet_ms = if snap.input_was_nav || snap.invalidated_at_ms >= snap.input_began_at_ms {
        QUIET_NAV_MS
    } else {
        QUIET_NORMAL_MS
    };
    let quiet_for = now_ms.saturating_sub(snap.changed_at_ms);
    if quiet_for >= quiet_ms {
        return SettleStep::Done;
    }
    let rem = quiet_ms.saturating_sub(quiet_for).min(cap_ms - since_input);
    SettleStep::Wait(Duration::from_millis(rem.clamp(1, POLL_SLICE_MS)))
}

fn is_sharing_pill_element(element: AXUIElementRef) -> bool {
    if element.is_null() {
        return false;
    }
    let Some(attr) = cf_string("AXIdentifier") else {
        return false;
    };
    let mut raw: *const c_void = ptr::null();
    // SAFETY: Bounded 5 ms single-attribute read on a live AXUIElementRef.
    let err = unsafe {
        let _ = AXUIElementSetMessagingTimeout(element, 0.005);
        AXUIElementCopyAttributeValue(element, attr.as_ptr(), &raw mut raw)
    };
    if err != K_AX_ERROR_SUCCESS {
        return false;
    }
    CfRef::from_owned(raw).and_then(|v| cf_string_to_rust(v.as_ptr())).as_deref() == Some(SHARING_PILL_NAME)
}

const WATCH_NOTIFICATIONS: &[&str] = &[
    "AXWindowCreated", "AXSheetCreated", "AXDialogCreated", "AXFocusedWindowChanged",
    "AXFocusedUIElementChanged", "AXApplicationActivated", "AXApplicationDeactivated",
    "AXWindowMoved", "AXWindowResized", "AXMoved", "AXResized", "AXTitleChanged", "AXUIElementDestroyed",
];

struct WatchTarget {
    window: CfRef,
    id: u64,
    focused: AtomicBool,
    changes: Arc<WindowSignals>,
}

impl WatchTarget {
    fn record(&self, name: &str, element: AXUIElementRef) {
        if element.is_null() {
            return;
        }
        // SAFETY: both references are live for the callback, even when the window has just closed.
        let same = unsafe { super::ffi::CFEqual(element, self.window.as_ptr()) != 0 };
        set_ax_timeout_secs(element, 0.015);
        let change = match name {
            "AXUIElementDestroyed" if same => WindowChange::Closed,
            "AXMoved" | "AXResized" | "AXWindowMoved" | "AXWindowResized" if same => WindowChange::Bounds,
            "AXTitleChanged" if same => WindowChange::Title,
            "AXApplicationActivated" | "AXApplicationDeactivated" if self.focused.load(Ordering::Relaxed) => WindowChange::Focus,
            "AXFocusedWindowChanged" if self.focused.swap(same, Ordering::Relaxed) || same => WindowChange::Focus,
            "AXFocusedUIElementChanged" if super::ax::element_window_id(element) == Some(self.id) => WindowChange::Focus,
            "AXSheetCreated" | "AXWindowCreated" | "AXDialogCreated" => {
                let sheet = name == "AXSheetCreated" || copy_ax_string(element, "AXRole").as_deref() == Some("AXSheet");
                if sheet {
                    if let Some(parent) = copy_ax_ui_element(element, "AXParent")
                        && ax_window_id(parent.as_ptr()).is_some_and(|id| id != self.id)
                    {
                        return;
                    }
                } else if copy_ax_bool_or_int(element, "AXModal") != Some(true) && name != "AXDialogCreated" {
                    return;
                }
                WindowChange::Modal
            }
            _ => return,
        };
        self.changes.notify(change);
    }
}

impl WindowSignals {
    pub(crate) fn attach(self: &Arc<Self>, pid: u32, id: u64) -> Result<Box<dyn Send>, DriverError> {
        let window = super::ax::find_ax_window(pid, id)
            .ok_or_else(|| DriverError::new("watch requires an accessible window"))?;
        let focused = AtomicBool::new(super::ax::ax_focused_window_id(pid) == Some(id));
        let target = WatchTarget { window, id, focused, changes: Arc::clone(self) };
        let observer = AxObserverHandle::start(pid, Some(target));
        if observer.state.attach_failed.load(Ordering::Acquire)
            || !observer.run_loop.lock().is_ok_and(|rl| rl.is_some())
        {
            return Err(DriverError::refused(RefusalCode::PermissionDenied, "could not subscribe to window notifications"));
        }
        let stream = super::sck::FrameStream::start(pid, u32::try_from(id).map_err(|_| DriverError::new("invalid CGWindowID"))?, self)?;
        Ok(Box::new((observer, stream)))
    }
}

struct ObserverCallbackCtx {
    watch: Option<WatchTarget>,
    state: Arc<ObserverState>,
    stop_flag: Arc<AtomicBool>,
}

extern "C" fn ax_observer_callback(
    _observer: AXObserverRef,
    element: AXUIElementRef,
    notification: CFStringRef,
    refcon: *mut c_void,
) {
    if refcon.is_null() {
        return;
    }
    // SAFETY: `refcon` points to heap-pinned `ObserverCallbackCtx` live until observer removal.
    let ctx = unsafe { &*(refcon.cast::<ObserverCallbackCtx>()) };
    if ctx.stop_flag.load(Ordering::Acquire) {
        return;
    }
    let Some(name) = cf_string_to_rust(notification) else {
        return;
    };
    if let Some(watch) = &ctx.watch {
        watch.record(&name, element);
        return;
    }
    if matches!(
        name.as_str(),
        "AXWindowCreated" | "AXFocusedWindowChanged" | "AXLayoutChanged" | "AXMoved" | "AXResized" | "AXTitleChanged"
    ) && is_sharing_pill_element(element)
    {
        return;
    }
    ctx.state.record_notification(&name, monotonic_ms());
}

struct AxObserverHandle {
    worker: Option<thread::JoinHandle<()>>,
    state: Arc<ObserverState>,
    stop_flag: Arc<AtomicBool>,
    run_loop: Arc<Mutex<Option<CfRef>>>,
}

impl AxObserverHandle {
    fn start(pid: u32, watch: Option<WatchTarget>) -> Self {
        let watching = watch.is_some();
        let state = Arc::new(ObserverState::default());
        let stop_flag = Arc::new(AtomicBool::new(false));
        let run_loop: Arc<Mutex<Option<CfRef>>> = Arc::new(Mutex::new(None));
        let Ok(pid_i32) = i32::try_from(pid) else {
            state.attach_failed.store(true, Ordering::Release);
            return Self { state, stop_flag, run_loop, worker: None };
        };
        let ready = Arc::new((Mutex::new(false), Condvar::new()));
        let (state_bg, stop_bg, rl_bg, ready_bg) =
            (Arc::clone(&state), Arc::clone(&stop_flag), Arc::clone(&run_loop), Arc::clone(&ready));

        let spawned = thread::Builder::new().name(format!("computah-ax-obs-{pid}")).spawn(move || {
            let signal_ready = || {
                if let Ok(mut g) = ready_bg.0.lock() {
                    *g = true;
                    ready_bg.1.notify_all();
                }
            };
            let mut raw_obs: AXObserverRef = ptr::null_mut();
            // SAFETY: Creates an owned (+1) AXObserver for `pid_i32`.
            let observer = (unsafe { AXObserverCreate(pid_i32, ax_observer_callback, &raw mut raw_obs) }
                == K_AX_ERROR_SUCCESS)
                .then(|| CfRef::from_owned(raw_obs.cast_const()))
                .flatten();
            // SAFETY: Creates an owned (+1) application AXUIElementRef for `pid_i32`.
            let app_el = CfRef::from_owned(unsafe { AXUIElementCreateApplication(pid_i32) });
            let (Some(observer), Some(app_el)) = (observer, app_el) else {
                state_bg.attach_failed.store(true, Ordering::Release);
                signal_ready();
                return;
            };
            // Bound subscription IPC so a hung/beachballing app cannot stall teardown or startup.
            // SAFETY: `app_el` is a live owned AXUIElementRef.
            unsafe {
                let _ = AXUIElementSetMessagingTimeout(app_el.as_ptr(), 0.25);
            }
            let names = if watching { WATCH_NOTIFICATIONS } else { AX_NOTIFICATIONS };
            let ctx = Box::new(ObserverCallbackCtx { watch, state: Arc::clone(&state_bg), stop_flag: Arc::clone(&stop_bg) });
            let ctx_ptr: *mut ObserverCallbackCtx = (&raw const *ctx).cast_mut();
            let mut subscribed: Vec<CfRef> = Vec::with_capacity(names.len());
            for &notif in names {
                if stop_bg.load(Ordering::Acquire) {
                    break;
                }
                if let Some(cf_notif) = cf_string(notif) {
                    // SAFETY: `observer`, `app_el`, `cf_notif`, and pinned `ctx_ptr` are live.
                    let err = unsafe {
                        AXObserverAddNotification(observer.as_mut_ptr(), app_el.as_ptr(), cf_notif.as_ptr(), ctx_ptr.cast())
                    };
                    if err == K_AX_ERROR_SUCCESS {
                        subscribed.push(cf_notif);
                    }
                }
            }
            // SAFETY: Borrowed run-loop source owned by `observer`.
            let source = (!subscribed.is_empty() && !stop_bg.load(Ordering::Acquire))
                .then(|| unsafe { AXObserverGetRunLoopSource(observer.as_mut_ptr()) })
                .filter(|s| !s.is_null());
            if let Some(source) = source {
                // SAFETY: Registers and later removes `source` on this thread's own CFRunLoop.
                unsafe {
                    let rl = CFRunLoopGetCurrent();
                    if let (Some(retained), Ok(mut g)) = (CfRef::retain_borrowed(rl.cast_const()), rl_bg.lock()) {
                        *g = Some(retained);
                    }
                    CFRunLoopAddSource(rl, source, kCFRunLoopDefaultMode);
                    signal_ready();
                    while !stop_bg.load(Ordering::Acquire) {
                        CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.2, 0);
                    }
                    CFRunLoopRemoveSource(rl, source, kCFRunLoopDefaultMode);
                    if let Ok(mut g) = rl_bg.lock() {
                        *g = None;
                    }
                }
            } else {
                state_bg.attach_failed.store(true, Ordering::Release);
                signal_ready();
            }
            for cf_notif in &subscribed {
                // SAFETY: Removes registered notifications before dropping `observer` and `ctx`.
                unsafe {
                    let _ = AXObserverRemoveNotification(observer.as_mut_ptr(), app_el.as_ptr(), cf_notif.as_ptr());
                }
            }
            drop(observer);
            drop(app_el);
            drop(ctx);
        });

        if spawned.is_ok()
            && let Ok(guard) = ready.0.lock()
        {
            drop(ready.1.wait_timeout_while(guard, STARTUP_WAIT, |done| !*done));
        } else if spawned.is_err() {
            state.attach_failed.store(true, Ordering::Release);
        }
        Self { state, stop_flag, run_loop, worker: spawned.ok().filter(|_| watching) }
    }

    fn stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(rl) = self.run_loop.lock().ok().and_then(|mut g| g.take()) {
            // SAFETY: `rl` is CFRetain-owned; `CFRunLoopStop` wakes the detached observer thread.
            unsafe { CFRunLoopStop(rl.as_mut_ptr()) };
        }
    }
}

impl Drop for AxObserverHandle {
    fn drop(&mut self) {
        self.stop();
        if let Some(worker) = self.worker.take() {
            drop(worker.join());
        }
    }
}

#[derive(Default)]
pub(super) struct AxObserverRegistry {
    handles: Mutex<HashMap<u32, AxObserverHandle>>,
}

impl AxObserverRegistry {
    fn state_for_pid(&self, pid: u32) -> (Arc<ObserverState>, Arc<AtomicBool>) {
        if let Ok(map) = self.handles.lock()
            && let Some(existing) = map.get(&pid)
        {
            return (Arc::clone(&existing.state), Arc::clone(&existing.stop_flag));
        }
        // Start outside `handles` lock so a 250 ms attach wait never serializes other PIDs.
        let handle = AxObserverHandle::start(pid, None);
        let pair = (Arc::clone(&handle.state), Arc::clone(&handle.stop_flag));
        let displaced = self.handles.lock().ok().and_then(|mut map| {
            if let Some(existing) = map.get(&pid) {
                return Some((handle, Some((Arc::clone(&existing.state), Arc::clone(&existing.stop_flag)))));
            }
            map.insert(pid, handle);
            None
        });
        if let Some((unused, existing_pair)) = displaced {
            drop(unused);
            if let Some(p) = existing_pair {
                return p;
            }
        }
        pair
    }

    pub(super) fn note_input(&self, pid: u32, was_navigation: bool) {
        let (state, _) = self.state_for_pid(pid);
        let now = monotonic_ms();
        state.input_was_nav.store(was_navigation, Ordering::Release);
        state.input_began_at_ms.store(now, Ordering::Release);
        state.input_ended_at_ms.store(now, Ordering::Release);
        state.pending_settle.store(true, Ordering::Release);
    }

    pub(super) fn note_input_finished(&self, pid: u32, delivered: bool) {
        let state = self.handles.lock().ok().and_then(|map| map.get(&pid).map(|h| Arc::clone(&h.state)));
        if let Some(state) = state {
            if delivered {
                state.input_ended_at_ms.store(monotonic_ms(), Ordering::Release);
            } else {
                state.pending_settle.store(false, Ordering::Release);
            }
        }
    }

    pub(super) fn is_menu_open(&self, pid: u32) -> bool {
        self.handles.lock().ok().and_then(|m| m.get(&pid).map(|h| h.state.menu_open.load(Ordering::Acquire))).unwrap_or(false)
    }

    pub(super) fn settle_after_input(&self, pid: u32) {
        let (state, stop_flag) = self.state_for_pid(pid);
        if state.attach_failed.load(Ordering::Acquire) {
            state.pending_settle.store(false, Ordering::Release);
            return;
        }
        if !state.pending_settle.load(Ordering::Acquire) || state.input_began_at_ms.load(Ordering::Acquire) == 0 {
            return;
        }
        loop {
            if stop_flag.load(Ordering::Acquire) || check_fence().is_err() {
                break;
            }
            let snap = state.snapshot();
            match evaluate_settle(snap, monotonic_ms()) {
                SettleStep::Done => {
                    if state.input_began_at_ms.load(Ordering::Acquire) == snap.input_began_at_ms {
                        state.pending_settle.store(false, Ordering::Release);
                    }
                    break;
                }
                SettleStep::Wait(dur) => thread::sleep(dur),
            }
        }
    }

    pub(super) fn stop_pid(&self, pid: u32) {
        drop(self.handles.lock().ok().and_then(|mut map| map.remove(&pid)));
    }

    pub(super) fn stop_all(&self) {
        let handles: Vec<AxObserverHandle> =
            self.handles.lock().ok().map(|mut map| map.drain().map(|(_, h)| h).collect()).unwrap_or_default();
        drop(handles);
    }
}

impl Drop for AxObserverRegistry {
    fn drop(&mut self) {
        self.stop_all();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        INITIAL_CHANGE_WAIT_MS, MAX_SETTLE_NAV_MS, MAX_SETTLE_NORMAL_MS, ObserverState, POLL_SLICE_MS, QUIET_NAV_MS,
        QUIET_NORMAL_MS, SettleSnapshot, SettleStep, evaluate_settle,
    };

    #[test]
    fn settle_waits_for_initial_change_quiet_windows_caps_and_long_inputs() {
        let base = SettleSnapshot {
            pending_settle: true,
            input_began_at_ms: 1_000,
            input_ended_at_ms: 1_000,
            input_was_nav: false,
            changed_at_ms: 500,
            invalidated_at_ms: 0,
        };
        assert_eq!(evaluate_settle(base, 1_000), SettleStep::Wait(Duration::from_millis(POLL_SLICE_MS)));
        assert_eq!(evaluate_settle(base, 1_000 + INITIAL_CHANGE_WAIT_MS), SettleStep::Done);

        // Quiet windows: 150 ms normal vs 300 ms nav/structural.
        let changed = SettleSnapshot { changed_at_ms: 1_050, ..base };
        assert_eq!(evaluate_settle(changed, 1_050 + QUIET_NORMAL_MS), SettleStep::Done);
        assert_eq!(evaluate_settle(SettleSnapshot { input_was_nav: true, ..changed }, 1_050 + QUIET_NORMAL_MS), SettleStep::Wait(Duration::from_millis(POLL_SLICE_MS)));
        assert_eq!(evaluate_settle(SettleSnapshot { invalidated_at_ms: 1_050, ..changed }, 1_050 + QUIET_NAV_MS), SettleStep::Done);

        // Long input (>2 s typing) still settles relative to input_ended_at_ms.
        let long_type = SettleSnapshot { input_began_at_ms: 1_000, input_ended_at_ms: 4_500, changed_at_ms: 4_520, ..base };
        assert_eq!(evaluate_settle(long_type, 4_550), SettleStep::Wait(Duration::from_millis(POLL_SLICE_MS)));
        assert_eq!(evaluate_settle(long_type, 4_520 + QUIET_NORMAL_MS), SettleStep::Done);

        // Caps at 1.0 s normal / 1.5 s nav; non-pending is 0 ms.
        assert_eq!(evaluate_settle(SettleSnapshot { changed_at_ms: 1_000 + MAX_SETTLE_NORMAL_MS - 5, ..base }, 1_000 + MAX_SETTLE_NORMAL_MS), SettleStep::Done);
        assert_eq!(evaluate_settle(SettleSnapshot { input_was_nav: true, changed_at_ms: 1_000 + MAX_SETTLE_NAV_MS - 5, ..base }, 1_000 + MAX_SETTLE_NAV_MS), SettleStep::Done);
        assert_eq!(evaluate_settle(SettleSnapshot { pending_settle: false, ..changed }, 1_060), SettleStep::Done);

        let st = ObserverState::default();
        st.record_notification("AXMenuOpened", 10);
        assert!(st.menu_open.load(std::sync::atomic::Ordering::Acquire));
        st.record_notification("AXMenuClosed", 20);
        assert!(!st.menu_open.load(std::sync::atomic::Ordering::Acquire));
    }
}
