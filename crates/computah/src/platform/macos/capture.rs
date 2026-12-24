//! Occlusion-proof macOS window capture + sender-side sRGB JPEG downscale.
//!
//! Capture pipeline:
//! 1. Verify live window ownership & bounds via `CGWindowListCopyWindowInfo` *before* capture.
//! 2. Primary: optional `dlsym` synchronous SkyLight `SLSHWCaptureWindowListInRect`
//!    (`options: 0x800`), prepending same-PID `kCGWindowLayer > 0` intersecting overlay windows
//!    (sheets, menus, popovers, tooltips) above the target window.
//!    The image must match the target's aspect ratio (2%) and width (>= 0.95x points) or it is rejected.
//! 3. Fallback (ONLY when SkyLight is unavailable/fails AND ownership/bounds still hold):
//!    public `ScreenCaptureKit` (`SCScreenshotManager`) with a `2.0 s` TTL `SCWindow` cache keyed by
//!    on-screen filter mode, `SCContentFilter.pointPixelScale` sizing, and ONE shared `5.0 s` deadline
//!    across `SCShareableContent` + `SCScreenshotManager`.
//! 4. Last resort `CGWindowListCreateImage`, accepted only when its pixels are not all transparent black.
//! 5. Geometry is re-verified before ANY failure is reported, so a moved window is `WindowMoved`,
//!    never `PermissionDenied`, and again *after* capture.
//! 5. High-quality sRGB downscale (`kCGColorSpaceSRGB`, `kCGInterpolationHigh`) and JPEG encode
//!    (`0.65` preview / `0.80` observe).

#![allow(unsafe_code, reason = "isolated macOS CoreGraphics/SkyLight/ScreenCaptureKit/ImageIO FFI")]

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::ptr;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;

use crate::driver::{DriverError, clamp_screenshot_region};
use crate::lease::WINDOW_MOVED_TOLERANCE_PT;
use crate::platform::planner::{WindowOverlayRecord, collect_composited_window_ids, compute_downscale_dimensions};
use crate::policy::plain_label;
use crate::protocol::{CapturedImage, DisplayInfo, Rect, WindowInfo};
use crate::receipt::RefusalCode;

use super::cf_helpers::{
    cf_bool, cf_dict_get, cf_number_f64, cf_number_from_f64, cf_number_i64, cf_string, cf_string_to_rust,
    optional_spis, process_path, window_is_ordered_out,
};
use super::ffi::{
    CFArrayGetCount, CFArrayGetTypeID, CFArrayGetValueAtIndex, CFDataCreate, CFDataCreateMutable, CFDataGetBytePtr,
    CFDataGetLength, CFDictionaryCreate, CFGetTypeID, CFTypeRef, CGBitmapContextCreate, CGBitmapContextCreateImage,
    CGColorSpaceCreateDeviceRGB, CGColorSpaceCreateWithName, CGContextDrawImage, CGContextSetInterpolationQuality,
    CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayModeGetPixelWidth, CGDisplayModeGetWidth,
    CGGetActiveDisplayList, CGGetDisplaysWithPoint, CGImageCreateWithImageInRect, CGImageDestinationAddImage,
    CGImageDestinationCreateWithData, CGImageDestinationFinalize, CGImageGetHeight, CGImageGetTypeID, CGImageGetWidth,
    CGImageRef,
    CGImageSourceCreateImageAtIndex, CGImageSourceCreateWithData, CGMainDisplayID, CGPoint, CGRect, CGSize,
    CGWindowListCopyWindowInfo, CfRef, K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST, K_CG_INTERPOLATION_HIGH,
    K_CG_WINDOW_IMAGE_BEST_RESOLUTION, K_CG_WINDOW_IMAGE_BOUNDS_IGNORE_FRAMING,
    K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS, K_CG_WINDOW_LIST_OPTION_ALL, K_CG_WINDOW_LIST_OPTION_INCLUDING_WINDOW,
    K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ABOVE_WINDOW, K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY, K_SLS_HW_CAPTURE_OPTIONS,
    kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks, kCGColorSpaceSRGB,
    kCGImageDestinationLossyCompressionQuality,
};
use super::objc_rt::{AutoreleasePool, ensure_appkit_loaded, msg_send_rect, objc_class, objc_msgSend, objc_sel};
use super::sck::capture_via_screencapturekit;
pub use super::sck::sck_cache_contains;

const SKYLIGHT_ASPECT_TOLERANCE: f64 = 0.02;
const SKYLIGHT_MIN_WIDTH_RATIO: f64 = 0.95;

/// Cross-process `flock` around macOS SkyLight / ScreenCaptureKit window capture.
///
/// On macOS 15+, `SLSHWCaptureWindowListInRect` proxies through `ScreenCaptureKit` → `replayd`
/// XPC (`SLSHWCaptureWindowListToIOSurfaceProxying`). Concurrent calls from two separate
/// `computah` processes wedge `replayd` for 15+ seconds; serializing just the ~20–70 ms capture
/// call (releasing before JPEG downscale/encode) keeps multi-agent screenshots fast and deadlock-free.
struct CaptureLock {
    _file: File,
}

impl CaptureLock {
    const MAX_WAIT: Duration = Duration::from_secs(4);
    const POLL_SLICE: Duration = Duration::from_millis(5);

    fn acquire() -> Option<Self> {
        Self::acquire_for(Self::MAX_WAIT)
    }

    fn acquire_for(timeout: Duration) -> Option<Self> {
        let path = std::env::temp_dir().join("computah-macos-capture.lock");
        let file = OpenOptions::new().create(true).read(true).write(true).truncate(false).open(&path).ok()?;
        let deadline = Instant::now() + timeout;
        loop {
            // SAFETY: `file` is an open file descriptor owned by this struct for its lifetime.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                return Some(Self { _file: file });
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EWOULDBLOCK) && err.raw_os_error() != Some(libc::EAGAIN) {
                return None;
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Self::POLL_SLICE);
        }
    }
}

/// Backend selection for `capture_window_with_backend` (default `Auto`: SkyLight -> SCK -> CG).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureBackendPreference {
    Auto,
    SkyLightOnly,
    ScreenCaptureKitOnly,
    CgWindowListOnly,
}

fn is_selectable_cg_window(title: &str, on_screen: bool, alpha: f64, bounds: Rect) -> bool {
    if title == "VCL ImplGetDefaultWindow" {
        return false;
    }
    let is_hidden_menubar_strip = title.is_empty() && !on_screen && bounds.height <= 44.0;
    let is_hidden_backing_tile = title.is_empty() && !on_screen && bounds.width <= 64.0 && bounds.height <= 64.0;
    !is_hidden_menubar_strip && !is_hidden_backing_tile && alpha > 0.01 && bounds.width >= 32.0 && bounds.height >= 32.0
}

fn parse_window_dict(
    dict: CFTypeRef,
    filter_pid: Option<u32>,
    layer_ok: impl Fn(i32) -> bool,
) -> Option<WindowInfo> {
    if dict.is_null() {
        return None;
    }
    let pid_i64 = cf_number_i64(cf_dict_get(dict, "kCGWindowOwnerPID"))?;
    let pid = u32::try_from(pid_i64).ok()?;
    if let Some(want) = filter_pid
        && pid != want
    {
        return None;
    }
    let wid_i64 = cf_number_i64(cf_dict_get(dict, "kCGWindowNumber"))?;
    let window_id = u64::try_from(wid_i64).ok()?;
    let layer = cf_number_i64(cf_dict_get(dict, "kCGWindowLayer")).and_then(|v| i32::try_from(v).ok()).unwrap_or(0);
    if !layer_ok(layer) {
        return None;
    }
    let bounds = parse_bounds_dict(cf_dict_get(dict, "kCGWindowBounds")).unwrap_or_default();
    if bounds.width < 16.0 || bounds.height < 16.0 {
        return None;
    }
    let title =
        cf_string_to_rust(cf_dict_get(dict, "kCGWindowName")).map(|t| plain_label(&t, 120)).unwrap_or_default();
    let on_screen = cf_bool(cf_dict_get(dict, "kCGWindowIsOnscreen")).unwrap_or(false);
    let alpha = cf_number_f64(cf_dict_get(dict, "kCGWindowAlpha")).unwrap_or(1.0);
    let selectable = is_selectable_cg_window(&title, on_screen, alpha, bounds);

    Some(WindowInfo {
        dialog: false,
        window_id,
        pid,
        title,
        bounds,
        focused: false,
        selectable,
        minimized: !on_screen,
        off_space: false,
        on_screen,
        layer,
    })
}

/// Convert an AppKit bottom-left screen rect (`visibleFrame`) to CoreGraphics top-left global
/// coordinates using the main display's height in points.
#[must_use]
fn cocoa_rect_to_quartz(cocoa: CGRect, main_height: f64) -> Rect {
    Rect {
        x: cocoa.origin.x,
        y: main_height - (cocoa.origin.y + cocoa.size.height),
        width: cocoa.size.width,
        height: cocoa.size.height,
    }
}

/// Query AppKit `NSScreen.screens` for `(visible_bounds_in_quartz, backing_scale_factor)` keyed by
/// `CGDirectDisplayID`, returning an empty map if AppKit is unavailable.
fn query_nsscreen_visible_map(main_height: f64) -> HashMap<u32, (Rect, f64)> {
    let mut out = HashMap::new();
    let _pool = AutoreleasePool::new();
    if !ensure_appkit_loaded() {
        return out;
    }
    // SAFETY: Standard read-only AppKit `NSScreen.screens` + `visibleFrame`/`backingScaleFactor` queries.
    unsafe {
        let (Some(ns_screen_cls), Some(sel_screens), Some(sel_desc), Some(sel_visible), Some(sel_scale)) = (
            objc_class("NSScreen"),
            objc_sel("screens"),
            objc_sel("deviceDescription"),
            objc_sel("visibleFrame"),
            objc_sel("backingScaleFactor"),
        ) else {
            return out;
        };
        let msg_ptr: unsafe extern "C" fn(*mut std::ffi::c_void, *mut std::ffi::c_void) -> *mut std::ffi::c_void =
            std::mem::transmute(objc_msgSend as *const ());
        let msg_f64: unsafe extern "C" fn(*mut std::ffi::c_void, *mut std::ffi::c_void) -> f64 =
            std::mem::transmute(objc_msgSend as *const ());
        let screens = msg_ptr(ns_screen_cls, sel_screens);
        if screens.is_null() {
            return out;
        }
        let count = CFArrayGetCount(screens.cast_const());
        for i in 0..count {
            let screen = CFArrayGetValueAtIndex(screens.cast_const(), i).cast_mut();
            if screen.is_null() {
                continue;
            }
            let desc = msg_ptr(screen, sel_desc);
            if desc.is_null() {
                continue;
            }
            let raw_id = cf_dict_get(desc.cast_const(), "NSScreenNumber");
            let Some(display_id) = cf_number_i64(raw_id).and_then(|v| u32::try_from(v).ok()) else {
                continue;
            };
            let visible_cocoa = msg_send_rect(screen, sel_visible);
            let scale = msg_f64(screen, sel_scale);
            let visible = cocoa_rect_to_quartz(visible_cocoa, main_height);
            let clean_scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
            out.insert(display_id, (visible, clean_scale));
        }
    }
    out
}

/// List all active macOS displays with full and menu-bar/Dock-adjusted visible bounds in Quartz
/// global top-left coordinates (main display sorted first).
pub(super) fn list_displays() -> Result<Vec<DisplayInfo>, DriverError> {
    const MAX_DISPLAYS: usize = 32;
    let mut ids = [0u32; MAX_DISPLAYS];
    let mut count: u32 = 0;
    // SAFETY: `ids` holds `MAX_DISPLAYS` writable display IDs and `count` is writable.
    let rc = unsafe { CGGetActiveDisplayList(MAX_DISPLAYS as u32, ids.as_mut_ptr(), &raw mut count) };
    if rc != 0 {
        return Err(DriverError::new(format!("CGGetActiveDisplayList failed (code {rc})")));
    }
    let n = usize::try_from(count).unwrap_or(0).min(MAX_DISPLAYS);
    // SAFETY: Pure CoreGraphics queries for the main display ID and its bounds.
    let (main_id, main_bounds) = unsafe {
        let id = CGMainDisplayID();
        (id, CGDisplayBounds(id))
    };
    let visible_map = query_nsscreen_visible_map(main_bounds.size.height);

    let mut out = Vec::with_capacity(n);
    for &display_id in &ids[..n] {
        // SAFETY: `display_id` is a live display ID returned by `CGGetActiveDisplayList`.
        let (cg, raw_mode) = unsafe { (CGDisplayBounds(display_id), CGDisplayCopyDisplayMode(display_id)) };
        let bounds = Rect { x: cg.origin.x, y: cg.origin.y, width: cg.size.width, height: cg.size.height };
        let fallback_scale = CfRef::from_owned(raw_mode)
            .map(|mode| {
                // SAFETY: `mode` is an owned CGDisplayModeRef.
                let (px, pt) = unsafe {
                    (CGDisplayModeGetPixelWidth(mode.as_ptr()), CGDisplayModeGetWidth(mode.as_ptr()))
                };
                if pt > 0 && px >= pt { px as f64 / pt as f64 } else { 1.0 }
            })
            .unwrap_or(1.0);
        let (visible_bounds, scale) = visible_map.get(&display_id).copied().unwrap_or((bounds, fallback_scale));
        out.push(DisplayInfo { display_id, bounds, visible_bounds, scale, is_main: display_id == main_id });
    }
    out.sort_by(|a, b| b.is_main.cmp(&a.is_main).then(a.display_id.cmp(&b.display_id)));
    Ok(out)
}

/// Maximum macOS `CGWindowLayer` treated as a first-class user window or floating/modal panel
/// (`NSFloatingWindowLevel = 3`, `NSModalPanelWindowLevel = 8`, `NSUtilityWindowLevel = 19`,
/// up to `20`, strictly excluding menubar/status/popup layers `>= 24` and negative desktop layers).
pub(super) const MAX_PANEL_WINDOW_LAYER: i32 = 20;
const MIN_PANEL_WINDOW_SIDE_PT: f64 = 48.0;

#[must_use]
pub(super) fn is_standard_or_panel_layer(layer: i32) -> bool {
    (0..=MAX_PANEL_WINDOW_LAYER).contains(&layer)
}

#[must_use]
pub(super) fn is_supported_cg_window(win: &WindowInfo) -> bool {
    if win.layer == 0 {
        return true;
    }
    (1..=MAX_PANEL_WINDOW_LAYER).contains(&win.layer)
        && win.on_screen
        && win.selectable
        && win.bounds.width >= MIN_PANEL_WINDOW_SIDE_PT
        && win.bounds.height >= MIN_PANEL_WINDOW_SIDE_PT
}

fn is_system_backdrop_pid(pid: u32) -> bool {
    process_path(pid).as_deref().and_then(classify_system_backdrop_path).is_some()
}

/// List live macOS standard windows (`layer == 0`) plus onscreen floating/modal panels
/// (`1..=20`, e.g. `NSFloatingWindowLevel` / `NSModalPanelWindowLevel`, >= 48x48 pt, excluding
/// system backdrops/Dock, menubar strips, and transparent overlays) via `CGWindowListCopyWindowInfo`.
pub(super) fn list_windows(filter_pid: Option<u32>) -> Result<Vec<WindowInfo>, DriverError> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut backdrops = HashMap::new();
    for mode in [K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY, K_CG_WINDOW_LIST_OPTION_ALL] {
        let options = mode | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS;
        // SAFETY: CGWindowListCopyWindowInfo returns an owned (+1) CFArrayRef of dictionaries.
        let arr = CfRef::from_owned(unsafe { CGWindowListCopyWindowInfo(options, 0) })
            .ok_or_else(|| DriverError::new("CGWindowListCopyWindowInfo returned null"))?;
        // SAFETY: `arr` is an owned CFArrayRef of CFDictionaryRef window records.
        unsafe {
            if CFGetTypeID(arr.as_ptr()) != CFArrayGetTypeID() {
                return Err(DriverError::new("invalid CGWindowListCopyWindowInfo result"));
            }
            for index in 0..CFArrayGetCount(arr.as_ptr()) {
                let dict = CFArrayGetValueAtIndex(arr.as_ptr(), index);
                if let Some(win) = parse_window_dict(dict, filter_pid, is_standard_or_panel_layer)
                    && win.on_screen == (mode == K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY)
                    && is_supported_cg_window(&win)
                    && (win.layer == 0 || !*backdrops.entry(win.pid).or_insert_with(|| is_system_backdrop_pid(win.pid)))
                    && (win.on_screen || !window_is_ordered_out(win.window_id))
                    && seen.insert(win.window_id)
                {
                    out.push(win);
                }
            }
        }
    }
    mark_focused_window(&mut out, None);
    Ok(out)
}

/// Match the substantial-window threshold used by AX default selection.
pub(super) fn is_untitled_helper(window: &WindowInfo) -> bool {
    !window.dialog && window.title.trim().is_empty() && (window.bounds.width < 200.0 || window.bounds.height < 120.0)
}

/// The one window both `listWindows` and a default `read` treat as an app's focused window.
/// `windows` is front-to-back. The AX-focused window wins unless a newer (higher `CGWindowID`)
/// same-PID layer-0 window sits at the CG z-top and overlaps it: a dialog stacked over a parent
/// that a stray background click made key. Without an AX-focused window, the CG z-top wins.
#[must_use]
pub(super) fn preferred_focused_window(windows: &[WindowInfo], ax_focused: Option<u64>) -> Option<u64> {
    let mut visible = windows.iter().filter(|w| w.on_screen && w.selectable && !is_untitled_helper(w));
    let top = visible.clone().find(|window| window.layer == 0).or_else(|| visible.next());
    let Some(focused) = ax_focused.and_then(|id| windows.iter().find(|w| w.window_id == id && !is_untitled_helper(w))) else {
        return top.map(|w| w.window_id);
    };
    match top {
        Some(top)
            if focused.layer == 0
                && top.layer == 0
                && top.pid == focused.pid
                && top.window_id > focused.window_id
                && top.bounds.intersects(&focused.bounds) =>
        {
            Some(top.window_id)
        }
        _ => Some(focused.window_id),
    }
}

/// Set `focused` on exactly the window `preferred_focused_window` picks.
pub(super) fn mark_focused_window(windows: &mut [WindowInfo], ax_focused: Option<u64>) {
    let chosen = preferred_focused_window(windows, ax_focused);
    for w in windows {
        w.focused = Some(w.window_id) == chosen;
    }
}

fn lookup_window_by_id(
    pid: Option<u32>,
    window_id: u64,
    layer_ok: impl Fn(i32) -> bool,
) -> Result<Option<WindowInfo>, DriverError> {
    let Ok(wid_u32) = u32::try_from(window_id) else {
        return Ok(None);
    };
    if wid_u32 == 0 {
        return Ok(None);
    }
    let (options, relative) = match pid {
        Some(_) => (K_CG_WINDOW_LIST_OPTION_INCLUDING_WINDOW, wid_u32),
        None => (K_CG_WINDOW_LIST_OPTION_ALL, 0),
    };
    // SAFETY: CGWindowListCopyWindowInfo returns an owned (+1) CFArrayRef of dictionaries.
    let arr = CfRef::from_owned(unsafe { CGWindowListCopyWindowInfo(options, relative) })
        .ok_or_else(|| DriverError::new("CGWindowListCopyWindowInfo returned null"))?;

    // SAFETY: `arr` is an owned CFArrayRef of CFDictionaryRef window records.
    unsafe {
        if CFGetTypeID(arr.as_ptr()) != CFArrayGetTypeID() {
            return Ok(None);
        }
        let count = CFArrayGetCount(arr.as_ptr());
        for i in 0..count {
            let dict = CFArrayGetValueAtIndex(arr.as_ptr(), i);
            if dict.is_null() {
                continue;
            }
            let Some(wid) = cf_number_i64(cf_dict_get(dict, "kCGWindowNumber"))
                .and_then(|v| u64::try_from(v).ok())
            else {
                continue;
            };
            if wid != window_id {
                continue;
            }
            return Ok(parse_window_dict(dict, pid, &layer_ok));
        }
    }
    Ok(None)
}

/// Find a same-PID standard (`layer == 0`) or onscreen floating/modal panel (`layer 1..=20`,
/// `>= 48x48 pt`, excluding system backdrops/Dock) window by `CGWindowID`.
pub(super) fn find_window_by_id(pid: u32, window_id: u64) -> Result<Option<WindowInfo>, DriverError> {
    Ok(lookup_window_by_id(Some(pid), window_id, is_standard_or_panel_layer)?
        .filter(|win| is_supported_cg_window(win) && (win.layer == 0 || !is_system_backdrop_pid(win.pid))))
}

/// Find a same-PID window including nonzero-layer popup/menu windows (`NSCarbonMenuWindow`).
pub(super) fn find_any_layer_window_by_id(pid: u32, window_id: u64) -> Result<Option<WindowInfo>, DriverError> {
    lookup_window_by_id(Some(pid), window_id, |_| true)
}

/// Find a same-PID window at `layer >= 0` (standard windows, sheets, floating panels, popovers,
/// and menus, excluding negative desktop/wallpaper layers).
pub(super) fn find_nonnegative_layer_window_by_id(pid: u32, window_id: u64) -> Result<Option<WindowInfo>, DriverError> {
    lookup_window_by_id(Some(pid), window_id, |layer| layer >= 0)
}

/// The process that owns a window, on screen or not.
pub(super) fn window_owner_pid(window_id: u64) -> Option<u32> {
    Some(lookup_window_by_id(None, window_id, |_| true).ok()??.pid)
}

pub(super) fn panel_service_pid(pid: u32, host_id: u64, proxy_id: u64) -> Option<u32> {
    const SERVICE: &str = "/System/Library/Frameworks/AppKit.framework/Versions/C/XPCServices/com.apple.appkit.xpc.openAndSavePanelService.xpc/Contents/MacOS/com.apple.appkit.xpc.openAndSavePanelService";
    let proxy = lookup_window_by_id(None, proxy_id, |layer| layer == 0).ok()??;
    if proxy.on_screen || proxy.pid == pid || process_path(proxy.pid).as_deref() != Some(SERVICE)
        || super::cf_helpers::responsible_pid_for(proxy.pid)? != super::cf_helpers::responsible_pid_for(pid)?
    {
        return None;
    }
    let host = find_window_by_id(pid, host_id).ok()??;
    (host.on_screen && host.bounds == proxy.bounds && super::ax::ax_focused_window_id(pid) == Some(host_id))
        .then_some(proxy.pid)
}

/// Query on-screen windows floating above `window_id` (`kCGWindowListOptionOnScreenAboveWindow`)
/// for same-PID overlay compositing.
#[must_use]
pub fn query_above_window_records(window_id: u32) -> Vec<WindowOverlayRecord> {
    query_above_window_records_filtered(window_id, None)
}

fn query_above_window_records_for_pid(window_id: u32, filter_pid: u32) -> Vec<WindowOverlayRecord> {
    query_above_window_records_filtered(window_id, Some(filter_pid))
}

fn query_above_window_records_filtered(window_id: u32, filter_pid: Option<u32>) -> Vec<WindowOverlayRecord> {
    // SAFETY: `CGWindowListCopyWindowInfo` returns an owned (+1) CFArrayRef in front-to-back order.
    let Some(arr) = CfRef::from_owned(unsafe {
        CGWindowListCopyWindowInfo(K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ABOVE_WINDOW, window_id)
    }) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    // SAFETY: `arr` is an owned CFArrayRef of window dictionaries.
    unsafe {
        if CFGetTypeID(arr.as_ptr()) != CFArrayGetTypeID() {
            return out;
        }
        let count = CFArrayGetCount(arr.as_ptr());
        for i in 0..count {
            let dict = CFArrayGetValueAtIndex(arr.as_ptr(), i);
            if dict.is_null() {
                continue;
            }
            let Some(owner_pid) =
                cf_number_i64(cf_dict_get(dict, "kCGWindowOwnerPID")).and_then(|v| u32::try_from(v).ok())
            else {
                continue;
            };
            if filter_pid.is_some_and(|want| owner_pid != want) {
                continue;
            }
            let Some(wid) = cf_number_i64(cf_dict_get(dict, "kCGWindowNumber")).and_then(|v| u32::try_from(v).ok())
            else {
                continue;
            };
            let layer =
                cf_number_i64(cf_dict_get(dict, "kCGWindowLayer")).and_then(|v| i32::try_from(v).ok()).unwrap_or(0);
            let Some(bounds) = parse_bounds_dict(cf_dict_get(dict, "kCGWindowBounds")) else {
                continue;
            };
            out.push(WindowOverlayRecord { window_id: wid, owner_pid, layer, bounds });
        }
    }
    out
}

pub(super) type WindowHit = (u32, u64);

/// Return `(owner_pid, window_id)` of the topmost visible on-screen window covering `(x, y)`
/// in front-to-back window server z-order (including overlays/dialogs/menus at layer >= 0).
#[must_use]
pub(super) fn topmost_window_at_point(x: f64, y: f64) -> Option<WindowHit> {
    hit_window_at_point(x, y, None)
}

/// Classification of display-sized system backdrop windows that sit in WindowServer z-order above
/// foreground apps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SystemBackdropKind {
    /// `Dock.app` full-display desktop/stage backdrop (always click-through).
    Dock,
    /// Full-display transparent overlay belonging to `NotificationCenter`, `ControlCenter`, or
    /// `WindowManager`: click-through everywhere except where an actual visible banner/control
    /// intercepts global AX hit-testing.
    TransparentOverlay,
}

#[derive(Default)]
struct BackdropSlot {
    below: Option<WindowHit>,
    kind: Option<SystemBackdropKind>,
}

/// Report a display-sized system backdrop and the raw window directly below it separately, for
/// foreground verification.
pub(super) fn foreground_window_hits(x: f64, y: f64) -> (Option<WindowHit>, Option<WindowHit>, Option<SystemBackdropKind>) {
    let mut slot = BackdropSlot::default();
    let top = hit_window_at_point(x, y, Some(&mut slot));
    (top, slot.below, slot.kind)
}

fn hit_window_at_point(x: f64, y: f64, below_backdrop: Option<&mut BackdropSlot>) -> Option<WindowHit> {
    let mut backdrop: Option<WindowHit> = None;
    let mut backdrop_kind: Option<SystemBackdropKind> = None;
    let options = K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS;
    // SAFETY: CGWindowListCopyWindowInfo returns an owned (+1) CFArrayRef in front-to-back z-order.
    let arr = CfRef::from_owned(unsafe { CGWindowListCopyWindowInfo(options, 0) })?;
    // SAFETY: `arr` is an owned CFArrayRef of window dictionaries.
    unsafe {
        if CFGetTypeID(arr.as_ptr()) != CFArrayGetTypeID() {
            return None;
        }
        let count = CFArrayGetCount(arr.as_ptr());
        for i in 0..count {
            let dict = CFArrayGetValueAtIndex(arr.as_ptr(), i);
            if dict.is_null() {
                continue;
            }
            let layer = cf_number_i64(cf_dict_get(dict, "kCGWindowLayer")).unwrap_or(0);
            let Some(pid) = cf_number_i64(cf_dict_get(dict, "kCGWindowOwnerPID")).and_then(|v| u32::try_from(v).ok())
            else {
                continue;
            };
            let owner = cf_string_to_rust(cf_dict_get(dict, "kCGWindowOwnerName"));
            if layer < 0 || is_cursor_window(layer, owner.as_deref(), || process_path(pid)) {
                continue;
            }
            let alpha = cf_number_f64(cf_dict_get(dict, "kCGWindowAlpha")).unwrap_or(1.0);
            if alpha <= 0.01 {
                continue;
            }
            let Some(bounds) = parse_bounds_dict(cf_dict_get(dict, "kCGWindowBounds")) else {
                continue;
            };
            if bounds.width < 1.0 || bounds.height < 1.0 || !bounds.contains(x, y) {
                continue;
            }
            let Some(wid) = cf_number_i64(cf_dict_get(dict, "kCGWindowNumber")).and_then(|v| u64::try_from(v).ok())
            else {
                continue;
            };
            if below_backdrop.is_some()
                && let Some(kind) = classify_display_sized_system_backdrop(pid, layer, bounds, (x, y))
            {
                backdrop.get_or_insert((pid, wid));
                // Upgrade to the stricter `TransparentOverlay` check if any skipped backdrop is one.
                if kind == SystemBackdropKind::TransparentOverlay || backdrop_kind.is_none() {
                    backdrop_kind = Some(kind);
                }
                continue;
            }
            if let Some(top_backdrop) = backdrop {
                if let Some(slot) = below_backdrop {
                    slot.below = Some((pid, wid));
                    slot.kind = backdrop_kind;
                }
                return Some(top_backdrop);
            }
            return Some((pid, wid));
        }
    }
    if let Some(slot) = below_backdrop {
        slot.kind = backdrop_kind;
    }
    backdrop
}

/// Cursor windows that never take input, so a hit test must look through them:
/// - the hardware pointer, a tiny top-layer window owned by `"Window Server"`
///   (`kCGCursorWindowLevel == 2_147_483_630`);
/// - the agent cursor overlay (`computah --cursor-overlay`, cursor_overlay.rs): click-through
///   windows at its level owned by a process running this same binary.
///
/// Without this, a cursor resting on the target point makes a click look covered.
#[must_use]
fn is_cursor_window(layer: i64, owner_name: Option<&str>, owner_path: impl FnOnce() -> Option<String>) -> bool {
    if layer >= 2_147_483_600 {
        return owner_name == Some("Window Server");
    }
    layer == super::cursor_overlay::WINDOW_LEVEL as i64 && own_exe_path().is_some_and(|own| owner_path().as_deref() == Some(own))
}

fn own_exe_path() -> Option<&'static str> {
    static OWN: OnceLock<Option<String>> = OnceLock::new();
    OWN.get_or_init(|| process_path(std::process::id())).as_deref()
}

fn classify_system_backdrop_path(path: &str) -> Option<SystemBackdropKind> {
    match path {
        "/System/Library/CoreServices/Dock.app/Contents/MacOS/Dock" => Some(SystemBackdropKind::Dock),
        "/System/Library/CoreServices/NotificationCenter.app/Contents/MacOS/NotificationCenter"
        | "/System/Library/CoreServices/ControlCenter.app/Contents/MacOS/ControlCenter"
        | "/System/Library/CoreServices/WindowManager.app/Contents/MacOS/WindowManager" => {
            Some(SystemBackdropKind::TransparentOverlay)
        }
        _ => None,
    }
}

fn classify_display_sized_system_backdrop(
    pid: u32,
    layer: i64,
    bounds: Rect,
    pt: (f64, f64),
) -> Option<SystemBackdropKind> {
    if layer < 0 {
        return None;
    }
    // SAFETY: `CGGetDisplaysWithPoint` writes at most one display ID and `CGDisplayBounds` is pure.
    let matches_display = unsafe {
        let (mut display, mut count) = (0, 0);
        if CGGetDisplaysWithPoint(CGPoint { x: pt.0, y: pt.1 }, 1, &mut display, &mut count) != 0 || count != 1 {
            return None;
        }
        let display = CGDisplayBounds(display);
        bounds
            == Rect {
                x: display.origin.x,
                y: display.origin.y,
                width: display.size.width,
                height: display.size.height,
            }
    };
    if !matches_display {
        return None;
    }
    process_path(pid).as_deref().and_then(classify_system_backdrop_path)
}

/// Capture an occlusion-proof window screenshot using the primary SkyLight -> SCK -> CG order.
pub(super) fn capture_window(
    pid: u32,
    window_id: u64,
    max_side: u32,
    jpeg_quality: f64,
) -> Result<CapturedImage, DriverError> {
    capture_window_with_backend(pid, window_id, max_side, jpeg_quality, CaptureBackendPreference::Auto)
}

/// Capture a window screenshot with an optional full-resolution Retina crop.
pub(super) fn capture_window_with_options(
    pid: u32,
    window_id: u64,
    max_side: u32,
    jpeg_quality: f64,
    region: Option<Rect>,
) -> Result<(CapturedImage, Option<Rect>), DriverError> {
    capture_window_impl(pid, window_id, max_side, jpeg_quality, CaptureBackendPreference::Auto, region)
}

/// Capture a window screenshot with an explicit backend preference (used by production `Auto`
/// and by live macOS SkyLight vs SCK latency benchmarks).
pub fn capture_window_with_backend(
    pid: u32,
    window_id: u64,
    max_side: u32,
    jpeg_quality: f64,
    preference: CaptureBackendPreference,
) -> Result<CapturedImage, DriverError> {
    let (img, _) = capture_window_impl(pid, window_id, max_side, jpeg_quality, preference, None)?;
    Ok(img)
}

fn capture_window_impl(
    pid: u32,
    window_id: u64,
    max_side: u32,
    jpeg_quality: f64,
    preference: CaptureBackendPreference,
    region: Option<Rect>,
) -> Result<(CapturedImage, Option<Rect>), DriverError> {
    let before = find_nonnegative_layer_window_by_id(pid, window_id)?.ok_or_else(|| {
        DriverError::refused(RefusalCode::WindowMoved, "target window not found or ownership changed")
    })?;
    let bounds_before = before.bounds;
    let Ok(wid_u32) = u32::try_from(window_id) else {
        return Err(DriverError::new("window ID exceeds u32"));
    };

    let fail = |what: &str| -> DriverError {
        // A window that moved/vanished must surface as `WindowMoved`, never as a permission problem.
        match verify_window_unchanged(pid, window_id, bounds_before) {
            Err(moved) => moved,
            Ok(()) => DriverError::refused(RefusalCode::PermissionDenied, what.to_string()),
        }
    };
    let skylight = || capture_via_skylight(pid, wid_u32, bounds_before).map(|img| (img, "skylight"));
    let sck = || {
        capture_via_screencapturekit(pid, wid_u32, before.on_screen, bounds_before, max_side)
            .map(|img| (img, "screencapturekit"))
    };
    let cg = || capture_via_cg_window_list(wid_u32, None).map(|img| (img, "cg_window_list"));

    let (cg_image, backend_name) = {
        let _capture_lock = CaptureLock::acquire();
        match preference {
            CaptureBackendPreference::SkyLightOnly => {
                skylight().ok_or_else(|| fail("SkyLight hardware window capture unavailable"))?
            }
            CaptureBackendPreference::ScreenCaptureKitOnly => {
                sck().ok_or_else(|| fail("ScreenCaptureKit window capture failed"))?
            }
            CaptureBackendPreference::CgWindowListOnly => {
                cg().ok_or_else(|| fail("CGWindowListCreateImage capture unavailable or blank"))?
            }
            CaptureBackendPreference::Auto => match skylight() {
                Some(found) => found,
                None => {
                    // Never fall back if window ownership or bounds changed.
                    verify_window_unchanged(pid, window_id, bounds_before)?;
                    if running_inside_app_bundle() {
                        match sck() {
                            Some(found) => found,
                            None => {
                                verify_window_unchanged(pid, window_id, bounds_before)?;
                                cg().ok_or_else(|| {
                                    fail(
                                        "window capture failed (grant Screen Recording permission or verify window backing store)",
                                    )
                                })?
                            }
                        }
                    } else {
                        // Bare (non-.app) CLI binaries on macOS 15+ hit an infinite ReplayKit
                        // `RPDaemonProxy issueSandboxExtensionForMainBundleRead` reconnect storm if
                        // ScreenCaptureKit initializes in-process inside a long-lived daemon. Use
                        // Apple's signed `/usr/sbin/screencapture -x -o -l <wid>` subprocess instead.
                        capture_via_screencapture_cli(wid_u32)
                            .map(|img| (img, "screencapture_cli"))
                            .ok_or_else(|| {
                                fail(
                                    "window capture failed (grant Screen Recording permission or verify window backing store)",
                                )
                            })?
                    }
                }
            },
        }
    };

    // Verify window did not disappear, change owner, or move/resize during capture!
    verify_window_unchanged(pid, window_id, bounds_before)?;

    // SAFETY: `cg_image` is a valid live CGImageRef.
    let (src_w, src_h) = unsafe {
        (
            u32::try_from(CGImageGetWidth(cg_image.as_mut_ptr())).unwrap_or(0),
            u32::try_from(CGImageGetHeight(cg_image.as_mut_ptr())).unwrap_or(0),
        )
    };
    if src_w == 0 || src_h == 0 {
        return Err(DriverError::new("captured image has zero dimensions"));
    }
    let (full_out_w, full_out_h) = compute_downscale_dimensions(src_w, src_h, max_side);
    let full_scale_x = bounds_before.width / f64::from(full_out_w.max(1));
    let full_scale_y = bounds_before.height / f64::from(full_out_h.max(1));

    let (encode_source, applied_region) = if let Some(req_region) = region {
        let clamped = clamp_screenshot_region(req_region, full_out_w, full_out_h).map_err(|err| {
            DriverError::refused(
                RefusalCode::InvalidCoordinate,
                format!(
                    "{} (observed window {window_id}; call screenshot() or listWindows() if a dialog opened)",
                    err.message
                ),
            )
        })?;
        let rx = f64::from(src_w) / f64::from(full_out_w.max(1));
        let ry = f64::from(src_h) / f64::from(full_out_h.max(1));
        let crop_rect = CGRect {
            origin: CGPoint { x: (clamped.x * rx).floor(), y: (clamped.y * ry).floor() },
            size: CGSize { width: (clamped.width * rx).ceil().max(1.0), height: (clamped.height * ry).ceil().max(1.0) },
        };
        // SAFETY: `cg_image` is a valid live CGImageRef; `CGImageCreateWithImageInRect` returns an owned (+1) CGImageRef.
        let cropped = CfRef::from_owned(unsafe { CGImageCreateWithImageInRect(cg_image.as_mut_ptr(), crop_rect).cast_const() })
            .ok_or_else(|| DriverError::new("failed to crop full-resolution window image"))?;
        // Enlarge small crops on 1x displays while preserving full-window coordinates.
        let crop_w = crop_rect.size.width.round() as u32;
        let crop_h = crop_rect.size.height.round() as u32;
        let crop_max = crop_w.max(crop_h).max(1);
        let zoom_img = if (crop_w < 320 || crop_h < 240) && crop_max < max_side {
            let factor = if crop_w.min(crop_h) < 120 { 3u32 } else { 2u32 };
            let (up_w, up_h) = compute_downscale_dimensions(crop_w.saturating_mul(factor), crop_h.saturating_mul(factor), max_side);
            resize_cg_image(cropped.as_mut_ptr(), up_w, up_h).unwrap_or(cropped)
        } else {
            cropped
        };
        (zoom_img, Some(clamped))
    } else {
        (cg_image, None)
    };
    let (jpeg_bytes, out_w, out_h) = downscale_and_encode_jpeg(&encode_source, max_side, jpeg_quality)?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg_bytes);

    Ok((
        CapturedImage {
            data_url: format!("data:image/jpeg;base64,{b64}"),
            width: out_w,
            height: out_h,
            scale_x: full_scale_x,
            scale_y: full_scale_y,
            window_id,
            captured_bounds: bounds_before,
            capture_backend: Some(backend_name.to_string()),
            frame_hash: None,
            unchanged: false,
        },
        applied_region,
    ))
}

fn verify_window_unchanged(pid: u32, window_id: u64, bounds_before: Rect) -> Result<(), DriverError> {
    let after = find_nonnegative_layer_window_by_id(pid, window_id)?.ok_or_else(|| {
        DriverError::refused(RefusalCode::WindowMoved, "window disappeared or changed owner during capture")
    })?;
    if bounds_before.moved_beyond(&after.bounds, WINDOW_MOVED_TOLERANCE_PT) {
        return Err(DriverError::refused(
            RefusalCode::WindowMoved,
            "the approved window moved or resized during capture",
        ));
    }
    Ok(())
}

/// Primary synchronous SkyLight capture: prepends same-PID `layer > 0` intersecting overlay windows
/// (and attached same-PID `AXSheets`) ahead of `wid` and passes `options: 0x800` to
/// `SLSHWCaptureWindowListInRect`. When one image per window comes back, overlays (tooltips,
/// popovers, sheets) are composited back-to-front onto the target window image so screenshots never
/// drop same-PID overlays; an ambiguous count or mismatched geometry falls back to ScreenCaptureKit.
/// True when a same-PID window above the target is large enough to be an attached `AXSheet`
/// (filters out tiny SwiftUI traffic-light/focus-ring accessory windows such as 66x20 pt).
fn is_sheet_candidate_bounds(bounds: Rect) -> bool {
    bounds.width >= 64.0 && bounds.height >= 40.0
}

const SKYLIGHT_CAPTURE_TIMEOUT: Duration = Duration::from_millis(1_500);
static SKYLIGHT_STALLED: AtomicBool = AtomicBool::new(false);

fn capture_via_skylight(pid: u32, wid: u32, bounds: Rect) -> Option<CfRef> {
    if SKYLIGHT_STALLED.load(Ordering::Acquire) {
        return None;
    }
    let above = query_above_window_records_for_pid(wid, pid);
    let mut ids = collect_composited_window_ids(wid, pid, bounds, &above);
    // Only incur an AX IPC round-trip for attached AXSheets if a sheet-sized same-PID window
    // sits above `wid` and was not already included as a `layer > 0` overlay.
    let has_sheet_candidate = above.iter().any(|rec| {
        rec.window_id != wid
            && rec.owner_pid == pid
            && is_sheet_candidate_bounds(rec.bounds)
            && bounds.intersects(&rec.bounds)
            && !ids.contains(&rec.window_id)
    });
    if has_sheet_candidate {
        let sheets = super::ax::attached_sheet_window_ids(pid, u64::from(wid));
        for rec in &above {
            if rec.window_id != wid
                && rec.owner_pid == pid
                && sheets.contains(&u64::from(rec.window_id))
                && bounds.intersects(&rec.bounds)
                && !ids.contains(&rec.window_id)
            {
                let insert_pos = ids.len().saturating_sub(1);
                ids.insert(insert_pos, rec.window_id);
            }
        }
    }
    let bounds_by_id: HashMap<u32, Rect> = above.iter().map(|r| (r.window_id, r.bounds)).collect();
    let arr = skylight_images(&ids, bounds, SKYLIGHT_CAPTURE_TIMEOUT)?;
    // SAFETY: Validate the owned array and each image before borrowing.
    let img = unsafe {
        if CFGetTypeID(arr.as_ptr()) != CFArrayGetTypeID() {
            return None;
        }
        let returned = usize::try_from(CFArrayGetCount(arr.as_ptr())).ok().filter(|&n| n > 0)?;
        match returned {
            1 => {
                let raw = CFArrayGetValueAtIndex(arr.as_ptr(), 0);
                if raw.is_null() || CFGetTypeID(raw) != CGImageGetTypeID() {
                    return None;
                }
                CfRef::retain_borrowed(raw)?
            }
            n if n == ids.len() => {
                let target_idx = ids.iter().position(|&id| id == wid)?;
                let base_raw = CFArrayGetValueAtIndex(arr.as_ptr(), isize::try_from(target_idx).ok()?);
                if base_raw.is_null() || CFGetTypeID(base_raw) != CGImageGetTypeID() {
                    return None;
                }
                let base_img = CfRef::retain_borrowed(base_raw)?;
                if target_idx == 0 {
                    base_img
                } else {
                    let mut overlays = Vec::with_capacity(target_idx);
                    for (idx, &ov_id) in ids[..target_idx].iter().enumerate() {
                        let Some(&ov_bounds) = bounds_by_id.get(&ov_id) else {
                            continue;
                        };
                        let ov_raw = CFArrayGetValueAtIndex(arr.as_ptr(), isize::try_from(idx).ok()?);
                        if !ov_raw.is_null()
                            && CFGetTypeID(ov_raw) == CGImageGetTypeID()
                            && let Some(ov_img) = CfRef::retain_borrowed(ov_raw)
                        {
                            overlays.push((ov_img, ov_bounds));
                        }
                    }
                    if overlays.is_empty() {
                        base_img
                    } else {
                        composite_skylight_overlays(&base_img, bounds, &overlays).unwrap_or(base_img)
                    }
                }
            }
            _ => return None,
        }
    };
    // SAFETY: `img` is a live CGImageRef.
    let (w, h) = unsafe { (CGImageGetWidth(img.as_mut_ptr()) as f64, CGImageGetHeight(img.as_mut_ptr()) as f64) };
    skylight_image_matches(w, h, bounds).then_some(img)
}

fn skylight_images(ids: &[u32], bounds: Rect, timeout: Duration) -> Option<CfRef> {
    let spis = optional_spis();
    let cid_fn = spis.sls_main_connection_id?;
    let cap_fn = spis.sls_hw_capture_window_list?;

    let count = i32::try_from(ids.len()).ok()?;

    // Run `SLSHWCaptureWindowListInRect` with a bounded timeout so a SkyLight WindowServer
    // surface stall never deadlocks the caller or wedges `--serve-socket` while holding `CaptureLock`.
    if SKYLIGHT_STALLED.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err() {
        return None;
    }
    let ids_for_thread = ids.to_vec();
    let rect_for_thread = CGRect::from_rect(bounds);
    let (tx, rx) = mpsc::sync_channel(1);
    if thread::Builder::new()
        .name("computah-skylight-cap".to_string())
        .spawn(move || {
            // SAFETY: Runtime-probed SkyLight SPIs with verified macOS C ABI signature; returns
            // an owned CFArrayRef (+1) transferred via the channel (or
            // released here if the caller already timed out).
            let raw = unsafe {
                let cid = cid_fn();
                cap_fn(cid, ids_for_thread.as_ptr(), count, K_SLS_HW_CAPTURE_OPTIONS, rect_for_thread)
            };
            SKYLIGHT_STALLED.store(false, Ordering::Release);
            drop(tx.send(CfRef::from_owned(raw)));
        })
        .is_err()
    {
        SKYLIGHT_STALLED.store(false, Ordering::Release);
        return None;
    }
    let Ok(array) = rx.recv_timeout(timeout) else {
        // Leave `SKYLIGHT_STALLED = true` until the stalled SkyLight call unblocks so at most one
        // thread can ever wait in SkyLight while callers fall straight through to ScreenCaptureKit.
        return None;
    };
    array
}

const SAMPLE_SIDE: usize = 160;

/// Retain only row and column fingerprints between calls. A narrow blinking
/// caret should not wake even if it spans many rows of the sampled image.
pub(super) struct WaitFrame {
    rows: Vec<u64>,
    columns: Vec<u64>,
}

impl WaitFrame {
    fn from_pixels(mut pixels: Vec<u8>) -> Self {
        use std::hash::{DefaultHasher, Hasher};
        for byte in &mut pixels {
            *byte >>= 4;
        }
        let mut columns = vec![DefaultHasher::new(); SAMPLE_SIDE];
        let mut rows = Vec::with_capacity(SAMPLE_SIDE);
        for row in pixels.chunks_exact(SAMPLE_SIDE * 4) {
            let mut hash = DefaultHasher::new();
            hash.write(row);
            rows.push(hash.finish());
            for (column, pixel) in columns.iter_mut().zip(row.chunks_exact(4)) {
                column.write(pixel);
            }
        }
        Self { rows, columns: columns.iter().map(Hasher::finish).collect() }
    }

    pub(super) fn repainted(&self, after: &Self) -> bool {
        let changed = |a: &[u64], b: &[u64]| a.iter().zip(b).filter(|(x, y)| x != y).nth(2).is_some();
        changed(&self.rows, &after.rows) && changed(&self.columns, &after.columns)
    }
}

#[test]
fn caret_and_small_pixel_noise_do_not_wake_a_visual_wait() {
    let mut pixels = vec![0; SAMPLE_SIDE * SAMPLE_SIDE * 4];
    let before = WaitFrame::from_pixels(pixels.clone());
    pixels.fill(1);
    for row in pixels.chunks_exact_mut(SAMPLE_SIDE * 4).take(40) {
        row[4..12].fill(255);
    }
    assert!(!before.repainted(&WaitFrame::from_pixels(pixels.clone())));
    pixels.fill(128);
    assert!(before.repainted(&WaitFrame::from_pixels(pixels)));
}

/// A private thumbnail of the target alone. Never prompt for permission, queue
/// behind a screenshot, launch a fallback, or encode/send an image for a wait.
pub(super) fn wait_frame(pid: u32, window_id: u64, deadline: Instant) -> Option<WaitFrame> {
    // SAFETY: Preflight only, no arguments or retained handles.
    if unsafe { super::ffi::CGPreflightScreenCaptureAccess() } == 0 {
        return None;
    }
    let _lock = CaptureLock::acquire_for(Duration::ZERO)?;
    let win = find_nonnegative_layer_window_by_id(pid, window_id).ok()??;
    let remaining = deadline.checked_duration_since(Instant::now())?;
    let arr = skylight_images(&[u32::try_from(window_id).ok()?], win.bounds, remaining.min(Duration::from_millis(32)))?;
    // SAFETY: Validate the owned array, then retain the one borrowed CGImage.
    let img = unsafe {
        if CFGetTypeID(arr.as_ptr()) != CFArrayGetTypeID() || CFArrayGetCount(arr.as_ptr()) != 1 {
            return None;
        }
        let raw = CFArrayGetValueAtIndex(arr.as_ptr(), 0);
        if raw.is_null() || CFGetTypeID(raw) != CGImageGetTypeID() { return None; }
        CfRef::retain_borrowed(raw)?
    };
    verify_window_unchanged(pid, window_id, win.bounds).ok()?;
    sample_image(&img, SAMPLE_SIDE).map(WaitFrame::from_pixels)
}

/// Convert top-left macOS logical overlay `Rect` into CoreGraphics bottom-left bitmap coordinates
/// relative to `base_bounds` and `(base_w, base_h)` pixels.
#[must_use]
fn overlay_cg_draw_rect(base_bounds: Rect, base_w: f64, base_h: f64, overlay_bounds: Rect) -> Option<CGRect> {
    if base_bounds.width <= 0.0 || base_bounds.height <= 0.0 || base_w <= 0.0 || base_h <= 0.0 {
        return None;
    }
    if overlay_bounds.width <= 0.0 || overlay_bounds.height <= 0.0 {
        return None;
    }
    let sx = base_w / base_bounds.width;
    let sy = base_h / base_bounds.height;
    let dx = (overlay_bounds.x - base_bounds.x) * sx;
    let dy_top = (overlay_bounds.y - base_bounds.y) * sy;
    let w = overlay_bounds.width * sx;
    let h = overlay_bounds.height * sy;
    let cg_y = base_h - (dy_top + h);
    Some(CGRect { origin: CGPoint { x: dx, y: cg_y }, size: CGSize { width: w, height: h } })
}

/// Composite front-to-back same-PID overlay images onto `base_img` in back-to-front painter's order.
fn composite_skylight_overlays(
    base_img: &CfRef,
    base_bounds: Rect,
    overlays_front_to_back: &[(CfRef, Rect)],
) -> Option<CfRef> {
    // SAFETY: `base_img` and all overlay `CfRef`s are verified live `CGImageRef`s.
    unsafe {
        let base_w = CGImageGetWidth(base_img.as_mut_ptr());
        let base_h = CGImageGetHeight(base_img.as_mut_ptr());
        if base_w == 0 || base_h == 0 {
            return None;
        }
        let cs = CfRef::from_owned(CGColorSpaceCreateWithName(kCGColorSpaceSRGB).cast_const())
            .or_else(|| CfRef::from_owned(CGColorSpaceCreateDeviceRGB().cast_const()))?;
        let ctx = CfRef::from_owned(
            CGBitmapContextCreate(
                ptr::null_mut(),
                base_w,
                base_h,
                8,
                base_w.checked_mul(4)?,
                cs.as_mut_ptr(),
                K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST,
            )
            .cast_const(),
        )?;
        CGContextSetInterpolationQuality(ctx.as_mut_ptr(), K_CG_INTERPOLATION_HIGH);
        let full_rect = CGRect {
            origin: CGPoint { x: 0.0, y: 0.0 },
            size: CGSize { width: base_w as f64, height: base_h as f64 },
        };
        CGContextDrawImage(ctx.as_mut_ptr(), full_rect, base_img.as_mut_ptr());
        for (ov_img, ov_bounds) in overlays_front_to_back.iter().rev() {
            if let Some(draw_rect) = overlay_cg_draw_rect(base_bounds, base_w as f64, base_h as f64, *ov_bounds) {
                CGContextDrawImage(ctx.as_mut_ptr(), draw_rect, ov_img.as_mut_ptr());
            }
        }
        CfRef::from_owned(CGBitmapContextCreateImage(ctx.as_mut_ptr()).cast_const())
    }
}

/// Sanity guard for SkyLight output: aspect ratio within 2% and pixel width >= 0.95x point width.
#[must_use]
pub fn skylight_image_matches(img_w: f64, img_h: f64, bounds: Rect) -> bool {
    if img_w <= 0.0 || img_h <= 0.0 || bounds.width <= 0.0 || bounds.height <= 0.0 {
        return false;
    }
    let want = bounds.width / bounds.height;
    ((img_w / img_h) - want).abs() / want <= SKYLIGHT_ASPECT_TOLERANCE
        && img_w >= SKYLIGHT_MIN_WIDTH_RATIO * bounds.width
}

const SCREENCAPTURE_CLI_TIMEOUT: Duration = Duration::from_millis(2_500);
static SCREENCAPTURE_SEQ: AtomicU64 = AtomicU64::new(0);

/// True when the current executable lives inside a macOS `.app` bundle (`.app/Contents/MacOS/`).
fn running_inside_app_bundle() -> bool {
    static IN_BUNDLE: OnceLock<bool> = OnceLock::new();
    *IN_BUNDLE.get_or_init(|| {
        std::env::current_exe().ok().is_some_and(|exe| exe.to_string_lossy().contains(".app/Contents/MacOS/"))
    })
}

struct TempCaptureFile(PathBuf);

impl Drop for TempCaptureFile {
    fn drop(&mut self) {
        drop(std::fs::remove_file(&self.0));
    }
}

/// Out-of-process fallback for bare CLI binaries using Apple's signed `/usr/sbin/screencapture`.
/// Bounded to 2.5 s and uses a private `0o600` temp file that is always unlinked on drop.
fn capture_via_screencapture_cli(wid: u32) -> Option<CfRef> {
    let seq = SCREENCAPTURE_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("computah-cap-{}-{seq}.png", std::process::id()));
    let _file = OpenOptions::new().create_new(true).write(true).mode(0o600).open(&path).ok()?;
    drop(_file);
    let guard = TempCaptureFile(path);

    let mut child = Command::new("/usr/sbin/screencapture")
        .args(["-x", "-o", "-a", "-l", &wid.to_string(), "-t", "png"])
        .arg(&guard.0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + SCREENCAPTURE_CLI_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) | Err(_) => return None,
            Ok(None) => {
                if Instant::now() >= deadline {
                    drop(child.kill());
                    drop(child.wait());
                    return None;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
    let bytes = std::fs::read(&guard.0).ok()?;
    let len = isize::try_from(bytes.len()).ok().filter(|&n| n > 0)?;
    // SAFETY: `bytes` stays live across `CFDataCreate` (which copies the buffer); all CF handles are owned.
    let img = unsafe {
        let cf_data = CfRef::from_owned(CFDataCreate(ptr::null(), bytes.as_ptr(), len))?;
        let src = CfRef::from_owned(CGImageSourceCreateWithData(cf_data.as_ptr(), ptr::null()))?;
        CfRef::from_owned(CGImageSourceCreateImageAtIndex(src.as_ptr(), 0, ptr::null()).cast_const())?
    };
    image_has_visible_pixels(&img).then_some(img)
}

const CG_CAPTURE_TIMEOUT: Duration = Duration::from_millis(1_500);
static CG_CAPTURE_STALLED: AtomicBool = AtomicBool::new(false);

/// Legacy last tier: only accepted when the image is not entirely transparent black (an unreadable
/// backing store comes back as a blank frame instead of an error). Bounded with a 1.5 s timeout
/// because macOS 15+ proxies `CGWindowListCreateImage` through ScreenCaptureKit / `replayd` with
/// no internal deadline.
fn capture_via_cg_window_list(wid: u32, desktop: Option<Rect>) -> Option<CfRef> {
    if CG_CAPTURE_STALLED.load(Ordering::Acquire) {
        return None;
    }
    let cap_fn = optional_spis().cg_window_list_create_image?;
    if CG_CAPTURE_STALLED.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err() {
        return None;
    }
    let (tx, rx) = mpsc::sync_channel::<usize>(1);
    if thread::Builder::new()
        .name("computah-cg-cap".to_string())
        .spawn(move || {
            // SAFETY: Dynamically resolved `CGWindowListCreateImage` returns an owned (+1) CGImageRef or NULL.
            let raw = unsafe {
                cap_fn(
                    desktop.map_or(CGRect::NULL, CGRect::from_rect),
                    if desktop.is_some() { K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY } else { K_CG_WINDOW_LIST_OPTION_INCLUDING_WINDOW },
                    wid,
                    K_CG_WINDOW_IMAGE_BOUNDS_IGNORE_FRAMING | K_CG_WINDOW_IMAGE_BEST_RESOLUTION,
                )
            };
            CG_CAPTURE_STALLED.store(false, Ordering::Release);
            if tx.send(raw as usize).is_err() {
                drop(CfRef::from_owned(raw.cast()));
            }
        })
        .is_err()
    {
        CG_CAPTURE_STALLED.store(false, Ordering::Release);
        return None;
    }
    let Ok(raw_addr) = rx.recv_timeout(CG_CAPTURE_TIMEOUT) else {
        return None;
    };
    CfRef::from_owned(raw_addr as *const std::ffi::c_void).filter(image_has_visible_pixels)
}

/// Capture the union of active displays in Quartz global coordinates.
pub(super) fn capture_desktop(bounds: Rect) -> Result<CapturedImage, DriverError> {
    let _lock = CaptureLock::acquire().ok_or_else(|| DriverError::new("desktop capture busy"))?;
    let image = capture_via_cg_window_list(0, Some(bounds)).filter(image_has_visible_pixels)
        .ok_or_else(|| DriverError::new("desktop capture failed; check Screen Recording permission"))?;
    let (bytes, width, height) = downscale_and_encode_jpeg(&image, crate::protocol::MAX_OBSERVE_SCREENSHOT_SIDE, crate::OBSERVE_JPEG_QUALITY)?;
    Ok(CapturedImage {
        data_url: format!("data:image/jpeg;base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes)),
        width, height, scale_x: bounds.width / f64::from(width), scale_y: bounds.height / f64::from(height),
        window_id: 0, captured_bounds: bounds, capture_backend: Some("desktop".into()), frame_hash: None, unchanged: false,
    })
}

/// Downsample to 32x32 RGBA and report whether any byte is non-zero.
fn image_has_visible_pixels(img: &CfRef) -> bool {
    sample_image(img, 32).is_some_and(|buf| buf.iter().any(|&b| b != 0))
}

fn sample_image(img: &CfRef, side: usize) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; side * side * 4];
    // SAFETY: `buf` outlives the bitmap context that draws `img` into it; all CF handles are owned.
    unsafe {
        let cs = CfRef::from_owned(CGColorSpaceCreateDeviceRGB().cast_const())?;
        let ctx = CfRef::from_owned(
            CGBitmapContextCreate(
                buf.as_mut_ptr().cast(),
                side,
                side,
                8,
                side * 4,
                cs.as_mut_ptr(),
                K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST,
            )
            .cast_const(),
        )?;
        let rect =
            CGRect { origin: CGPoint { x: 0.0, y: 0.0 }, size: CGSize { width: side as f64, height: side as f64 } };
        CGContextDrawImage(ctx.as_mut_ptr(), rect, img.as_mut_ptr());
    }
    Some(buf)
}

/// Downscale `cg_image` to fit `<= max_side` using sRGB + high-quality CoreGraphics resampling,
/// then encode to JPEG via ImageIO at `jpeg_quality`.
fn downscale_and_encode_jpeg(
    cg_image: &CfRef,
    max_side: u32,
    jpeg_quality: f64,
) -> Result<(Vec<u8>, u32, u32), DriverError> {
    // SAFETY: `cg_image` is a valid live CGImageRef.
    let (src_w, src_h) = unsafe {
        (
            u32::try_from(CGImageGetWidth(cg_image.as_mut_ptr())).unwrap_or(0),
            u32::try_from(CGImageGetHeight(cg_image.as_mut_ptr())).unwrap_or(0),
        )
    };
    if src_w == 0 || src_h == 0 {
        return Err(DriverError::new("captured image has zero dimensions"));
    }

    let (dst_w, dst_h) = compute_downscale_dimensions(src_w, src_h, max_side);
    let image_to_encode = if dst_w < src_w || dst_h < src_h {
        resize_cg_image(cg_image.as_mut_ptr(), dst_w, dst_h)
            .ok_or_else(|| DriverError::new("failed to downscale captured window image"))?
    } else {
        cg_image.clone()
    };

    let clamped_quality = jpeg_quality.clamp(0.1, 1.0);
    let bytes = encode_cg_image_jpeg(image_to_encode.as_mut_ptr(), clamped_quality)
        .ok_or_else(|| DriverError::new("failed to JPEG-encode captured image"))?;
    Ok((bytes, dst_w, dst_h))
}

fn resize_cg_image(src: CGImageRef, dst_w: u32, dst_h: u32) -> Option<CfRef> {
    let w = usize::try_from(dst_w).ok()?;
    let h = usize::try_from(dst_h).ok()?;
    // SAFETY: Creates an sRGB bitmap context (fallback DeviceRGB), draws `src` with
    // `kCGInterpolationHigh`, produces an owned CGImageRef, and releases resources via `CfRef`.
    unsafe {
        let cs = CfRef::from_owned(CGColorSpaceCreateWithName(kCGColorSpaceSRGB).cast_const())
            .or_else(|| CfRef::from_owned(CGColorSpaceCreateDeviceRGB().cast_const()))?;
        let ctx = CfRef::from_owned(
            CGBitmapContextCreate(
                ptr::null_mut(),
                w,
                h,
                8,
                w.checked_mul(4)?,
                cs.as_mut_ptr(),
                K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST,
            )
            .cast_const(),
        )?;
        CGContextSetInterpolationQuality(ctx.as_mut_ptr(), K_CG_INTERPOLATION_HIGH);
        let draw_rect = CGRect {
            origin: CGPoint { x: 0.0, y: 0.0 },
            size: CGSize { width: f64::from(dst_w), height: f64::from(dst_h) },
        };
        CGContextDrawImage(ctx.as_mut_ptr(), draw_rect, src);
        CfRef::from_owned(CGBitmapContextCreateImage(ctx.as_mut_ptr()).cast_const())
    }
}

fn encode_cg_image_jpeg(img: CGImageRef, quality: f64) -> Option<Vec<u8>> {
    let uti = cf_string("public.jpeg")?;
    let q_num = cf_number_from_f64(quality)?;
    // SAFETY: Allocates mutable CFData + ImageIO destination, writes JPEG, reads resulting bytes.
    unsafe {
        let data = CfRef::from_owned(CFDataCreateMutable(ptr::null(), 0).cast_const())?;
        let dest = CfRef::from_owned(
            CGImageDestinationCreateWithData(data.as_mut_ptr(), uti.as_ptr(), 1, ptr::null()).cast_const(),
        )?;
        let keys = [kCGImageDestinationLossyCompressionQuality];
        let vals = [q_num.as_ptr()];
        let props = CfRef::from_owned(CFDictionaryCreate(
            ptr::null(),
            keys.as_ptr(),
            vals.as_ptr(),
            1,
            &raw const kCFTypeDictionaryKeyCallBacks,
            &raw const kCFTypeDictionaryValueCallBacks,
        ))?;
        CGImageDestinationAddImage(dest.as_mut_ptr(), img, props.as_ptr());
        if CGImageDestinationFinalize(dest.as_mut_ptr()) == 0 {
            return None;
        }
        let len = usize::try_from(CFDataGetLength(data.as_ptr())).ok()?;
        let ptr = CFDataGetBytePtr(data.as_ptr());
        if ptr.is_null() || len == 0 {
            return None;
        }
        Some(std::slice::from_raw_parts(ptr, len).to_vec())
    }
}

fn parse_bounds_dict(dict: CFTypeRef) -> Option<Rect> {
    if dict.is_null() {
        return None;
    }
    let x = cf_number_f64(cf_dict_get(dict, "X"))?;
    let y = cf_number_f64(cf_dict_get(dict, "Y"))?;
    let width = cf_number_f64(cf_dict_get(dict, "Width"))?;
    let height = cf_number_f64(cf_dict_get(dict, "Height"))?;
    Some(Rect { x, y, width, height })
}

#[cfg(test)]
mod tests {
    use super::{SystemBackdropKind, classify_system_backdrop_path, overlay_cg_draw_rect};
    use crate::protocol::Rect;

    #[test]
    fn hit_test_looks_through_pointer_and_agent_cursor_windows_only() {
        let own = || super::own_exe_path().map(str::to_string);
        let other = || Some("/Applications/Other.app/Contents/MacOS/other".to_string());
        let overlay = super::super::cursor_overlay::WINDOW_LEVEL as i64;
        assert!(super::is_cursor_window(2_147_483_630, Some("Window Server"), || None));
        assert!(!super::is_cursor_window(0, Some("Window Server"), || None));
        assert!(!super::is_cursor_window(2_147_483_630, Some("OtherApp"), || None));
        assert!(!super::is_cursor_window(2_147_483_630, None, || None));
        assert!(super::is_cursor_window(overlay, Some("computah"), own));
        assert!(!super::is_cursor_window(overlay, Some("SecurityAgent"), other));
        assert!(!super::is_cursor_window(overlay, None, || None));
        assert!(!super::is_cursor_window(0, Some("computah"), own));
    }

    #[test]
    fn classify_system_backdrop_path_matches_dock_and_transparent_system_overlays_only() {
        assert_eq!(
            classify_system_backdrop_path("/System/Library/CoreServices/Dock.app/Contents/MacOS/Dock"),
            Some(SystemBackdropKind::Dock)
        );
        for path in [
            "/System/Library/CoreServices/NotificationCenter.app/Contents/MacOS/NotificationCenter",
            "/System/Library/CoreServices/ControlCenter.app/Contents/MacOS/ControlCenter",
            "/System/Library/CoreServices/WindowManager.app/Contents/MacOS/WindowManager",
        ] {
            assert_eq!(classify_system_backdrop_path(path), Some(SystemBackdropKind::TransparentOverlay));
        }
        for path in [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/System/Applications/Notes.app/Contents/MacOS/Notes",
            "/usr/bin/open",
            "",
        ] {
            assert_eq!(classify_system_backdrop_path(path), None);
        }
    }

    #[test]
    fn overlay_cg_draw_rect_maps_top_left_overlays_to_bottom_left_pixels() -> Result<(), &'static str> {
        let base = Rect { x: 100.0, y: 100.0, width: 800.0, height: 600.0 };
        // Sheet attached at top of window (2x Retina -> 1600x1200)
        let top_sheet = Rect { x: 200.0, y: 100.0, width: 400.0, height: 200.0 };
        let r_top = overlay_cg_draw_rect(base, 1600.0, 1200.0, top_sheet).ok_or("valid top overlay rect")?;
        assert!((r_top.origin.x - 200.0).abs() < 1e-6);
        assert!((r_top.origin.y - 800.0).abs() < 1e-6);
        assert!((r_top.size.width - 800.0).abs() < 1e-6);
        assert!((r_top.size.height - 400.0).abs() < 1e-6);

        // Tooltip near bottom of window
        let tooltip = Rect { x: 200.0, y: 650.0, width: 100.0, height: 50.0 };
        let r_bot = overlay_cg_draw_rect(base, 1600.0, 1200.0, tooltip).ok_or("valid bottom overlay rect")?;
        assert!((r_bot.origin.x - 200.0).abs() < 1e-6);
        assert!((r_bot.origin.y - 0.0).abs() < 1e-6);
        assert!((r_bot.size.width - 200.0).abs() < 1e-6);
        assert!((r_bot.size.height - 100.0).abs() < 1e-6);
        Ok(())
    }

    #[test]
    fn sheet_candidate_bounds_filters_tiny_swiftui_chrome_overlays() {
        use super::is_sheet_candidate_bounds;
        assert!(!is_sheet_candidate_bounds(Rect { x: 236.0, y: 176.0, width: 66.0, height: 20.0 }));
        assert!(!is_sheet_candidate_bounds(Rect { x: 0.0, y: 0.0, width: 1800.0, height: 39.0 }));
        assert!(is_sheet_candidate_bounds(Rect { x: 200.0, y: 100.0, width: 360.0, height: 180.0 }));
    }

    #[test]
    fn selectable_cg_window_filters_hidden_menubar_strips_and_backing_tiles() {
        use super::is_selectable_cg_window;
        // Hidden menubar strip (height <= 44, untitled, off-screen)
        assert!(!is_selectable_cg_window("", false, 1.0, Rect { x: 0.0, y: 0.0, width: 1800.0, height: 39.0 }));
        // Hidden 64x64 AppKit/Metal backing tile (untitled, off-screen)
        assert!(!is_selectable_cg_window("", false, 1.0, Rect { x: 0.0, y: 669.0, width: 64.0, height: 64.0 }));
        // Real minimized user window (larger than 64x64 or titled)
        assert!(is_selectable_cg_window("", false, 1.0, Rect { x: 0.0, y: 0.0, width: 1440.0, height: 900.0 }));
        assert!(is_selectable_cg_window("DemoApp", false, 1.0, Rect { x: 0.0, y: 0.0, width: 64.0, height: 64.0 }));
        // LibreOffice internal invisible default window is excluded
        assert!(!is_selectable_cg_window("VCL ImplGetDefaultWindow", true, 1.0, Rect { x: 0.0, y: 0.0, width: 100.0, height: 100.0 }));
        // Real visible window
        assert!(is_selectable_cg_window("DemoApp", true, 1.0, Rect { x: 120.0, y: 60.0, width: 1440.0, height: 900.0 }));
    }

    #[test]
    fn clamp_screenshot_region_clamps_to_image_bounds_and_rejects_empty() {
        use super::clamp_screenshot_region;
        let r = clamp_screenshot_region(Rect { x: -20.0, y: 50.0, width: 400.0, height: 200.0 }, 1000, 800);
        assert_eq!(r, Ok(Rect { x: 0.0, y: 50.0, width: 380.0, height: 200.0 }));
        assert!(clamp_screenshot_region(Rect { x: 1200.0, y: 50.0, width: 100.0, height: 100.0 }, 1000, 800).is_err());
        assert!(clamp_screenshot_region(Rect { x: 10.0, y: 10.0, width: 0.0, height: 100.0 }, 1000, 800).is_err());
    }

    #[test]
    fn panel_layer_and_supported_window_rules_allow_onscreen_panels_and_exclude_overlays() {
        use super::{is_standard_or_panel_layer, is_supported_cg_window};
        use crate::protocol::WindowInfo;

        assert!(!is_standard_or_panel_layer(-1));
        for layer in [0, 1, 3, 8, 19, 20] {
            assert!(is_standard_or_panel_layer(layer), "layer {layer} should be supported");
        }
        for layer in [21, 24, 25, 101] {
            assert!(!is_standard_or_panel_layer(layer), "layer {layer} must be excluded");
        }

        let make = |layer: i32, on_screen: bool, selectable: bool, w: f64, h: f64| WindowInfo {
            dialog: false,
            window_id: 42,
            pid: 1000,
            title: "Panel".into(),
            bounds: Rect { x: 80.0, y: 80.0, width: w, height: h },
            focused: false,
            selectable,
            minimized: !on_screen,
            off_space: false,
            on_screen,
            layer,
        };

        // Standard layer-0 windows (on-screen and off-screen) remain supported.
        assert!(is_supported_cg_window(&make(0, true, true, 800.0, 600.0)));
        assert!(is_supported_cg_window(&make(0, false, true, 800.0, 600.0)));
        // On-screen floating/modal panels >= 48x48 pt are supported.
        assert!(is_supported_cg_window(&make(3, true, true, 260.0, 140.0)));
        assert!(is_supported_cg_window(&make(8, true, true, 320.0, 200.0)));
        assert!(is_supported_cg_window(&make(20, true, true, 48.0, 48.0)));
        // Off-screen panels, tiny <48x48 overlays, menubar strips, transparent/non-selectable, and layer > 20 stay excluded.
        assert!(!is_supported_cg_window(&make(3, false, true, 260.0, 140.0)));
        assert!(!is_supported_cg_window(&make(3, true, true, 47.0, 140.0)));
        assert!(!is_supported_cg_window(&make(3, true, true, 1440.0, 38.0)));
        assert!(!is_supported_cg_window(&make(3, true, false, 260.0, 140.0)));
        assert!(!is_supported_cg_window(&make(24, true, true, 260.0, 140.0)));
        assert!(!is_supported_cg_window(&make(101, true, true, 260.0, 140.0)));
    }

    fn win(window_id: u64, pid: u32, layer: i32, bounds: Rect) -> crate::protocol::WindowInfo {
        crate::protocol::WindowInfo {
            dialog: false,
            window_id,
            pid,
            title: String::new(),
            bounds,
            focused: false,
            selectable: true,
            minimized: false,
            off_space: false,
            on_screen: true,
            layer,
        }
    }

    #[test]
    fn newer_stacked_dialog_beats_stale_ax_focused_parent() {
        use super::{mark_focused_window, preferred_focused_window};
        let parent = Rect { x: 0.0, y: 0.0, width: 800.0, height: 600.0 };
        let dialog = Rect { x: 200.0, y: 150.0, width: 400.0, height: 300.0 };
        // Front-to-back: dialog 129 (newer) over parent 111, AX says the parent is focused.
        let mut windows = vec![win(129, 7, 0, dialog), win(111, 7, 0, parent)];
        assert_eq!(preferred_focused_window(&windows, Some(111)), Some(129));
        assert_eq!(preferred_focused_window(&windows, Some(129)), Some(129));
        assert_eq!(preferred_focused_window(&windows, None), Some(129));
        mark_focused_window(&mut windows, Some(111));
        assert!(windows[0].focused && !windows[1].focused);
        windows[0].selectable = false;
        assert_eq!(preferred_focused_window(&windows, Some(111)), Some(111));
        assert_eq!(preferred_focused_window(&windows, None), Some(111));
    }

    #[test]
    fn short_untitled_notice_does_not_displace_document() {
        let doc = win(41, 7, 0, Rect { x: 0.0, y: 0.0, width: 760.0, height: 540.0 });
        let tip = win(53, 7, 0, Rect { x: 2.0, y: 5.0, width: 310.0, height: 97.0 });
        let mut windows = [tip, doc];
        assert_eq!(super::preferred_focused_window(&windows, Some(41)), Some(41));
        assert_eq!(super::preferred_focused_window(&windows, None), Some(41));
        assert_eq!(super::preferred_focused_window(&windows, Some(53)), Some(41));
        windows[0].dialog = true;
        assert_eq!(super::preferred_focused_window(&windows, Some(41)), Some(53));
    }

    #[test]
    fn ax_focus_kept_when_top_is_older_disjoint_or_a_panel() {
        use super::preferred_focused_window;
        let a = Rect { x: 0.0, y: 0.0, width: 500.0, height: 400.0 };
        let far = Rect { x: 900.0, y: 0.0, width: 300.0, height: 300.0 };
        // Older window raised to the top: AX focus stays.
        assert_eq!(preferred_focused_window(&[win(100, 7, 0, a), win(200, 7, 0, a)], Some(200)), Some(200));
        // Newer top window that does not overlap the focused one: AX focus stays.
        assert_eq!(preferred_focused_window(&[win(300, 7, 0, far), win(200, 7, 0, a)], Some(200)), Some(200));
        // AX-focused floating panel (layer > 0) is never displaced by a layer-0 window.
        assert_eq!(preferred_focused_window(&[win(300, 7, 0, a), win(200, 7, 8, a)], Some(200)), Some(200));
        // Unknown AX focus falls back to the CG z-top layer-0 window.
        assert_eq!(preferred_focused_window(&[win(5, 7, 8, a), win(4, 7, 0, a)], Some(999)), Some(4));
        // Tiny untitled layer-0 helper overlapping the focused document never steals focus.
        let tiny = Rect { x: 10.0, y: 10.0, width: 60.0, height: 40.0 };
        assert_eq!(preferred_focused_window(&[win(300, 7, 0, tiny), win(200, 7, 0, a)], Some(200)), Some(200));
        assert_eq!(preferred_focused_window(&[], Some(1)), None);
    }
}
