//! Activity-scoped macOS background focus preservation, synthetic activation lifecycle,
//! `CPSReleaseKeyFocus` interception, Z-order restore, and `make_key`.

#![allow(unsafe_code, reason = "isolated macOS CoreGraphics/AppKit/AX focus preservation FFI")]

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::{Duration, Instant};

use crate::driver::RevocationFence;
use crate::platform::foreground_lease::foreground_is_held;
use crate::protocol::{MouseButton, Rect};
use crate::receipt::{ActionEffect, RefusalCode};

use super::ax::{copy_ax_element, find_ax_window};
use super::ax_filters::read_activation_point;
use super::cf_helpers::{ax_window_id, cf_dict_get, cf_number_i64, cf_string, frontmost_application_pid, optional_spis};
use super::fence::{active_fence, check_fence};
use super::ffi::{
    AXUIElementCreateApplication, AXUIElementPerformAction, AXUIElementSetAttributeValue,
    AXUIElementSetMessagingTimeout, CFArrayGetCount, CFArrayGetTypeID, CFArrayGetValueAtIndex, CFGetTypeID,
    CGEventPostToPid, CGEventRef, CGEventSetIntegerValueField, CGPoint, CGWindowListCopyWindowInfo, CfRef,
    COMPUTAH_SYNTHETIC_EVENT_MAGIC, GetProcessForPID, K_CG_EVENT_APPKIT_DEFINED,
    K_CG_EVENT_FOCUS_CHANGE, K_CG_EVENT_SOURCE_UNIX_PROCESS_ID, K_CG_EVENT_SOURCE_USER_DATA,
    K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS, K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY, ProcessSerialNumber,
    SUBTYPE_APP_ACTIVATED, SUBTYPE_APP_DEACTIVATED, SUBTYPE_FOCUS_GAINED, SUBTYPE_FOCUS_LOST, kCFBooleanTrue,
};
use super::focus_tap::{FocusShared, MutationTap, release_key_focus};
pub use super::focus_tap::{FocusTapDecision, drive_key_focus_claim_for_test, evaluate_focus_tap_event};
use super::objc_rt::{AutoreleasePool, ensure_appkit_loaded, objc_class, objc_msgSend, objc_sel};

const DEFAULT_DOUBLE_CLICK_INTERVAL: Duration = Duration::from_millis(500);
const MAKE_KEY_POLL_SLICE: Duration = Duration::from_millis(10);
const MAKE_KEY_POST_CLICK_SETTLE: Duration = Duration::from_millis(25);
const Z_ORDER_AX_TIMEOUT_SECS: f32 = 0.05;
const SESSION_IDLE_TIMEOUT_MS: u64 = 400;

const SESSION_STATE_RUNNING: u8 = 0;
const SESSION_STATE_STOPPING: u8 = 1;
const SESSION_STATE_STOPPED: u8 = 2;

fn monotonic_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    let elapsed = START.get_or_init(Instant::now).elapsed().as_millis();
    u64::try_from(elapsed).unwrap_or(u64::MAX - 1).saturating_add(1)
}

fn next_session_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn synthetic_focus_pids() -> &'static Mutex<HashSet<u32>> {
    static PIDS: OnceLock<Mutex<HashSet<u32>>> = OnceLock::new();
    PIDS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn primed_key_windows() -> &'static Mutex<HashSet<(u32, u64)>> {
    static WINDOWS: OnceLock<Mutex<HashSet<(u32, u64)>>> = OnceLock::new();
    WINDOWS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn is_key_window_primed(pid: u32, window_id: u64) -> bool {
    primed_key_windows().lock().ok().is_some_and(|guard| guard.contains(&(pid, window_id)))
}

fn mark_key_window_primed(pid: u32, window_id: u64) {
    if let Ok(mut guard) = primed_key_windows().lock() {
        guard.insert((pid, window_id));
    }
}

pub(super) fn clear_primed_key_windows_for_pid(pid: u32) {
    if let Ok(mut guard) = primed_key_windows().lock() {
        guard.retain(|(p, _)| *p != pid);
    }
}

pub(super) fn clear_all_primed_key_windows() {
    if let Ok(mut guard) = primed_key_windows().lock() {
        guard.clear();
    }
}

/// Post synthetic activation (`type 13, subtype 1`) and optional key focus (`type 21, subtype 0x8000`)
/// to `target_pid`, stamped with `field 41 = self_pid`, and record `target_pid` for clean reset on stop.
/// Both posts pass the in-flight revocation fence.
pub(super) fn prepare_window(target_pid: u32, window_id: u64, key_focus: bool) -> Result<(), ActionEffect> {
    let Ok(pid_i32) = i32::try_from(target_pid) else {
        return Ok(());
    };
    let win_num = isize::try_from(window_id).unwrap_or(0);
    let activated =
        post_synthetic_other_event(pid_i32, K_CG_EVENT_APPKIT_DEFINED, 0xc0000, win_num, SUBTYPE_APP_ACTIVATED, true)?;
    if activated && let Ok(mut guard) = synthetic_focus_pids().lock() {
        guard.insert(target_pid);
    }
    if key_focus {
        post_synthetic_other_event(pid_i32, K_CG_EVENT_FOCUS_CHANGE, 0, 0, SUBTYPE_FOCUS_GAINED as i16, true)?;
    }
    Ok(())
}

/// Reset synthetic focus on `pid` by posting `(type 21, subtype 0x4000)` + `(type 13, subtype 2)`
/// if `pid` was synthetically activated, is still alive, and is NOT genuinely frontmost.
pub(super) fn reset_synthetic_focus(pid: u32) {
    evict_pid_lock(pid);
    if let Ok(mut guard) = primed_key_windows().lock() {
        guard.retain(|(p, _)| *p != pid);
    }
    let was_tracked = synthetic_focus_pids().lock().ok().is_some_and(|mut guard| guard.remove(&pid));
    if !was_tracked {
        return;
    }
    reset_synthetic_focus_pid_unchecked(pid);
}

/// Reset synthetic focus for all tracked background PIDs (invoked on driver drop/shutdown).
pub(super) fn reset_all_synthetic_focus() {
    evict_all_pid_locks();
    if let Ok(mut guard) = primed_key_windows().lock() {
        guard.clear();
    }
    let pids: Vec<u32> =
        synthetic_focus_pids().lock().ok().map(|mut guard| guard.drain().collect()).unwrap_or_default();
    for pid in pids {
        reset_synthetic_focus_pid_unchecked(pid);
    }
}

fn reset_synthetic_focus_pid_unchecked(pid: u32) {
    let Ok(pid_i32) = i32::try_from(pid) else {
        return;
    };
    // SAFETY: `kill(pid, 0)` checks liveness without delivering any signal.
    if unsafe { libc::kill(pid_i32, 0) } != 0 {
        return;
    }
    if frontmost_application_pid() == Some(pid) {
        return;
    }
    // Cleanup is never fenced: a revoked action must still hand focus back.
    drop(post_synthetic_other_event(pid_i32, K_CG_EVENT_FOCUS_CHANGE, 0, 0, SUBTYPE_FOCUS_LOST as i16, false));
    drop(post_synthetic_other_event(pid_i32, K_CG_EVENT_APPKIT_DEFINED, 0, 0, SUBTYPE_APP_DEACTIVATED, false));
}

/// Build an `NSEvent` "other" event and post its `CGEvent` to `target_pid`. With `fenced`, the
/// revocation fence is checked immediately before the post. `Ok(false)` = event not created.
fn post_synthetic_other_event(
    target_pid: i32,
    event_type: u32,
    modifier_flags: usize,
    window_num: isize,
    subtype: i16,
    fenced: bool,
) -> Result<bool, ActionEffect> {
    let _pool = AutoreleasePool::new();
    if !ensure_appkit_loaded() {
        return Ok(false);
    }
    // SAFETY: Calls documented `[NSEvent otherEventWithType:...]` and extracts its `CGEvent`,
    // stamping `field 41 = self_pid` before posting directly to `target_pid`.
    unsafe {
        let Some(cls_nsevent) = objc_class("NSEvent") else {
            return Ok(false);
        };
        let Some(sel_other) =
            objc_sel("otherEventWithType:location:modifierFlags:timestamp:windowNumber:context:subtype:data1:data2:")
        else {
            return Ok(false);
        };
        let Some(sel_cg_event) = objc_sel("CGEvent") else {
            return Ok(false);
        };
        let send_other: extern "C" fn(
            *mut c_void,
            *mut c_void,
            usize,
            CGPoint,
            usize,
            f64,
            isize,
            *mut c_void,
            i16,
            isize,
            isize,
        ) -> *mut c_void = std::mem::transmute(objc_msgSend as *const c_void);
        let ns_ev = send_other(
            cls_nsevent,
            sel_other,
            usize::try_from(event_type).unwrap_or(0),
            CGPoint { x: 0.0, y: 0.0 },
            modifier_flags,
            0.0,
            window_num,
            ptr::null_mut(),
            subtype,
            0,
            0,
        );
        if ns_ev.is_null() {
            return Ok(false);
        }
        let send_cg: extern "C" fn(*mut c_void, *mut c_void) -> CGEventRef =
            std::mem::transmute(objc_msgSend as *const c_void);
        let raw_cg = send_cg(ns_ev, sel_cg_event);
        let Some(cg_ev) = CfRef::retain_borrowed(raw_cg.cast_const()) else {
            return Ok(false);
        };
        CGEventSetIntegerValueField(
            cg_ev.as_mut_ptr(),
            K_CG_EVENT_SOURCE_UNIX_PROCESS_ID,
            i64::from(std::process::id()),
        );
        CGEventSetIntegerValueField(
            cg_ev.as_mut_ptr(),
            K_CG_EVENT_SOURCE_USER_DATA,
            COMPUTAH_SYNTHETIC_EVENT_MAGIC,
        );
        if fenced {
            check_fence()?;
        }
        super::foreground::record_self_input();
        CGEventPostToPid(target_pid, cg_ev.as_mut_ptr());
        Ok(true)
    }
}

/// Live qualification hook: build a real `NSEvent` type-21 focus event (`0x8000` gained or
/// `0x4000` lost) and post it to `pid`. Returns whether the event was created and posted.
#[must_use]
pub fn post_focus_event_for_test(pid: i32, gained: bool) -> bool {
    let subtype = if gained { SUBTYPE_FOCUS_GAINED } else { SUBTYPE_FOCUS_LOST };
    post_synthetic_other_event(pid, K_CG_EVENT_FOCUS_CHANGE, 0, 0, subtype as i16, false).unwrap_or(false)
}

/// Per-PID lock entry refcounted by owning `ThreadId` so nested calls on the same thread re-enter
/// cleanly while concurrent threads and separate OS processes strictly serialize.
struct ProcessPidLock {
    file: File,
    owner: Option<ThreadId>,
    refcount: usize,
}

fn pid_locks() -> &'static Mutex<HashMap<u32, ProcessPidLock>> {
    static LOCKS: OnceLock<Mutex<HashMap<u32, ProcessPidLock>>> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn evict_pid_lock(target_pid: u32) {
    let removed = pid_locks().lock().ok().and_then(|mut map| {
        if map.get(&target_pid).is_some_and(|e| e.refcount == 0) { map.remove(&target_pid) } else { None }
    });
    drop(removed);
}

fn evict_all_pid_locks() {
    let removed: Vec<ProcessPidLock> = pid_locks()
        .lock()
        .ok()
        .map(|mut map| {
            let idle: Vec<u32> = map.iter().filter_map(|(&p, e)| (e.refcount == 0).then_some(p)).collect();
            idle.into_iter().filter_map(|p| map.remove(&p)).collect()
        })
        .unwrap_or_default();
    drop(removed);
}

struct TargetPidLock {
    target_pid: u32,
}

impl TargetPidLock {
    const MAX_WAIT: Duration = Duration::from_millis(2_500);
    const POLL_SLICE: Duration = Duration::from_millis(5);

    fn acquire(target_pid: u32) -> Result<Option<Self>, ActionEffect> {
        let deadline = Instant::now() + Self::MAX_WAIT;
        let me = thread::current().id();
        loop {
            check_fence()?;
            let mut stale_fd = None;
            {
                let Ok(mut map) = pid_locks().lock() else {
                    return Ok(None);
                };
                if let Some(entry) = map.get_mut(&target_pid) {
                    if entry.refcount > 0 {
                        if entry.owner == Some(me) {
                            entry.refcount += 1;
                            return Ok(Some(Self { target_pid }));
                        }
                        // Another thread in this process holds the target PID lock: wait.
                    } else {
                        // SAFETY: `entry.file` is a valid open descriptor owned by this entry.
                        let rc = unsafe { libc::flock(entry.file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
                        if rc == 0 {
                            entry.owner = Some(me);
                            entry.refcount = 1;
                            return Ok(Some(Self { target_pid }));
                        }
                        let err = std::io::Error::last_os_error();
                        if err.raw_os_error() != Some(libc::EWOULDBLOCK) && err.raw_os_error() != Some(libc::EAGAIN) {
                            stale_fd = map.remove(&target_pid);
                        }
                    }
                } else {
                    drop(map);
                    let path = std::env::temp_dir().join(format!("computah-bg-pid-{target_pid}.lock"));
                    let Ok(file) = OpenOptions::new().create(true).read(true).write(true).truncate(false).open(&path)
                    else {
                        return Ok(None);
                    };
                    // SAFETY: `file` is a valid open descriptor for this check.
                    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
                    if rc == 0 {
                        if let Ok(mut map) = pid_locks().lock() {
                            if let Some(existing) = map.get_mut(&target_pid) {
                                if existing.refcount == 0 {
                                    existing.owner = Some(me);
                                    existing.refcount = 1;
                                    drop(map);
                                    drop(file);
                                    return Ok(Some(Self { target_pid }));
                                }
                            } else {
                                map.insert(target_pid, ProcessPidLock { file, owner: Some(me), refcount: 1 });
                                return Ok(Some(Self { target_pid }));
                            }
                        }
                        return Ok(None);
                    }
                    let err = std::io::Error::last_os_error();
                    if err.raw_os_error() != Some(libc::EWOULDBLOCK) && err.raw_os_error() != Some(libc::EAGAIN) {
                        return Ok(None);
                    }
                }
            }
            drop(stale_fd);
            if Instant::now() >= deadline {
                return Err(ActionEffect::refused(
                    RefusalCode::BackgroundUnavailable,
                    format!("another computah agent is currently mutating pid {target_pid}; retry shortly"),
                ));
            }
            thread::sleep(Self::POLL_SLICE);
        }
    }
}

impl Drop for TargetPidLock {
    fn drop(&mut self) {
        if let Ok(mut map) = pid_locks().lock()
            && let Some(entry) = map.get_mut(&self.target_pid)
        {
            entry.refcount = entry.refcount.saturating_sub(1);
            if entry.refcount == 0 {
                entry.owner = None;
                // SAFETY: Releases cross-process `flock` while keeping FD cached.
                unsafe {
                    let _ = libc::flock(entry.file.as_raw_fd(), libc::LOCK_UN);
                }
            }
        }
    }
}

struct ActiveFocusSession {
    id: u64,
    target_pid: u32,
    user_pid: u32,
    shared: Arc<FocusShared>,
    state: Arc<AtomicU8>,
    last_activity_ms: Arc<AtomicU64>,
    tap: MutationTap,
}

fn focus_sessions() -> &'static Mutex<HashMap<u32, Arc<ActiveFocusSession>>> {
    static SESSIONS: OnceLock<Mutex<HashMap<u32, Arc<ActiveFocusSession>>>> = OnceLock::new();
    SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn remove_session_if_matching(target_pid: u32, session_id: u64) -> Option<Arc<ActiveFocusSession>> {
    let mut map = focus_sessions().lock().ok()?;
    if map.get(&target_pid).is_some_and(|s| s.id == session_id) { map.remove(&target_pid) } else { None }
}

/// Flush any captured `0x4000` focus-lost events: if `user_pid` is genuinely frontmost and the
/// human did not take over, immediately tell it that it is key again (`0x8000`) and release
/// WindowServer key focus from `target_pid`; otherwise replay the captured loss.
fn flush_pending_focus_events(shared: &FocusShared, target_pid: u32, user_pid: u32, took_over: bool) {
    let live_front = frontmost_application_pid();
    let pending = shared.pending_loss.lock().map(|mut g| std::mem::take(&mut *g)).unwrap_or_default();
    for (recipient, ev) in pending {
        if u32::try_from(recipient).ok().is_some_and(|pid| live_front == Some(pid)) {
            if !took_over && Some(user_pid) == live_front {
                drop(post_synthetic_other_event(
                    recipient,
                    K_CG_EVENT_FOCUS_CHANGE,
                    0,
                    0,
                    SUBTYPE_FOCUS_GAINED as i16,
                    false,
                ));
                release_target_key_focus(target_pid);
            }
            continue;
        }
        if let Ok(pid) = u32::try_from(recipient) {
            clear_primed_key_windows_for_pid(pid);
        }
        super::foreground::record_self_input();
        // SAFETY: `ev` is an owned copy of the swallowed event; self-originated events pass straight through Tap 1.
        unsafe { CGEventPostToPid(recipient, ev.as_mut_ptr()) };
    }
}

/// Finalize focus state on session teardown (Tap 1 & Tap 2 already stopped).
/// Only restores focus if the user did not take over AND `user_pid` is still frontmost — never
/// yanks the user out of `target_pid` if they deliberately switched there while the session was idle.
fn finalize_session_focus(shared: &FocusShared, target_pid: u32, user_pid: u32) {
    let took_over = shared.user_took_over.load(Ordering::Acquire);
    let front = frontmost_application_pid();
    if !took_over && front == Some(user_pid) {
        let claim = shared.last_key_focus_claim.swap(0, Ordering::AcqRel);
        if claim != 0 {
            let _ = release_key_focus(claim);
        }
        restore_order(user_pid, target_pid, shared.already_above.load(Ordering::Acquire));
    }

    flush_pending_focus_events(shared, target_pid, user_pid, took_over);
    clear_primed_key_windows_for_pid(target_pid);
}

impl ActiveFocusSession {
    fn acquire(
        target_pid: u32,
        user_pid: u32,
        already_above: u64,
        action_fence: Option<RevocationFence>,
    ) -> Option<Arc<Self>> {
        let stale: Option<Arc<Self>> = {
            let mut map = focus_sessions().lock().ok()?;
            if let Some(existing) = map.get(&target_pid) {
                let reusable = existing.user_pid == user_pid
                    && existing.state.load(Ordering::Acquire) == SESSION_STATE_RUNNING
                    && !existing.shared.user_took_over.load(Ordering::Acquire)
                    && !existing.tap.is_stopped();
                if reusable {
                    existing.shared.active_scopes.fetch_add(1, Ordering::AcqRel);
                    existing.last_activity_ms.store(monotonic_ms(), Ordering::Release);
                    existing.shared.already_above.store(already_above, Ordering::Release);
                    existing.shared.set_action_fence(action_fence);
                    return Some(Arc::clone(existing));
                }
                map.remove(&target_pid)
            } else {
                None
            }
        };
        if let Some(old) = stale {
            old.stop_immediate();
        }

        let id = next_session_id();
        let shared = Arc::new(FocusShared::default());
        shared.active_scopes.store(1, Ordering::Release);
        shared.already_above.store(already_above, Ordering::Release);
        shared.set_action_fence(action_fence);
        let state = Arc::new(AtomicU8::new(SESSION_STATE_RUNNING));
        let last_activity_ms = Arc::new(AtomicU64::new(monotonic_ms()));

        let (shared_idle, state_idle, last_idle) =
            (Arc::clone(&shared), Arc::clone(&state), Arc::clone(&last_activity_ms));
        let should_idle_stop = move || {
            if shared_idle.user_took_over.load(Ordering::Acquire) {
                state_idle.store(SESSION_STATE_STOPPING, Ordering::Release);
                return true;
            }
            let wid = shared_idle.already_above.load(Ordering::Acquire);
            if shared_idle.active_scopes.load(Ordering::Acquire) > 0 {
                // While an action is in flight, only raise the user's window if target jumped above
                // it at layer 0 (never touch AXFrontmost mid-action, which can abort native popups).
                raise_user_window_if_target_jumped(user_pid, target_pid, wid);
                return false;
            }
            let elapsed = monotonic_ms().saturating_sub(last_idle.load(Ordering::Acquire));
            let front = frontmost_application_pid();
            if front != Some(user_pid) {
                // During the post-scope settle tail, target_pid briefly stealing frontmost (e.g.
                // AppKit dismissing an NSAlert sheet or popup) is an app quirk, not human takeover.
                if front == Some(target_pid) && elapsed < SESSION_IDLE_TIMEOUT_MS {
                    restore_order(user_pid, target_pid, wid);
                    return false;
                }
                // User switched to another app while idle (Spotlight, hotkey, gesture): yield immediately.
                shared_idle.user_took_over.store(true, Ordering::Release);
                state_idle.store(SESSION_STATE_STOPPING, Ordering::Release);
                return true;
            }
            // Catch delayed AppKit sheet/popup dismissal layer-0 Z-order jumps during the post-scope tail.
            restore_order(user_pid, target_pid, wid);
            if elapsed < SESSION_IDLE_TIMEOUT_MS {
                return false;
            }
            let Ok(_map) = focus_sessions().lock() else {
                return true;
            };
            if shared_idle.active_scopes.load(Ordering::Acquire) == 0
                && monotonic_ms().saturating_sub(last_idle.load(Ordering::Acquire)) >= SESSION_IDLE_TIMEOUT_MS
            {
                state_idle.store(SESSION_STATE_STOPPING, Ordering::Release);
                true
            } else {
                false
            }
        };

        let state_teardown = Arc::clone(&state);
        let on_teardown = move |s: &FocusShared| {
            state_teardown.store(SESSION_STATE_STOPPING, Ordering::Release);
            finalize_session_focus(s, target_pid, user_pid);
        };

        let state_done = Arc::clone(&state);
        let on_finished = move || {
            state_done.store(SESSION_STATE_STOPPED, Ordering::Release);
            drop(remove_session_if_matching(target_pid, id));
        };

        let tap = MutationTap::start_managed(
            target_pid,
            user_pid,
            Arc::clone(&shared),
            should_idle_stop,
            on_teardown,
            on_finished,
        )?;

        let session = Arc::new(Self { id, target_pid, user_pid, shared, state, last_activity_ms, tap });
        let displaced = focus_sessions().lock().ok().and_then(|mut map| map.insert(target_pid, Arc::clone(&session)));
        if let Some(old) = displaced {
            old.stop_immediate();
        }
        Some(session)
    }

    fn stop_immediate(&self) {
        self.state.store(SESSION_STATE_STOPPED, Ordering::Release);
        self.tap.stop_immediate();
    }
}

pub(super) fn stop_session_for_pid(pid: u32) {
    if let Some(session) = focus_sessions().lock().ok().and_then(|mut map| map.remove(&pid)) {
        session.stop_immediate();
    }
    evict_pid_lock(pid);
}

/// Tear down only idle sessions (`active_scopes == 0`), leaving any concurrent active mutation intact.
pub(super) fn stop_idle_sessions() {
    let idle: Vec<Arc<ActiveFocusSession>> = focus_sessions()
        .lock()
        .ok()
        .map(|mut map| {
            let pids: Vec<u32> = map
                .iter()
                .filter_map(|(&p, s)| (s.shared.active_scopes.load(Ordering::Acquire) == 0).then_some(p))
                .collect();
            pids.into_iter().filter_map(|p| map.remove(&p)).collect()
        })
        .unwrap_or_default();
    for session in idle {
        session.stop_immediate();
    }
    evict_all_pid_locks();
}

pub(super) fn stop_all_sessions() {
    let sessions: Vec<Arc<ActiveFocusSession>> =
        focus_sessions().lock().ok().map(|mut map| map.drain().map(|(_, s)| s).collect()).unwrap_or_default();
    for session in sessions {
        session.stop_immediate();
    }
    evict_all_pid_locks();
}

pub(super) struct BackgroundFocusScope {
    user_pid: Option<u32>,
    target_pid: u32,
    already_above: u64,
    session: Option<Arc<ActiveFocusSession>>,
    _pid_lock: Option<TargetPidLock>,
}

impl BackgroundFocusScope {
    pub(super) fn enter(target_pid: u32, target_window_id: u64, key_focus: bool) -> Result<Self, ActionEffect> {
        Self::enter_inner(target_pid, target_window_id, key_focus, false)
    }

    pub(super) fn enter_drag(target_pid: u32, target_window_id: u64) -> Result<Self, ActionEffect> {
        Self::enter_inner(target_pid, target_window_id, true, true)
    }

    fn enter_inner(target_pid: u32, target_window_id: u64, key_focus: bool, drag: bool) -> Result<Self, ActionEffect> {
        let pid_lock = TargetPidLock::acquire(target_pid)?;
        check_fence()?;
        let user_pid = frontmost_application_pid().filter(|&u| u != target_pid && u != std::process::id());
        // Raising a frontmost app whose window was *behind* the drop point changes the
        // recipient. Preserve that one window's initial order in both guards and their idle tail.
        let already_above = if drag && user_pid.is_some_and(|user| {
            layer0_window_above_user(user, |pid, wid| pid == target_pid && wid == target_window_id).is_some()
        }) { target_window_id } else { 0 };
        let session = match user_pid {
            Some(u_pid) => Some(
                ActiveFocusSession::acquire(target_pid, u_pid, already_above, active_fence()).ok_or_else(|| {
                    ActionEffect::refused(
                        RefusalCode::BackgroundUnavailable,
                        "focus-guard event tap could not start (grant Accessibility/Input Monitoring); refusing to \
                         risk stealing the user's focus",
                    )
                })?,
            ),
            None => None,
        };
        let scope = Self { user_pid, target_pid, already_above, session, _pid_lock: pid_lock };
        prepare_window(target_pid, target_window_id, key_focus)?;
        Ok(scope)
    }

    pub(super) fn user_focus_pending(&self) -> bool {
        let (Some(session), Some(Ok(user))) = (&self.session, self.user_pid.map(i32::try_from)) else {
            return false;
        };
        session.shared.pending_loss.lock().is_ok_and(|g| g.contains_key(&user))
    }

    /// Short-lived Z-order guard strictly for native `NSPopUpButton` selection: pre-resolves
    /// `user_pid`'s focused window once, polls WindowServer's on-screen Z-order list, and
    /// reorders `user_wid` directly in WindowServer via `_SLPSSetFrontProcessWithOptions` (`0x100`,
    /// avoiding a round-trip through the user app's RunLoop) with `AXRaise` fallback whenever
    /// `target_pid` jumps above `user_pid` at layer 0.
    pub(super) fn start_popup_z_order_guard(&self) -> Option<PopupZOrderGuard> {
        let (session, user_pid) = (self.session.as_ref()?, self.user_pid?);
        if self.already_above != 0 || session.shared.user_took_over.load(Ordering::Acquire) {
            return None;
        }
        let user_i32 = i32::try_from(user_pid).ok()?;
        let app_el = create_timed_ax_app(user_i32)?;
        let user_win = copy_ax_element(app_el.as_ptr(), "AXFocusedWindow")
            .or_else(|| copy_ax_element(app_el.as_ptr(), "AXMainWindow"))?;
        // SAFETY: `user_win` is a live owned AXUIElementRef.
        unsafe {
            let _ = AXUIElementSetMessagingTimeout(user_win.as_ptr(), Z_ORDER_AX_TIMEOUT_SECS);
        }
        let user_wid = ax_window_id(user_win.as_ptr()).and_then(|id| u32::try_from(id).ok()).unwrap_or(0);
        let user_psn = resolve_psn(user_pid);
        let mut user_wids: Vec<u32> = super::capture::list_windows(Some(user_pid))
            .unwrap_or_default()
            .into_iter()
            .filter(|w| w.on_screen && w.layer == 0)
            .filter_map(|w| u32::try_from(w.window_id).ok())
            .collect();
        if user_wid > 0 && !user_wids.contains(&user_wid) && user_wids.is_empty() {
            user_wids.push(user_wid);
        }
        let target_wids: Vec<u32> = super::capture::list_windows(Some(self.target_pid))
            .unwrap_or_default()
            .into_iter()
            .filter(|w| w.on_screen && w.layer == 0 && w.window_id != self.already_above)
            .filter_map(|w| u32::try_from(w.window_id).ok())
            .collect();
        let stop = Arc::new(AtomicBool::new(false));
        let (stop_bg, shared_bg, target_pid, wid) =
            (Arc::clone(&stop), Arc::clone(&session.shared), self.target_pid, self.already_above);
        let thread = thread::Builder::new()
            .name("computah-popup-zguard".to_string())
            .spawn(move || {
                let mut tick: u32 = 0;
                while !stop_bg.load(Ordering::Acquire) && !shared_bg.user_took_over.load(Ordering::Acquire) {
                    let (jumped, used_slow) = if tick.is_multiple_of(20) {
                        (target_jumped_above_user_l0(user_pid, target_pid, wid), true)
                    } else if let Some(fast) = fast_target_above_user(&user_wids, &target_wids) {
                        (fast, false)
                    } else {
                        (target_jumped_above_user_l0(user_pid, target_pid, wid), true)
                    };
                    tick = tick.wrapping_add(1);
                    if jumped
                        && !shared_bg.user_took_over.load(Ordering::Acquire)
                        && matches!(frontmost_application_pid(), Some(front) if front == user_pid || front == target_pid)
                        && !user_psn.is_some_and(|psn| slps_raise_psn_window(&psn, user_wid))
                        && let Some(raise) = cf_string("AXRaise")
                    {
                        // SAFETY: `user_win` and `raise` are live owned CF objects.
                        unsafe {
                            let _ = AXUIElementPerformAction(user_win.as_ptr(), raise.as_ptr());
                        }
                    }
                    thread::sleep(Duration::from_micros(if used_slow { 1_000 } else { 150 }));
                }
            })
            .ok()?;
        Some(PopupZOrderGuard { stop, thread: Some(thread) })
    }
}

pub(super) struct PopupZOrderGuard {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for PopupZOrderGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.thread.take() {
            drop(h.join());
        }
    }
}

fn fast_target_above_user(user_wids: &[u32], target_wids: &[u32]) -> Option<bool> {
    if user_wids.is_empty() || target_wids.is_empty() {
        return None;
    }
    let spis = optional_spis();
    let (Some(main_conn), Some(get_list)) = (spis.sls_main_connection_id, spis.sls_get_on_screen_window_list) else {
        return None;
    };
    let mut ids = [0_u32; 256];
    let mut count: i32 = 0;
    // SAFETY: Stack buffer of 256 u32s with valid out-count pointer.
    if unsafe { get_list(main_conn(), 0, 256, ids.as_mut_ptr(), &raw mut count) } != 0 {
        return None;
    }
    let len = usize::try_from(count).unwrap_or(0).min(ids.len());
    let mut saw_target = false;
    for &id in &ids[..len] {
        if user_wids.contains(&id) {
            return Some(saw_target);
        }
        if target_wids.contains(&id) {
            saw_target = true;
        }
    }
    // User window not present in this slice (off-space, closed, or list truncated): defer to slow path.
    None
}

fn resolve_psn(pid: u32) -> Option<ProcessSerialNumber> {
    let pid_i32 = i32::try_from(pid).ok()?;
    let mut psn = ProcessSerialNumber::default();
    // SAFETY: `psn` is initialized and writable for `GetProcessForPID`.
    (unsafe { GetProcessForPID(pid_i32, &raw mut psn) } == 0).then_some(psn)
}

fn slps_raise_psn_window(psn: &ProcessSerialNumber, user_wid: u32) -> bool {
    const SLPS_MODE_ALL_WINDOWS: u32 = 0x100;
    if user_wid == 0 {
        return false;
    }
    let Some(set_front) = optional_spis().slps_set_front_process_with_options else {
        return false;
    };
    // SAFETY: `psn` is a live ProcessSerialNumber; `0x100` (`kCPSAllWindows`) is the mode
    // WindowServer honors to reorder an already-frontmost `user_pid` above `target_pid` without
    // waiting on its RunLoop (`0x200` returns 0 as a no-op when `user_pid` is already frontmost).
    unsafe { set_front(psn, user_wid, SLPS_MODE_ALL_WINDOWS) == 0 }
}

fn slps_raise_user_window(user_pid: u32, user_wid: u32) -> bool {
    resolve_psn(user_pid).is_some_and(|psn| slps_raise_psn_window(&psn, user_wid))
}

fn target_jumped_above_user_l0(user_pid: u32, target_pid: u32, already_above: u64) -> bool {
    // With its window above the user's from the start, nothing the target adds has jumped over them: the image of a drag
    // can show at layer 0 for a moment, and raising the user's window for it would cover the drop point.
    already_above == 0 && layer0_window_above_user(user_pid, |pid, _| pid == target_pid).is_some()
}

impl Drop for BackgroundFocusScope {
    fn drop(&mut self) {
        let Some(session) = self.session.take() else {
            return;
        };
        session.shared.set_action_fence(None);
        let took_over = session.shared.user_took_over.load(Ordering::Acquire);
        let front = frontmost_application_pid();
        if let Some(u_pid) = self.user_pid
            && !took_over
            && (front == Some(u_pid) || front == Some(self.target_pid))
        {
            let claim = session.shared.last_key_focus_claim.swap(0, Ordering::AcqRel);
            if claim != 0 {
                let _ = release_key_focus(claim);
            }
            restore_order(u_pid, self.target_pid, self.already_above);
        }
        session.last_activity_ms.store(monotonic_ms(), Ordering::Release);
        let prev_scopes = session.shared.active_scopes.fetch_sub(1, Ordering::AcqRel);
        if prev_scopes <= 1
            && let Some(u_pid) = self.user_pid
        {
            // Immediately restore the bystander's key state (`0x8000`) and release target key
            // focus at the end of every action rather than waiting for the idle session timeout.
            flush_pending_focus_events(&session.shared, self.target_pid, u_pid, took_over);
        }

        if took_over {
            let removed = remove_session_if_matching(session.target_pid, session.id);
            session.stop_immediate();
            drop(removed);
        }
    }
}

fn release_target_key_focus(target_pid: u32) {
    let Ok(pid) = i32::try_from(target_pid) else {
        return;
    };
    let mut psn = ProcessSerialNumber::default();
    // SAFETY: `psn` is a writable stack PSN for `GetProcessForPID`.
    if unsafe { GetProcessForPID(pid, &raw mut psn) } == 0 && psn.high_long_of_psn == 0 && psn.low_long_of_psn != 0 {
        let _ = release_key_focus(psn.low_long_of_psn);
    }
}

fn create_timed_ax_app(pid: i32) -> Option<CfRef> {
    // SAFETY: Creates an owned AX application handle and sets a short messaging timeout on it.
    let app_el = CfRef::from_owned(unsafe { AXUIElementCreateApplication(pid) })?;
    // SAFETY: `app_el` is a live owned AXUIElementRef.
    unsafe { let _ = AXUIElementSetMessagingTimeout(app_el.as_ptr(), Z_ORDER_AX_TIMEOUT_SECS); }
    Some(app_el)
}

/// Raise `user_pid`'s focused/main window if any layer-0 window of `target_pid` rose above
/// `user_pid`, strictly while `user_pid` or `target_pid` is still frontmost (never pulling
/// `user_pid` over a third app the user switched to).
fn raise_user_window_if_target_jumped(user_pid: u32, target_pid: u32, already_above: u64) {
    if matches!(frontmost_application_pid(), Some(front) if front == user_pid || front == target_pid)
        && target_jumped_above_user_l0(user_pid, target_pid, already_above)
        && let Ok(user_i32) = i32::try_from(user_pid)
        && let Some(app_el) = create_timed_ax_app(user_i32)
    {
        raise_app_main_window(user_pid, target_pid, app_el.as_ptr());
    }
}

fn raise_app_main_window(user_pid: u32, target_pid: u32, app_el: *const c_void) {
    let user_win = copy_ax_element(app_el, "AXFocusedWindow").or_else(|| copy_ax_element(app_el, "AXMainWindow"));
    if let Some(win) = user_win {
        let wid = ax_window_id(win.as_ptr()).and_then(|id| u32::try_from(id).ok()).unwrap_or(0);
        if !matches!(frontmost_application_pid(), Some(front) if front == user_pid || front == target_pid) {
            return;
        }
        if slps_raise_user_window(user_pid, wid) {
            return;
        }
        if !matches!(frontmost_application_pid(), Some(front) if front == user_pid || front == target_pid) {
            return;
        }
        if let Some(raise) = cf_string("AXRaise") {
            // SAFETY: `win` and `raise` are live owned CF objects.
            unsafe {
                let _ = AXUIElementSetMessagingTimeout(win.as_ptr(), Z_ORDER_AX_TIMEOUT_SECS);
                let _ = AXUIElementPerformAction(win.as_ptr(), raise.as_ptr());
            }
        }
    }
}

/// Return any layer-0 PID ordered above `user_pid` on screen whose bundle matches `matches_pid`.
pub(super) fn layer0_pid_above_user<F>(user_pid: u32, mut matches_pid: F) -> Option<u32>
where
    F: FnMut(u32) -> bool,
{
    layer0_window_above_user(user_pid, |pid, _| matches_pid(pid))
}

fn layer0_window_above_user(user_pid: u32, mut matches: impl FnMut(u32, u64) -> bool) -> Option<u32> {
    let options = K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS;
    // SAFETY: Returns owned (+1) front-to-back window list.
    let arr = CfRef::from_owned(unsafe { CGWindowListCopyWindowInfo(options, 0) })?;
    // SAFETY: Iterates owned CFArrayRef of CFDictionaryRef window records.
    unsafe {
        if CFGetTypeID(arr.as_ptr()) != CFArrayGetTypeID() { return None; }
        for i in 0..CFArrayGetCount(arr.as_ptr()) {
            let dict = CFArrayGetValueAtIndex(arr.as_ptr(), i);
            if dict.is_null() || cf_number_i64(cf_dict_get(dict, "kCGWindowLayer")).unwrap_or(0) != 0 { continue; }
            let Some(pid) = cf_number_i64(cf_dict_get(dict, "kCGWindowOwnerPID")).and_then(|v| u32::try_from(v).ok()) else { continue; };
            if pid == user_pid { return None; }
            let wid = cf_number_i64(cf_dict_get(dict, "kCGWindowNumber")).and_then(|v| u64::try_from(v).ok()).unwrap_or(0);
            if matches(pid, wid) { return Some(pid); }
        }
    }
    None
}

/// Strictly bounded focus & Z-order check: if `target_pid` stole frontmost application focus OR
/// any layer-0 window of `target_pid` rose above `user_pid`'s topmost layer-0 window during a
/// background mutation (e.g. dismissing a floating panel or sheet), restore `user_pid`'s focus.
pub(super) fn restore_user_z_order_if_jumped(user_pid: u32, target_pid: u32, _target_window_id: u64) {
    restore_order(user_pid, target_pid, 0);
}

/// Puts the user's app back over a background action's target, unless an agent took the front for that app on purpose.
/// That agent can run in another process, so only the lock they share can tell.
fn restore_order(user_pid: u32, target_pid: u32, already_above: u64) {
    let on_purpose = || super::FOREGROUND_LOCK.get().is_some_and(|path| foreground_is_held(path));
    if frontmost_application_pid() != Some(target_pid) || !on_purpose() {
        give_front_back(user_pid, target_pid, already_above);
    }
}

/// [`restore_order`] for the agent that holds the front itself.
pub(super) fn give_front_back(user_pid: u32, target_pid: u32, already_above: u64) {
    let front = frontmost_application_pid();
    if front != Some(user_pid) && front != Some(target_pid) {
        return;
    }
    let stole_frontmost = front == Some(target_pid);
    if (stole_frontmost || target_jumped_above_user_l0(user_pid, target_pid, already_above))
        && let Ok(user_i32) = i32::try_from(user_pid)
        && let Some(app_el) = create_timed_ax_app(user_i32)
    {
        if !matches!(frontmost_application_pid(), Some(f) if f == user_pid || f == target_pid) {
            return;
        }
        let ask_ax = || {
            if let Some(attr) = cf_string("AXFrontmost") {
                // SAFETY: `app_el`, `attr`, and `kCFBooleanTrue` are live CF objects.
                unsafe { let _ = AXUIElementSetAttributeValue(app_el.as_ptr(), attr.as_ptr(), kCFBooleanTrue); }
            }
        };
        if stole_frontmost {
            // Quickest first, as the user may be typing. The process call takes milliseconds for any app. AXFrontmost is
            // denied for an app with no windows, such as Finder with the user on the desktop, and an accessory app
            // ignores it. NSRunningApplication blocks for a second off the main thread.
            let activate = || {
                super::verify::activate_running_application(user_i32, 0);
            };
            let ways: [&dyn Fn(); 3] = [&|| super::verify::activate_via_set_front_process(user_i32), &ask_ax, &activate];
            for way in ways {
                if !matches!(frontmost_application_pid(), Some(f) if f == user_pid || f == target_pid) {
                    return;
                }
                way();
                match wait_for_user_frontmost(user_pid, target_pid, Duration::from_millis(40)) {
                    FrontmostWait::ThirdApp => return,
                    FrontmostWait::UserFront => break,
                    FrontmostWait::TimedOut => {}
                }
            }
        } else {
            ask_ax();
        }
        if already_above == 0 {
            raise_app_main_window(user_pid, target_pid, app_el.as_ptr());
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FrontmostWait {
    UserFront,
    ThirdApp,
    TimedOut,
}

fn wait_for_user_frontmost(user_pid: u32, target_pid: u32, wait: Duration) -> FrontmostWait {
    let deadline = Instant::now() + wait;
    loop {
        match frontmost_application_pid() {
            Some(front) if front == user_pid => return FrontmostWait::UserFront,
            Some(front) if front != target_pid => return FrontmostWait::ThirdApp,
            _ => {}
        }
        if Instant::now() >= deadline {
            return FrontmostWait::TimedOut;
        }
        std::thread::sleep(Duration::from_millis(3));
    }
}

/// Outcome of a guarded `make_key` invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MakeKeyOutcome {
    SkippedAlreadyFocused,
    /// The window exposes no in-bounds `AXActivationPoint`; no click is guessed.
    SkippedNoActivationPoint,
    Clicked {
        waited_cooldown: bool,
        button: MouseButton,
        click_count: u8,
    },
}

/// Per-driver `make_key` cooldown tracker guarding against accidental titlebar double-clicks.
#[derive(Default)]
pub struct MakeKeyState {
    last_click: Mutex<Option<(u64, Instant)>>,
}

impl MakeKeyState {
    #[must_use]
    pub fn new() -> Self {
        Self { last_click: Mutex::new(None) }
    }

    /// Execute `make_key` with `doubleClickInterval` cooldown and 10 ms `AXFocusedWindow` polling.
    /// Always sends left-click (`button: Left, click_count: 1`) — NEVER middle-click!
    pub fn ensure_key_with<F, C>(
        &self,
        window_id: u64,
        key_focus: bool,
        cooldown: Duration,
        mut is_window_focused: F,
        mut click_left_once: C,
    ) -> MakeKeyOutcome
    where
        F: FnMut() -> bool,
        C: FnMut(MouseButton, u8),
    {
        if key_focus && is_window_focused() {
            return MakeKeyOutcome::SkippedAlreadyFocused;
        }

        let prev = self.last_click.lock().ok().and_then(|g| *g);
        let mut waited_cooldown = false;
        if let Some((prev_wid, prev_at)) = prev
            && prev_wid == window_id
        {
            while prev_at.elapsed() < cooldown {
                waited_cooldown = true;
                if key_focus && is_window_focused() {
                    return MakeKeyOutcome::SkippedAlreadyFocused;
                }
                let rem = cooldown.saturating_sub(prev_at.elapsed());
                thread::sleep(rem.min(MAKE_KEY_POLL_SLICE));
            }
        }

        click_left_once(MouseButton::Left, 1);
        if let Ok(mut guard) = self.last_click.lock() {
            *guard = Some((window_id, Instant::now()));
        }
        MakeKeyOutcome::Clicked { waited_cooldown, button: MouseButton::Left, click_count: 1 }
    }

    /// Perform live macOS `make_key` on `(pid, window_id)` using `AXActivationPoint` only (never a
    /// guessed offset), `NSEvent.doubleClickInterval` cooldown, and a single left click whose
    /// dispatch failure is propagated.
    pub(super) fn make_key_window<C>(
        &self,
        pid: u32,
        window_id: u64,
        win_bounds: Rect,
        key_focus: bool,
        mut dispatch_left_click: C,
    ) -> Result<MakeKeyOutcome, ActionEffect>
    where
        C: FnMut((f64, f64), MouseButton, u8) -> Result<(), ActionEffect>,
    {
        prepare_window(pid, window_id, key_focus)?;
        let already_primed = is_key_window_primed(pid, window_id);
        if key_focus && already_primed && is_ax_window_focused(pid, window_id) {
            return Ok(MakeKeyOutcome::SkippedAlreadyFocused);
        }
        let Some(activation_pt) =
            find_ax_window(pid, window_id).and_then(|win_el| read_activation_point(pid, win_el.as_ptr(), win_bounds))
        else {
            mark_key_window_primed(pid, window_id);
            return Ok(MakeKeyOutcome::SkippedNoActivationPoint);
        };
        let mut click_err = None;
        let outcome = self.ensure_key_with(
            window_id,
            key_focus,
            system_double_click_interval(),
            || already_primed && is_ax_window_focused(pid, window_id),
            |button, count| click_err = dispatch_left_click(activation_pt, button, count).err(),
        );
        if let Some(err) = click_err {
            return Err(err);
        }
        if matches!(outcome, MakeKeyOutcome::Clicked { .. }) {
            mark_key_window_primed(pid, window_id);
            thread::sleep(MAKE_KEY_POST_CLICK_SETTLE);
        }
        Ok(outcome)
    }
}

/// Query `[NSEvent doubleClickInterval]` via Objective-C runtime (fallback `0.5 s`).
#[must_use]
pub fn system_double_click_interval() -> Duration {
    let _pool = AutoreleasePool::new();
    if !ensure_appkit_loaded() {
        return DEFAULT_DOUBLE_CLICK_INTERVAL;
    }
    // SAFETY: `[NSEvent doubleClickInterval]` returns `NSTimeInterval` (`f64`).
    let secs = unsafe {
        let Some(cls) = objc_class("NSEvent") else {
            return DEFAULT_DOUBLE_CLICK_INTERVAL;
        };
        let Some(sel) = objc_sel("doubleClickInterval") else {
            return DEFAULT_DOUBLE_CLICK_INTERVAL;
        };
        // Plain `objc_msgSend` on both arm64 and x86-64: `double` returns in d0/xmm0
        // (`objc_msgSend_fpret` is only for x86-64 `long double`).
        let send: extern "C" fn(*mut c_void, *mut c_void) -> f64 = std::mem::transmute(objc_msgSend as *const c_void);
        send(cls, sel)
    };
    if secs.is_finite() && secs > 0.05 && secs <= 5.0 {
        Duration::from_secs_f64(secs)
    } else {
        DEFAULT_DOUBLE_CLICK_INTERVAL
    }
}

fn is_ax_window_focused(pid: u32, window_id: u64) -> bool {
    let Ok(pid_i32) = i32::try_from(pid) else {
        return false;
    };
    // SAFETY: Creates owned AX application handle to inspect `AXFocusedWindow`.
    let Some(app_el) = CfRef::from_owned(unsafe { AXUIElementCreateApplication(pid_i32) }) else {
        return false;
    };
    // SAFETY: Short timeout prevents hanging during `make_key` poll.
    unsafe {
        let _ = AXUIElementSetMessagingTimeout(app_el.as_ptr(), Z_ORDER_AX_TIMEOUT_SECS);
    }
    copy_ax_element(app_el.as_ptr(), "AXFocusedWindow").and_then(|win| ax_window_id(win.as_ptr())) == Some(window_id)
}

#[cfg(test)]
mod tests {
    use super::{TargetPidLock, evict_pid_lock};

    #[test]
    fn target_pid_lock_reenters_on_same_thread_and_serializes_other_threads() {
        let test_pid = 0x7fff_fe99;
        let first = TargetPidLock::acquire(test_pid);
        assert!(first.is_ok());
        let second = TargetPidLock::acquire(test_pid);
        assert!(second.is_ok());
        drop(second);
        drop(first);
        let third = TargetPidLock::acquire(test_pid);
        assert!(third.is_ok());
        drop(third);
        evict_pid_lock(test_pid);
    }
}
