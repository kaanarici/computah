//! macOS Accessibility filters & low-level attribute readers: occluded-spinner hit-test filter
//! (`is_hidden_spinner`), OS sharing pill detector (`is_sharing_indicator`), `AXActivationPoint`,
//! and safe CF/AX value copy helpers.

#![allow(unsafe_code, reason = "isolated macOS Accessibility attribute/hit-test FFI")]

use std::ptr;
use std::time::Instant;

use crate::platform::planner::{classify_spinner_occlusion, is_sharing_indicator_children};
use crate::policy::plain_label;
use crate::protocol::Rect;
use crate::tree::MAX_LABEL_CHARS;

use super::cf_helpers::{
    ax_error_code, ax_is_error_sentinel, ax_value_point, ax_value_size, ax_window_id, cf_bool, cf_is_null,
    cf_number_f64, cf_number_i64, cf_string, cf_string_to_rust,
};
use super::ffi::{
    AXUIElementCopyActionNames, AXUIElementCopyAttributeValue, AXUIElementCopyAttributeValues,
    AXUIElementCopyElementAtPosition, AXUIElementCreateApplication, AXUIElementGetPid, AXUIElementGetTypeID,
    AXUIElementIsAttributeSettable, AXUIElementRef, AXUIElementSetMessagingTimeout, CFArrayGetCount, CFArrayGetTypeID,
    CFArrayGetValueAtIndex, CFEqual, CFGetTypeID, CFTypeRef, CfRef, K_AX_ERROR_ATTRIBUTE_UNSUPPORTED,
    K_AX_ERROR_CANNOT_COMPLETE, K_AX_ERROR_FAILURE, K_AX_ERROR_NO_VALUE, K_AX_ERROR_NOT_IMPLEMENTED,
    K_AX_ERROR_SUCCESS,
};

const SPINNER_HIT_TEST_TIMEOUT_SECS: f32 = 0.1;
const MAX_SPINNER_PARENT_HOPS: usize = 32;

/// Detect an occluded native `AXBusyIndicator` so hidden background-tab/sheet spinners never stall `observe`.
///
/// Hit-tests the spinner's visible center via `AXUIElementCopyElementAtPosition` and walks up to
/// `32` `AXParent` hops, every AX call bounded by `min(0.1 s, time left before deadline)`; ignores
/// the spinner ONLY when occluded by an unrelated same-window native view (never dismissing
/// spinners inside an `AXWebArea`). Running out of time or of ancestor role evidence keeps it visible.
#[must_use]
pub(super) fn is_hidden_spinner(spinner: AXUIElementRef, window_bounds: Rect, deadline: Instant) -> bool {
    // A degenerate window frame proves nothing about visibility.
    if window_bounds.width <= 0.0 || window_bounds.height <= 0.0 {
        return false;
    }
    let mut pid: i32 = 0;
    // SAFETY: `spinner` is a live AXUIElementRef.
    if unsafe { AXUIElementGetPid(spinner, &mut pid) } != K_AX_ERROR_SUCCESS || pid <= 0 {
        return false;
    }
    let Some(timeout) = spinner_call_timeout(deadline) else {
        return false;
    };
    // SAFETY: `spinner` is a live AXUIElementRef; bounds its `AXWindow` and geometry IPC below.
    unsafe {
        let _ = AXUIElementSetMessagingTimeout(spinner, timeout);
    }
    let Some(win_id) = ax_window_id(spinner) else {
        return false;
    };
    let Some(timeout) = spinner_call_timeout(deadline) else {
        return false;
    };
    // SAFETY: `spinner` is a live AXUIElementRef.
    unsafe {
        let _ = AXUIElementSetMessagingTimeout(spinner, timeout);
    }
    let Some(spinner_bounds) = read_element_bounds(spinner) else {
        return false;
    };
    // Spinner frame lies wholly outside its own (non-degenerate) window: it cannot be on screen.
    let Some(visible) = spinner_bounds.intersection(&window_bounds) else {
        return spinner_bounds.width > 0.0 && spinner_bounds.height > 0.0;
    };
    let (cx, cy) = visible.center();

    // SAFETY: Creates owned AX application handle with 0.1 s timeout and hit-tests `(cx, cy)`.
    let Some(app_el) = CfRef::from_owned(unsafe { AXUIElementCreateApplication(pid) }) else {
        return false;
    };
    let Some(timeout) = spinner_call_timeout(deadline) else {
        return false;
    };
    // SAFETY: `app_el` is a live AXUIElementRef.
    unsafe {
        let _ = AXUIElementSetMessagingTimeout(app_el.as_ptr(), timeout);
    }
    let mut hit_raw: AXUIElementRef = ptr::null();
    // SAFETY: `app_el` is live and `hit_raw` receives an owned (+1) AXUIElementRef on success.
    let rc = unsafe { AXUIElementCopyElementAtPosition(app_el.as_ptr(), cx as f32, cy as f32, &mut hit_raw) };
    if rc != K_AX_ERROR_SUCCESS {
        return false;
    }
    let Some(hit) = CfRef::from_owned(hit_raw) else {
        return false;
    };
    let Some(timeout) = spinner_call_timeout(deadline) else {
        return false;
    };
    // SAFETY: `hit` is a live AXUIElementRef; bounds its `AXWindow` read below.
    unsafe {
        let _ = AXUIElementSetMessagingTimeout(hit.as_ptr(), timeout);
    }

    // SAFETY: Both `hit` and `spinner` are live CF objects.
    let same_element = unsafe { CFEqual(hit.as_ptr(), spinner) != 0 };
    if same_element {
        return false;
    }
    let same_window = ax_window_id(hit.as_ptr()) == Some(win_id);
    if !same_window {
        return false;
    }

    let mut ancestors: Vec<(Option<String>, bool)> = Vec::with_capacity(MAX_SPINNER_PARENT_HOPS);
    let mut reached_root = false;
    let mut cur = match copy_ax_parent(spinner, deadline) {
        Ok(Some(parent)) => parent,
        // AX error or deadline: the chain is unproven, so the spinner stays visible.
        Ok(None) | Err(_) => return false,
    };
    for _ in 0..MAX_SPINNER_PARENT_HOPS {
        // SAFETY: Both `cur` and `hit` are live CF objects.
        let is_hit = unsafe { CFEqual(cur.as_ptr(), hit.as_ptr()) != 0 };
        let Some(timeout) = spinner_call_timeout(deadline) else {
            return false;
        };
        // SAFETY: `cur` is a live AXUIElementRef; bounds its `AXRole` IPC strictly within `deadline`.
        unsafe {
            let _ = AXUIElementSetMessagingTimeout(cur.as_ptr(), timeout);
        }
        let Some(role) = copy_ax_string(cur.as_ptr(), "AXRole") else {
            return false;
        };
        let stop_early = is_hit || role == "AXWebArea";
        ancestors.push((Some(role), is_hit));
        if stop_early {
            break;
        }
        match copy_ax_parent(cur.as_ptr(), deadline) {
            Ok(Some(parent)) => cur = parent,
            Ok(None) => {
                reached_root = true;
                break;
            }
            Err(_) => break,
        }
    }

    let borrowed: Vec<(Option<&str>, bool)> = ancestors.iter().map(|(r, is_hit)| (r.as_deref(), *is_hit)).collect();
    classify_spinner_occlusion(same_element, same_window, &borrowed, reached_root)
}

/// Per-call AX timeout for the spinner probe: `min(0.1 s, time left)`, `None` once out of time.
fn spinner_call_timeout(deadline: Instant) -> Option<f32> {
    let left = deadline.saturating_duration_since(Instant::now()).as_secs_f32();
    (left > 0.001).then(|| left.min(SPINNER_HIT_TEST_TIMEOUT_SECS))
}

/// Read `AXParent` with a deadline-bounded timeout: `Ok(None)` is a genuine root (`NoValue` or
/// `AttributeUnsupported` for spinner occlusion).
pub(super) fn copy_ax_parent(el: AXUIElementRef, deadline: Instant) -> Result<Option<CfRef>, i32> {
    let timeout = spinner_call_timeout(deadline).ok_or(K_AX_ERROR_CANNOT_COMPLETE)?;
    // SAFETY: `el` is a live AXUIElementRef; bounds the IPC so hung apps cannot stall `observe`.
    unsafe {
        let _ = AXUIElementSetMessagingTimeout(el, timeout);
    }
    let parent = copy_ax_raw(el, "AXParent")?;
    if let Some(p) = parent.as_ref() {
        let t = spinner_call_timeout(deadline).ok_or(K_AX_ERROR_CANNOT_COMPLETE)?;
        // SAFETY: `p` is a live AXUIElementRef; bounds its upcoming `AXRole` read.
        unsafe {
            let _ = AXUIElementSetMessagingTimeout(p.as_ptr(), t);
        }
    }
    Ok(parent)
}

/// Set an explicit per-element AX messaging timeout (used at dispatch time so late walk deadlines never linger).
pub(super) fn set_ax_timeout_secs(el: AXUIElementRef, secs: f32) {
    // SAFETY: `el` is a valid live AXUIElementRef.
    unsafe {
        let _ = AXUIElementSetMessagingTimeout(el, secs);
    }
}

/// Apply an adaptive timeout strictly bounded by remaining time before `deadline`, returning `false` once expired.
#[must_use]
pub(super) fn apply_deadline_timeout(el: AXUIElementRef, deadline: Instant) -> bool {
    let remaining = deadline.saturating_duration_since(Instant::now()).as_secs_f32();
    if remaining <= 0.001 {
        return false;
    }
    let clamped = (remaining * 0.25).clamp(0.001, 0.15).min(remaining);
    // SAFETY: `el` is a valid AXUIElementRef.
    unsafe {
        let _ = AXUIElementSetMessagingTimeout(el, clamped);
    }
    true
}

/// Read the owning PID of an `AXUIElementRef`, surfacing the raw `AXError` code on failure.
pub(super) fn ax_element_pid_checked(el: AXUIElementRef) -> Result<u32, i32> {
    let mut pid: i32 = 0;
    // SAFETY: `el` is a valid AXUIElementRef.
    let rc = unsafe { AXUIElementGetPid(el, &mut pid) };
    if rc != K_AX_ERROR_SUCCESS {
        return Err(rc);
    }
    if pid <= 0 {
        return Err(K_AX_ERROR_NO_VALUE);
    }
    u32::try_from(pid).map_err(|_| K_AX_ERROR_NO_VALUE)
}

/// Read the owning PID of an `AXUIElementRef`.
#[must_use]
pub(super) fn ax_element_pid(el: AXUIElementRef) -> Option<u32> {
    ax_element_pid_checked(el).ok()
}

/// Returns `true` if `el` is macOS's native OS window-sharing pill (`WindowSharingSessionButton`).
/// Pages at most 2 children and bounds every IPC call to `deadline` when provided.
#[must_use]
pub(super) fn is_sharing_indicator(el: AXUIElementRef, deadline: Option<Instant>) -> bool {
    if let Some(dl) = deadline
        && !apply_deadline_timeout(el, dl)
    {
        return false;
    }
    let children = copy_ax_element_array_paged(el, "AXChildren", 2);
    if children.len() != 1 {
        return false;
    }
    if let Some(dl) = deadline
        && !apply_deadline_timeout(children[0].as_ptr(), dl)
    {
        return false;
    }
    let title = copy_ax_string(children[0].as_ptr(), "AXTitle");
    is_sharing_indicator_children(&[title.as_deref()])
}

const TITLEBAR_BAND_MAX_HEIGHT: f64 = 64.0;
const TRAFFIC_LIGHT_MARGIN: f64 = 4.0;
const TRAFFIC_LIGHT_CLEARANCE: f64 = 16.0;

fn read_rect(el: AXUIElementRef) -> Option<Rect> {
    let pos = copy_ax_element(el, "AXPosition").and_then(|v| ax_value_point(v.as_ptr()))?;
    let sz = copy_ax_element(el, "AXSize").and_then(|v| ax_value_size(v.as_ptr()))?;
    if !pos.x.is_finite() || !pos.y.is_finite() || !sz.width.is_finite() || !sz.height.is_finite() {
        return None;
    }
    if sz.width <= 0.0 || sz.height <= 0.0 {
        return None;
    }
    Some(Rect { x: pos.x, y: pos.y, width: sz.width, height: sz.height })
}

fn rect_in_titlebar_band(r: Rect, win_bounds: Rect) -> bool {
    r.width > 0.0
        && r.height > 0.0
        && r.x >= win_bounds.x - 1.0
        && r.x + r.width <= win_bounds.x + win_bounds.width + 1.0
        && r.y >= win_bounds.y - 1.0
        && r.y + r.height <= win_bounds.y + TITLEBAR_BAND_MAX_HEIGHT
}

fn hits_any_rect_with_margin(pt: (f64, f64), rects: &[Rect], margin: f64) -> bool {
    rects.iter().any(|r| {
        pt.0 >= r.x - margin && pt.0 <= r.x + r.width + margin && pt.1 >= r.y - margin && pt.1 <= r.y + r.height + margin
    })
}

#[derive(Debug, PartialEq)]
struct TitlebarActivationPlan {
    direct_title: Option<(f64, f64)>,
    strip_candidates: Vec<(f64, f64)>,
}

/// Pure titlebar activation-point planner used when macOS reports `AXActivationPoint` as unset
/// (`(-1, screenH + 1)` on Chromium, Electron, GTK3, and other cross-platform toolkits).
fn plan_titlebar_activation_points(
    win_bounds: Rect,
    title_el: Option<Rect>,
    traffic_lights: &[Rect],
) -> TitlebarActivationPlan {
    if win_bounds.width < 60.0 || win_bounds.height < 40.0 {
        return TitlebarActivationPlan { direct_title: None, strip_candidates: Vec::new() };
    }
    let valid_lights: Vec<Rect> =
        traffic_lights.iter().copied().filter(|&r| rect_in_titlebar_band(r, win_bounds)).collect();

    let direct_title = title_el.and_then(|tr| {
        if !rect_in_titlebar_band(tr, win_bounds) {
            return None;
        }
        let pt = tr.center();
        (win_bounds.contains(pt.0, pt.1) && !hits_any_rect_with_margin(pt, &valid_lights, TRAFFIC_LIGHT_MARGIN))
            .then_some(pt)
    });

    let mut strip_candidates = Vec::new();
    if !valid_lights.is_empty() {
        let sum_y: f64 = valid_lights.iter().map(|r| r.y + r.height * 0.5).sum();
        let ty = sum_y / (valid_lights.len() as f64);
        let max_light_right = valid_lights.iter().map(|r| r.x + r.width).fold(win_bounds.x, f64::max);
        let left_safe = max_light_right + TRAFFIC_LIGHT_CLEARANCE;
        let right_safe = win_bounds.x + win_bounds.width - TRAFFIC_LIGHT_CLEARANCE;
        if left_safe <= right_safe && win_bounds.contains(left_safe, ty) {
            for px in [win_bounds.x + win_bounds.width * 0.5, left_safe, right_safe] {
                if px >= left_safe
                    && px <= right_safe
                    && win_bounds.contains(px, ty)
                    && !hits_any_rect_with_margin((px, ty), &valid_lights, TRAFFIC_LIGHT_MARGIN)
                    && !strip_candidates.iter().any(|&(ex, _): &(f64, f64)| (ex - px).abs() < 4.0)
                {
                    strip_candidates.push((px, ty));
                }
            }
        }
    }
    TitlebarActivationPlan { direct_title, strip_candidates }
}

fn is_inert_titlebar_hit_role(role: &str) -> bool {
    matches!(role, "AXWindow" | "AXStaticText" | "AXToolbar")
}

/// Resolve a safe, verified titlebar activation point for `make_key` on `(pid, win_el)`:
/// 1. `AXActivationPoint` when finite and inside `win_bounds`.
/// 2. `AXTitleUIElement` center when inside the top titlebar band away from traffic lights.
/// 3. An AX-hit-tested inert chrome point along the verified traffic-light titlebar strip.
///
/// Returns `None` on borderless panels or when no safe inert point can be verified.
#[must_use]
pub(super) fn read_activation_point(pid: u32, win_el: AXUIElementRef, win_bounds: Rect) -> Option<(f64, f64)> {
    if let Some(val) = copy_ax_element(win_el, "AXActivationPoint")
        && let Some(pt) = ax_value_point(val.as_ptr())
        && pt.x.is_finite()
        && pt.y.is_finite()
        && win_bounds.contains(pt.x, pt.y)
    {
        return Some((pt.x, pt.y));
    }

    let title_rect = copy_ax_ui_element(win_el, "AXTitleUIElement").and_then(|el| read_rect(el.as_ptr()));
    let mut lights = Vec::new();
    for attr in ["AXCloseButton", "AXMinimizeButton", "AXZoomButton", "AXFullScreenButton"] {
        if let Some(btn) = copy_ax_ui_element(win_el, attr)
            && let Some(r) = read_rect(btn.as_ptr())
        {
            lights.push(r);
        }
    }
    let plan = plan_titlebar_activation_points(win_bounds, title_rect, &lights);
    if let Some(pt) = plan.direct_title {
        return Some(pt);
    }
    if plan.strip_candidates.is_empty() {
        return None;
    }

    let pid_i32 = i32::try_from(pid).ok()?;
    // SAFETY: Creates an owned AX application handle with a short timeout to verify each strip point.
    let app_el = CfRef::from_owned(unsafe { AXUIElementCreateApplication(pid_i32) })?;
    // SAFETY: `app_el` is a live AXUIElementRef.
    unsafe {
        let _ = AXUIElementSetMessagingTimeout(app_el.as_ptr(), 0.08);
    }
    for pt in plan.strip_candidates {
        let mut hit_raw: AXUIElementRef = ptr::null();
        // SAFETY: `app_el` is live and `hit_raw` receives an owned (+1) AXUIElementRef on success.
        if unsafe { AXUIElementCopyElementAtPosition(app_el.as_ptr(), pt.0 as f32, pt.1 as f32, &mut hit_raw) }
            != K_AX_ERROR_SUCCESS
        {
            continue;
        }
        let Some(hit) = CfRef::from_owned(hit_raw) else {
            continue;
        };
        if copy_ax_string(hit.as_ptr(), "AXRole").as_deref().is_some_and(is_inert_titlebar_hit_role) {
            return Some(pt);
        }
    }
    None
}

pub(super) fn cf_array_to_ax_elements(arr: CFTypeRef) -> Vec<CfRef> {
    if arr.is_null() {
        return Vec::new();
    }
    // SAFETY: Checks CFArray type ID and each item's AXUIElement type ID before retaining.
    unsafe {
        if CFGetTypeID(arr) != CFArrayGetTypeID() {
            return Vec::new();
        }
        let count = CFArrayGetCount(arr);
        let ax_tid = AXUIElementGetTypeID();
        let mut out = Vec::with_capacity(usize::try_from(count.max(0)).unwrap_or(0));
        for i in 0..count {
            let item = CFArrayGetValueAtIndex(arr, i);
            if !item.is_null()
                && CFGetTypeID(item) == ax_tid
                && let Some(retained) = CfRef::retain_borrowed(item)
            {
                out.push(retained);
            }
        }
        out
    }
}

pub(super) fn copy_ax_string(el: AXUIElementRef, attr: &str) -> Option<String> {
    let cf_attr = cf_string(attr)?;
    let mut out: CFTypeRef = ptr::null();
    // SAFETY: `el` and `cf_attr` are valid live CF objects.
    let rc = unsafe { AXUIElementCopyAttributeValue(el, cf_attr.as_ptr(), &mut out) };
    if rc != K_AX_ERROR_SUCCESS {
        return None;
    }
    let val = CfRef::from_owned(out)?;
    cf_string_to_rust(val.as_ptr())
}

/// `AXValue` as text. Number inputs, date parts and sliders report a number; an empty part reports 0 below its minimum.
pub(super) fn copy_ax_value_text(el: AXUIElementRef) -> Option<String> {
    let value = copy_ax_raw(el, "AXValue").ok()??;
    if let Some(text) = cf_string_to_rust(value.as_ptr()) {
        return Some(text);
    }
    let number = cf_number_f64(value.as_ptr())?;
    let unset = number == 0.0 && copy_ax_f64(el, "AXMinValue").is_some_and(|min| min >= 1.0);
    Some(if unset { String::new() } else { number.to_string() })
}

/// Copy an attribute distinguishing "absent" (`Ok(None)`: no value / unsupported) from AX failures
/// such as timeouts or a dead element (`Err(rc)`).
pub(super) fn copy_ax_raw(el: AXUIElementRef, attr: &str) -> Result<Option<CfRef>, i32> {
    let cf_attr = cf_string(attr).ok_or(K_AX_ERROR_NO_VALUE)?;
    let mut out: CFTypeRef = ptr::null();
    // SAFETY: `el` and `cf_attr` are valid live CF objects.
    let rc = unsafe { AXUIElementCopyAttributeValue(el, cf_attr.as_ptr(), &mut out) };
    match rc {
        K_AX_ERROR_SUCCESS => Ok(CfRef::from_owned(out)),
        K_AX_ERROR_NO_VALUE | K_AX_ERROR_ATTRIBUTE_UNSUPPORTED => Ok(None),
        err => Err(err),
    }
}

/// Exact three-state checkbox value decoding: preserves Chromium/AppKit mixed (`2`) instead of collapsing it to `true`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CheckedState {
    Unchecked,
    Checked,
    Mixed,
}

pub(super) fn copy_ax_checked_state(el: AXUIElementRef) -> Option<CheckedState> {
    let cf_attr = cf_string("AXValue")?;
    let mut out: CFTypeRef = ptr::null();
    // SAFETY: `el` and `cf_attr` are valid live CF objects.
    let rc = unsafe { AXUIElementCopyAttributeValue(el, cf_attr.as_ptr(), &mut out) };
    if rc != K_AX_ERROR_SUCCESS {
        return None;
    }
    let val = CfRef::from_owned(out)?;
    if let Some(b) = cf_bool(val.as_ptr()) {
        return Some(if b { CheckedState::Checked } else { CheckedState::Unchecked });
    }
    match cf_number_i64(val.as_ptr()) {
        Some(0) => Some(CheckedState::Unchecked),
        Some(1) => Some(CheckedState::Checked),
        Some(2) => Some(CheckedState::Mixed),
        _ => None,
    }
}

pub(super) fn copy_ax_bool_or_int(el: AXUIElementRef, attr: &str) -> Option<bool> {
    let cf_attr = cf_string(attr)?;
    let mut out: CFTypeRef = ptr::null();
    // SAFETY: `el` and `cf_attr` are valid live CF objects.
    let rc = unsafe { AXUIElementCopyAttributeValue(el, cf_attr.as_ptr(), &mut out) };
    if rc != K_AX_ERROR_SUCCESS {
        return None;
    }
    let val = CfRef::from_owned(out)?;
    cf_bool(val.as_ptr()).or_else(|| cf_number_i64(val.as_ptr()).map(|n| n != 0))
}

pub(super) fn copy_ax_i64(el: AXUIElementRef, attr: &str) -> Option<i64> {
    let cf_attr = cf_string(attr)?;
    let mut out: CFTypeRef = ptr::null();
    // SAFETY: `el` and `cf_attr` are valid live CF objects.
    let rc = unsafe { AXUIElementCopyAttributeValue(el, cf_attr.as_ptr(), &mut out) };
    if rc != K_AX_ERROR_SUCCESS {
        return None;
    }
    let val = CfRef::from_owned(out)?;
    cf_number_i64(val.as_ptr())
}

pub(super) fn copy_ax_f64(el: AXUIElementRef, attr: &str) -> Option<f64> {
    let cf_attr = cf_string(attr)?;
    let mut out: CFTypeRef = ptr::null();
    // SAFETY: `el` and `cf_attr` are valid live CF objects.
    let rc = unsafe { AXUIElementCopyAttributeValue(el, cf_attr.as_ptr(), &mut out) };
    if rc != K_AX_ERROR_SUCCESS {
        return None;
    }
    let val = CfRef::from_owned(out)?;
    cf_number_f64(val.as_ptr()).or_else(|| cf_number_i64(val.as_ptr()).map(|n| n as f64))
}

pub(super) fn copy_ax_element(el: AXUIElementRef, attr: &str) -> Option<CfRef> {
    let cf_attr = cf_string(attr)?;
    let mut out: CFTypeRef = ptr::null();
    // SAFETY: `el` and `cf_attr` are valid live CF objects.
    let rc = unsafe { AXUIElementCopyAttributeValue(el, cf_attr.as_ptr(), &mut out) };
    if rc != K_AX_ERROR_SUCCESS {
        return None;
    }
    CfRef::from_owned(out)
}

/// Copy an attribute strictly verified to be a CoreFoundation `AXUIElementRef` (`AXUIElementGetTypeID()`).
pub(super) fn copy_ax_ui_element(el: AXUIElementRef, attr: &str) -> Option<CfRef> {
    let val = copy_ax_element(el, attr)?;
    // SAFETY: `val` is a valid live CF object.
    unsafe { (CFGetTypeID(val.as_ptr()) == AXUIElementGetTypeID()).then_some(val) }
}

/// Checked typed `AXUIElementRef` read distinguishing absence (`Ok(None)`) from IPC errors or wrong CF types (`Err`).
pub(super) fn copy_ax_ui_element_checked(
    el: AXUIElementRef,
    attr: &str,
    deadline: Instant,
) -> Result<Option<CfRef>, i32> {
    if !apply_deadline_timeout(el, deadline) {
        return Err(K_AX_ERROR_CANNOT_COMPLETE);
    }
    match copy_ax_raw(el, attr)? {
        None => Ok(None),
        Some(val) => {
            // SAFETY: `val` is a valid live CF object.
            if unsafe { CFGetTypeID(val.as_ptr()) == AXUIElementGetTypeID() } {
                Ok(Some(val))
            } else {
                Err(K_AX_ERROR_CANNOT_COMPLETE)
            }
        }
    }
}

/// Page up to `max_items` `AXUIElementRef` items starting at `start`, returning `(elements, raw_count)`.
pub(super) fn copy_ax_element_array_paged_from(
    el: AXUIElementRef,
    attr: &str,
    start: usize,
    max_items: usize,
) -> Option<(Vec<CfRef>, usize)> {
    if max_items == 0 {
        return Some((Vec::new(), 0));
    }
    let cf_attr = cf_string(attr)?;
    let offset = isize::try_from(start).ok()?;
    let limit = isize::try_from(max_items).ok()?;
    let mut out: CFTypeRef = ptr::null();
    // SAFETY: `el` and `cf_attr` are valid live CF objects; `out` receives an owned CFArrayRef.
    let rc = unsafe { AXUIElementCopyAttributeValues(el, cf_attr.as_ptr(), offset, limit, &mut out) };
    if rc != K_AX_ERROR_SUCCESS {
        return None;
    }
    let arr = CfRef::from_owned(out)?;
    // SAFETY: `arr` is an owned CFArrayRef returned by `AXUIElementCopyAttributeValues`.
    let raw_count = usize::try_from(unsafe { CFArrayGetCount(arr.as_ptr()) }).unwrap_or(0);
    Some((cf_array_to_ax_elements(arr.as_ptr()), raw_count))
}

/// Page up to `max_items` `AXUIElementRef` items from an AX array attribute without bulk-copying.
pub(super) fn copy_ax_element_array_paged(el: AXUIElementRef, attr: &str, max_items: usize) -> Vec<CfRef> {
    copy_ax_element_array_paged_from(el, attr, 0, max_items).map_or_else(Vec::new, |(elems, _)| elems)
}

pub(super) fn read_element_bounds(el: AXUIElementRef) -> Option<Rect> {
    let pos_ref = copy_ax_element(el, "AXPosition")?;
    let sz_ref = copy_ax_element(el, "AXSize")?;
    let p = ax_value_point(pos_ref.as_ptr())?;
    let s = ax_value_size(sz_ref.as_ptr())?;
    Some(Rect { x: p.x, y: p.y, width: s.width, height: s.height })
}

pub(super) fn is_attr_settable(el: AXUIElementRef, attr: &str) -> bool {
    let Some(cf_attr) = cf_string(attr) else {
        return false;
    };
    let mut settable: u8 = 0;
    // SAFETY: `el` and `cf_attr` are live CF objects; `settable` is writable stack u8.
    let rc = unsafe { AXUIElementIsAttributeSettable(el, cf_attr.as_ptr(), &mut settable) };
    rc == K_AX_ERROR_SUCCESS && settable != 0
}

pub(super) fn batch_ref(batch: &CfRef, idx: isize) -> Option<CFTypeRef> {
    // SAFETY: `batch` is a CFArray returned by AXUIElementCopyMultipleAttributeValues.
    unsafe {
        if CFGetTypeID(batch.as_ptr()) != CFArrayGetTypeID() {
            return None;
        }
        if idx < 0 || idx >= CFArrayGetCount(batch.as_ptr()) {
            return None;
        }
        let val = CFArrayGetValueAtIndex(batch.as_ptr(), idx);
        if ax_is_error_sentinel(val) { None } else { Some(val) }
    }
}

/// Distinguish benignly absent batch attributes (`kCFNull` / `kAXErrorNoValue` / `kAXErrorAttributeUnsupported`)
/// from AX IPC failures or malformed values (`Err`) so security classification fails closed.
fn batch_ref_checked(batch: &CfRef, idx: isize, allow_appkit_label_absence: bool) -> Result<Option<CFTypeRef>, i32> {
    // SAFETY: `batch` is a CFArray returned by AXUIElementCopyMultipleAttributeValues.
    unsafe {
        if CFGetTypeID(batch.as_ptr()) != CFArrayGetTypeID() || idx < 0 || idx >= CFArrayGetCount(batch.as_ptr()) {
            return Err(-1);
        }
        let val = CFArrayGetValueAtIndex(batch.as_ptr(), idx);
        if cf_is_null(val) {
            return Ok(None);
        }
        if let Some(code) = ax_error_code(val) {
            return if is_benign_batch_absence(code, allow_appkit_label_absence) { Ok(None) } else { Err(code) };
        }
        Ok(Some(val))
    }
}

#[must_use]
fn is_benign_batch_absence(code: i32, allow_appkit_label_absence: bool) -> bool {
    if code == K_AX_ERROR_NO_VALUE || code == K_AX_ERROR_ATTRIBUTE_UNSUPPORTED {
        return true;
    }
    // AppKit `NSTextView` (TextEdit, Notes, etc.) routinely returns `kAXErrorFailure (-25200)` or
    // `kAXErrorNotImplemented (-25208)` for optional label attributes like `AXDescription`, and
    // macOS 27 AppKit `AXToolbar` `AXButton`s return `-25200` for `AXSubrole`, even while `AXRole`
    // succeeds cleanly in the same IPC batch. Keep `AXRole` and text/value/unclassified `AXSubrole`
    // strict, and always fail closed on IPC/element errors (`CannotComplete`, `InvalidUIElement`, etc.).
    allow_appkit_label_absence && matches!(code, K_AX_ERROR_FAILURE | K_AX_ERROR_NOT_IMPLEMENTED)
}

/// Non-text action/chrome roles that cannot be macOS secure text inputs (`AXSecureTextField`),
/// where AppKit (e.g. macOS 27 `AXToolbar` `AXButton`s) can return `kAXErrorFailure (-25200)` or
/// `kAXErrorNotImplemented (-25208)` for `AXSubrole` even while `AXRole` succeeds cleanly.
#[must_use]
pub(super) fn allows_appkit_subrole_absence(role: &str) -> bool {
    matches!(
        role,
        "AXButton"
            | "AXCheckBox"
            | "AXRadioButton"
            | "AXDisclosureTriangle"
            | "AXToolbar"
            | "AXMenuButton"
            | "AXLink"
            | "AXTab"
    )
}

pub(super) fn batch_string_checked(batch: &CfRef, idx: isize) -> Result<Option<String>, i32> {
    batch_ref_checked(batch, idx, false)?.map(|val| cf_string_to_rust(val).ok_or(-1)).transpose()
}

/// Read `AXSubrole` with role-aware AppKit absence tolerance: text/value-bearing, web, container,
/// and unclassified roles stay strictly fail-closed on every error code, while verified non-text
/// action/chrome roles tolerate AppKit `kAXErrorFailure`/`kAXErrorNotImplemented` (still failing
/// closed on IPC/element errors like `CannotComplete`/`InvalidUIElement` and non-string values).
pub(super) fn batch_subrole_checked(
    batch: &CfRef,
    idx: isize,
    verified_role: Option<&str>,
) -> Result<Option<String>, i32> {
    let allow_appkit = verified_role.is_some_and(allows_appkit_subrole_absence);
    batch_ref_checked(batch, idx, allow_appkit)?.map(|val| cf_string_to_rust(val).ok_or(-1)).transpose()
}

pub(super) fn batch_optional_label_checked(batch: &CfRef, idx: isize) -> Result<Option<String>, i32> {
    batch_ref_checked(batch, idx, true)?.map(|val| cf_string_to_rust(val).ok_or(-1)).transpose()
}

pub(super) fn batch_bool(batch: &CfRef, idx: isize) -> Option<bool> {
    batch_ref(batch, idx).and_then(cf_bool)
}

pub(super) fn batch_i64(batch: &CfRef, idx: isize) -> Option<i64> {
    batch_ref(batch, idx).and_then(cf_number_i64)
}

/// Distinguish absent numeric batch attributes from IPC failures or malformed non-number values.
pub(super) fn batch_i64_checked(batch: &CfRef, idx: isize) -> Result<Option<i64>, i32> {
    batch_ref_checked(batch, idx, false)?.map(|val| cf_number_i64(val).ok_or(-1)).transpose()
}

pub(super) fn extract_batch_children(el: AXUIElementRef, batch: &CfRef, role: &str) -> (Vec<CfRef>, bool) {
    // Only query virtualized visibility arrays (`AXVisibleRows` / `AXVisibleChildren`) on roles
    // that actually virtualize children; regular buttons/groups/windows read `AXChildren` directly
    // from the already-fetched batch without forcing target-app visibility rect computation.
    if matches!(role, "AXOutline" | "AXTable") {
        let rows = copy_ax_element_array_paged(el, "AXVisibleRows", 512);
        if !rows.is_empty() {
            return (rows, true);
        }
        let visible = copy_ax_element_array_paged(el, "AXVisibleChildren", 512);
        if !visible.is_empty() {
            return (visible, true);
        }
    } else if matches!(role, "AXScrollArea" | "AXList" | "AXGrid" | "AXCollectionView") {
        let visible = copy_ax_element_array_paged(el, "AXVisibleChildren", 512);
        if !visible.is_empty() {
            return (visible, true);
        }
    }
    batch_children(batch)
}

pub(super) fn batch_children(batch: &CfRef) -> (Vec<CfRef>, bool) {
    match batch_ref_checked(batch, 7, false) {
        Ok(Some(array)) => {
            let items = cf_array_to_ax_elements(array);
            // SAFETY: The non-null borrowed value is live while the batch is held. Check the type before using it.
            let valid = unsafe {
                CFGetTypeID(array) == CFArrayGetTypeID() && CFArrayGetCount(array) as usize == items.len()
            };
            (items, valid)
        }
        Ok(None) => (Vec::new(), true),
        Err(_) => (Vec::new(), false),
    }
}

pub(super) fn should_read_secondary_actions(role: &str, subrole: Option<&str>, in_web_area: bool) -> bool {
    match role {
        "AXButton" => matches!(subrole, Some("AXMenuButton" | "AXFullScreenButton" | "AXZoomButton")),
        "AXPopUpButton"
        | "AXMenuButton"
        | "AXComboBox"
        | "AXStepper"
        | "AXIncrementor"
        | "AXSlider"
        | "AXDisclosureTriangle" => true,
        // Chromium/Electron attach generic `AXShowMenu`/`AXScrollToVisible` to every web row and
        // cell; skip per-cell IPC inside web areas so empty structural rows/cells collapse cleanly.
        "AXRow" | "AXCell" => !in_web_area,
        _ => false,
    }
}

pub(super) fn read_secondary_actions(el: AXUIElementRef, role: &str) -> Vec<String> {
    let mut names: CFTypeRef = ptr::null();
    // SAFETY: `el` is a valid AXUIElementRef; `names` receives an owned CFArrayRef on success.
    let rc = unsafe { AXUIElementCopyActionNames(el, &mut names) };
    if rc != K_AX_ERROR_SUCCESS {
        return Vec::new();
    }
    let Some(arr) = CfRef::from_owned(names) else {
        return Vec::new();
    };
    let keep_show_menu = matches!(role, "AXPopUpButton" | "AXMenuButton" | "AXComboBox");
    // SAFETY: `arr` is an owned CFArrayRef of CFString action names.
    unsafe {
        let count = CFArrayGetCount(arr.as_ptr());
        let mut out = Vec::new();
        for i in 0..count {
            if let Some(name) = cf_string_to_rust(CFArrayGetValueAtIndex(arr.as_ptr(), i))
                && !matches!(
                    name.as_str(),
                    "AXPress" | "AXConfirm" | "AXScrollToVisible" | "AXShowDefaultUI" | "AXShowAlternateUI"
                )
                && (keep_show_menu || name != "AXShowMenu")
            {
                out.push(name);
            }
        }
        out
    }
}

pub(super) fn choose_label(
    title: Option<&str>,
    desc: Option<&str>,
    help: Option<&str>,
    placeholder: Option<&str>,
    subrole: Option<&str>,
) -> String {
    for candidate in [title, desc, help, placeholder].into_iter().flatten() {
        if !candidate.trim().is_empty() {
            return plain_label(candidate, MAX_LABEL_CHARS);
        }
    }
    match subrole {
        Some("AXCloseButton") => "Close",
        Some("AXMinimizeButton") => "Minimize",
        Some("AXZoomButton") => "Zoom",
        Some("AXFullScreenButton") => "Full Screen",
        _ => "",
    }.to_owned()
}

#[cfg(test)]
mod tests {
    use super::{is_inert_titlebar_hit_role, plan_titlebar_activation_points};
    use crate::protocol::Rect;

    #[test]
    fn unnamed_chrome_buttons_have_distinct_actions() {
        let label = |role| super::choose_label(None, None, None, None, Some(role));
        assert_eq!(label("AXCloseButton"), "Close");
        assert_eq!(label("AXMinimizeButton"), "Minimize");
        assert_eq!(label("AXZoomButton"), "Zoom");
        assert_eq!(label("AXFullScreenButton"), "Full Screen");
        assert_eq!(label("AXMenuButton"), "");
        assert_eq!(super::choose_label(Some("Leave"), None, None, None, Some("AXCloseButton")), "Leave");
    }

    #[test]
    fn titlebar_activation_prefers_title_element_and_avoids_traffic_lights() {
        let win = Rect { x: 100.0, y: 40.0, width: 1150.0, height: 800.0 };
        let close = Rect { x: 112.0, y: 52.0, width: 16.0, height: 16.0 };
        let title = Rect { x: 450.0, y: 48.0, width: 250.0, height: 22.0 };
        let plan = plan_titlebar_activation_points(win, Some(title), &[close]);
        assert_eq!(plan.direct_title, Some((575.0, 59.0)));
        assert!(!plan.strip_candidates.is_empty());
        assert!(plan.strip_candidates.iter().all(|&(x, _)| x >= close.x + close.width + 16.0));
    }

    #[test]
    fn titlebar_activation_generates_verified_strip_for_chrome_and_skips_borderless_panels() {
        let chrome = Rect { x: 262.0, y: 39.0, width: 1200.0, height: 1086.0 };
        let close = Rect { x: 274.0, y: 51.5, width: 16.0, height: 16.0 };
        let plan = plan_titlebar_activation_points(chrome, None, &[close]);
        assert_eq!(plan.direct_title, None);
        assert_eq!(plan.strip_candidates.len(), 3);
        assert!((plan.strip_candidates[0].1 - 59.5).abs() < 1e-6);
        assert!(plan.strip_candidates.iter().all(|&(x, _)| (306.0..=1446.0).contains(&x)));

        // Borderless floating panel (no title element, no traffic lights): never guess!
        let panel = Rect { x: 16.0, y: 100.0, width: 300.0, height: 200.0 };
        let empty = plan_titlebar_activation_points(panel, None, &[]);
        assert_eq!(empty.direct_title, None);
        assert!(empty.strip_candidates.is_empty());

        for role in ["AXWindow", "AXStaticText", "AXToolbar"] {
            assert!(is_inert_titlebar_hit_role(role), "{role}");
        }
        for role in ["AXButton", "AXRadioButton", "AXWebArea"] {
            assert!(!is_inert_titlebar_hit_role(role), "{role}");
        }
    }

    #[test]
    fn plain_ax_button_skips_secondary_actions_while_menu_and_zoom_buttons_keep_them() {
        use super::should_read_secondary_actions;
        assert!(!should_read_secondary_actions("AXButton", None, false));
        assert!(!should_read_secondary_actions("AXButton", Some("AXCloseButton"), false));
        assert!(should_read_secondary_actions("AXButton", Some("AXMenuButton"), false));
        assert!(should_read_secondary_actions("AXButton", Some("AXFullScreenButton"), false));
        assert!(should_read_secondary_actions("AXButton", Some("AXZoomButton"), false));
        assert!(should_read_secondary_actions("AXPopUpButton", None, false));
        assert!(should_read_secondary_actions("AXDisclosureTriangle", None, false));
        assert!(!should_read_secondary_actions("AXStaticText", None, false));
        assert!(should_read_secondary_actions("AXRow", None, false));
        assert!(!should_read_secondary_actions("AXRow", None, true));
        assert!(!should_read_secondary_actions("AXCell", None, true));
    }
}
