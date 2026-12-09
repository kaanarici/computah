//! ScreenCaptureKit window capture: `SCWindow` resolution with a 2.0 s TTL cache keyed by on-screen
//! filter mode, `SCContentFilter.pointPixelScale` sizing, and one shared 5.0 s deadline across
//! `SCShareableContent` enumeration and `SCScreenshotManager` capture.

#![allow(unsafe_code, reason = "isolated macOS ScreenCaptureKit Objective-C runtime FFI")]

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::platform::planner::compute_downscale_dimensions;
use crate::protocol::Rect;

use super::ffi::CfRef;
use super::objc_rt::{
    _NSConcreteStackBlock, AutoreleasePool, BLOCK_HAS_COPY_DISPOSE, COMPLETION_DESC, CompletionState, ObjCBlock,
    ensure_sck_loaded, objc_class, objc_msgSend, objc_sel, responds_to_selector, sc_object_cb,
};

const SCK_TIMEOUT: Duration = Duration::from_secs(3);
const SCK_WINDOW_CACHE_TTL: Duration = Duration::from_secs(2);
const DEFAULT_POINT_PIXEL_SCALE: f64 = 2.0;

/// `SCWindow` cache keyed by `(window_id, on_screen_only)` so both filter modes stay consistent.
type ScWindowCache = Mutex<HashMap<(u32, bool), (CfRef, Instant)>>;

fn sc_window_cache() -> &'static ScWindowCache {
    static CACHE: OnceLock<ScWindowCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Inspect whether `window_id` currently has a fresh entry in the 2.0 s `SCWindow` cache.
#[must_use]
pub fn sck_cache_contains(window_id: u32) -> bool {
    sc_window_cache()
        .lock()
        .ok()
        .map(|guard| guard.iter().any(|((wid, _), (_, ts))| *wid == window_id && ts.elapsed() < SCK_WINDOW_CACHE_TTL))
        .unwrap_or(false)
}

/// Resolve an `SCWindow` matching `(pid, target_wid)` using the `2.0 s` TTL cache first. The same
/// on-screen filter (`onScreenWindowsOnly == live_on_screen`) is used for enumeration, cache key,
/// and the `isOnScreen` verification, so the two paths can never disagree.
pub(super) fn resolve_sc_window(pid: u32, target_wid: u32, live_on_screen: bool, deadline: Instant) -> Option<CfRef> {
    let _pool = AutoreleasePool::new();
    if !ensure_sck_loaded() {
        return None;
    }
    let pid_i32 = i32::try_from(pid).ok()?;
    let key = (target_wid, live_on_screen);

    let cached = sc_window_cache().lock().ok().and_then(|mut guard| match guard.get(&key) {
        Some((w, ts)) if ts.elapsed() < SCK_WINDOW_CACHE_TTL => Some(w.clone()),
        _ => {
            guard.remove(&key);
            None
        }
    });
    if let Some(cached) = cached {
        if sc_window_matches(&cached, pid_i32, live_on_screen) {
            return Some(cached);
        }
        if let Ok(mut guard) = sc_window_cache().lock() {
            guard.remove(&key);
        }
    }

    // SAFETY: Objective-C runtime class/selector lookups match ScreenCaptureKit's macOS 15+ ABI.
    unsafe {
        let cls_content = objc_class("SCShareableContent")?;
        let sel_get = objc_sel("getShareableContentExcludingDesktopWindows:onScreenWindowsOnly:completionHandler:")?;
        let state_content = CompletionState::new();
        let state_ptr = Arc::into_raw(Arc::clone(&state_content));
        let mut blk_content = ObjCBlock {
            isa: &raw const _NSConcreteStackBlock,
            flags: BLOCK_HAS_COPY_DISPOSE,
            reserved: 0,
            invoke: sc_object_cb as *const c_void,
            descriptor: &raw const COMPLETION_DESC,
            state: state_ptr,
        };
        let send_get: extern "C" fn(*mut c_void, *mut c_void, u8, u8, *mut c_void) =
            std::mem::transmute(objc_msgSend as *const c_void);
        send_get(cls_content, sel_get, 0, u8::from(live_on_screen), (&raw mut blk_content).cast());
        drop(Arc::from_raw(state_ptr));

        let content = state_content.wait(deadline.saturating_duration_since(Instant::now()))?;
        let sel_windows = objc_sel("windows")?;
        let send_id: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        let windows_ns = send_id(content.as_mut_ptr(), sel_windows);
        if windows_ns.is_null() {
            return None;
        }
        let sel_count = objc_sel("count")?;
        let send_usize: extern "C" fn(*mut c_void, *mut c_void) -> usize =
            std::mem::transmute(objc_msgSend as *const c_void);
        let sel_obj_at = objc_sel("objectAtIndex:")?;
        let send_at: extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        let sel_wid = objc_sel("windowID")?;
        let send_u32: extern "C" fn(*mut c_void, *mut c_void) -> u32 =
            std::mem::transmute(objc_msgSend as *const c_void);

        let count = send_usize(windows_ns, sel_count);
        for i in 0..count {
            let win = send_at(windows_ns, sel_obj_at, i);
            if !win.is_null() && send_u32(win, sel_wid) == target_wid {
                let retained = CfRef::retain_borrowed(win.cast_const())?;
                if !sc_window_matches(&retained, pid_i32, live_on_screen) {
                    return None;
                }
                if let Ok(mut guard) = sc_window_cache().lock() {
                    if guard.len() > 64 {
                        guard.retain(|_, (_, ts)| ts.elapsed() < SCK_WINDOW_CACHE_TTL);
                    }
                    guard.insert(key, (retained.clone(), Instant::now()));
                }
                return Some(retained);
            }
        }
        None
    }
}

/// `SCShareableContent` deadline for callers that only need the `SCWindow` (sharing indicator).
#[must_use]
pub(super) fn default_deadline() -> Instant {
    Instant::now() + SCK_TIMEOUT
}

fn sc_window_matches(sc_win: &CfRef, expected_pid: i32, require_on_screen: bool) -> bool {
    // SAFETY: `sc_win` is a retained `SCWindow` ObjC object with `owningApplication` & `isOnScreen`.
    unsafe {
        let Some(sel_app) = objc_sel("owningApplication") else {
            return false;
        };
        let Some(sel_pid) = objc_sel("processID") else {
            return false;
        };
        let send_id: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_i32: extern "C" fn(*mut c_void, *mut c_void) -> i32 =
            std::mem::transmute(objc_msgSend as *const c_void);
        let app = send_id(sc_win.as_mut_ptr(), sel_app);
        if app.is_null() || send_i32(app, sel_pid) != expected_pid {
            return false;
        }
        if require_on_screen {
            let Some(sel_on_screen) = objc_sel("isOnScreen") else {
                return false;
            };
            let send_bool: extern "C" fn(*mut c_void, *mut c_void) -> u8 =
                std::mem::transmute(objc_msgSend as *const c_void);
            if send_bool(sc_win.as_mut_ptr(), sel_on_screen) == 0 {
                return false;
            }
        }
        true
    }
}

/// Capture `target_wid` with `SCScreenshotManager`, sized from the filter's `pointPixelScale`, under
/// one shared 5.0 s deadline covering cold `SCShareableContent` enumeration and the screenshot.
pub(super) fn capture_via_screencapturekit(
    pid: u32,
    target_wid: u32,
    live_on_screen: bool,
    bounds: Rect,
    max_side: u32,
) -> Option<CfRef> {
    let _pool = AutoreleasePool::new();
    let deadline = Instant::now() + SCK_TIMEOUT;
    let sc_window = resolve_sc_window(pid, target_wid, live_on_screen, deadline)?;

    // SAFETY: Objective-C runtime calls match ScreenCaptureKit's macOS 15+ signatures.
    unsafe {
        let cls_filter = objc_class("SCContentFilter")?;
        let cls_config = objc_class("SCStreamConfiguration")?;
        let cls_mgr = objc_class("SCScreenshotManager")?;

        let sel_alloc = objc_sel("alloc")?;
        let sel_init_win = objc_sel("initWithDesktopIndependentWindow:")?;
        let sel_init = objc_sel("init")?;
        let sel_point_pixel_scale = objc_sel("pointPixelScale")?;
        let sel_set_cursor = objc_sel("setShowsCursor:")?;
        let sel_set_shadow_single = objc_sel("setIgnoreShadowsSingleWindow:")?;
        let sel_set_shadow_display = objc_sel("setIgnoreShadowsDisplay:")?;
        let sel_set_include_children = objc_sel("setIncludeChildWindows:")?;
        let sel_set_opaque = objc_sel("setShouldBeOpaque:")?;
        let sel_set_width = objc_sel("setWidth:")?;
        let sel_set_height = objc_sel("setHeight:")?;
        let sel_set_scales = objc_sel("setScalesToFit:")?;
        let sel_capture = objc_sel("captureImageWithFilter:configuration:completionHandler:")?;

        let send_id: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_init_win: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_f32: extern "C" fn(*mut c_void, *mut c_void) -> f32 =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_bool: extern "C" fn(*mut c_void, *mut c_void, u8) = std::mem::transmute(objc_msgSend as *const c_void);
        let send_set_usize: extern "C" fn(*mut c_void, *mut c_void, usize) =
            std::mem::transmute(objc_msgSend as *const c_void);

        let filter_alloc = send_id(cls_filter, sel_alloc);
        let filter = CfRef::from_owned(send_init_win(filter_alloc, sel_init_win, sc_window.as_mut_ptr()).cast_const())?;
        let scale = if responds_to_selector(filter.as_mut_ptr(), sel_point_pixel_scale) {
            f64::from(send_f32(filter.as_mut_ptr(), sel_point_pixel_scale))
        } else {
            DEFAULT_POINT_PIXEL_SCALE
        };
        let scale = if scale.is_finite() && scale > 0.0 { scale } else { DEFAULT_POINT_PIXEL_SCALE };
        let (target_w, target_h) = compute_downscale_dimensions(
            (bounds.width * scale).round().max(1.0) as u32,
            (bounds.height * scale).round().max(1.0) as u32,
            max_side,
        );

        let cfg_alloc = send_id(cls_config, sel_alloc);
        let cfg = CfRef::from_owned(send_id(cfg_alloc, sel_init).cast_const())?;
        let cfg_ptr = cfg.as_mut_ptr();

        send_bool(cfg_ptr, sel_set_cursor, 0);
        // Include same-PID child windows (tooltips, popovers, sheets) owned by the desktop-independent window.
        for (sel, val) in [
            (sel_set_include_children, 1),
            (sel_set_shadow_single, 1),
            (sel_set_shadow_display, 1),
            (sel_set_opaque, 1),
            (sel_set_scales, 1),
        ] {
            if responds_to_selector(cfg_ptr, sel) {
                send_bool(cfg_ptr, sel, val);
            }
        }
        send_set_usize(cfg_ptr, sel_set_width, usize::try_from(target_w).unwrap_or(960));
        send_set_usize(cfg_ptr, sel_set_height, usize::try_from(target_h).unwrap_or(600));

        // Cold enumeration may have used the whole shared budget: never submit a capture it can't await.
        if Instant::now() >= deadline {
            return None;
        }
        let state_img = CompletionState::new();
        let state_img_ptr = Arc::into_raw(Arc::clone(&state_img));
        let mut blk_img = ObjCBlock {
            isa: &raw const _NSConcreteStackBlock,
            flags: BLOCK_HAS_COPY_DISPOSE,
            reserved: 0,
            invoke: sc_object_cb as *const c_void,
            descriptor: &raw const COMPLETION_DESC,
            state: state_img_ptr,
        };
        let send_cap: extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *mut c_void, *mut c_void) =
            std::mem::transmute(objc_msgSend as *const c_void);
        send_cap(cls_mgr, sel_capture, filter.as_mut_ptr(), cfg_ptr, (&raw mut blk_img).cast());
        drop(Arc::from_raw(state_img_ptr));

        state_img.wait(deadline.saturating_duration_since(Instant::now()))
    }
}
