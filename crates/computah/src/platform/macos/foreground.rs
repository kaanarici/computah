//! macOS explicit opt-in HID foreground lock (strict `source_pid == self_pid` filter, Escape abort
//! from any non-self source keyed by `foreground_id` that trips the reservation's in-flight fences
//! on the tap thread, a bounded Escape-only key-up drain, retained `CFRunLoopRef` for zero UAF,
//! fail-closed tap/run-loop-source startup with a verified keyboard event mask) and target-scoped
//! human-activity yield.

#![allow(unsafe_code, reason = "isolated macOS Quartz HID event tap & cursor FFI")]

use std::cell::Cell;
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::driver::{DriverError, RevocationFence};
use crate::lease::now_epoch_ms;
use crate::platform::foreground_lease::CrossAgentForegroundLease;
use crate::platform::planner::should_yield_to_human;
use crate::protocol::Rect;
use crate::receipt::RefusalCode;

use super::capture::{find_window_by_id, topmost_window_at_point};
use super::cf_helpers::frontmost_application_pid;
use super::ffi::{
    CFMachPortCreateRunLoopSource, CFMachPortInvalidate, CFRelease, CFRunLoopAddSource, CFRunLoopGetCurrent,
    CFRunLoopRemoveSource, CFRunLoopRunInMode, CFRunLoopStop, CGAssociateMouseAndMouseCursorPosition, CGEventCreate,
    CGEventCreateKeyboardEvent, CGEventGetIntegerValueField, CGEventGetLocation, CGEventGetType, CGEventPost, CGEventRef,
    CGEventSetIntegerValueField, CGEventSourceButtonState, CGEventSourceCounterForEventType, CGEventSourceCreate,
    CGEventSourceSecondsSinceLastEventType, CGEventTapCreate, CGEventTapEnable, CGPoint, CGWarpMouseCursorPosition,
    CfRef, K_CG_ANNOTATED_SESSION_EVENT_TAP, K_CG_ANY_INPUT_EVENT_TYPE, K_CG_EVENT_FLAGS_CHANGED, K_CG_EVENT_LEFT_MOUSE_DOWN,
    K_CG_EVENT_LEFT_MOUSE_UP, K_CG_EVENT_OTHER_MOUSE_DOWN, K_CG_EVENT_OTHER_MOUSE_UP, K_CG_EVENT_RIGHT_MOUSE_DOWN,
    K_CG_EVENT_RIGHT_MOUSE_UP, K_CG_EVENT_TAP_OPTION_LISTEN_ONLY, K_CG_TAIL_APPEND_EVENT_TAP,
    COMPUTAH_SYNTHETIC_EVENT_MAGIC, K_CG_EVENT_KEY_DOWN, K_CG_EVENT_KEY_UP,
    K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION, K_CG_EVENT_SOURCE_STATE_HID_SYSTEM,
    K_CG_EVENT_SOURCE_UNIX_PROCESS_ID, K_CG_EVENT_SOURCE_USER_DATA, K_CG_EVENT_TARGET_UNIX_PROCESS_ID,
    K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT,
    K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT, K_CG_EVENT_TAP_OPTION_DEFAULT, K_CG_HEAD_INSERT_EVENT_TAP,
    K_CG_HID_EVENT_TAP, K_CG_KEYBOARD_EVENT_KEYCODE, K_CG_MOUSE_BUTTON_LEFT, kCFRunLoopDefaultMode,
};
use super::tap_list::{new_tap_keeps_keyboard_events, tap_ids_before};

const ESCAPE_KEYCODE: i64 = 0x35;
const KEYBOARD_QUIET_SECS: f64 = 0.5;
const KEY_EVENTS: [u32; 2] = [K_CG_EVENT_KEY_DOWN, K_CG_EVENT_KEY_UP];
/// Exact 24-type HID event mask covering mouse, keyboard, scroll, tablet, gesture, magnify, swipe, rotate, pressure.
const FOREGROUND_HID_EVENTS_MASK: u64 = 0x0000_0005_efdc_1cfe;
/// After Escape KEY_DOWN the tap stays up only to swallow the paired KEY_UP, for at most this long.
const ESCAPE_DRAIN_WINDOW: Duration = Duration::from_millis(250);

/// Keys and button presses this process posted as hardware input that have yet to come out at the far end.
static IN_FLIGHT: AtomicI64 = AtomicI64::new(0);
/// Quartz times a key when it is delivered, which can be well after our own tap saw it.
static LAST_DELIVERED_KEY: Mutex<Option<Instant>> = Mutex::new(None);
/// Another program's event tap can hold our input this long between events, or swallow one for good.
const DELIVERY_PATIENCE: Duration = Duration::from_millis(300);
const DELIVERY_LIMIT: Duration = Duration::from_secs(5);
const DELIVERED_EVENTS_MASK: u64 = 1 << K_CG_EVENT_KEY_DOWN | 1 << K_CG_EVENT_KEY_UP
    | 1 << K_CG_EVENT_LEFT_MOUSE_DOWN | 1 << K_CG_EVENT_LEFT_MOUSE_UP
    | 1 << K_CG_EVENT_RIGHT_MOUSE_DOWN | 1 << K_CG_EVENT_RIGHT_MOUSE_UP
    | 1 << K_CG_EVENT_OTHER_MOUSE_DOWN | 1 << K_CG_EVENT_OTHER_MOUSE_UP;

/// Post `event` as hardware input. It reaches whichever app is in front when it is delivered, not when it is posted.
pub(super) fn post_hid(event: &CfRef) {
    // SAFETY: `event` is an owned live CGEventRef.
    unsafe {
        if DELIVERED_EVENTS_MASK & 1 << CGEventGetType(event.as_mut_ptr()) != 0 {
            IN_FLIGHT.fetch_add(1, Ordering::AcqRel);
        }
        CGEventPost(K_CG_HID_EVENT_TAP, event.as_mut_ptr());
    }
}

/// Listens after every other tap, where an event goes to its app.
extern "C" fn delivered_tap_cb(_: *mut c_void, event_type: u32, event: *mut c_void, _: *mut c_void) -> *mut c_void {
    if !event.is_null()
        // SAFETY: Quartz passes a live event, or null when it disables the tap.
        && unsafe { CGEventGetIntegerValueField(event, K_CG_EVENT_SOURCE_UNIX_PROCESS_ID) } == i64::from(std::process::id())
    {
        IN_FLIGHT.fetch_sub(1, Ordering::AcqRel);
        if KEY_EVENTS.contains(&event_type)
            && let Ok(mut at) = LAST_DELIVERED_KEY.lock()
        {
            *at = Some(Instant::now());
        }
    }
    event
}

/// Wait until nothing of ours is on its way, for as long as it keeps moving.
fn wait_for_delivery(stopped: &AtomicBool) {
    let limit = Instant::now() + DELIVERY_LIMIT;
    let mut left = IN_FLIGHT.load(Ordering::Acquire);
    let mut moved = Instant::now();
    while left > 0 && !stopped.load(Ordering::Acquire) && moved.elapsed() < DELIVERY_PATIENCE && Instant::now() < limit {
        thread::sleep(Duration::from_millis(1));
        let now = IN_FLIGHT.load(Ordering::Acquire);
        if now != left {
            (left, moved) = (now, Instant::now());
        }
    }
}

pub(super) type EscapeCallback = Arc<dyn Fn(String) + Send + Sync>;
/// Latched `foreground_id` whose lock saw Escape.
pub(super) type EscapeLatch = Arc<Mutex<Option<String>>>;

/// In-flight fences of `act`s dispatched under one reservation; Escape trips them on the tap thread.
#[derive(Default)]
struct EscapeFences {
    latched: bool,
    armed: Vec<Weak<AtomicBool>>,
}

impl EscapeFences {
    fn trip_all(&mut self) {
        self.latched = true;
        for flag in self.armed.drain(..).filter_map(|weak| weak.upgrade()) {
            flag.store(true, Ordering::Release);
        }
    }
}

/// Process-wide timestamp (epoch ms) of the most recent synthetic CGEvent posted by this helper
/// (including focus events, button-release drops, and keyboard posts) so `hid_interacted_since`
/// never mistakes our own synthetic events for human activity (`UserActive`).
static LAST_SELF_INPUT_EPOCH_MS: AtomicU64 = AtomicU64::new(0);

/// Record that this helper just posted a synthetic CGEvent.
pub(super) fn record_self_input() {
    LAST_SELF_INPUT_EPOCH_MS.store(now_epoch_ms(), Ordering::Release);
}

/// Active HID foreground lock passing ONLY self-tagged events. Escape from any non-self source
/// revokes immediately, then the tap drains just the paired Escape KEY_UP before tearing down.
pub(super) struct ForegroundGuard {
    saved_cursor: Arc<Mutex<Option<CGPoint>>>,
    stop_flag: Arc<AtomicBool>,
    run_loop: Arc<Mutex<Option<CfRef>>>,
    fences: Arc<Mutex<EscapeFences>>,
    last_non_self_hid_ms: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
    _cross_agent: CrossAgentForegroundLease,
}

// Quartz counts foreground posts as activity even in the HID state table. Carry the
// expected session counters from one foreground tap to the next in the shared driver.
// Only keys actually observed with our PID and stamp advance the expected counts.
#[derive(Clone, Copy, Default)]
struct KeyboardHistory {
    expected: [u32; 2],
    last_agent: Option<Instant>,
    last_other: Option<Instant>,
}

static LAST_KEYBOARD: Mutex<Option<KeyboardHistory>> = Mutex::new(None);

impl KeyboardHistory {
    fn observe(&mut self, event_type: u32, agent: bool) {
        let Some(index) = KEY_EVENTS.iter().position(|&kind| kind == event_type) else { return };
        if agent {
            self.expected[index] = self.expected[index].wrapping_add(1);
            self.last_agent = Some(Instant::now());
        } else {
            // A human key can be swallowed by the lock before Quartz updates its clocks.
            self.last_other = Some(Instant::now());
        }
    }

    fn check(&self, now: Instant, counts: [u32; 2], down: f64, up: f64) -> Result<(), DriverError> {
        let age = |at| now.saturating_duration_since(at).as_secs_f64();
        // Repeats may reset an idle clock without advancing a counter. Never excuse
        // an event newer than the tap's last stamped key, or a swallowed user key.
        let agent = self.last_agent.map_or(f64::INFINITY, age);
        let quiet = down >= KEYBOARD_QUIET_SECS && up >= KEYBOARD_QUIET_SECS;
        let ours = self.expected == counts && agent < KEYBOARD_QUIET_SECS && down >= agent && up >= agent;
        if (quiet || ours) && self.last_other.is_none_or(|at| age(at) >= KEYBOARD_QUIET_SECS) {
            return Ok(());
        }
        Err(DriverError::refused(RefusalCode::UserActive, "wait for typing to stop before taking foreground control"))
    }
}

#[derive(Default)]
struct TapContext {
    keyboard: Cell<KeyboardHistory>,
    self_pid: i64,
    foreground_id: String,
    escaped: EscapeLatch,
    fences: Arc<Mutex<EscapeFences>>,
    stop_flag: Arc<AtomicBool>,
    tap_port: AtomicUsize,
    escape_down: Cell<Option<Instant>>,
    escape_up_seen: Cell<bool>,
    /// Epoch ms of the most recent non-self HID event observed by this foreground tap (`0` = none).
    last_non_self_hid_ms: Arc<AtomicU64>,
    on_escape: Option<EscapeCallback>,
}

impl TapContext {
    fn draining(&self) -> bool {
        !self.escape_up_seen.get() && self.escape_down.get().is_some_and(|at| at.elapsed() < ESCAPE_DRAIN_WINDOW)
    }
}

extern "C" fn foreground_hid_tap_cb(
    _proxy: *mut c_void,
    event_type: u32,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef {
    if user_info.is_null() {
        return event;
    }
    // SAFETY: `user_info` points to heap-pinned `TapContext` alive until tap invalidation.
    let ctx = unsafe { &*(user_info.cast::<TapContext>()) };

    if event_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT || event_type == K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT {
        if !ctx.stop_flag.load(Ordering::Acquire) || ctx.draining() {
            let port = ctx.tap_port.load(Ordering::Acquire);
            if port != 0 {
                // SAFETY: `port` is this tap's live CFMachPortRef while not stopping.
                unsafe { CGEventTapEnable(port as *mut c_void, 1) };
            }
        }
        return event;
    }

    if event.is_null() {
        return event;
    }
    // SAFETY: `event` is a non-null Quartz CGEventRef.
    let (source_pid, user_data, target_pid) = unsafe {
        (
            CGEventGetIntegerValueField(event, K_CG_EVENT_SOURCE_UNIX_PROCESS_ID),
            CGEventGetIntegerValueField(event, K_CG_EVENT_SOURCE_USER_DATA),
            CGEventGetIntegerValueField(event, K_CG_EVENT_TARGET_UNIX_PROCESS_ID),
        )
    };
    let mut keyboard = ctx.keyboard.get();
    keyboard.observe(event_type, source_pid == ctx.self_pid && user_data == COMPUTAH_SYNTHETIC_EVENT_MAGIC);
    ctx.keyboard.set(keyboard);
    // Allow our own process's stamped events, and pass through targeted background events from
    // sibling `computah` agents without mistaking them for human input or Escape.
    if source_pid == ctx.self_pid || (user_data == COMPUTAH_SYNTHETIC_EVENT_MAGIC && target_pid != 0) {
        return event;
    }
    ctx.last_non_self_hid_ms.store(now_epoch_ms(), Ordering::Release);
    let is_escape = KEY_EVENTS.contains(&event_type)
        // SAFETY: `event` is a keyboard CGEventRef.
        && unsafe { CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) } == ESCAPE_KEYCODE;

    // Escape already revoked control: only the paired Escape KEY_UP is still swallowed.
    if ctx.escape_down.get().is_some() {
        if is_escape && event_type == K_CG_EVENT_KEY_UP && ctx.draining() {
            ctx.escape_up_seen.set(true);
            return ptr::null_mut();
        }
        return event;
    }

    // Escape from ANY non-self source (hardware, Screen Sharing, accessibility tools) aborts:
    // trip this reservation's in-flight fences right here, then queue the lease cleanup.
    if is_escape && event_type == K_CG_EVENT_KEY_DOWN {
        if let Ok(mut fences) = ctx.fences.lock() {
            fences.trip_all();
        }
        ctx.escape_down.set(Some(Instant::now()));
        if let Ok(mut latch) = ctx.escaped.lock() {
            *latch = Some(ctx.foreground_id.clone());
        }
        ctx.stop_flag.store(true, Ordering::Release);
        if let Some(cb) = ctx.on_escape.clone() {
            let fg_id = ctx.foreground_id.clone();
            // Release the reservation off the tap thread so the tap never stalls.
            drop(thread::Builder::new().name("computah-escape".to_string()).spawn(move || cb(fg_id)));
        }
        return ptr::null_mut();
    }
    ptr::null_mut()
}

/// Result of driving a synthetic `CGEvent` directly through `foreground_hid_tap_cb` in tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HidTapTestOutcome {
    pub passed_through: bool,
    pub escape_triggered: bool,
    pub draining: bool,
    pub stop_triggered: bool,
    /// The in-flight fence armed under this reservation was tripped synchronously by the tap.
    pub fence_tripped: bool,
}

/// Drive real CoreGraphics keyboard events directly through `foreground_hid_tap_cb` to verify
/// Escape revocation (latched by `foreground_id`, fence tripped on the tap thread), the
/// Escape-only key-up drain, and strict `source_pid == self_pid` filtering.
#[must_use]
pub fn test_hid_tap_sequence(self_pid: i64, events: &[(u32, u16, i64)]) -> Option<Vec<HidTapTestOutcome>> {
    let fence = RevocationFence::for_foreground("fg-test");
    let mut fences = EscapeFences::default();
    fences.armed.push(fence.downgrade());
    let ctx = Box::new(TapContext {
        self_pid,
        foreground_id: "fg-test".to_string(),
        fences: Arc::new(Mutex::new(fences)),
        ..TapContext::default()
    });
    let ctx_ptr: *mut TapContext = (&raw const *ctx).cast_mut();
    // SAFETY: Allocates real Quartz keyboard CGEvents and invokes `foreground_hid_tap_cb` directly
    // without posting them to the OS.
    let src = CfRef::from_owned(unsafe { CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM).cast_const() })?;
    let mut results = Vec::with_capacity(events.len());
    for &(event_type, keycode, source_pid) in events {
        let is_down = u8::from(event_type == K_CG_EVENT_KEY_DOWN);
        // SAFETY: `src` is a live CGEventSourceRef.
        let ev =
            CfRef::from_owned(unsafe { CGEventCreateKeyboardEvent(src.as_mut_ptr(), keycode, is_down).cast_const() })?;
        // SAFETY: Stamps field 41 (`source_pid`) onto the freshly created event.
        unsafe {
            CGEventSetIntegerValueField(ev.as_mut_ptr(), K_CG_EVENT_SOURCE_UNIX_PROCESS_ID, source_pid);
        }
        let ret = foreground_hid_tap_cb(ptr::null_mut(), event_type, ev.as_mut_ptr(), ctx_ptr.cast());
        results.push(HidTapTestOutcome {
            passed_through: !ret.is_null(),
            escape_triggered: ctx.escaped.lock().ok().is_some_and(|g| g.as_deref() == Some("fg-test")),
            draining: ctx.draining(),
            stop_triggered: ctx.stop_flag.load(Ordering::Acquire),
            fence_tripped: fence.is_revoked(),
        });
    }
    drop(ctx);
    Some(results)
}

fn require_quiet_keyboard() -> Result<KeyboardHistory, DriverError> {
    let history = LAST_KEYBOARD.lock().ok().and_then(|h| *h).unwrap_or_default();
    let now = Instant::now();
    let down = session_idle_secs(K_CG_EVENT_KEY_DOWN);
    let up = session_idle_secs(K_CG_EVENT_KEY_UP);
    let counts = KEY_EVENTS.map(|kind| {
        // SAFETY: Pure read of the WindowServer session event counter.
        unsafe { CGEventSourceCounterForEventType(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION, kind) }
    });
    history.check(now, counts, down, up)?;
    Ok(KeyboardHistory { expected: counts, ..history })
}

impl ForegroundGuard {
    pub(super) fn engage(
        foreground_id: &str,
        escaped: EscapeLatch,
        on_escape: Option<EscapeCallback>,
        cross_agent: CrossAgentForegroundLease,
    ) -> Result<Self, DriverError> {
        let saved_cursor = Arc::new(Mutex::new(current_cursor_location_point()));
        let run_loop: Arc<Mutex<Option<CfRef>>> = Arc::default();
        let (sender, ready) = mpsc::channel();
        let signal = move |result| drop(sender.send(result));
        let tap_ctx = Box::new(TapContext {
            self_pid: i64::from(std::process::id()),
            foreground_id: foreground_id.to_owned(),
            escaped,
            on_escape,
            ..TapContext::default()
        });
        let fences = Arc::clone(&tap_ctx.fences);
        let last_non_self_hid_ms = Arc::clone(&tap_ctx.last_non_self_hid_ms);
        let stop_flag = Arc::clone(&tap_ctx.stop_flag);
        let rl_clone = Arc::clone(&run_loop);
        let cursor_clone = Arc::clone(&saved_cursor);
        let denied = |msg: &str| DriverError::refused(RefusalCode::PermissionDenied, msg);

        let handle = thread::Builder::new()
            .name("computah-hid-tap".to_string())
            .spawn(move || {
                let Some(taps_before) = tap_ids_before() else {
                    return signal(Err(denied("CGGetEventTapList failed before creating HID event tap")));
                };
                match require_quiet_keyboard() {
                    Ok(history) => tap_ctx.keyboard.set(history),
                    Err(err) => return signal(Err(err)),
                }
                let ctx_ptr: *mut TapContext = (&raw const *tap_ctx).cast_mut();
                // SAFETY: `ctx_ptr` stays pinned until after `CFMachPortInvalidate` below.
                let tap = unsafe {
                    CGEventTapCreate(
                        K_CG_HID_EVENT_TAP,
                        K_CG_HEAD_INSERT_EVENT_TAP,
                        K_CG_EVENT_TAP_OPTION_DEFAULT,
                        FOREGROUND_HID_EVENTS_MASK,
                        foreground_hid_tap_cb,
                        ctx_ptr.cast(),
                    )
                };
                if tap.is_null() {
                    return signal(Err(denied("failed to create HID event tap (grant Input Monitoring permission)")));
                }
                // Quartz strips keyboard bits it will not deliver: without them Escape cannot abort.
                let keys_granted = new_tap_keeps_keyboard_events(&taps_before, K_CG_HID_EVENT_TAP);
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
                    return signal(Err(denied(if keys_granted {
                        "failed to create HID event tap run-loop source"
                    } else {
                        "HID event tap was granted without key down/up events; Escape could not abort (grant \
                         Input Monitoring)"
                    })));
                }
                tap_ctx.tap_port.store(tap as usize, Ordering::Release);
                IN_FLIGHT.store(0, Ordering::Release);
                // Without this tap, input is only as safe as before: letting go waits `DELIVERY_PATIENCE` at most.
                // SAFETY: The callback uses no context. Both handles are released after the run loop ends.
                let (delivered, delivered_src) = unsafe {
                    let tap = CGEventTapCreate(
                        K_CG_ANNOTATED_SESSION_EVENT_TAP, K_CG_TAIL_APPEND_EVENT_TAP, K_CG_EVENT_TAP_OPTION_LISTEN_ONLY,
                        DELIVERED_EVENTS_MASK, delivered_tap_cb, ptr::null_mut(),
                    );
                    let src = if tap.is_null() { ptr::null_mut() } else { CFMachPortCreateRunLoopSource(ptr::null(), tap, 0) };
                    (tap, src)
                };

                // SAFETY: `tap`/`src` are live; the run loop is retained with `CfRef` before sharing
                // across threads and released only after removal/invalidation.
                unsafe {
                    let rl = CFRunLoopGetCurrent();
                    if let Some(retained_rl) = CfRef::retain_borrowed(rl.cast_const())
                        && let Ok(mut guard) = rl_clone.lock()
                    {
                        *guard = Some(retained_rl);
                    }
                    CFRunLoopAddSource(rl, src, kCFRunLoopDefaultMode);
                    CGEventTapEnable(tap, 1);
                    if !delivered_src.is_null() {
                        CFRunLoopAddSource(rl, delivered_src, kCFRunLoopDefaultMode);
                        CGEventTapEnable(delivered, 1);
                    }
                    signal(Ok(()));
                    while !tap_ctx.stop_flag.load(Ordering::Acquire) || tap_ctx.draining() {
                        CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.02, 0);
                    }
                    CGEventTapEnable(tap, 0);
                    CFRunLoopRemoveSource(rl, src, kCFRunLoopDefaultMode);
                    CFMachPortInvalidate(tap);
                    if !delivered.is_null() {
                        CFMachPortInvalidate(delivered);
                        CFRelease(delivered.cast());
                    }
                    if !delivered_src.is_null() {
                        CFRelease(delivered_src.cast());
                    }
                    if let Ok(mut guard) = rl_clone.lock() {
                        *guard = None;
                    }
                    tap_ctx.tap_port.store(0, Ordering::Release);
                    CFRelease(src.cast());
                    CFRelease(tap.cast());
                }
                if let Ok(mut history) = LAST_KEYBOARD.lock() {
                    let mut keyboard = tap_ctx.keyboard.get();
                    let delivered = LAST_DELIVERED_KEY.lock().ok().and_then(|at| *at);
                    keyboard.last_agent = keyboard.last_agent.map(|at| delivered.map_or(at, |late| late.max(at)));
                    *history = Some(keyboard);
                }
                if tap_ctx.escape_down.get().is_some() {
                    restore_saved_cursor(&cursor_clone);
                }
                drop(tap_ctx);
            })
            .map_err(|err| DriverError::new(format!("failed to spawn HID tap thread: {err}")))?;

        let startup = ready.recv_timeout(Duration::from_secs(2))
            .unwrap_or_else(|_| Err(denied("HID tap startup timed out")));

        if let Err(err) = startup {
            stop_flag.store(true, Ordering::Release);
            drop(handle.join());
            return Err(err);
        }

        Ok(Self {
            saved_cursor,
            stop_flag,
            run_loop,
            fences,
            last_non_self_hid_ms,
            thread: Some(handle),
            _cross_agent: cross_agent,
        })
    }

    #[must_use]
    pub(super) fn last_non_self_hid_ms(&self) -> u64 {
        self.last_non_self_hid_ms.load(Ordering::Acquire)
    }

    /// Arm `fence` so Escape on this lock trips it from the tap thread (at once if already latched).
    pub(super) fn attach_fence(&self, fence: &RevocationFence) {
        match self.fences.lock() {
            Ok(mut fences) if !fences.latched => {
                fences.armed.retain(|weak| weak.strong_count() > 0);
                fences.armed.push(fence.downgrade());
            }
            _ => fence.revoke(),
        }
    }

    pub(super) fn stop_tap(&mut self) {
        let Some(handle) = self.thread.take() else { return };
        // Keys still on their way would go to the user's app once it is back in front.
        wait_for_delivery(&self.stop_flag);
        self.stop_flag.store(true, Ordering::Release);
        let retained_rl = self.run_loop.lock().ok().and_then(|mut guard| guard.take());
        if let Some(rl) = retained_rl {
            // SAFETY: `rl` is a CFRetain-owned CFRunLoopRef; stopping it cannot UAF.
            unsafe { CFRunLoopStop(rl.as_mut_ptr()) };
        }
        if handle.thread().id() != thread::current().id() {
            drop(handle.join());
        }
        restore_saved_cursor(&self.saved_cursor);
    }
}

impl Drop for ForegroundGuard {
    fn drop(&mut self) {
        self.stop_tap();
    }
}

fn restore_saved_cursor(saved: &Mutex<Option<CGPoint>>) {
    let pt = saved.lock().ok().and_then(|mut guard| guard.take());
    if let Some(pt) = pt {
        // SAFETY: Restores the user's pre-foreground cursor location and mouse association.
        unsafe {
            let _ = CGWarpMouseCursorPosition(pt);
            let _ = CGAssociateMouseAndMouseCursorPosition(1);
        }
    }
}

/// Target-scoped human-activity yield check.
///
/// When `fg_non_self_hid_ms` is `Some(ts)` (an active `ForegroundGuard` HID tap is filtering
/// `source_pid == self_pid`), yields ONLY when the tap actually saw a non-self HID event after
/// `since_epoch_ms` — eliminating false `UserActive` from synthetic events or clock jitter.
/// In background mode, yields only when human HID input targets the leased app/window.
#[must_use]
pub(super) fn human_interacted_with_target(
    pid: u32,
    window_id: u64,
    since_epoch_ms: u64,
    last_self_input: Option<Instant>,
    fg_non_self_hid_ms: Option<u64>,
) -> bool {
    if let Some(non_self_ms) = fg_non_self_hid_ms {
        return non_self_ms > since_epoch_ms;
    }
    let hid_active = hid_interacted_since(since_epoch_ms, last_self_input);
    if !hid_active {
        return false;
    }
    let front_pid = frontmost_application_pid();
    let cursor = current_cursor_location_point().map(|p| (p.x, p.y));
    let leased_bounds: Option<Rect> = find_window_by_id(pid, window_id).ok().flatten().map(|w| w.bounds);
    let top_is_leased = cursor
        .and_then(|(x, y)| topmost_window_at_point(x, y))
        .is_some_and(|(top_pid, top_wid)| top_pid == pid && top_wid == window_id);

    should_yield_to_human(false, pid, front_pid, leased_bounds, cursor, top_is_leased, hid_active)
}

fn classify_hid_activity(elapsed_secs: f64, idle_secs: f64, since_self_secs: Option<f64>, button_held: bool) -> bool {
    if elapsed_secs <= 0.02 {
        return false;
    }
    if button_held {
        return true;
    }
    if !idle_secs.is_finite() || idle_secs < 0.0 || idle_secs >= elapsed_secs {
        return false;
    }
    // If our own helper posted a synthetic CGEvent at `since_self` ago, and the OS session idle
    // timer is at or older than `since_self` (within 200 ms VM/kernel delivery tolerance), the
    // observed session activity came from our own synthetic post rather than a human.
    if let Some(since_self) = since_self_secs
        && since_self <= elapsed_secs + 0.25
        && idle_secs + 0.20 >= since_self
    {
        return false;
    }
    true
}

fn session_idle_secs(event_type: u32) -> f64 {
    // SAFETY: Pure read of Quartz combined session idle time since the specified event type.
    unsafe { CGEventSourceSecondsSinceLastEventType(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION, event_type) }
}

/// True when the person at the machine may have changed the front app since `since_epoch_ms`: a mouse press, or a
/// modifier released in the last 250 ms (Cmd+Tab switches on release). Plain typing changes no front app.
pub(super) fn user_switched_app_since(since_epoch_ms: u64) -> bool {
    // SAFETY: Pure reads of the hardware event state, which events posted to one process do not touch.
    let idle = |kind| unsafe { CGEventSourceSecondsSinceLastEventType(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM, kind) };
    let elapsed = now_epoch_ms().saturating_sub(since_epoch_ms) as f64 / 1000.0;
    idle(K_CG_EVENT_LEFT_MOUSE_DOWN) < elapsed || idle(K_CG_EVENT_FLAGS_CHANGED) < 0.25
}

pub(super) fn hid_interacted_since(since_epoch_ms: u64, last_self_input: Option<Instant>) -> bool {
    let now_ms = now_epoch_ms();
    let elapsed_secs = now_ms.saturating_sub(since_epoch_ms) as f64 / 1000.0;
    if elapsed_secs <= 0.02 {
        return false;
    }
    let idle_secs = session_idle_secs(K_CG_ANY_INPUT_EVENT_TYPE);
    let local = last_self_input.map(|time| time.elapsed().as_secs_f64());
    let posted = LAST_SELF_INPUT_EPOCH_MS.load(Ordering::Acquire);
    let global = (posted > 0).then(|| now_ms.saturating_sub(posted) as f64 / 1000.0);
    let since_self = local.into_iter().chain(global).reduce(f64::min);
    // SAFETY: Pure read of left mouse button state.
    let button_held =
        unsafe { CGEventSourceButtonState(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION, K_CG_MOUSE_BUTTON_LEFT) != 0 };
    classify_hid_activity(elapsed_secs, idle_secs, since_self, button_held)
}

fn current_cursor_location_point() -> Option<CGPoint> {
    // SAFETY: `CGEventCreate(NULL)` snapshots current cursor coordinates.
    let ev = CfRef::from_owned(unsafe { CGEventCreate(ptr::null_mut()).cast_const() })?;
    // SAFETY: `ev` is a live CGEventRef.
    Some(unsafe { CGEventGetLocation(ev.as_mut_ptr()) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_accounted_agent_keys_bypass_the_quiet_period() {
        let mut keys = KeyboardHistory { expected: [10, 7], ..KeyboardHistory::default() };
        keys.observe(K_CG_EVENT_KEY_DOWN, true);
        keys.observe(K_CG_EVENT_KEY_UP, true);
        let now = Instant::now() + Duration::from_millis(100);
        assert!(keys.check(now, [11, 8], 0.12, 0.11).is_ok());

        // An extra down or up, or a newer repeat that did not advance either counter.
        for (counts, down, up) in [([12, 8], 0.12, 0.11), ([11, 9], 0.12, 0.11), ([11, 8], 0.04, 0.11)] {
            let refusal = keys.check(now, counts, down, up).err().and_then(|err| err.refusal);
            assert_eq!(refusal, Some(RefusalCode::UserActive));
        }

        // A swallowed user key still blocks even if another agent key follows it.
        keys.observe(K_CG_EVENT_KEY_DOWN, false);
        keys.observe(K_CG_EVENT_KEY_DOWN, true);
        let now = Instant::now();
        let refusal = keys.check(now, [12, 8], 0.02, 0.1).err().and_then(|err| err.refusal);
        assert_eq!(refusal, Some(RefusalCode::UserActive));
        assert!(keys.check(now + Duration::from_secs(1), [12, 8], 1.02, 1.1).is_ok());
    }

    #[test]
    fn recent_press_or_release_blocks_foreground_until_quiet() {
        let handover = |down, up| KeyboardHistory::default().check(Instant::now(), [0; 2], down, up);
        for (down, up) in [(0.12, 1.0), (1.0, 0.12)] {
            assert_eq!(handover(down, up).err().and_then(|err| err.refusal), Some(RefusalCode::UserActive));
        }
        assert!(handover(0.6, 0.5).is_ok());
    }

    #[test]
    fn synthetic_event_jitter_does_not_trigger_false_user_active_but_real_human_input_does() {
        // Synthetic post happened 0.12s ago; OS reports idle_secs=0.05s (70ms skew) -> NOT human!
        assert!(!classify_hid_activity(0.50, 0.05, Some(0.12), false));
        // Synthetic post happened 0.10s ago; OS reports idle_secs=0.19s (90ms skew) -> NOT human!
        assert!(!classify_hid_activity(0.50, 0.19, Some(0.10), false));
        // No synthetic post since observe, human acted 0.10s ago (elapsed 0.50s) -> human!
        assert!(classify_hid_activity(0.50, 0.10, None, false));
        // Synthetic post happened 0.45s ago, human acted 0.05s ago (400ms AFTER self) -> human!
        assert!(classify_hid_activity(0.60, 0.05, Some(0.45), false));
        // Held mouse button always reports active human input.
        assert!(classify_hid_activity(0.50, 5.0, Some(0.10), true));
        // No activity since observe.
        assert!(!classify_hid_activity(0.50, 1.2, None, false));
    }
}
