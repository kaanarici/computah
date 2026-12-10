//! Minimal dummy `2x2 @ 1 fps` `SCStream` per leased window to activate macOS's native OS
//! window-sharing transparency pill and listen for `SCStreamError.userStopped` (`-3817`).
//!
//! Streams are keyed by `(lease_id, generation, window_id)`: a window switch replaces the stream,
//! a start that times out is torn down (never reported active), every startup failure rolls back
//! its delegate registration, and ANY terminal `stream:didStopWithError:` frees exactly that
//! stream's slot (so it can restart); only `-3817` also revokes the lease. Fails soft without
//! Screen Recording or in headless sessions.

#![allow(unsafe_code, reason = "isolated macOS ScreenCaptureKit SCStream Objective-C runtime FFI")]

use std::collections::HashMap;
use std::ffi::{CString, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread;
use std::time::Duration;

use super::ffi::{CGPreflightScreenCaptureAccess, CfRef};
use super::objc_rt::{
    _NSConcreteStackBlock, AutoreleasePool, BLOCK_HAS_COPY_DISPOSE, COMPLETION_DESC, CompletionState, ObjCBlock,
    WaitOutcome, add_protocol, class_addMethod, ensure_sck_loaded, objc_allocateClassPair, objc_class, objc_getClass,
    objc_msgSend, objc_registerClassPair, objc_sel, sc_error_only_cb,
};
use super::sck::{default_deadline, resolve_sc_window};

pub const SC_STREAM_ERROR_USER_STOPPED: isize = -3817;
const K_CMTIME_FLAGS_VALID: u32 = 1;
const STREAM_START_STOP_TIMEOUT: Duration = Duration::from_secs(2);

#[repr(C)]
#[derive(Clone, Copy)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

type StopCallback = Arc<dyn Fn(String, String) + Send + Sync>;
type StreamSlots = Arc<Mutex<HashMap<String, ActiveStream>>>;

/// What a delegate's terminal callback needs: its lease, its slot's exact token, and the owners.
struct DelegateEntry {
    lease_id: String,
    token: Arc<AtomicBool>,
    slots: Weak<Mutex<HashMap<String, ActiveStream>>>,
    on_stopped: Option<StopCallback>,
}

fn delegate_registry() -> &'static Mutex<HashMap<usize, DelegateEntry>> {
    static REG: OnceLock<Mutex<HashMap<usize, DelegateEntry>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Delegate registry slot removed on drop unless the stream started and took ownership of it.
struct DelegateRegistration {
    key: usize,
    keep: bool,
}

impl Drop for DelegateRegistration {
    fn drop(&mut self) {
        if !self.keep
            && let Ok(mut reg) = delegate_registry().lock()
        {
            reg.remove(&self.key);
        }
    }
}

/// Result of `startCaptureWithCompletionHandler:`; a timeout is never treated as success.
enum StartOutcome {
    Started,
    Failed,
    TimedOut,
}

fn start_outcome(state: &CompletionState) -> StartOutcome {
    match state.wait_outcome(STREAM_START_STOP_TIMEOUT) {
        WaitOutcome::Completed(None) => StartOutcome::Started,
        WaitOutcome::Completed(Some(_err)) => StartOutcome::Failed,
        WaitOutcome::TimedOut => StartOutcome::TimedOut,
    }
}

fn error_code(error: *mut c_void) -> isize {
    // SAFETY: `error` is a live `NSError*`; `-code` returns `NSInteger`.
    unsafe {
        let Some(sel_code) = objc_sel("code") else {
            return 0;
        };
        let send: extern "C" fn(*mut c_void, *mut c_void) -> isize = std::mem::transmute(objc_msgSend as *const c_void);
        send(error, sel_code)
    }
}

extern "C" fn did_output_sample_buffer_noop(
    _this: *mut c_void,
    _cmd: *mut c_void,
    _stream: *mut c_void,
    _sample_buf: *mut c_void,
    _kind: isize,
) {
    // Intentionally empty: 2x2 @ 1 fps frames are discarded immediately.
}

extern "C" fn stream_did_stop_with_error(
    this: *mut c_void,
    _cmd: *mut c_void,
    _stream: *mut c_void,
    error: *mut c_void,
) {
    let _pool = AutoreleasePool::new();
    let user_stopped = !error.is_null() && error_code(error) == SC_STREAM_ERROR_USER_STOPPED;
    let Some(entry) = delegate_registry().lock().ok().and_then(|mut g| g.remove(&(this as usize))) else {
        return;
    };
    // Off the SCK callback queue: detach this exact stream's slot, revoke the lease BEFORE waiting
    // up to 500 ms for native SCStream teardown on "Stop Sharing" (`-3817`), then stop the stream.
    drop(thread::Builder::new().name("computah-share-stop".to_string()).spawn(move || {
        let freed = entry.slots.upgrade().and_then(|slots| {
            let mut guard = slots.lock().ok()?;
            let ours = guard.get(&entry.lease_id).is_some_and(|slot| Arc::ptr_eq(&slot.cancelled, &entry.token));
            if ours { guard.remove(&entry.lease_id) } else { None }
        });
        if user_stopped && let Some(cb) = entry.on_stopped {
            cb(entry.lease_id, "sharing_stopped".to_string());
        }
        if let Some(slot) = freed {
            slot.stop();
        }
    }));
}

fn sharing_delegate_class() -> Option<*mut c_void> {
    static CLS: OnceLock<usize> = OnceLock::new();
    let ptr = *CLS.get_or_init(|| {
        if !ensure_sck_loaded() {
            return 0;
        }
        // SAFETY: Registers a single process-wide NSObject subclass implementing SCStreamDelegate & SCStreamOutput.
        unsafe {
            let Some(super_cls) = objc_class("NSObject") else {
                return 0;
            };
            let Ok(name) = CString::new("ComputahSharingStreamDelegate") else {
                return 0;
            };
            let existing = objc_getClass(name.as_ptr());
            if !existing.is_null() {
                return existing as usize;
            }
            let cls = objc_allocateClassPair(super_cls, name.as_ptr(), 0);
            if cls.is_null() {
                return 0;
            }
            let _ = add_protocol(cls, "SCStreamDelegate");
            let _ = add_protocol(cls, "SCStreamOutput");
            if let (Some(sel_stop), Ok(sig_stop)) = (objc_sel("stream:didStopWithError:"), CString::new("v@:@@")) {
                let _ = class_addMethod(cls, sel_stop, stream_did_stop_with_error as *const c_void, sig_stop.as_ptr());
            }
            if let (Some(sel_out), Ok(sig_out)) =
                (objc_sel("stream:didOutputSampleBuffer:ofType:"), CString::new("v@:@@q"))
            {
                let _ = class_addMethod(cls, sel_out, did_output_sample_buffer_noop as *const c_void, sig_out.as_ptr());
            }
            objc_registerClassPair(cls);
            cls as usize
        }
    });
    (ptr != 0).then_some(ptr as *mut c_void)
}

struct ActiveStream {
    generation: u64,
    window_id: u32,
    cancelled: Arc<AtomicBool>,
    stream: Option<CfRef>,
    delegate: Option<CfRef>,
}

impl ActiveStream {
    fn stop(self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let (Some(stream), Some(delegate)) = (self.stream, self.delegate) {
            stop_and_release_stream(stream, delegate);
        }
    }
}

/// Manages minimal `2x2 @ 1 fps` dummy `SCStream`s, one per lease, bound to `(generation, window)`.
pub(super) struct SharingIndicatorManager {
    streams: StreamSlots,
    on_stopped: Arc<Mutex<Option<StopCallback>>>,
}

impl SharingIndicatorManager {
    #[must_use]
    pub(super) fn new() -> Self {
        Self { streams: Arc::new(Mutex::new(HashMap::new())), on_stopped: Arc::new(Mutex::new(None)) }
    }

    pub(super) fn set_callback(&self, callback: StopCallback) {
        if let Ok(mut guard) = self.on_stopped.lock() {
            *guard = Some(callback);
        }
    }

    /// Start (or keep) the OS sharing pill for `(lease_id, generation, window_id)`, replacing any
    /// stream the lease holds for a different generation/window. Setup runs asynchronously and
    /// tears itself down if the slot was stopped or replaced meanwhile.
    pub(super) fn ensure_started(&self, lease_id: &str, generation: u64, pid: u32, window_id: Option<u64>) {
        let Some(wid) = window_id.and_then(|w| u32::try_from(w).ok()) else {
            return;
        };
        // Avoid ScreenCaptureKit `replayd` client-ID storms when multiple unbundled CLI helper
        // processes run in parallel (`trycua/cua#7639`); only attach the cosmetic SCStream pill
        // when running inside a self-responsible `.app` bundle.
        if !super::cf_helpers::is_responsible_self() {
            return;
        }
        // SAFETY: Pure read-only TCC preflight check.
        if unsafe { CGPreflightScreenCaptureAccess() } == 0 || !ensure_sck_loaded() {
            return;
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        let replaced = {
            let Ok(mut guard) = self.streams.lock() else {
                return;
            };
            if guard.get(lease_id).is_some_and(|s| s.generation == generation && s.window_id == wid) {
                return;
            }
            guard.insert(
                lease_id.to_string(),
                ActiveStream {
                    generation,
                    window_id: wid,
                    cancelled: Arc::clone(&cancelled),
                    stream: None,
                    delegate: None,
                },
            )
        };
        if let Some(old) = replaced {
            old.stop();
        }

        let lease_owned = lease_id.to_string();
        let streams = Arc::clone(&self.streams);
        let on_stopped = Arc::clone(&self.on_stopped);

        drop(thread::Builder::new().name("computah-indicator".to_string()).spawn(move || {
            if cancelled.load(Ordering::Acquire) {
                return;
            }
            let entry = DelegateEntry {
                lease_id: lease_owned.clone(),
                token: Arc::clone(&cancelled),
                slots: Arc::downgrade(&streams),
                on_stopped: on_stopped.lock().ok().and_then(|g| g.clone()),
            };
            let started = start_dummy_sc_stream(pid, wid, entry, &cancelled);
            let Ok(mut guard) = streams.lock() else {
                if let Some((stream, delegate)) = started {
                    stop_and_release_stream(stream, delegate);
                }
                return;
            };
            let ours = guard.get_mut(&lease_owned).filter(|slot| Arc::ptr_eq(&slot.cancelled, &cancelled));
            match (started, ours) {
                (Some((stream, delegate)), Some(slot)) if !cancelled.load(Ordering::Acquire) => {
                    slot.stream = Some(stream);
                    slot.delegate = Some(delegate);
                }
                (started, ours) => {
                    if ours.is_some() {
                        guard.remove(&lease_owned);
                    }
                    drop(guard);
                    if let Some((stream, delegate)) = started {
                        stop_and_release_stream(stream, delegate);
                    }
                }
            }
        }));
    }

    pub(super) fn stop_lease(&self, lease_id: &str) {
        let removed = self.streams.lock().ok().and_then(|mut g| g.remove(lease_id));
        if let Some(active) = removed {
            active.stop();
        }
    }

    pub(super) fn stop_all(&self) {
        let all: Vec<ActiveStream> =
            self.streams.lock().ok().map(|mut g| g.drain().map(|(_, v)| v).collect()).unwrap_or_default();
        for active in all {
            active.stop();
        }
    }
}

impl Drop for SharingIndicatorManager {
    fn drop(&mut self) {
        self.stop_all();
    }
}

fn start_dummy_sc_stream(pid: u32, wid: u32, entry: DelegateEntry, cancelled: &AtomicBool) -> Option<(CfRef, CfRef)> {
    let _pool = AutoreleasePool::new();
    let sc_window = resolve_sc_window(pid, wid, true, default_deadline())?;
    if cancelled.load(Ordering::Acquire) {
        return None;
    }
    let delegate_cls = sharing_delegate_class()?;

    // SAFETY: Objective-C runtime calls match ScreenCaptureKit's `SCStream` macOS 15+ signatures.
    unsafe {
        let cls_filter = objc_class("SCContentFilter")?;
        let cls_config = objc_class("SCStreamConfiguration")?;
        let cls_stream = objc_class("SCStream")?;

        let sel_alloc = objc_sel("alloc")?;
        let sel_init = objc_sel("init")?;
        let sel_init_win = objc_sel("initWithDesktopIndependentWindow:")?;
        let sel_set_width = objc_sel("setWidth:")?;
        let sel_set_height = objc_sel("setHeight:")?;
        let sel_set_cursor = objc_sel("setShowsCursor:")?;
        let sel_set_min_interval = objc_sel("setMinimumFrameInterval:")?;
        let sel_init_stream = objc_sel("initWithFilter:configuration:delegate:")?;
        let sel_add_output = objc_sel("addStreamOutput:type:sampleHandlerQueue:error:")?;
        let sel_start = objc_sel("startCaptureWithCompletionHandler:")?;

        let send_id: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_init_win: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_usize: extern "C" fn(*mut c_void, *mut c_void, usize) =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_bool: extern "C" fn(*mut c_void, *mut c_void, u8) = std::mem::transmute(objc_msgSend as *const c_void);
        let send_cmtime: extern "C" fn(*mut c_void, *mut c_void, CMTime) =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_init_stream: extern "C" fn(
            *mut c_void,
            *mut c_void,
            *mut c_void,
            *mut c_void,
            *mut c_void,
        ) -> *mut c_void = std::mem::transmute(objc_msgSend as *const c_void);
        let send_add_output: extern "C" fn(
            *mut c_void,
            *mut c_void,
            *mut c_void,
            isize,
            *mut c_void,
            *mut *mut c_void,
        ) -> u8 = std::mem::transmute(objc_msgSend as *const c_void);
        let send_start: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
            std::mem::transmute(objc_msgSend as *const c_void);

        let filter = CfRef::from_owned(
            send_init_win(send_id(cls_filter, sel_alloc), sel_init_win, sc_window.as_mut_ptr()).cast_const(),
        )?;
        let cfg = CfRef::from_owned(send_id(send_id(cls_config, sel_alloc), sel_init).cast_const())?;
        send_usize(cfg.as_mut_ptr(), sel_set_width, 2);
        send_usize(cfg.as_mut_ptr(), sel_set_height, 2);
        send_bool(cfg.as_mut_ptr(), sel_set_cursor, 0);
        send_cmtime(
            cfg.as_mut_ptr(),
            sel_set_min_interval,
            CMTime { value: 1, timescale: 1, flags: K_CMTIME_FLAGS_VALID, epoch: 0 },
        );

        let delegate = CfRef::from_owned(send_id(send_id(delegate_cls, sel_alloc), sel_init).cast_const())?;
        let mut registration = DelegateRegistration { key: delegate.as_mut_ptr() as usize, keep: false };
        if let Ok(mut reg) = delegate_registry().lock() {
            reg.insert(registration.key, entry);
        }

        let stream = CfRef::from_owned(
            send_init_stream(
                send_id(cls_stream, sel_alloc),
                sel_init_stream,
                filter.as_mut_ptr(),
                cfg.as_mut_ptr(),
                delegate.as_mut_ptr(),
            )
            .cast_const(),
        )?;

        let mut err_ptr: *mut c_void = ptr::null_mut();
        let added = send_add_output(
            stream.as_mut_ptr(),
            sel_add_output,
            delegate.as_mut_ptr(),
            0,
            ptr::null_mut(),
            &mut err_ptr,
        );
        if added == 0 {
            return None;
        }

        let state = CompletionState::new();
        let state_ptr = Arc::into_raw(Arc::clone(&state));
        let mut blk = ObjCBlock {
            isa: &raw const _NSConcreteStackBlock,
            flags: BLOCK_HAS_COPY_DISPOSE,
            reserved: 0,
            invoke: sc_error_only_cb as *const c_void,
            descriptor: &raw const COMPLETION_DESC,
            state: state_ptr,
        };
        send_start(stream.as_mut_ptr(), sel_start, (&raw mut blk).cast());
        drop(Arc::from_raw(state_ptr));

        match start_outcome(&state) {
            StartOutcome::Started => {
                registration.keep = true;
                Some((stream, delegate))
            }
            StartOutcome::Failed => None,
            // A start that never completed may still come up later: stop it so no pill is orphaned.
            StartOutcome::TimedOut => {
                drop(registration);
                stop_and_release_stream(stream, delegate);
                None
            }
        }
    }
}

fn stop_and_release_stream(stream: CfRef, delegate: CfRef) {
    let _pool = AutoreleasePool::new();
    // Unregister delegate BEFORE stopping so our own teardown never emits `sharing_stopped`.
    if let Ok(mut reg) = delegate_registry().lock() {
        reg.remove(&(delegate.as_mut_ptr() as usize));
    }
    // SAFETY: Stops the live `SCStream` asynchronously with a completion handler block.
    unsafe {
        let Some(sel_stop) = objc_sel("stopCaptureWithCompletionHandler:") else {
            return;
        };
        let state = CompletionState::new();
        let state_ptr = Arc::into_raw(Arc::clone(&state));
        let mut blk = ObjCBlock {
            isa: &raw const _NSConcreteStackBlock,
            flags: BLOCK_HAS_COPY_DISPOSE,
            reserved: 0,
            invoke: sc_error_only_cb as *const c_void,
            descriptor: &raw const COMPLETION_DESC,
            state: state_ptr,
        };
        let send_stop: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
            std::mem::transmute(objc_msgSend as *const c_void);
        send_stop(stream.as_mut_ptr(), sel_stop, (&raw mut blk).cast());
        drop(Arc::from_raw(state_ptr));
        let _ = state.wait(Duration::from_millis(500));
    }
    drop(stream);
    drop(delegate);
}
