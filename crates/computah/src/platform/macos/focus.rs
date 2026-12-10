//! Mutation-scoped macOS background focus preservation, synthetic activation lifecycle,
//! `CPSReleaseKeyFocus` interception, bounded Z-order guard, and `make_key` cooldown.
//!
//! Strictly active ONLY during active background mutations (ZERO idle polling timers!).

#![allow(unsafe_code, reason = "isolated macOS CoreGraphics/AppKit/AX focus preservation FFI")]

use std::collections::HashSet;
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::protocol::{MouseButton, Rect};
use crate::receipt::{ActionEffect, RefusalCode};

use super::ax::{copy_ax_element, find_ax_window};
use super::ax_filters::read_activation_point;
use super::cf_helpers::{ax_window_id, cf_dict_get, cf_number_i64, cf_string, frontmost_application_pid};
use super::fence::{active_fence, check_fence};
use super::ffi::{
    AXUIElementCreateApplication, AXUIElementPerformAction, AXUIElementSetAttributeValue,
    AXUIElementSetMessagingTimeout, CFArrayGetCount, CFArrayGetTypeID, CFArrayGetValueAtIndex, CFGetTypeID,
    CGEventPostToPid, CGEventRef, CGEventSetIntegerValueField, CGPoint, CGWindowListCopyWindowInfo, CfRef,
    GetProcessForPID, ProcessSerialNumber,
    COMPUTAH_SYNTHETIC_EVENT_MAGIC, K_CG_EVENT_APPKIT_DEFINED, K_CG_EVENT_FOCUS_CHANGE,
    K_CG_EVENT_SOURCE_UNIX_PROCESS_ID, K_CG_EVENT_SOURCE_USER_DATA,
    K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS, K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY, SUBTYPE_APP_ACTIVATED,
    SUBTYPE_APP_DEACTIVATED, SUBTYPE_FOCUS_GAINED, SUBTYPE_FOCUS_LOST, kCFBooleanTrue,
};
use super::focus_tap::{MutationTap, release_key_focus};
pub use super::focus_tap::{FocusTapDecision, drive_key_focus_claim_for_test, evaluate_focus_tap_event};
use super::objc_rt::{AutoreleasePool, ensure_appkit_loaded, objc_class, objc_msgSend, objc_sel};

const DEFAULT_DOUBLE_CLICK_INTERVAL: Duration = Duration::from_millis(500);
const MAKE_KEY_POLL_SLICE: Duration = Duration::from_millis(10);
const Z_ORDER_AX_TIMEOUT_SECS: f32 = 0.05;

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

/// Cross-process per-target-PID `flock` held only for the duration of a short background CGEvent
/// mutation burst so sibling `computah` agents driving two windows of the SAME app never stomp
/// each other's synthetic focus/key claims, while agents targeting different apps run in parallel.
struct TargetPidLock {
    _file: File,
}

impl TargetPidLock {
    const MAX_WAIT: Duration = Duration::from_millis(2_500);
    const POLL_SLICE: Duration = Duration::from_millis(5);

    fn acquire(target_pid: u32) -> Result<Option<Self>, ActionEffect> {
        let path = std::env::temp_dir().join(format!("computah-bg-pid-{target_pid}.lock"));
        let Ok(file) = OpenOptions::new().create(true).read(true).write(true).truncate(false).open(&path) else {
            return Ok(None);
        };
        let deadline = Instant::now() + Self::MAX_WAIT;
        loop {
            check_fence()?;
            // SAFETY: `file` is a valid open file descriptor for the duration of this struct.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                return Ok(Some(Self { _file: file }));
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EWOULDBLOCK) && err.raw_os_error() != Some(libc::EAGAIN) {
                return Ok(None);
            }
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

/// RAII focus preservation guard active STRICTLY during an active background mutation
/// (ZERO idle background threads or polling timers).
pub(super) struct BackgroundFocusScope {
    user_pid: Option<u32>,
    target_pid: u32,
    target_window_id: u64,
    tap: Option<MutationTap>,
    _pid_lock: Option<TargetPidLock>,
}

impl BackgroundFocusScope {
    /// Enter a mutation-scoped background focus guard:
    /// 1. Acquires the per-target-PID `flock` so sibling agents targeting the same app serialize
    ///    cleanly without crosstalk (different apps never contend).
    /// 2. Snapshots `user_pid` (if different from `target_pid`).
    /// 3. Starts the mutation-only session tap, failing closed if it cannot start.
    /// 4. Calls the fenced `prepare_window(target_pid, target_window_id, key_focus)`; on refusal the
    ///    scope is dropped normally, so captured focus events are still replayed.
    pub(super) fn enter(target_pid: u32, target_window_id: u64, key_focus: bool) -> Result<Self, ActionEffect> {
        let pid_lock = TargetPidLock::acquire(target_pid)?;
        check_fence()?;
        let user_pid = frontmost_application_pid().filter(|&u| u != target_pid && u != std::process::id());
        let tap = match user_pid {
            Some(u_pid) => Some(MutationTap::start(target_pid, u_pid, active_fence()).ok_or_else(|| {
                ActionEffect::refused(
                    RefusalCode::BackgroundUnavailable,
                    "focus-guard event tap could not start (grant Accessibility/Input Monitoring); refusing to \
                     risk stealing the user's focus",
                )
            })?),
            None => None,
        };
        let scope = Self { user_pid, target_pid, target_window_id, tap, _pid_lock: pid_lock };
        prepare_window(target_pid, target_window_id, key_focus)?;
        Ok(scope)
    }

    /// True while the tap holds a swallowed focus-lost for the user's app with no matching gain yet.
    pub(super) fn user_focus_pending(&self) -> bool {
        let (Some(tap), Some(Ok(user))) = (&self.tap, self.user_pid.map(i32::try_from)) else {
            return false;
        };
        tap.shared.pending_loss.lock().is_ok_and(|g| g.contains_key(&user))
    }

    /// Start a short-lived concurrent Z-order guard strictly for the duration of a background
    /// popup-menu selection (`NSPopUpButton`). Pre-resolves `user_pid`'s focused window once and
    /// issues `AXRaise` (without `AXFrontmost`, so the menu is not aborted) within ~1ms whenever
    /// `target_window_id` jumps above `user_pid`'s layer-0 window. Stopped and joined on `Drop`.
    pub(super) fn start_popup_z_order_guard(&self) -> Option<PopupZOrderGuard> {
        let tap = self.tap.as_ref()?;
        let u_pid = self.user_pid?;
        if tap.shared.user_took_over.load(Ordering::Acquire) {
            return None;
        }
        let user_i32 = i32::try_from(u_pid).ok()?;
        // SAFETY: Pre-resolves the user's focused/main window handle once before opening the popup.
        let app_el = CfRef::from_owned(unsafe { AXUIElementCreateApplication(user_i32) })?;
        // SAFETY: Short timeout prevents stalling the 1ms guard thread.
        unsafe {
            let _ = AXUIElementSetMessagingTimeout(app_el.as_ptr(), Z_ORDER_AX_TIMEOUT_SECS);
        }
        let user_win = copy_ax_element(app_el.as_ptr(), "AXFocusedWindow")
            .or_else(|| copy_ax_element(app_el.as_ptr(), "AXMainWindow"))?;
        // SAFETY: `user_win` is a live owned AXUIElementRef.
        unsafe {
            let _ = AXUIElementSetMessagingTimeout(user_win.as_ptr(), Z_ORDER_AX_TIMEOUT_SECS);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let shared = Arc::clone(&tap.shared);
        let target_pid = self.target_pid;
        let target_window_id = self.target_window_id;
        let handle = thread::Builder::new()
            .name("computah-popup-zguard".to_string())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    if shared.user_took_over.load(Ordering::Acquire) {
                        break;
                    }
                    if target_jumped_above_user_l0(u_pid, target_pid, target_window_id)
                        && let Some(raise) = cf_string("AXRaise")
                    {
                        // SAFETY: `user_win` and `raise` are live owned CF objects.
                        unsafe {
                            let _ = AXUIElementPerformAction(user_win.as_ptr(), raise.as_ptr());
                        }
                    }
                    thread::sleep(Duration::from_millis(1));
                }
            })
            .ok()?;
        Some(PopupZOrderGuard { stop, handle: Some(handle) })
    }
}

/// RAII handle for the temporary 1ms popup Z-order guard thread (ZERO idle threads after drop).
pub(super) struct PopupZOrderGuard {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for PopupZOrderGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            drop(h.join());
        }
    }
}

fn target_jumped_above_user_l0(user_pid: u32, target_pid: u32, _target_window_id: u64) -> bool {
    let options = K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS;
    // SAFETY: Returns owned (+1) front-to-back window list.
    let Some(arr) = CfRef::from_owned(unsafe { CGWindowListCopyWindowInfo(options, 0) }) else {
        return false;
    };
    let mut target_idx: Option<isize> = None;
    let mut user_idx: Option<isize> = None;
    // SAFETY: Iterates owned CFArrayRef of CFDictionaryRef window records.
    unsafe {
        if CFGetTypeID(arr.as_ptr()) != CFArrayGetTypeID() {
            return false;
        }
        let count = CFArrayGetCount(arr.as_ptr());
        for i in 0..count {
            let dict = CFArrayGetValueAtIndex(arr.as_ptr(), i);
            if dict.is_null() {
                continue;
            }
            let layer = cf_number_i64(cf_dict_get(dict, "kCGWindowLayer")).unwrap_or(0);
            if layer != 0 {
                continue;
            }
            let Some(pid) = cf_number_i64(cf_dict_get(dict, "kCGWindowOwnerPID")).and_then(|v| u32::try_from(v).ok())
            else {
                continue;
            };
            // Check ANY layer-0 window of `target_pid` (not only `target_window_id`), because
            // dismissing a floating panel (`layer > 0`) or clicking a background control can order
            // the target app's main layer-0 window forward above the user's window.
            if target_idx.is_none() && pid == target_pid {
                target_idx = Some(i);
            }
            if user_idx.is_none() && pid == user_pid {
                user_idx = Some(i);
            }
            if target_idx.is_some() && user_idx.is_some() {
                break;
            }
        }
    }
    matches!((target_idx, user_idx), (Some(t), Some(u)) if t < u)
}

impl Drop for BackgroundFocusScope {
    fn drop(&mut self) {
        let Some(mut tap) = self.tap.take() else {
            return;
        };
        let took_over = tap.shared.user_took_over.load(Ordering::Acquire);
        let front = frontmost_application_pid();
        // Never yank the old app forward if the human clicked during the mutation or moved on elsewhere.
        if let Some(u_pid) = self.user_pid
            && !took_over
            && (front == Some(u_pid) || front == Some(self.target_pid))
        {
            let claim = tap.shared.last_key_focus_claim.load(Ordering::Acquire);
            if claim != 0 {
                let _ = release_key_focus(claim);
            }
            restore_user_z_order_if_jumped(u_pid, self.target_pid, self.target_window_id);
        }
        tap.stop();
        // Replay the latest swallowed focus-lost per positive recipient PID whose latest event was
        // neither a gain nor a passed-through loss — except skip any PID that is genuinely the
        // live frontmost application so a transient background mutation never resigns its key window.
        let live_front = frontmost_application_pid();
        let pending = tap.shared.pending_loss.lock().map(|mut g| std::mem::take(&mut *g)).unwrap_or_default();
        for (recipient, ev) in pending {
            if u32::try_from(recipient).ok().is_some_and(|pid| live_front == Some(pid)) {
                // The frontmost app's loss was swallowed and WindowServer never sent the matching
                // gain: tell it it is key again and drop the target's WindowServer key focus.
                if !took_over && self.user_pid == live_front {
                    drop(post_synthetic_other_event(
                        recipient,
                        K_CG_EVENT_FOCUS_CHANGE,
                        0,
                        0,
                        SUBTYPE_FOCUS_GAINED as i16,
                        false,
                    ));
                    release_target_key_focus(self.target_pid);
                }
                continue;
            }
            if let Ok(pid) = u32::try_from(recipient) {
                clear_primed_key_windows_for_pid(pid);
            }
            super::foreground::record_self_input();
            // SAFETY: `ev` is an owned copy of the swallowed event; the tap is already stopped.
            unsafe { CGEventPostToPid(recipient, ev.as_mut_ptr()) };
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

/// Strictly bounded focus & Z-order check: if `target_pid` stole frontmost application focus OR
/// any layer-0 window of `target_pid` rose above `user_pid`'s topmost layer-0 window during a
/// background mutation (e.g. dismissing a floating panel or sheet), restore `user_pid`'s focus.
pub(super) fn restore_user_z_order_if_jumped(user_pid: u32, target_pid: u32, target_window_id: u64) {
    let stole_frontmost = frontmost_application_pid() == Some(target_pid);
    if (stole_frontmost || target_jumped_above_user_l0(user_pid, target_pid, target_window_id))
        && let Ok(user_i32) = i32::try_from(user_pid)
    {
        // SAFETY: Short-timeout AXFrontmost + AXRaise on the user's window.
        if let Some(app_el) = CfRef::from_owned(unsafe { AXUIElementCreateApplication(user_i32) }) {
            // SAFETY: `app_el` is a live AXUIElementRef.
            unsafe {
                let _ = AXUIElementSetMessagingTimeout(app_el.as_ptr(), Z_ORDER_AX_TIMEOUT_SECS);
            }
            if let Some(attr) = cf_string("AXFrontmost") {
                // SAFETY: `app_el`, `attr`, and `kCFBooleanTrue` are live CF objects.
                unsafe {
                    let _ = AXUIElementSetAttributeValue(app_el.as_ptr(), attr.as_ptr(), kCFBooleanTrue);
                }
            }
            // AXFrontmost reports success but does nothing for an app with no windows (Finder on
            // the desktop); AppKit activation, without raising every window, does.
            if stole_frontmost && !frontmost_within(user_pid, Duration::from_millis(150)) {
                super::verify::activate_running_application(user_i32, 0);
            }
            let user_win = copy_ax_element(app_el.as_ptr(), "AXFocusedWindow")
                .or_else(|| copy_ax_element(app_el.as_ptr(), "AXMainWindow"));
            if let Some(win) = user_win
                && let Some(raise) = cf_string("AXRaise")
            {
                // SAFETY: `win` and `raise` are live CF objects.
                unsafe {
                    let _ = AXUIElementSetMessagingTimeout(win.as_ptr(), Z_ORDER_AX_TIMEOUT_SECS);
                    let _ = AXUIElementPerformAction(win.as_ptr(), raise.as_ptr());
                }
            }
        }
    }
}

fn frontmost_within(pid: u32, wait: Duration) -> bool {
    let deadline = Instant::now() + wait;
    loop {
        if frontmost_application_pid() == Some(pid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(15));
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
        if !already_primed {
            // Let the target run loop (AppKit/GLib/Qt) process synthetic activation and flip
            // `[NSApp isActive]` before any activation-point or content mouse event arrives.
            thread::sleep(Duration::from_millis(60));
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
            // Allow the app's run loop to settle `keyWindow` before the content click/keystroke arrives.
            thread::sleep(Duration::from_millis(60));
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
