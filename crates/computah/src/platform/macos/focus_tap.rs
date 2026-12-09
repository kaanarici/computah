//! Mutation-scoped focus-guard session tap: pure decision logic, swallowed focus-lost capture for
//! replay (per-PID gain/loss ordering, pass-through when it cannot be captured), human-takeover
//! detection that ends all interception, a verified keyboard event mask, and `CPSReleaseKeyFocus`
//! (`ProcessSerialNumber *` ABI) with its real status recorded.

#![allow(unsafe_code, reason = "isolated macOS Quartz event tap & key-focus SPI FFI")]

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::cf_helpers::optional_spis;
use super::ffi::{
    CFMachPortCreateRunLoopSource, CFMachPortInvalidate, CFRelease, CFRunLoopAddSource, CFRunLoopGetCurrent,
    CFRunLoopRemoveSource, CFRunLoopRunInMode, CFRunLoopStop, CGEventCreate, CGEventCreateCopy,
    CGEventGetIntegerValueField, CGEventPostToPid, CGEventRef, CGEventSetIntegerValueField, CGEventSetType,
    CGEventTapCreate, CGEventTapEnable, CfRef, GetProcessForPID, K_CG_ANNOTATED_SESSION_EVENT_TAP,
    K_CG_EVENT_COMPOUND_SUBTYPE, K_CG_EVENT_FLAGS_CHANGED, K_CG_EVENT_FOCUS_CAUSING_PID, K_CG_EVENT_FOCUS_CHANGE,
    K_CG_EVENT_KEY_DOWN, K_CG_EVENT_KEY_FOCUS_CLAIM, K_CG_EVENT_KEY_UP, K_CG_EVENT_LEFT_MOUSE_DOWN,
    COMPUTAH_SYNTHETIC_EVENT_MAGIC, K_CG_EVENT_OTHER_MOUSE_DOWN, K_CG_EVENT_RIGHT_MOUSE_DOWN,
    K_CG_EVENT_SOURCE_UNIX_PROCESS_ID, K_CG_EVENT_SOURCE_USER_DATA,
    K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT, K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT, K_CG_EVENT_TAP_OPTION_DEFAULT,
    K_CG_EVENT_TARGET_UNIX_PROCESS_ID, K_CG_TAIL_APPEND_EVENT_TAP, ProcessSerialNumber, SUBTYPE_FOCUS_GAINED,
    SUBTYPE_FOCUS_LOST, SUBTYPE_KEY_FOCUS_CLAIM, kCFRunLoopDefaultMode,
};
use crate::driver::RevocationFence;

use super::tap_list::{new_tap_keeps_keyboard_events, tap_ids_before, wait_for_own_tap_drain};

const MAX_SWALLOWED_FOCUS_EVENTS: usize = 16;
const TAP_STARTUP_TIMEOUT: Duration = Duration::from_millis(1500);
const TAP_START_ATTEMPTS: usize = 4;
const TAP_LIST_POLL_ATTEMPTS: usize = 12;
const TAP_DRAIN_WAIT_BUDGET: Duration = Duration::from_millis(250);
const RELEASE_KEY_FOCUS_DEDUP_MS: i64 = 5;
const NO_RELEASE_STATUS: i64 = i64::MIN;

fn monotonic_ms() -> i64 {
    static START: OnceLock<Instant> = OnceLock::new();
    let elapsed = START.get_or_init(Instant::now).elapsed().as_millis();
    i64::try_from(elapsed).unwrap_or(i64::MAX)
}

/// True when a `0xf102` key-focus claim should invoke `CPSReleaseKeyFocus`: suppresses duplicate
/// broadcasts of the same PSN arriving within 5 ms while still releasing genuine repeat claims
/// later in the same scope (e.g. on drag start and drag drop).
#[must_use]
fn should_release_key_focus(prev_claim: u32, prev_ms: i64, claim: u32, now_ms: i64) -> bool {
    prev_claim != claim || prev_ms == 0 || now_ms.saturating_sub(prev_ms) >= RELEASE_KEY_FOCUS_DEDUP_MS
}

/// Decision produced by the mutation-scoped background focus event tap filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusTapDecision {
    Pass,
    Swallow,
    RedirectToUser { user_pid: i32 },
    ReleaseKeyFocus { claim: u32 },
}

/// Pure, unit-testable focus-tap decision logic matching WindowServer event fields `41`, `45`, `64`, `71`, `73`.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn evaluate_focus_tap_event(
    event_type: u32,
    source_pid: i64,
    target_pid_field: i64,
    subtype_raw: i64,
    claim_raw: i64,
    causing_pid: i64,
    self_pid: i64,
    target_pid: i64,
    user_pid: i64,
) -> FocusTapDecision {
    if source_pid == self_pid {
        return FocusTapDecision::Pass;
    }

    if matches!(event_type, K_CG_EVENT_KEY_DOWN | K_CG_EVENT_KEY_UP | K_CG_EVENT_FLAGS_CHANGED) {
        if target_pid_field == target_pid
            && user_pid > 0
            && user_pid != target_pid
            && let Ok(uid) = i32::try_from(user_pid)
        {
            return FocusTapDecision::RedirectToUser { user_pid: uid };
        }
        return FocusTapDecision::Pass;
    }

    if event_type == K_CG_EVENT_FOCUS_CHANGE {
        let subtype = (subtype_raw & 0xffff) as u16;
        if subtype == SUBTYPE_KEY_FOCUS_CLAIM && causing_pid == target_pid {
            let raw_u64 = claim_raw as u64;
            if (raw_u64 >> 32) == 0 {
                return FocusTapDecision::ReleaseKeyFocus { claim: raw_u64 as u32 };
            }
        }
        if subtype == SUBTYPE_FOCUS_LOST && causing_pid == target_pid && target_pid_field != target_pid {
            return FocusTapDecision::Swallow;
        }
    }

    FocusTapDecision::Pass
}

/// State the tap thread shares with its owning scope.
#[derive(Default)]
pub(super) struct FocusShared {
    /// Latest swallowed `0x4000` focus-lost event per positive recipient PID; cleared whenever a
    /// newer gain or passed-through loss arrives for that PID so stale losses are never replayed.
    pub(super) pending_loss: Mutex<HashMap<i32, CfRef>>,
    /// A non-self mouse-down arrived during the scope: the human took over, so the tap stops
    /// redirecting keys and swallowing focus events.
    pub(super) user_took_over: AtomicBool,
    /// Most recent `0xf102` key-focus claim PSN low word observed for `target_pid` in this scope,
    /// used on scope exit to issue one final `CPSReleaseKeyFocus` if needed.
    pub(super) last_key_focus_claim: AtomicU32,
}

struct FocusTapContext {
    self_pid: i64,
    target_pid: i64,
    user_pid: i64,
    stop_flag: Arc<AtomicBool>,
    tap_port: AtomicUsize,
    last_released_claim: AtomicU32,
    last_release_ms: AtomicI64,
    /// Status of the last `CPSReleaseKeyFocus` the callback actually issued.
    last_release_status: AtomicI64,
    shared: Arc<FocusShared>,
    action_fence: Option<RevocationFence>,
}

/// Release WindowServer key focus for the process whose PSN low word is `claim`.
/// `CPSReleaseKeyFocus` takes a `ProcessSerialNumber *`, never the claim by value.
pub(super) fn release_key_focus(claim: u32) -> Option<i32> {
    let release_fn = optional_spis().cps_release_key_focus?;
    let psn = ProcessSerialNumber { high_long_of_psn: 0, low_long_of_psn: claim };
    // SAFETY: `psn` is a live stack `ProcessSerialNumber` matching the SPI's pointer argument.
    Some(unsafe { release_fn(&raw const psn) })
}

extern "C" fn focus_guard_tap_cb(
    _proxy: *mut c_void,
    event_type: u32,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef {
    if user_info.is_null() {
        return event;
    }
    // SAFETY: `user_info` points to heap-pinned `FocusTapContext` kept alive until port invalidation.
    let ctx = unsafe { &*(user_info.cast::<FocusTapContext>()) };

    if event_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT || event_type == K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT {
        if !ctx.stop_flag.load(Ordering::Acquire) {
            let port = ctx.tap_port.load(Ordering::Acquire);
            if port != 0 {
                // SAFETY: Re-enables our own live CFMachPortRef.
                unsafe { CGEventTapEnable(port as *mut c_void, 1) };
            }
        }
        return event;
    }

    if event.is_null() {
        return event;
    }

    // SAFETY: `event` is a non-null Quartz CGEventRef; reads documented/observed integer fields.
    let (source_pid, user_data, target_pid_field, subtype_raw, claim_raw, causing_pid) = unsafe {
        (
            CGEventGetIntegerValueField(event, K_CG_EVENT_SOURCE_UNIX_PROCESS_ID),
            CGEventGetIntegerValueField(event, K_CG_EVENT_SOURCE_USER_DATA),
            CGEventGetIntegerValueField(event, K_CG_EVENT_TARGET_UNIX_PROCESS_ID),
            CGEventGetIntegerValueField(event, K_CG_EVENT_COMPOUND_SUBTYPE),
            CGEventGetIntegerValueField(event, K_CG_EVENT_KEY_FOCUS_CLAIM),
            CGEventGetIntegerValueField(event, K_CG_EVENT_FOCUS_CAUSING_PID),
        )
    };

    // Pass sibling `computah` synthetic events straight through so concurrent agents never
    // mistake each other for human input or revoke each other's action fences.
    if source_pid != ctx.self_pid && user_data == COMPUTAH_SYNTHETIC_EVENT_MAGIC {
        return event;
    }

    let positive_recipient = i32::try_from(target_pid_field).ok().filter(|&pid| pid > 0);
    if source_pid != ctx.self_pid {
        if matches!(event_type, K_CG_EVENT_LEFT_MOUSE_DOWN | K_CG_EVENT_RIGHT_MOUSE_DOWN | K_CG_EVENT_OTHER_MOUSE_DOWN)
        {
            ctx.shared.user_took_over.store(true, Ordering::Release);
            if target_pid_field == ctx.target_pid
                && let Some(fence) = &ctx.action_fence
            {
                fence.revoke();
            }
            return event;
        }
        // A newer gain (or any focus event passing through after takeover) obsoletes any prior
        // swallowed loss for that PID.
        if event_type == K_CG_EVENT_FOCUS_CHANGE
            && let Some(recipient) = positive_recipient
            && let Ok(mut pending) = ctx.shared.pending_loss.lock()
        {
            match (subtype_raw & 0xffff) as u16 {
                SUBTYPE_FOCUS_GAINED => {
                    pending.remove(&recipient);
                }
                SUBTYPE_FOCUS_LOST if ctx.shared.user_took_over.load(Ordering::Acquire) => {
                    pending.remove(&recipient);
                }
                _ => {}
            }
        }
        // The human is driving now: never redirect their keys or hide their focus changes.
        if ctx.shared.user_took_over.load(Ordering::Acquire) {
            return event;
        }
    }

    match evaluate_focus_tap_event(
        event_type,
        source_pid,
        target_pid_field,
        subtype_raw,
        claim_raw,
        causing_pid,
        ctx.self_pid,
        ctx.target_pid,
        ctx.user_pid,
    ) {
        FocusTapDecision::Pass => {
            // A newer focus-lost that passes through supersedes any older swallowed loss for this PID.
            if event_type == K_CG_EVENT_FOCUS_CHANGE
                && (subtype_raw & 0xffff) as u16 == SUBTYPE_FOCUS_LOST
                && let Some(recipient) = positive_recipient
                && let Ok(mut pending) = ctx.shared.pending_loss.lock()
            {
                pending.remove(&recipient);
            }
            event
        }
        FocusTapDecision::Swallow => {
            // SAFETY: `event` is live; the copy is owned (+1) and replayed or released on scope drop.
            let copy = CfRef::from_owned(unsafe { CGEventCreateCopy(event) }.cast_const());
            if let (Some(copy), Some(recipient), Ok(mut pending)) =
                (copy, positive_recipient, ctx.shared.pending_loss.lock())
                && (pending.contains_key(&recipient) || pending.len() < MAX_SWALLOWED_FOCUS_EVENTS)
            {
                pending.insert(recipient, copy);
                return ptr::null_mut();
            }
            // Never swallow a focus loss that could not be captured for replay; drop any older
            // pending loss for that recipient since this newer loss is passing through.
            if let Some(recipient) = positive_recipient
                && let Ok(mut pending) = ctx.shared.pending_loss.lock()
            {
                pending.remove(&recipient);
            }
            event
        }
        FocusTapDecision::RedirectToUser { user_pid } => {
            // SAFETY: Redirects stray user keystroke back to the user's frontmost app.
            unsafe { CGEventPostToPid(user_pid, event) };
            ptr::null_mut()
        }
        FocusTapDecision::ReleaseKeyFocus { claim } => {
            let now_ms = monotonic_ms();
            let prev_claim = ctx.last_released_claim.load(Ordering::Acquire);
            let prev_ms = ctx.last_release_ms.load(Ordering::Acquire);
            ctx.shared.last_key_focus_claim.store(claim, Ordering::Release);
            if should_release_key_focus(prev_claim, prev_ms, claim, now_ms) {
                ctx.last_released_claim.store(claim, Ordering::Release);
                ctx.last_release_ms.store(now_ms, Ordering::Release);
                if let Some(status) = release_key_focus(claim) {
                    ctx.last_release_status.store(i64::from(status), Ordering::Release);
                }
            }
            event
        }
    }
}

/// Live qualification hook: drive a real `0xf102` key-focus-claim `CGEvent` through the focus tap
/// callback so it performs a genuine `CPSReleaseKeyFocus` for this process's own PSN (harmless:
/// a CLI test process holds no key focus). `None` unless the PSN lookup really succeeded.
/// Returns `(decision_was_release, status_of_the_callback's_own_release_call)`.
#[must_use]
pub fn drive_key_focus_claim_for_test() -> Option<(bool, Option<i32>)> {
    let mut own = ProcessSerialNumber::default();
    // SAFETY: `own` is a writable stack PSN; looks up this process's own serial number.
    let rc = unsafe { GetProcessForPID(i32::try_from(std::process::id()).ok()?, &raw mut own) };
    if rc != 0 || own.high_long_of_psn != 0 || own.low_long_of_psn == 0 {
        return None;
    }
    let claim = own.low_long_of_psn;
    let self_pid = i64::from(std::process::id());
    // SAFETY: Creates an owned blank CGEvent stamped as a WindowServer `0xf102` claim from `self_pid`.
    let ev = CfRef::from_owned(unsafe { CGEventCreate(ptr::null_mut()) }.cast_const())?;
    // SAFETY: `ev` is a live owned CGEventRef.
    unsafe {
        CGEventSetType(ev.as_mut_ptr(), K_CG_EVENT_FOCUS_CHANGE);
        CGEventSetIntegerValueField(ev.as_mut_ptr(), K_CG_EVENT_SOURCE_UNIX_PROCESS_ID, 0);
        CGEventSetIntegerValueField(ev.as_mut_ptr(), K_CG_EVENT_COMPOUND_SUBTYPE, i64::from(SUBTYPE_KEY_FOCUS_CLAIM));
        CGEventSetIntegerValueField(ev.as_mut_ptr(), K_CG_EVENT_KEY_FOCUS_CLAIM, i64::from(claim));
        CGEventSetIntegerValueField(ev.as_mut_ptr(), K_CG_EVENT_FOCUS_CAUSING_PID, self_pid);
    }
    let decision = evaluate_focus_tap_event(
        K_CG_EVENT_FOCUS_CHANGE,
        0,
        0,
        i64::from(SUBTYPE_KEY_FOCUS_CLAIM),
        i64::from(claim),
        self_pid,
        -1,
        self_pid,
        0,
    );
    let ctx = Box::new(FocusTapContext {
        self_pid: -1,
        target_pid: self_pid,
        user_pid: 0,
        stop_flag: Arc::new(AtomicBool::new(false)),
        tap_port: AtomicUsize::new(0),
        last_released_claim: AtomicU32::new(claim.wrapping_add(1)),
        last_release_ms: AtomicI64::new(0),
        last_release_status: AtomicI64::new(NO_RELEASE_STATUS),
        shared: Arc::new(FocusShared::default()),
        action_fence: None,
    });
    let ret = focus_guard_tap_cb(
        ptr::null_mut(),
        K_CG_EVENT_FOCUS_CHANGE,
        ev.as_mut_ptr(),
        (&raw const *ctx).cast_mut().cast(),
    );
    let passed = !ret.is_null();
    let released = ctx.last_released_claim.load(Ordering::Acquire) == claim;
    let raw_status = ctx.last_release_status.load(Ordering::Acquire);
    let status = (raw_status != NO_RELEASE_STATUS).then(|| i32::try_from(raw_status).ok()).flatten();
    Some((passed && released && decision == FocusTapDecision::ReleaseKeyFocus { claim }, status))
}

/// Running focus-guard tap thread owned by a `BackgroundFocusScope`.
pub(super) struct MutationTap {
    pub(super) shared: Arc<FocusShared>,
    stop_flag: Arc<AtomicBool>,
    run_loop: Arc<Mutex<Option<CfRef>>>,
    thread: Option<JoinHandle<()>>,
}

impl MutationTap {
    /// Start the tap and wait for it to be live. Retries once on transient WindowServer startup or
    /// event-tap table settlement races, and still fails closed (`None`) when permissions are
    /// missing or the tap cannot keep keyboard events.
    pub(super) fn start(target_pid: u32, user_pid: u32, action_fence: Option<RevocationFence>) -> Option<Self> {
        for attempt in 0..TAP_START_ATTEMPTS {
            if attempt > 0 {
                thread::sleep(Duration::from_millis(25));
            }
            if let Some(tap) = Self::start_once(target_pid, user_pid, action_fence.clone()) {
                return Some(tap);
            }
        }
        None
    }

    fn start_once(target_pid: u32, user_pid: u32, action_fence: Option<RevocationFence>) -> Option<Self> {
        let ready = Arc::new((Mutex::new(None::<bool>), Condvar::new()));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(FocusShared::default());
        let run_loop: Arc<Mutex<Option<CfRef>>> = Arc::new(Mutex::new(None));
        let (ready_bg, stop_bg, shared_bg) = (Arc::clone(&ready), Arc::clone(&stop_flag), Arc::clone(&shared));
        let rl_bg = Arc::clone(&run_loop);
        let self_pid = i64::from(std::process::id());
        let signal = move |ok: bool| {
            if let Ok(mut g) = ready_bg.0.lock() {
                *g = Some(ok);
                ready_bg.1.notify_all();
            }
        };

        let handle = thread::Builder::new()
            .name("computah-focus-guard".to_string())
            .spawn(move || {
                let ctx = Box::new(FocusTapContext {
                    self_pid,
                    target_pid: i64::from(target_pid),
                    user_pid: i64::from(user_pid),
                    stop_flag: Arc::clone(&stop_bg),
                    tap_port: AtomicUsize::new(0),
                    last_released_claim: AtomicU32::new(0),
                    last_release_ms: AtomicI64::new(0),
                    last_release_status: AtomicI64::new(NO_RELEASE_STATUS),
                    shared: shared_bg,
                    action_fence,
                });
                let mask: u64 = (1u64 << K_CG_EVENT_KEY_DOWN)
                    | (1u64 << K_CG_EVENT_KEY_UP)
                    | (1u64 << K_CG_EVENT_FLAGS_CHANGED)
                    | (1u64 << K_CG_EVENT_FOCUS_CHANGE)
                    | (1u64 << K_CG_EVENT_LEFT_MOUSE_DOWN)
                    | (1u64 << K_CG_EVENT_RIGHT_MOUSE_DOWN)
                    | (1u64 << K_CG_EVENT_OTHER_MOUSE_DOWN);
                let ctx_ptr: *mut FocusTapContext = (&raw const *ctx).cast_mut();
                wait_for_own_tap_drain(K_CG_ANNOTATED_SESSION_EVENT_TAP, TAP_DRAIN_WAIT_BUDGET);
                let Some(taps_before) = tap_ids_before() else {
                    signal(false);
                    return;
                };
                // SAFETY: `ctx_ptr` remains pinned until after `CFMachPortInvalidate` below.
                let tap = unsafe {
                    CGEventTapCreate(
                        K_CG_ANNOTATED_SESSION_EVENT_TAP,
                        K_CG_TAIL_APPEND_EVENT_TAP,
                        K_CG_EVENT_TAP_OPTION_DEFAULT,
                        mask,
                        focus_guard_tap_cb,
                        ctx_ptr.cast(),
                    )
                };
                if tap.is_null() {
                    signal(false);
                    return;
                }
                // Without key down/up the tap could not redirect stray keystrokes: fail closed.
                // Poll briefly in case WindowServer takes a few milliseconds under load to publish
                // the new tap in `CGGetEventTapList`.
                let mut keys_granted = false;
                for poll in 0..TAP_LIST_POLL_ATTEMPTS {
                    if poll > 0 {
                        thread::sleep(Duration::from_millis(10));
                    }
                    if new_tap_keeps_keyboard_events(&taps_before, K_CG_ANNOTATED_SESSION_EVENT_TAP) {
                        keys_granted = true;
                        break;
                    }
                }
                let src = if keys_granted {
                    // SAFETY: `tap` is a live owned CFMachPortRef.
                    unsafe { CFMachPortCreateRunLoopSource(ptr::null(), tap, 0) }
                } else {
                    ptr::null_mut()
                };
                if src.is_null() {
                    // SAFETY: Invalidates and releases the tap we own before reporting failure.
                    unsafe {
                        CFMachPortInvalidate(tap);
                        CFRelease(tap.cast());
                    }
                    signal(false);
                    return;
                }
                ctx.tap_port.store(tap as usize, Ordering::Release);
                // SAFETY: `tap` and `src` are live; both are removed, invalidated, and released below.
                unsafe {
                    let rl = CFRunLoopGetCurrent();
                    if let (Some(retained), Ok(mut g)) = (CfRef::retain_borrowed(rl.cast_const()), rl_bg.lock()) {
                        *g = Some(retained);
                    }
                    CFRunLoopAddSource(rl, src, kCFRunLoopDefaultMode);
                    CGEventTapEnable(tap, 1);
                    signal(true);
                    while !stop_bg.load(Ordering::Acquire) {
                        CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.05, 0);
                    }
                    CGEventTapEnable(tap, 0);
                    CFRunLoopRemoveSource(rl, src, kCFRunLoopDefaultMode);
                    CFMachPortInvalidate(tap);
                    if let Ok(mut g) = rl_bg.lock() {
                        *g = None;
                    }
                    ctx.tap_port.store(0, Ordering::Release);
                    CFRelease(src.cast());
                    CFRelease(tap.cast());
                }
                drop(ctx);
            })
            .ok()?;

        let (lock, cvar) = &*ready;
        let ok = lock
            .lock()
            .ok()
            .and_then(|g| cvar.wait_timeout_while(g, TAP_STARTUP_TIMEOUT, |r| r.is_none()).ok())
            .and_then(|(g, _)| *g)
            .unwrap_or(false);
        let tap = Self { shared, stop_flag, run_loop, thread: Some(handle) };
        ok.then_some(tap)
    }

    /// Stop the tap thread (waking its run loop) and wait for it to tear down the port.
    pub(super) fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(rl) = self.run_loop.lock().ok().and_then(|mut g| g.take()) {
            // SAFETY: `rl` is a CFRetain-owned CFRunLoopRef; stopping it only wakes `CFRunLoopRunInMode`.
            unsafe { CFRunLoopStop(rl.as_mut_ptr()) };
        }
        if let Some(handle) = self.thread.take()
            && handle.thread().id() != thread::current().id()
        {
            drop(handle.join());
        }
    }
}

impl Drop for MutationTap {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Live qualification helper: start and immediately stop a real annotated-session focus-guard tap
/// (verifying `CGGetEventTapList` kept its key down/up bits on this host).
#[must_use]
pub fn qualify_focus_tap_for_test(target_pid: u32, user_pid: u32) -> bool {
    let Some(mut tap) = MutationTap::start(target_pid, user_pid, None) else {
        return false;
    };
    tap.stop();
    true
}

#[cfg(test)]
mod tests {
    use std::ptr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicI64, AtomicU32, AtomicUsize, Ordering};

    use super::{
        CGEventCreate, CGEventSetIntegerValueField, CGEventSetType, CfRef, FocusTapContext,
        K_CG_EVENT_COMPOUND_SUBTYPE, K_CG_EVENT_FOCUS_CAUSING_PID, K_CG_EVENT_FOCUS_CHANGE, K_CG_EVENT_KEY_DOWN,
        K_CG_EVENT_LEFT_MOUSE_DOWN, K_CG_EVENT_SOURCE_UNIX_PROCESS_ID, K_CG_EVENT_TARGET_UNIX_PROCESS_ID,
        MAX_SWALLOWED_FOCUS_EVENTS, NO_RELEASE_STATUS, SUBTYPE_FOCUS_GAINED, SUBTYPE_FOCUS_LOST, focus_guard_tap_cb,
        should_release_key_focus,
    };

    #[test]
    fn key_focus_release_dedupes_burst_but_allows_repeat_claims_for_same_psn() {
        let psn = 0x1234;
        assert!(should_release_key_focus(0, 0, psn, 100));
        // Duplicate broadcast within 5 ms is suppressed.
        assert!(!should_release_key_focus(psn, 100, psn, 102));
        assert!(!should_release_key_focus(psn, 100, psn, 104));
        // Later claim for the same constant process PSN (e.g. drag drop) MUST be released again.
        assert!(should_release_key_focus(psn, 100, psn, 105));
        assert!(should_release_key_focus(psn, 100, psn, 250));
        // Different PSN is always released immediately.
        assert!(should_release_key_focus(psn, 100, psn + 1, 101));
    }

    // Pids no process can hold; no event below is ever posted.
    const SELF: i64 = 0x7fff_ff01;
    const TARGET: i64 = 0x7fff_ff02;
    const USER: i64 = 0x7fff_ff03;

    fn ctx() -> Box<FocusTapContext> {
        Box::new(FocusTapContext {
            self_pid: SELF,
            target_pid: TARGET,
            user_pid: USER,
            stop_flag: Arc::default(),
            tap_port: AtomicUsize::new(0),
            last_released_claim: AtomicU32::new(0),
            last_release_ms: AtomicI64::new(0),
            last_release_status: AtomicI64::new(NO_RELEASE_STATUS),
            shared: Arc::default(),
            action_fence: None,
        })
    }

    /// Drive one real `CGEvent` (from a non-self source) through the tap callback.
    fn passes(ctx: &FocusTapContext, event_type: u32, fields: &[(u32, i64)]) -> bool {
        // SAFETY: `CGEventCreate(NULL)` returns an owned blank event.
        let Some(ev) = CfRef::from_owned(unsafe { CGEventCreate(ptr::null_mut()) }.cast_const()) else {
            return false;
        };
        // SAFETY: `ev` is a live owned CGEventRef.
        unsafe {
            CGEventSetType(ev.as_mut_ptr(), event_type);
            CGEventSetIntegerValueField(ev.as_mut_ptr(), K_CG_EVENT_SOURCE_UNIX_PROCESS_ID, 0);
            for &(field, value) in fields {
                CGEventSetIntegerValueField(ev.as_mut_ptr(), field, value);
            }
        }
        let user_info = (&raw const *ctx).cast_mut().cast();
        !focus_guard_tap_cb(ptr::null_mut(), event_type, ev.as_mut_ptr(), user_info).is_null()
    }

    fn focus(ctx: &FocusTapContext, subtype: u16, recipient: i64, causing: i64) -> bool {
        passes(
            ctx,
            K_CG_EVENT_FOCUS_CHANGE,
            &[
                (K_CG_EVENT_COMPOUND_SUBTYPE, i64::from(subtype)),
                (K_CG_EVENT_TARGET_UNIX_PROCESS_ID, recipient),
                (K_CG_EVENT_FOCUS_CAUSING_PID, causing),
            ],
        )
    }

    fn has_pending_loss(ctx: &FocusTapContext, pid: i32) -> bool {
        ctx.shared.pending_loss.lock().is_ok_and(|g| g.contains_key(&pid))
    }

    fn pending_len(ctx: &FocusTapContext) -> usize {
        ctx.shared.pending_loss.lock().map_or(0, |g| g.len())
    }

    #[test]
    fn focus_loss_after_a_gain_is_still_replayed() {
        let c = ctx();
        assert!(focus(&c, SUBTYPE_FOCUS_GAINED, USER, USER));
        assert!(!has_pending_loss(&c, USER as i32));
        assert!(!focus(&c, SUBTYPE_FOCUS_LOST, USER, TARGET), "the target-caused loss is swallowed");
        assert!(has_pending_loss(&c, USER as i32));
        assert!(focus(&c, SUBTYPE_FOCUS_GAINED, USER, USER));
        assert!(!has_pending_loss(&c, USER as i32), "a later gain clears the pending loss");
    }

    #[test]
    fn passed_focus_loss_clears_older_swallowed_loss_and_ignores_pid_zero() {
        let c = ctx();
        assert!(!focus(&c, SUBTYPE_FOCUS_LOST, USER, TARGET));
        assert!(has_pending_loss(&c, USER as i32));
        assert!(focus(&c, SUBTYPE_FOCUS_LOST, USER, USER), "non-target loss passes through");
        assert!(!has_pending_loss(&c, USER as i32), "passed loss must clear older swallowed loss");
        assert!(focus(&c, SUBTYPE_FOCUS_LOST, 0, TARGET), "PID 0 must not be swallowed for replay");
        assert_eq!(pending_len(&c), 0);
    }

    #[test]
    fn click_in_the_target_interrupts_dispatch_but_other_apps_do_not() {
        let mut context = ctx();
        let fence = crate::driver::RevocationFence::new();
        context.action_fence = Some(fence.clone());
        assert!(passes(&context, K_CG_EVENT_LEFT_MOUSE_DOWN, &[(K_CG_EVENT_TARGET_UNIX_PROCESS_ID, USER)]));
        assert!(!fence.is_revoked());
        assert!(passes(&context, K_CG_EVENT_LEFT_MOUSE_DOWN, &[(K_CG_EVENT_TARGET_UNIX_PROCESS_ID, TARGET)]));
        assert!(fence.is_revoked());
    }

    #[test]
    fn human_takeover_stops_all_interception() {
        let c = ctx();
        assert!(passes(&c, K_CG_EVENT_LEFT_MOUSE_DOWN, &[]));
        assert!(c.shared.user_took_over.load(Ordering::Acquire));
        assert!(focus(&c, SUBTYPE_FOCUS_LOST, USER, TARGET), "focus changes pass once the human took over");
        assert_eq!(pending_len(&c), 0);
        assert!(
            passes(&c, K_CG_EVENT_KEY_DOWN, &[(K_CG_EVENT_TARGET_UNIX_PROCESS_ID, TARGET)]),
            "keys aimed at the target are no longer redirected"
        );
    }

    #[test]
    fn focus_loss_that_cannot_be_captured_passes_through() {
        let c = ctx();
        for i in 0..MAX_SWALLOWED_FOCUS_EVENTS {
            let pid = USER + i as i64;
            assert!(!focus(&c, SUBTYPE_FOCUS_LOST, pid, TARGET));
        }
        let overflow_pid = USER + MAX_SWALLOWED_FOCUS_EVENTS as i64;
        assert!(focus(&c, SUBTYPE_FOCUS_LOST, overflow_pid, TARGET), "a full replay map must not swallow more");
        assert_eq!(pending_len(&c), MAX_SWALLOWED_FOCUS_EVENTS);
    }

    #[test]
    fn sibling_computah_synthetic_events_do_not_trigger_human_takeover_or_revoke_fence() {
        use super::super::ffi::{COMPUTAH_SYNTHETIC_EVENT_MAGIC, K_CG_EVENT_SOURCE_USER_DATA};

        let mut context = ctx();
        let fence = crate::driver::RevocationFence::new();
        context.action_fence = Some(fence.clone());
        // Sibling computah process clicking the same target app with the shared synthetic magic:
        assert!(passes(
            &context,
            K_CG_EVENT_LEFT_MOUSE_DOWN,
            &[
                (K_CG_EVENT_SOURCE_UNIX_PROCESS_ID, 9999),
                (K_CG_EVENT_SOURCE_USER_DATA, COMPUTAH_SYNTHETIC_EVENT_MAGIC),
                (K_CG_EVENT_TARGET_UNIX_PROCESS_ID, TARGET),
            ],
        ));
        assert!(!context.shared.user_took_over.load(Ordering::Acquire), "sibling agent must not trip human takeover");
        assert!(!fence.is_revoked(), "sibling agent must not revoke action fence");

        // Genuine human click (user_data == 0) in the same target app MUST still revoke immediately:
        assert!(passes(
            &context,
            K_CG_EVENT_LEFT_MOUSE_DOWN,
            &[(K_CG_EVENT_TARGET_UNIX_PROCESS_ID, TARGET)],
        ));
        assert!(context.shared.user_took_over.load(Ordering::Acquire));
        assert!(fence.is_revoked());
    }
}
