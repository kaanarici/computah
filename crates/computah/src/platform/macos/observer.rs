//! Event-driven per-PID `AXObserver` settle engine for macOS.

#![allow(unsafe_code, reason = "isolated macOS Accessibility AXObserver & CFRunLoop FFI")]

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::ax_filters::{copy_ax_element, copy_ax_ui_element};
use super::capture::{WaitFrame, wait_frame};
use super::cf_helpers::{cf_string, cf_string_to_rust};
use super::ffi::{
    AXObserverAddNotification, AXObserverCreate, AXObserverGetRunLoopSource, AXObserverRef,
    AXObserverRemoveNotification, AXUIElementCopyAttributeValue, AXUIElementCreateApplication, AXUIElementRef,
    AXUIElementSetMessagingTimeout, CFRunLoopAddSource, CFRunLoopGetCurrent, CFRunLoopRemoveSource, CFRunLoopRunInMode,
    CFRunLoopStop, CFStringRef, CfRef, K_AX_ERROR_SUCCESS, kCFRunLoopDefaultMode,
};
use crate::driver::RevocationFence;
use crate::lease::LeaseRecord;

const AX_NOTIFICATIONS: &[&str] = &[
    "AXWindowCreated",
    "AXSheetCreated",
    "AXFocusedWindowChanged",
    "AXFocusedUIElementChanged",
    "AXValueChanged",
    "AXSelectedChildrenChanged",
    "AXSelectedChildrenMoved",
    "AXSelectedRowsChanged",
    "AXSelectedCellsChanged",
    "AXRowCountChanged",
    "AXSelectedTextChanged",
    "AXLayoutChanged",
    "AXMoved",
    "AXResized",
    "AXTitleChanged",
    "AXUIElementDestroyed",
    "AXMenuOpened",
    "AXMenuClosed",
];

const SHARING_PILL_NAME: &str = "WindowSharingSessionButton";
const STARTUP_WAIT: Duration = Duration::from_millis(250);
const NORMAL: Duration = Duration::from_millis(200);
const NAVIGATION: Duration = Duration::from_millis(1_500);
const FRAME_INTERVAL: Duration = Duration::from_millis(16);

#[derive(Default)]
struct ObserverState {
    events: Mutex<Events>,
    wake: Condvar,
    menu_open: AtomicBool,
}

#[derive(Default, Clone, Copy)]
struct Events {
    sequence: u64,
    dialog: u64,
}

impl ObserverState {
    fn record_notification(&self, name: &str) {
        let Ok(mut events) = self.events.lock() else { return };
        events.sequence += 1;
        match name {
            "AXMenuOpened" => self.menu_open.store(true, Ordering::Release),
            "AXMenuClosed" => self.menu_open.store(false, Ordering::Release),
            "AXWindowCreated" | "AXFocusedWindowChanged" | "AXSheetCreated" => events.dialog += 1,
            _ => {}
        }
        self.wake.notify_all();
    }
}

// Compare focus and selection without retaining field contents or reading AXValue.
#[derive(PartialEq)]
struct Focus {
    window: usize,
    element: Option<usize>,
    selection: Option<usize>,
}

fn focus(pid: u32) -> Option<Focus> {
    let pid = i32::try_from(pid).ok()?;
    // SAFETY: Owned app handle, bounded read-only AX calls on live objects.
    let app = CfRef::from_owned(unsafe { AXUIElementCreateApplication(pid) })?;
    // SAFETY: All handles are retained across the synchronous reads and hashes.
    unsafe {
        AXUIElementSetMessagingTimeout(app.as_ptr(), 0.005);
        let window = copy_ax_ui_element(app.as_ptr(), "AXFocusedWindow")?;
        let element = copy_ax_ui_element(app.as_ptr(), "AXFocusedUIElement");
        let selection = element.as_ref().and_then(|el| {
            AXUIElementSetMessagingTimeout(el.as_ptr(), 0.005);
            copy_ax_element(el.as_ptr(), "AXSelectedTextRange")
        });
        Some(Focus {
            window: super::ffi::CFHash(window.as_ptr()),
            element: element.map(|el| super::ffi::CFHash(el.as_ptr())),
            selection: selection.map(|v| super::ffi::CFHash(v.as_ptr())),
        })
    }
}

pub(super) struct Pending {
    window_id: u64,
    fence: RevocationFence,
    events: Events,
    menu: bool,
    focus: Option<Focus>,
    frame: Option<WaitFrame>,
    navigation: bool,
    ended: Instant,
}

impl Pending {
    fn deadline(&self, events: Events, limit: Instant) -> Instant {
        let extended = self.navigation || events.dialog != self.events.dialog;
        limit.min(self.ended + if extended { NAVIGATION } else { NORMAL })
    }

    fn wait(self, state: &ObserverState, stop: &AtomicBool, pid: u32, limit: Instant) {
        let mut seen = self.events.sequence;
        let mut next_sample = Instant::now();
        while !stop.load(Ordering::Acquire) && !self.fence.is_revoked() {
            let Ok(events) = state.events.lock() else { return };
            let deadline = self.deadline(*events, limit);
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            if events.sequence == seen && now < next_sample {
                drop(state.wake.wait_timeout(events, next_sample.min(deadline) - now));
                continue;
            }
            let notified = events.sequence != seen;
            seen = events.sequence;
            drop(events);
            if notified
                && (state.menu_open.load(Ordering::Acquire) != self.menu
                    || focus(pid).is_some_and(|current| Some(current) != self.focus))
            {
                return;
            }
            if now >= next_sample {
                if let Some(before) = &self.frame
                    && let Some(after) = wait_frame(pid, self.window_id, deadline)
                    && before.repainted(&after)
                {
                    return;
                }
                next_sample = Instant::now() + FRAME_INTERVAL;
            }
        }
    }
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

struct ObserverCallbackCtx {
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
    if matches!(
        name.as_str(),
        "AXWindowCreated" | "AXFocusedWindowChanged" | "AXLayoutChanged" | "AXMoved" | "AXResized" | "AXTitleChanged"
    ) && is_sharing_pill_element(element)
    {
        return;
    }
    ctx.state.record_notification(&name);
}

struct AxObserverHandle {
    state: Arc<ObserverState>,
    stop_flag: Arc<AtomicBool>,
    run_loop: Arc<Mutex<Option<CfRef>>>,
}

impl AxObserverHandle {
    fn start(pid: u32) -> Self {
        let state = Arc::new(ObserverState::default());
        let stop_flag = Arc::new(AtomicBool::new(false));
        let run_loop: Arc<Mutex<Option<CfRef>>> = Arc::new(Mutex::new(None));
        let Ok(pid_i32) = i32::try_from(pid) else {
            return Self { state, stop_flag, run_loop };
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
                signal_ready();
                return;
            };
            // Bound subscription IPC so a hung/beachballing app cannot stall teardown or startup.
            // SAFETY: `app_el` is a live owned AXUIElementRef.
            unsafe {
                let _ = AXUIElementSetMessagingTimeout(app_el.as_ptr(), 0.25);
            }
            let ctx = Box::new(ObserverCallbackCtx { state: Arc::clone(&state_bg), stop_flag: Arc::clone(&stop_bg) });
            let ctx_ptr: *mut ObserverCallbackCtx = (&raw const *ctx).cast_mut();
            let mut subscribed: Vec<CfRef> = Vec::with_capacity(AX_NOTIFICATIONS.len());
            for &notif in AX_NOTIFICATIONS {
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
        }
        Self { state, stop_flag, run_loop }
    }

    fn stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
        self.state.wake.notify_all();
        if let Some(rl) = self.run_loop.lock().ok().and_then(|mut g| g.take()) {
            // SAFETY: `rl` is CFRetain-owned; `CFRunLoopStop` wakes the detached observer thread.
            unsafe { CFRunLoopStop(rl.as_mut_ptr()) };
        }
    }
}

impl Drop for AxObserverHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Default)]
pub(super) struct AxObserverRegistry {
    handles: Mutex<HashMap<u32, AxObserverHandle>>,
    pending: Mutex<HashMap<String, Pending>>,
}

impl AxObserverRegistry {
    fn state_for_pid(&self, pid: u32) -> (Arc<ObserverState>, Arc<AtomicBool>) {
        if let Ok(map) = self.handles.lock()
            && let Some(existing) = map.get(&pid)
        {
            return (Arc::clone(&existing.state), Arc::clone(&existing.stop_flag));
        }
        // Start outside `handles` lock so a 250 ms attach wait never serializes other PIDs.
        let handle = AxObserverHandle::start(pid);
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

    pub(super) fn arm(
        &self,
        lease: &LeaseRecord,
        window_id: u64,
        navigation: bool,
        fence: &RevocationFence,
    ) -> Pending {
        self.cancel(&lease.lease_id);
        let pid = lease.app.pid;
        let (state, _) = self.state_for_pid(pid);
        let frame = wait_frame(pid, window_id, Instant::now() + Duration::from_millis(32));
        let focus = focus(pid);
        Pending {
            window_id,
            fence: fence.clone(),
            navigation,
            focus,
            frame,
            events: state.events.lock().map(|e| *e).unwrap_or_default(),
            menu: state.menu_open.load(Ordering::Acquire),
            ended: Instant::now(),
        }
    }

    pub(super) fn finish(&self, lease: &LeaseRecord, mut input: Pending) {
        input.ended = Instant::now();
        if let Ok(mut map) = self.pending.lock()
            && !input.fence.is_revoked()
        {
            map.insert(lease.lease_id.clone(), input);
        }
    }

    pub(super) fn cancel(&self, lease_id: &str) {
        if let Ok(mut map) = self.pending.lock() {
            map.remove(lease_id);
        }
    }

    pub(super) fn is_menu_open(&self, pid: u32) -> bool {
        self.handles
            .lock()
            .ok()
            .and_then(|m| m.get(&pid).map(|h| h.state.menu_open.load(Ordering::Acquire)))
            .unwrap_or(false)
    }

    pub(super) fn settle_after_input(&self, lease: &LeaseRecord, window_id: Option<u64>, ms: u64) -> bool {
        let limit = Instant::now() + Duration::from_millis(ms.min(1500));
        let input = self.pending.lock().ok().and_then(|mut map| {
            let input = map.get(&lease.lease_id)?;
            if window_id.is_some_and(|id| id != input.window_id) {
                return None;
            }
            map.remove(&lease.lease_id)
        });
        let Some(input) = input else { return false };
        let pid = lease.app.pid;
        let handle = self
            .handles
            .lock()
            .ok()
            .and_then(|map| map.get(&pid).map(|h| (h.state.clone(), h.stop_flag.clone())));
        if let Some((state, stop)) = handle {
            input.wait(&state, &stop, pid, limit);
        }
        true
    }

    pub(super) fn stop_pid(&self, pid: u32) {
        drop(self.handles.lock().ok().and_then(|mut map| map.remove(&pid)));
    }

    pub(super) fn stop_all(&self) {
        let handles: Vec<AxObserverHandle> = self
            .handles
            .lock()
            .ok()
            .map(|mut map| map.drain().map(|(_, h)| h).collect())
            .unwrap_or_default();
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
    use super::*;

    fn pending(ended: Instant) -> Pending {
        Pending {
            window_id: 1,
            fence: RevocationFence::new(),
            events: Events::default(),
            menu: false,
            focus: None,
            frame: None,
            navigation: false,
            ended,
        }
    }

    #[test]
    fn silence_waits_until_the_caller_limit_but_revocation_does_not_wait() {
        let state = ObserverState::default();
        let stopped = AtomicBool::new(false);
        let now = Instant::now();
        let limit = now + Duration::from_millis(25);
        pending(now).wait(&state, &stopped, 0, limit);
        assert!(Instant::now() >= limit);

        let now = Instant::now();
        let mut input = pending(now);
        input.navigation = true;
        input.fence.revoke();
        input.wait(&state, &stopped, 0, now + NAVIGATION);
        assert!(now.elapsed() < NORMAL);
    }

    #[test]
    fn settle_caps_are_relative_to_input_completion_and_dialog_notifications_extend_them() {
        let state = ObserverState::default();
        let ended = Instant::now();
        let mut input = pending(ended);
        let limit = ended + Duration::from_secs(2);
        assert_eq!(
            input.deadline(Events::default(), limit),
            ended + Duration::from_millis(200)
        );
        state.record_notification("AXMenuOpened");
        assert!(state.menu_open.load(Ordering::Acquire));
        state.record_notification("AXMenuClosed");
        assert!(!state.menu_open.load(Ordering::Acquire));
        state.record_notification("AXFocusedWindowChanged");
        let events = *state.events.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(input.deadline(events, limit), ended + NAVIGATION);
        input.navigation = true;
        assert_eq!(input.deadline(Events::default(), limit), ended + NAVIGATION);
        assert_eq!(input.deadline(events, ended + FRAME_INTERVAL), ended + FRAME_INTERVAL);
    }

}
