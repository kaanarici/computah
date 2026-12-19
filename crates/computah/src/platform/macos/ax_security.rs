//! Live macOS Accessibility security verification & menu-shortcut decoding:
//! fail-closed element/ancestor checks, pointer hit-tests, Apple menu-bar filtering, and
//! Carbon virtual-key/glyph shortcut resolution.

#![allow(unsafe_code, reason = "isolated macOS Accessibility security hit-test and CFTypeID FFI")]

use std::collections::{HashMap, VecDeque};
use std::ptr;
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use crate::platform::planner::{WindowOverlayRecord, is_same_pid_foreground_target};
use crate::policy::{
    blocked_menu_item_reason_in_mode, is_apple_menu_label, is_menu_role, is_password_node, is_sensitive_field_label,
    is_text_input_role, normalize_key_chord,
};
use crate::protocol::{DeliveryMode, Rect};
use crate::receipt::{ActionEffect, RefusalCode};

use super::ax::{attached_sheet_window_ids, copy_ax_bool_or_int, element_window_id, find_ax_window};
use super::ax_filters::{
    apply_deadline_timeout, ax_element_pid_checked, batch_bool, batch_i64, batch_i64_checked,
    batch_optional_label_checked, batch_string_checked, batch_subrole_checked, copy_ax_element_array_paged,
    copy_ax_raw, copy_ax_string, copy_ax_ui_element, is_attr_settable, read_element_bounds,
};
use super::capture::{find_nonnegative_layer_window_by_id, find_window_by_id, query_above_window_records};
use super::cf_helpers::{
    ax_window_id, cf_array_from_refs, cf_string, cf_string_to_rust, frontmost_application_pid, query_session_security,
};
use super::fence::check_fence;
use super::ffi::{
    AXUIElementCopyAttributeValue, AXUIElementCopyElementAtPosition, AXUIElementCopyMultipleAttributeValues,
    AXUIElementCreateApplication, AXUIElementGetTypeID, AXUIElementRef, AXUIElementSetAttributeValue,
    AXUIElementSetMessagingTimeout, CFArrayGetCount, CFArrayGetTypeID, CFArrayGetValueAtIndex, CFEqual, CFGetTypeID,
    CFHash, CFTypeRef, CfRef, K_AX_ERROR_ATTRIBUTE_UNSUPPORTED, K_AX_ERROR_CANNOT_COMPLETE,
    K_AX_ERROR_INVALID_UI_ELEMENT, K_AX_ERROR_NOT_IMPLEMENTED, K_AX_ERROR_NO_VALUE, K_AX_ERROR_SUCCESS,
    kCFBooleanFalse,
};

const HIT_PARENT_TIMEOUT_SECS: f32 = 0.35;
const MAX_HIT_PARENT_HOPS: usize = 24;
const MAX_REBIND_PARENT_HOPS: usize = 12;
const MAX_REBIND_WINDOW_NODES: usize = 1200;
const MAX_FALLBACK_SCAN_NODES: usize = 256;

fn build_static_attr_array(names: &[&str]) -> Option<CfRef> {
    let mut owned = Vec::with_capacity(names.len());
    for name in names {
        owned.push(cf_string(name)?);
    }
    let ptrs: Vec<CFTypeRef> = owned.iter().map(CfRef::as_ptr).collect();
    cf_array_from_refs(&ptrs)
}

fn live_element_attr_array() -> Option<&'static CfRef> {
    static ATTRS: OnceLock<Option<CfRef>> = OnceLock::new();
    ATTRS
        .get_or_init(|| {
            build_static_attr_array(&["AXRole", "AXSubrole", "AXTitle", "AXDescription", "AXHelp", "AXPlaceholderValue"])
        })
        .as_ref()
}

fn ancestor_role_attr_array() -> Option<&'static CfRef> {
    static ATTRS: OnceLock<Option<CfRef>> = OnceLock::new();
    ATTRS.get_or_init(|| build_static_attr_array(&["AXRole", "AXSubrole"])).as_ref()
}

fn menu_shortcut_attr_array() -> Option<&'static CfRef> {
    static ATTRS: OnceLock<Option<CfRef>> = OnceLock::new();
    ATTRS
        .get_or_init(|| {
            build_static_attr_array(&[
                "AXMenuItemCmdChar",
                "AXMenuItemCmdModifiers",
                "AXMenuItemCmdVirtualKey",
                "AXMenuItemCmdGlyph",
            ])
        })
        .as_ref()
}

fn menu_labels_attr_array() -> Option<&'static CfRef> {
    static ATTRS: OnceLock<Option<CfRef>> = OnceLock::new();
    ATTRS
        .get_or_init(|| build_static_attr_array(&["AXTitle", "AXDescription", "AXHelp", "AXPlaceholderValue"]))
        .as_ref()
}

fn copy_batch(el: AXUIElementRef, attrs: &CfRef) -> Result<CfRef, i32> {
    let mut out: CFTypeRef = ptr::null();
    // SAFETY: `el` and `attrs` are live CF objects; `out` receives an owned CFArrayRef on success.
    let rc = unsafe { AXUIElementCopyMultipleAttributeValues(el, attrs.as_ptr(), 0, &mut out) };
    if rc != K_AX_ERROR_SUCCESS {
        return Err(rc);
    }
    CfRef::from_owned(out).ok_or(K_AX_ERROR_CANNOT_COMPLETE)
}

fn call_timeout(deadline: Instant) -> Option<f32> {
    let left = deadline.saturating_duration_since(Instant::now()).as_secs_f32();
    (left > 0.001).then(|| left.min(HIT_PARENT_TIMEOUT_SECS))
}

/// Shared predicate identifying Apple menu items or blank/unlabeled `AXMenuBarItem` entries.
#[must_use]
pub(super) fn is_blocked_menubar_labels(title: Option<&str>, desc: Option<&str>) -> bool {
    title.is_some_and(is_apple_menu_label)
        || desc.is_some_and(is_apple_menu_label)
        || (title.is_none_or(|t| t.trim().is_empty()) && desc.is_none_or(|d| d.trim().is_empty()))
}

/// Checked classifier for `AXMenuBarItem` bounded by `deadline`: returns `(title, skip)` where
/// `skip == true` if the item is the Apple menu OR its title/description cannot be safely established.
#[must_use]
pub(super) fn classify_menubar_item(el: AXUIElementRef, deadline: Instant) -> (Option<String>, bool) {
    let read_checked = |attr: &str| {
        if !apply_deadline_timeout(el, deadline) {
            return Err(K_AX_ERROR_CANNOT_COMPLETE);
        }
        match copy_ax_raw(el, attr) {
            Ok(None) => Ok(None),
            Ok(Some(v)) => cf_string_to_rust(v.as_ptr()).map(Some).ok_or(-1),
            Err(rc) => Err(rc),
        }
    };
    let Ok(title) = read_checked("AXTitle") else {
        return (None, true);
    };
    let Ok(desc) = read_checked("AXDescription") else {
        return (title, true);
    };
    let skip = is_blocked_menubar_labels(title.as_deref(), desc.as_deref());
    (title, skip)
}

/// Strict typed `AXParent` read for security ancestor walks: treats `AttributeUnsupported` as an
/// error (fail-closed) and verifies the returned CF object is an `AXUIElementRef`.
fn copy_ax_parent_strict(el: AXUIElementRef, deadline: Instant) -> Result<Option<CfRef>, i32> {
    let timeout = call_timeout(deadline).ok_or(K_AX_ERROR_CANNOT_COMPLETE)?;
    // SAFETY: `el` is a live AXUIElementRef.
    unsafe {
        let _ = AXUIElementSetMessagingTimeout(el, timeout);
    }
    let cf_attr = cf_string("AXParent").ok_or(K_AX_ERROR_NO_VALUE)?;
    let mut out: CFTypeRef = ptr::null();
    // SAFETY: `el` and `cf_attr` are valid live CF objects.
    let rc = unsafe { AXUIElementCopyAttributeValue(el, cf_attr.as_ptr(), &mut out) };
    match rc {
        K_AX_ERROR_NO_VALUE => Ok(None),
        K_AX_ERROR_SUCCESS => {
            let val = CfRef::from_owned(out).ok_or(K_AX_ERROR_CANNOT_COMPLETE)?;
            // SAFETY: Verifies CFTypeID is AXUIElementRef before returning.
            if unsafe { CFGetTypeID(val.as_ptr()) != AXUIElementGetTypeID() } {
                return Err(K_AX_ERROR_CANNOT_COMPLETE);
            }
            let t = call_timeout(deadline).ok_or(K_AX_ERROR_CANNOT_COMPLETE)?;
            // SAFETY: `val` is a live AXUIElementRef.
            unsafe {
                let _ = AXUIElementSetMessagingTimeout(val.as_ptr(), t);
            }
            Ok(Some(val))
        }
        err => Err(err),
    }
}

fn timed_point_hit(scope: &CfRef, pt: (f64, f64), deadline: Instant) -> Result<Option<CfRef>, i32> {
    let timeout = call_timeout(deadline).ok_or(K_AX_ERROR_CANNOT_COMPLETE)?;
    let mut raw = ptr::null();
    // SAFETY: scope is a live AX object; on success raw receives one owned reference.
    unsafe {
        let _ = AXUIElementSetMessagingTimeout(scope.as_ptr(), timeout);
        match AXUIElementCopyElementAtPosition(scope.as_ptr(), pt.0 as f32, pt.1 as f32, &mut raw) {
            K_AX_ERROR_SUCCESS => CfRef::from_owned(raw).map(Some).ok_or(K_AX_ERROR_CANNOT_COMPLETE),
            K_AX_ERROR_NO_VALUE => Ok(None),
            err => Err(err),
        }
    }
}

const POINT_PROBE_BUDGET: Duration = Duration::from_millis(600);
const POINT_RECOVERY_BUDGET: Duration = Duration::from_millis(1_200);
const LIVE_ELEMENT_RETRY_SETTLE: Duration = Duration::from_millis(25);

enum PointProbe {
    Verified,
    NoHit,
}

enum PointProbeError {
    Ax(&'static str, i32),
    Refusal(ActionEffect),
}

impl From<ActionEffect> for PointProbeError {
    fn from(effect: ActionEffect) -> Self {
        Self::Refusal(effect)
    }
}

impl PointProbeError {
    fn into_effect(self) -> ActionEffect {
        match self {
            // Destroyed/invalid AXUIElementRef (-25202 / kAXErrorInvalidUIElement): fail closed
            // cleanly as `StaleElement` so callers re-observe.
            Self::Ax(stage, K_AX_ERROR_INVALID_UI_ELEMENT) => ActionEffect::refused(
                RefusalCode::StaleElement,
                format!(
                    "target element became invalid during live accessibility {stage} (kAXErrorInvalidUIElement / AXError {K_AX_ERROR_INVALID_UI_ELEMENT}); refusing fail-closed"
                ),
            ),
            // Never misreport transient AX timeouts or stale element handles as `PasswordField`
            // or `BlockedKeyChord`; still fail closed with `StaleElement`.
            Self::Ax(stage, code) => ActionEffect::refused(
                RefusalCode::StaleElement,
                format!("live accessibility {stage} failed (AXError {code}); refusing fail-closed"),
            ),
            Self::Refusal(effect) => effect,
        }
    }
}

fn should_retry_point_probe(err: &PointProbeError) -> bool {
    match err {
        PointProbeError::Ax(_, K_AX_ERROR_CANNOT_COMPLETE) => true,
        // If `AXUIElementCopyElementAtPosition` succeeded (`stage != "hit-test"`) and the dynamic
        // DOM/Electron/GTK node was replaced mid-probe (`-25202`), redo the entire probe once from
        // scratch under the single recovery budget. An invalid `app_el` at `"hit-test"` still
        // fails closed immediately without retry.
        PointProbeError::Ax(stage, K_AX_ERROR_INVALID_UI_ELEMENT) => *stage != "hit-test",
        _ => false,
    }
}

fn verify_point_with_recovery(
    mut probe: impl FnMut(Instant) -> Result<PointProbe, PointProbeError>,
    before_retry: impl FnOnce() -> Result<(), ActionEffect>,
) -> Result<(), ActionEffect> {
    let start = Instant::now();
    match probe(start + POINT_PROBE_BUDGET) {
        Err(ref err) if should_retry_point_probe(err) && Instant::now() < start + POINT_RECOVERY_BUDGET => {
            // A busy or dynamically re-rendering app can interrupt a read before any input is sent.
            // Redo the entire probe under one hard budget so a refreshed hit is never combined with
            // old ancestors.
            before_retry()?;
            match probe(start + POINT_RECOVERY_BUDGET) {
                Ok(PointProbe::Verified) => Ok(()),
                Ok(PointProbe::NoHit) => Err(ActionEffect::refused(
                    RefusalCode::StaleElement,
                    "the pointer target no longer exposes an Accessibility hit after the retry",
                )),
                Err(err) => Err(err.into_effect()),
            }
        }
        result => result.map(|_| ()).map_err(PointProbeError::into_effect),
    }
}

/// Strict checked `AXChildren` read for exhaustive fallback security scans:
/// - `NoValue` / `AttributeUnsupported` / `NotImplemented` => leaf node (`Ok(Vec::new())`)
/// - Any transport/invalid-element error (`-25204`, `-25202`, etc.) => `Err(code)` (fail-closed)
fn copy_ax_children_strict(el: AXUIElementRef, deadline: Instant) -> Result<Vec<CfRef>, i32> {
    let timeout = call_timeout(deadline).ok_or(K_AX_ERROR_CANNOT_COMPLETE)?;
    // SAFETY: `el` is a live AXUIElementRef.
    unsafe {
        let _ = AXUIElementSetMessagingTimeout(el, timeout);
    }
    let cf_attr = cf_string("AXChildren").ok_or(K_AX_ERROR_CANNOT_COMPLETE)?;
    let mut out: CFTypeRef = ptr::null();
    // SAFETY: `el` and `cf_attr` are valid live CF objects.
    let rc = unsafe { AXUIElementCopyAttributeValue(el, cf_attr.as_ptr(), &mut out) };
    match rc {
        K_AX_ERROR_NO_VALUE | K_AX_ERROR_ATTRIBUTE_UNSUPPORTED | K_AX_ERROR_NOT_IMPLEMENTED => Ok(Vec::new()),
        K_AX_ERROR_SUCCESS => {
            let arr = CfRef::from_owned(out).ok_or(K_AX_ERROR_CANNOT_COMPLETE)?;
            // SAFETY: `arr` is an owned CF object; verify CFArray type and retain child AXUIElementRefs.
            unsafe {
                if CFGetTypeID(arr.as_ptr()) != CFArrayGetTypeID() {
                    return Err(K_AX_ERROR_CANNOT_COMPLETE);
                }
                let count = CFArrayGetCount(arr.as_ptr());
                let mut children = Vec::with_capacity(usize::try_from(count).unwrap_or(0));
                for i in 0..count {
                    let raw = CFArrayGetValueAtIndex(arr.as_ptr(), i);
                    if raw.is_null() || CFGetTypeID(raw) != AXUIElementGetTypeID() {
                        continue;
                    }
                    if let Some(child) = CfRef::retain_borrowed(raw) {
                        children.push(child);
                    }
                }
                Ok(children)
            }
        }
        err => Err(err),
    }
}

fn mark_cf_visited(visited: &mut HashMap<usize, Vec<CfRef>>, el: &CfRef) -> bool {
    // SAFETY: `el` is a live AXUIElementRef supporting `CFHash` and `CFEqual`.
    let hash = unsafe { CFHash(el.as_ptr()) };
    let bucket = visited.entry(hash).or_default();
    for existing in bucket.iter() {
        // SAFETY: Both `existing` and `el` are live CF objects.
        if unsafe { CFEqual(existing.as_ptr(), el.as_ptr()) != 0 } {
            return false;
        }
    }
    bucket.push(el.clone());
    true
}

/// Fail-closed fallback when `AXUIElementCopyElementAtPosition` persistently returns
/// `kAXErrorCannotComplete (-25204)` on a custom-drawn canvas, scrollbar track, or GTK3 region
/// inside an otherwise live, responsive AX window.
///
/// Security proof (never relaxes password/secure-field or foreign-window guarantees):
/// 1. Lease fence must be live and OS `screen_locked` / `secure_input_active` must both be false.
/// 2. `expected_window_id` must exist in `CGWindowList` owned by `pid` and contain `pt`.
/// 3. No same-PID window/sheet stacked above `expected_window_id` may cover `pt` (foreign windows
///    are independently blocked by `ensure_foreground_mouse_target` in foreground mode and by
///    kernel-pinned `CGEventPostToPid` in background mode).
/// 4. The live `AXWindow` for `(pid, expected_window_id)` must pass PID, window-ID, and live
///    security checks, and its ENTIRE AX subtree must be exhaustively scanned (<= 256 nodes,
///    <= 250 ms, 0 AX errors). Any password/sensitive/blocked node whose bounds contain `pt` OR
///    whose bounds are unreadable refuses immediately; any truncation or AX error fails closed.
fn verify_point_via_exhaustive_window_scan(
    pid: u32,
    expected_window_id: u64,
    pt: (f64, f64),
    mode: DeliveryMode,
    original_err: ActionEffect,
) -> Result<(), ActionEffect> {
    check_fence()?;
    let (screen_locked, secure_input) = query_session_security();
    if screen_locked {
        return Err(ActionEffect::refused(
            RefusalCode::ScreenLocked,
            "screen is locked; pointer target refused fail-closed",
        ));
    }
    if secure_input {
        return Err(ActionEffect::refused(
            RefusalCode::SecureInput,
            "OS Secure Event Input is active; pointer target refused fail-closed",
        ));
    }
    let Ok(Some(cg_win)) = find_nonnegative_layer_window_by_id(pid, expected_window_id) else {
        return Err(original_err);
    };
    if !cg_win.bounds.contains(pt.0, pt.1) {
        return Err(original_err);
    }
    // Any same-PID overlay/sheet covering `pt` cannot be verified without hit-testing: fail closed.
    if let Ok(wid_u32) = u32::try_from(expected_window_id) {
        let above = query_above_window_records(wid_u32);
        let sheets = attached_sheet_window_ids(pid, expected_window_id);
        let covered_by_same_pid_overlay = above.iter().any(|rec| {
            rec.owner_pid == pid
                && u64::from(rec.window_id) != expected_window_id
                && rec.bounds.contains(pt.0, pt.1)
                && (rec.layer > 0 || sheets.contains(&u64::from(rec.window_id)))
        });
        if covered_by_same_pid_overlay {
            return Err(original_err);
        }
    }
    let Some(win_el) = find_ax_window(pid, expected_window_id) else {
        return Err(original_err);
    };
    if ax_element_pid_checked(win_el.as_ptr()).ok() != Some(pid)
        || ax_window_id(win_el.as_ptr()) != Some(expected_window_id)
    {
        return Err(original_err);
    }
    let deadline = Instant::now() + Duration::from_millis(250);
    let mut visited: HashMap<usize, Vec<CfRef>> = HashMap::new();
    let mut queue = VecDeque::new();
    mark_cf_visited(&mut visited, &win_el);
    queue.push_back(win_el);
    let mut scanned = 0usize;

    while let Some(cur) = queue.pop_front() {
        check_fence()?;
        if scanned >= MAX_FALLBACK_SCAN_NODES || !apply_deadline_timeout(cur.as_ptr(), deadline) {
            return Err(original_err);
        }
        scanned += 1;
        if ax_element_pid_checked(cur.as_ptr()).ok() != Some(pid) {
            return Err(original_err);
        }
        let cur_role = match check_live_element_probe(cur.as_ptr(), mode) {
            Ok(role) => role,
            Err(PointProbeError::Refusal(sec_eff)) => {
                // Fail closed if this password/sensitive/blocked node covers `pt` OR has unreadable bounds.
                let covers_pt = read_element_bounds(cur.as_ptr()).is_none_or(|b| b.contains(pt.0, pt.1));
                if covers_pt {
                    return Err(sec_eff);
                }
                continue;
            }
            Err(PointProbeError::Ax(..)) => return Err(original_err),
        };
        // Skip descending into clipped layout/table containers whose own live bounds exclude `pt`
        // so large spreadsheets or tables (e.g. LibreOffice Calc) never exhaust the scan budget on
        // off-point cells while every container covering `pt` is still scanned exhaustively.
        if matches!(
            cur_role.as_str(),
            "AXTable" | "AXOutline" | "AXRow" | "AXColumn" | "AXScrollArea" | "AXSplitGroup" | "AXGroup" | "AXWebArea"
        ) && let Some(b) = read_element_bounds(cur.as_ptr())
            && b.width > 0.0
            && b.height > 0.0
            && !b.contains(pt.0, pt.1)
        {
            continue;
        }
        let Ok(children) = copy_ax_children_strict(cur.as_ptr(), deadline) else {
            return Err(original_err);
        };
        for child in children {
            if mark_cf_visited(&mut visited, &child) {
                queue.push_back(child);
            }
        }
    }
    Ok(())
}

/// Hit-test a pointer coordinate against `pid`'s live AX tree and verify the hit element, its
/// window identity (for non-menu hits), and up to 24 `AXParent` hops (checking password roles and
/// menu-item policy on ancestors without falsely blocking whole windows for sensitive page titles).
/// Unhide a Cmd+H-hidden macOS app (`AXHidden = false`) behind the user's frontmost window so
/// background pointer/keyboard verification can resolve its windows without stealing focus.
fn unhide_hidden_app_in_background(pid: u32, expected_window_id: u64) -> bool {
    if check_fence().is_err() {
        return false;
    }
    let Ok(pid_i32) = i32::try_from(pid) else {
        return false;
    };
    // SAFETY: Creates owned AX application handle for `pid`.
    let Some(app_el) = CfRef::from_owned(unsafe { AXUIElementCreateApplication(pid_i32) }) else {
        return false;
    };
    // SAFETY: Bounds the AXHidden probe and write.
    unsafe {
        let _ = AXUIElementSetMessagingTimeout(app_el.as_ptr(), HIT_PARENT_TIMEOUT_SECS);
    }
    if copy_ax_bool_or_int(app_el.as_ptr(), "AXHidden") != Some(true) {
        return false;
    }
    let user_pid = frontmost_application_pid().filter(|&u| u != pid && u != std::process::id());
    let Some(attr) = cf_string("AXHidden") else {
        return false;
    };
    if check_fence().is_err() {
        return false;
    }
    // SAFETY: `app_el`, `attr`, and `kCFBooleanFalse` are valid live CF objects.
    let rc = unsafe { AXUIElementSetAttributeValue(app_el.as_ptr(), attr.as_ptr(), kCFBooleanFalse) };
    if rc != K_AX_ERROR_SUCCESS {
        return false;
    }
    thread::sleep(Duration::from_millis(80));
    if let Some(u_pid) = user_pid {
        super::focus::restore_user_z_order_if_jumped(u_pid, pid, expected_window_id);
    }
    true
}

pub(super) fn check_live_point_target(
    pid: u32,
    expected_window_id: u64,
    pt: (f64, f64),
    mode: DeliveryMode,
) -> Result<(), ActionEffect> {
    check_live_point_target_hit(pid, expected_window_id, pt, mode).map(|_| ())
}

pub(super) fn check_live_point_target_hit(
    pid: u32,
    expected_window_id: u64,
    pt: (f64, f64),
    mode: DeliveryMode,
) -> Result<Option<(CfRef, String)>, ActionEffect> {
    let mut terminal_hit_cannot_complete = false;
    let mut verified_hit: Option<(CfRef, String)> = None;
    let mut res = verify_point_with_recovery(
        |deadline| {
            verified_hit = None;
            let outcome = check_live_point_target_once(pid, expected_window_id, pt, mode, deadline, &mut verified_hit);
            terminal_hit_cannot_complete = matches!(
                outcome,
                Err(PointProbeError::Ax("hit-test", K_AX_ERROR_CANNOT_COMPLETE | K_AX_ERROR_NOT_IMPLEMENTED))
            );
            outcome
        },
        check_fence,
    );
    if res.as_ref().err().and_then(ActionEffect::refusal_code) == Some(RefusalCode::CoveredTarget)
        && mode == DeliveryMode::Background
        && unhide_hidden_app_in_background(pid, expected_window_id)
    {
        terminal_hit_cannot_complete = false;
        res = verify_point_with_recovery(
            |deadline| {
                verified_hit = None;
                let outcome =
                    check_live_point_target_once(pid, expected_window_id, pt, mode, deadline, &mut verified_hit);
                terminal_hit_cannot_complete = matches!(
                    outcome,
                    Err(PointProbeError::Ax("hit-test", K_AX_ERROR_CANNOT_COMPLETE | K_AX_ERROR_NOT_IMPLEMENTED))
                );
                outcome
            },
            check_fence,
        );
    }
    match res {
        Ok(()) => Ok(verified_hit),
        Err(eff) if terminal_hit_cannot_complete => {
            verify_point_via_exhaustive_window_scan(pid, expected_window_id, pt, mode, eff).map(|()| None)
        }
        Err(eff) => Err(eff),
    }
}

fn check_live_point_target_once(
    pid: u32,
    expected_window_id: u64,
    pt: (f64, f64),
    mode: DeliveryMode,
    deadline: Instant,
    verified_hit: &mut Option<(CfRef, String)>,
) -> Result<PointProbe, PointProbeError> {
    let Ok(pid_i32) = i32::try_from(pid) else {
        return Err(ActionEffect::refused(RefusalCode::InvalidAction, "invalid target pid for hit-test").into());
    };
    // SAFETY: Creates an owned AX application handle for `pid`.
    let Some(app_el) = CfRef::from_owned(unsafe { AXUIElementCreateApplication(pid_i32) }) else {
        return Err(ActionEffect::refused(
            RefusalCode::SurfaceIdentityUnproven,
            "failed to create AX application handle for live pointer security check",
        )
        .into());
    };
    let hit = match timed_point_hit(&app_el, pt, deadline) {
        Ok(Some(hit)) => hit,
        Ok(None) => return Ok(PointProbe::NoHit),
        Err(rc) => return Err(PointProbeError::Ax("hit-test", rc)),
    };
    let timeout = call_timeout(deadline).ok_or(PointProbeError::Ax("hit-test", K_AX_ERROR_CANNOT_COMPLETE))?;
    match ax_element_pid_checked(hit.as_ptr()) {
        Ok(actual) if actual == pid => {}
        Err(K_AX_ERROR_INVALID_UI_ELEMENT) => {
            return Err(PointProbeError::Ax("PID verification", K_AX_ERROR_INVALID_UI_ELEMENT));
        }
        Ok(_) | Err(_) => {
            return Err(ActionEffect::refused(
                RefusalCode::CoveredTarget,
                "live pointer hit-test failed PID verification",
            )
            .into());
        }
    }
    // SAFETY: hit owns a live AX element.
    unsafe {
        let _ = AXUIElementSetMessagingTimeout(hit.as_ptr(), timeout);
    }
    let hit_role = check_live_element_probe(hit.as_ptr(), mode)?;
    let mut saw_menu = is_menu_role(&hit_role) || hit_role == "AXMenu";
    let mut saw_attached_overlay = matches!(hit_role.as_str(), "AXSheet" | "AXPopover");
    let mut ancestor_wid: Option<u64> = if hit_role == "AXWindow" { ax_window_id(hit.as_ptr()) } else { None };
    if !matches!(hit_role.as_str(), "AXMenu" | "AXWindow" | "AXApplication") {
        let mut cur = hit.clone();
        for _ in 0..MAX_HIT_PARENT_HOPS {
            match copy_ax_parent_strict(cur.as_ptr(), deadline) {
                Ok(None) => break,
                Ok(Some(parent)) => {
                    match ax_element_pid_checked(parent.as_ptr()) {
                        Ok(actual) if actual == pid => {}
                        Err(K_AX_ERROR_INVALID_UI_ELEMENT) => {
                            return Err(PointProbeError::Ax("ancestor PID verification", K_AX_ERROR_INVALID_UI_ELEMENT));
                        }
                        Ok(_) | Err(_) => {
                            return Err(ActionEffect::refused(
                                RefusalCode::CoveredTarget,
                                "live pointer ancestor belongs to a different process",
                            )
                            .into());
                        }
                    }
                    let role = check_live_ancestor_element_probe(parent.as_ptr(), mode)?;
                    if is_menu_role(&role) || role == "AXMenu" {
                        saw_menu = true;
                    }
                    if matches!(role.as_str(), "AXSheet" | "AXPopover") {
                        saw_attached_overlay = true;
                    }
                    if role == "AXWindow" {
                        ancestor_wid = ax_window_id(parent.as_ptr());
                    }
                    if matches!(role.as_str(), "AXMenu" | "AXWindow" | "AXApplication") {
                        break;
                    }
                    cur = parent;
                }
                Err(err) => return Err(PointProbeError::Ax("ancestor walk", err)),
            }
        }
    }
    if !saw_menu {
        let mut hit_wid = element_window_id(hit.as_ptr());
        if mode == DeliveryMode::Foreground && ancestor_wid == Some(expected_window_id)
            && let Some(proxy) = hit_wid
            && proxy != expected_window_id
            && super::capture::panel_service_pid(pid, expected_window_id, proxy).is_some()
        {
            hit_wid = ancestor_wid;
        }
        if let (Some(hw), Some(aw)) = (hit_wid, ancestor_wid)
            && hw != aw
            && !(saw_attached_overlay && aw == expected_window_id)
        {
            return Err(ActionEffect::refused(
                RefusalCode::CoveredTarget,
                format!("live pointer hit-test window {hw} disagreed with AXWindow ancestor {aw}"),
            )
            .into());
        }
        let resolved_wid = if saw_attached_overlay && ancestor_wid == Some(expected_window_id) {
            ancestor_wid
        } else {
            hit_wid.or(ancestor_wid)
        };
        if resolved_wid != Some(expected_window_id) {
            let overlay_ok = match resolved_wid {
                Some(wid) => {
                    let above = u32::try_from(expected_window_id).ok().map(query_above_window_records).unwrap_or_default();
                    let sheets = attached_sheet_window_ids(pid, expected_window_id);
                    is_same_pid_foreground_target(pid, expected_window_id, Some((pid, wid)), &above, &sheets)
                }
                // Some non-Cocoa toolkits (e.g. LibreOffice VCL formula bars, GTK3/Qt subwidgets)
                // return a live same-PID AX child whose `_AXUIElementGetWindow` is unavailable and
                // whose `AXParent` chain terminates without an `AXWindow`. Accept only when
                // WindowServer proves `expected_window_id` is on-screen at `pt` with no other
                // same-PID window covering `pt` above it (the hit + ancestors already passed
                // live PID and password/sensitive checks).
                None if hit_role != "AXApplication" => {
                    let on_screen_bounds = find_window_by_id(pid, expected_window_id)
                        .ok()
                        .flatten()
                        .filter(|w| w.on_screen)
                        .map(|w| w.bounds);
                    let above = u32::try_from(expected_window_id).ok().map(query_above_window_records).unwrap_or_default();
                    detached_hit_belongs_to_unobscured_window(pid, expected_window_id, pt, on_screen_bounds, &above)
                }
                None => false,
            };
            if !overlay_ok {
                let detail = match resolved_wid {
                    None => format!(
                        "live pointer hit-test resolved window None, not leased window {expected_window_id} \
                         (window may be covered by a dialog or on an inactive macOS Space; call listWindows() or \
                         setFrame({{ displayId }}))"
                    ),
                    Some(other_wid) => {
                        let title = find_ax_window(pid, other_wid)
                            .and_then(|w| copy_ax_raw(w.as_ptr(), "AXTitle").ok().flatten())
                            .and_then(|v| cf_string_to_rust(v.as_ptr()))
                            .map(|t| t.trim().to_string())
                            .filter(|t| !t.is_empty());
                        match title {
                            Some(t) => format!(
                                "live pointer hit-test resolved same-app window {other_wid} “{t}”, not leased \
                                 window {expected_window_id} (pass {{ windowId: {other_wid} }} to inspect or close it)"
                            ),
                            None => format!(
                                "live pointer hit-test resolved same-app window {other_wid}, not leased window \
                                 {expected_window_id} (pass {{ windowId: {other_wid} }} to inspect or close it)"
                            ),
                        }
                    }
                };
                return Err(ActionEffect::refused(RefusalCode::CoveredTarget, detail).into());
            }
        }
    }
    *verified_hit = Some((hit, hit_role));
    Ok(PointProbe::Verified)
}

fn detached_hit_belongs_to_unobscured_window(
    pid: u32,
    expected_window_id: u64,
    pt: (f64, f64),
    expected_on_screen_bounds: Option<Rect>,
    above: &[WindowOverlayRecord],
) -> bool {
    let Some(bounds) = expected_on_screen_bounds else {
        return false;
    };
    if !bounds.contains(pt.0, pt.1) {
        return false;
    }
    !above.iter().any(|rec| {
        rec.owner_pid == pid
            && u64::from(rec.window_id) != expected_window_id
            && rec.layer >= 0
            && rec.bounds.width >= 48.0
            && rec.bounds.height >= 48.0
            && rec.bounds.contains(pt.0, pt.1)
    })
}

fn check_live_menu_item_probe(
    el: AXUIElementRef,
    role: &str,
    labels: &[String],
    mode: DeliveryMode,
) -> Result<(), PointProbeError> {
    let attrs = menu_shortcut_attr_array().ok_or(PointProbeError::Ax("menu shortcut", K_AX_ERROR_CANNOT_COMPLETE))?;
    let batch = copy_batch(el, attrs).map_err(|rc| PointProbeError::Ax("menu shortcut", rc))?;
    let cmd_char = batch_string_checked(&batch, 0).map_err(|rc| PointProbeError::Ax("AXMenuItemCmdChar", rc))?;
    let cmd_mods = batch_i64_checked(&batch, 1).map_err(|rc| PointProbeError::Ax("AXMenuItemCmdModifiers", rc))?;
    let cmd_vk = batch_i64_checked(&batch, 2).map_err(|rc| PointProbeError::Ax("AXMenuItemCmdVirtualKey", rc))?;
    let cmd_glyph = batch_i64_checked(&batch, 3).map_err(|rc| PointProbeError::Ax("AXMenuItemCmdGlyph", rc))?;
    for sc in menu_shortcut_candidates(cmd_char.as_deref(), cmd_mods, cmd_vk, cmd_glyph) {
        if let Some(reason) = blocked_menu_item_reason_in_mode(role, "", Some(&sc), mode) {
            return Err(ActionEffect::refused(RefusalCode::BlockedKeyChord, reason).into());
        }
    }
    for label in labels {
        if let Some(reason) = blocked_menu_item_reason_in_mode(role, label, None, mode) {
            return Err(ActionEffect::refused(RefusalCode::BlockedKeyChord, reason).into());
        }
    }
    Ok(())
}

/// Batched live dispatch-time security check for `AXParent` ancestors during pointer hit-tests:
/// enforces password/secure roles and menu-item rules in 1 IPC without blocking ordinary windows
/// for sensitive titles.
fn check_live_ancestor_element_probe(el: AXUIElementRef, mode: DeliveryMode) -> Result<String, PointProbeError> {
    let attrs = ancestor_role_attr_array().ok_or(PointProbeError::Ax("ancestor batch", K_AX_ERROR_CANNOT_COMPLETE))?;
    let batch = copy_batch(el, attrs).map_err(|rc| PointProbeError::Ax("ancestor batch", rc))?;
    let role = batch_string_checked(&batch, 0)
        .map_err(|rc| PointProbeError::Ax("ancestor AXRole", rc))?
        .filter(|r| !r.trim().is_empty())
        .ok_or_else(|| {
            ActionEffect::refused(
                RefusalCode::StaleElement,
                "AXRole of the ancestor element was empty; refusing fail-closed",
            )
        })?;
    let subrole = batch_subrole_checked(&batch, 1, Some(role.trim()))
        .map_err(|rc| PointProbeError::Ax("ancestor AXSubrole", rc))?;
    if is_password_node(&role, false) || subrole.as_deref().is_some_and(|s| is_password_node(s, false)) {
        return Err(ActionEffect::refused(RefusalCode::PasswordField, "ancestor is a secure/password field").into());
    }
    if is_menu_role(&role) {
        let label_attrs =
            menu_labels_attr_array().ok_or(PointProbeError::Ax("ancestor menu labels", K_AX_ERROR_CANNOT_COMPLETE))?;
        let label_batch = copy_batch(el, label_attrs).map_err(|rc| PointProbeError::Ax("ancestor menu labels", rc))?;
        let mut labels = Vec::with_capacity(4);
        for idx in 0..4 {
            if let Some(label) = batch_optional_label_checked(&label_batch, idx)
                .map_err(|rc| PointProbeError::Ax("ancestor menu label", rc))?
            {
                labels.push(label);
            }
        }
        check_live_menu_item_probe(el, &role, &labels, mode)?;
    }
    Ok(role)
}

/// Batched live dispatch-time security check that fails closed in a single AX IPC:
/// re-reads `AXRole`, `AXSubrole`, and label attributes (`AXTitle`, `AXDescription`, `AXHelp`,
/// `AXPlaceholderValue`). Refuses secure fields (`PasswordField`), sensitive labels
/// (`SensitiveField`), blocked menu items (`BlockedKeyChord`), and transient AX failures
/// (`StaleElement` — never falsely reporting `PasswordField` or `BlockedKeyChord` on timeouts).
fn check_live_element_probe(el: AXUIElementRef, mode: DeliveryMode) -> Result<String, PointProbeError> {
    let attrs = live_element_attr_array().ok_or(PointProbeError::Ax("attribute batch", K_AX_ERROR_CANNOT_COMPLETE))?;
    let batch = copy_batch(el, attrs).map_err(|rc| PointProbeError::Ax("attribute batch", rc))?;
    let role = batch_string_checked(&batch, 0)
        .map_err(|rc| PointProbeError::Ax("AXRole", rc))?
        .filter(|r| !r.trim().is_empty())
        .ok_or_else(|| {
            ActionEffect::refused(
                RefusalCode::StaleElement,
                "AXRole of the target element was empty; refusing fail-closed",
            )
        })?;
    let subrole =
        batch_subrole_checked(&batch, 1, Some(role.trim())).map_err(|rc| PointProbeError::Ax("AXSubrole", rc))?;
    if is_password_node(&role, false) || subrole.as_deref().is_some_and(|s| is_password_node(s, false)) {
        return Err(ActionEffect::refused(RefusalCode::PasswordField, "element is a secure/password field").into());
    }
    let check_sensitive = is_text_input_role(&role) || is_attr_settable(el, "AXValue");
    let label_names = ["AXTitle", "AXDescription", "AXHelp", "AXPlaceholderValue"];
    let mut live_labels = Vec::with_capacity(4);
    for (offset, attr_name) in label_names.iter().enumerate() {
        let idx = isize::try_from(offset + 2).unwrap_or(2);
        if let Some(label) =
            batch_optional_label_checked(&batch, idx).map_err(|rc| PointProbeError::Ax(attr_name, rc))?
        {
            if check_sensitive && is_sensitive_field_label(&label) {
                return Err(ActionEffect::refused(
                    RefusalCode::SensitiveField,
                    format!("live {attr_name} marks the element as a payment/OTP/secret field"),
                )
                .into());
            }
            live_labels.push(label);
        }
    }
    if is_menu_role(&role) {
        check_live_menu_item_probe(el, &role, &live_labels, mode)?;
    }
    Ok(role)
}

pub(super) fn check_live_element(el: AXUIElementRef, mode: DeliveryMode) -> Result<String, ActionEffect> {
    probe_live_element_with_retry(|| check_live_element_probe(el, mode)).map_err(PointProbeError::into_effect)
}

// The previous key can keep AppKit busy through both reads. Before sending anything else,
// require fresh focus, window, identity and field checks. Never retry a refusal or a key.
pub(super) fn check_background_typing_element(
    el: AXUIElementRef,
    recheck_recipient: impl FnOnce() -> Result<(), ActionEffect>,
) -> Result<(), ActionEffect> {
    verify_typing_probe(|| check_live_element_probe(el, DeliveryMode::Background), recheck_recipient)
}

fn verify_typing_probe(
    probe: impl FnMut() -> Result<String, PointProbeError>,
    recheck_recipient: impl FnOnce() -> Result<(), ActionEffect>,
) -> Result<(), ActionEffect> {
    match probe_live_element_with_retry(probe) {
        Err(PointProbeError::Ax(_, K_AX_ERROR_CANNOT_COMPLETE)) => {
            check_fence()?;
            recheck_recipient()
        }
        other => other.map(drop).map_err(PointProbeError::into_effect),
    }
}

fn probe_live_element_with_retry(
    mut probe: impl FnMut() -> Result<String, PointProbeError>,
) -> Result<String, PointProbeError> {
    match probe() {
        Err(PointProbeError::Ax(_, K_AX_ERROR_CANNOT_COMPLETE)) => {
            thread::sleep(LIVE_ELEMENT_RETRY_SETTLE);
            check_fence()?;
            probe()
        }
        other => other,
    }
}

fn roles_match_ax(live_role: &str, expected_role: &str) -> bool {
    let norm = |r: &str| {
        let lower = r.trim().to_ascii_lowercase();
        lower.strip_prefix("ax").unwrap_or(&lower).to_string()
    };
    !live_role.trim().is_empty() && norm(live_role) == norm(expected_role)
}

fn normalize_rebind_label(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase()
}

#[must_use]
fn labels_match_exact(candidate: &str, expected: &str) -> bool {
    let want = normalize_rebind_label(expected);
    if want.is_empty() {
        return false;
    }
    let got = normalize_rebind_label(candidate);
    if got == want {
        return true;
    }
    // Cached snapshot labels are truncated with a trailing `…` (`plain_label`); allow normalized
    // prefix matching ONLY for truncated labels (>= 12 chars before `…`) so short labels
    // like "Save" vs "Don't Save" can never falsely match.
    if let Some(prefix) = want.strip_suffix('…').map(str::trim)
        && prefix.chars().count() >= 12
    {
        return got.starts_with(prefix);
    }
    false
}

#[must_use]
fn rebind_search_query(expected_label: &str) -> &str {
    let trimmed = expected_label.trim().trim_end_matches('…').trim();
    if trimmed.chars().count() <= 64 {
        return trimmed;
    }
    let end = trimmed.char_indices().nth(64).map_or(trimmed.len(), |(idx, _)| idx);
    trimmed[..end].trim()
}

#[must_use]
fn rebind_short_search_query(search_q: &str) -> Option<&str> {
    let mut words = search_q.split_whitespace();
    let _first = words.next()?;
    let second = words.next()?;
    let _third = words.next()?;
    let end = (second.as_ptr() as usize + second.len()).saturating_sub(search_q.as_ptr() as usize);
    let prefix = search_q.get(..end)?.trim();
    (prefix.chars().count() >= 4 && prefix.len() < search_q.len()).then_some(prefix)
}

fn collect_nested_static_text(el: AXUIElementRef, depth: u8, expected: &str, out: &mut Vec<String>) -> bool {
    const MAX_LEAVES: usize = 12;
    if depth == 0 || out.len() >= MAX_LEAVES {
        return false;
    }
    for child in copy_ax_element_array_paged(el, "AXChildren", MAX_LEAVES) {
        if out.len() >= MAX_LEAVES {
            break;
        }
        let role = copy_ax_raw(child.as_ptr(), "AXRole").ok().flatten().and_then(|r| cf_string_to_rust(r.as_ptr()));
        if role.as_deref() == Some("AXStaticText") {
            for attr in ["AXValue", "AXTitle", "AXDescription"] {
                if let Ok(Some(raw)) = copy_ax_raw(child.as_ptr(), attr)
                    && let Some(val) = cf_string_to_rust(raw.as_ptr())
                {
                    let trimmed = val.trim();
                    if !trimmed.is_empty() {
                        if labels_match_exact(trimmed, expected) {
                            return true;
                        }
                        out.push(trimmed.to_string());
                        break;
                    }
                }
            }
        } else if depth > 1 && collect_nested_static_text(child.as_ptr(), depth - 1, expected, out) {
            return true;
        }
    }
    false
}

fn live_label_matches_exact(el: AXUIElementRef, expected_label: &str) -> bool {
    if normalize_rebind_label(expected_label).is_empty() {
        return false;
    }
    for attr in ["AXTitle", "AXDescription", "AXHelp", "AXPlaceholderValue", "AXValue"] {
        if let Ok(Some(raw)) = copy_ax_raw(el, attr)
            && let Some(val) = cf_string_to_rust(raw.as_ptr())
            && labels_match_exact(&val, expected_label)
        {
            return true;
        }
    }
    // Chromium/Electron controls and multi-child rows (e.g. `AXCheckBox -> AXGroup -> AXStaticText`)
    // often expose visible text via nested `AXStaticText` descendants while leaving direct attributes
    // blank. Collect up to 12 leaves within depth 2 and match strictly.
    let mut parts = Vec::new();
    if collect_nested_static_text(el, 2, expected_label, &mut parts) {
        return true;
    }
    !parts.is_empty() && labels_match_exact(&parts.join(" "), expected_label)
}

fn live_label_matches_tier1(el: AXUIElementRef, expected_label: &str) -> bool {
    if expected_label.trim().is_empty() {
        return true;
    }
    live_label_matches_exact(el, expected_label)
}

/// Verify that a rebound candidate's live screen geometry is consistent with the snapshot's known
/// `expected_bounds` or `pt` so rebinding never jumps to an unrelated sibling or outer container.
#[must_use]
fn rebind_bounds_match(expected_bounds: Option<Rect>, pt: Option<(f64, f64)>, live_bounds: Option<Rect>) -> bool {
    match (expected_bounds, pt, live_bounds) {
        (Some(exp), _, Some(live)) => {
            if exp.intersects(&live) {
                return true;
            }
            let (ec_x, ec_y) = exp.center();
            let (lc_x, lc_y) = live.center();
            let dist = (ec_x - lc_x).hypot(ec_y - lc_y);
            let max_shift = (exp.width.max(exp.height) * 1.5).clamp(48.0, 160.0);
            dist <= max_shift
        }
        (None, Some((px, py)), Some(live)) => {
            let pad = 24.0;
            px >= live.x - pad
                && px <= live.x + live.width + pad
                && py >= live.y - pad
                && py <= live.y + live.height + pad
        }
        (None, None, _) => true,
        (_, _, None) => false,
    }
}

/// Verify all remaining `AXParent` ancestors up to `AXWindow`/`AXApplication` belong to `pid` and
/// are not password/secure fields or blocked menu items. Propagates any hard security refusal.
fn verify_rebind_ancestors(
    el: &CfRef,
    pid: u32,
    mode: DeliveryMode,
    deadline: Instant,
) -> Result<bool, ActionEffect> {
    let mut cur = el.clone();
    for _ in 0..MAX_HIT_PARENT_HOPS {
        match copy_ax_parent_strict(cur.as_ptr(), deadline) {
            Ok(None) => return Ok(true),
            Ok(Some(parent)) => {
                if ax_element_pid_checked(parent.as_ptr()).ok() != Some(pid) {
                    return Ok(false);
                }
                match check_live_ancestor_element_probe(parent.as_ptr(), mode) {
                    Ok(role) => {
                        if matches!(role.as_str(), "AXWindow" | "AXApplication") {
                            return Ok(true);
                        }
                        cur = parent;
                    }
                    Err(PointProbeError::Refusal(sec_eff)) => return Err(sec_eff),
                    Err(PointProbeError::Ax(..)) => return Ok(false),
                }
            }
            Err(_) => return Ok(false),
        }
    }
    Ok(true)
}

/// Safely rebind an invalidated (`kAXErrorInvalidUIElement` / `-25202`) element handle in dynamic
/// web/Electron/GTK/AppKit UIs.
///
/// 1. When a verified in-window coordinate or snapshot bounds are available, hit-test `pt` and walk
///    up to 12 ancestors checking PID, `expected_window_id`, live element & ancestor security
///    policy (immediately propagating `PasswordField`/`SensitiveField`/`BlockedKeyChord`), role,
///    label, and bounds proximity.
/// 2. If hit-test did not resolve (e.g., default `whole=false` observe without cached bounds, or a
///    slightly shifted dynamic list row) and `expected_label` is non-empty, perform a bounded
///    same-window BFS of `find_ax_window(pid, expected_window_id)` and accept ONLY a unique match
///    that passes identical PID, window, security, role, label, and bounds checks (failing closed
///    if 0 or >= 2 candidates match or if traversal did not complete when no coordinates exist).
pub(super) fn rebind_stale_ax_element(
    pid: u32,
    expected_window_id: u64,
    pt: Option<(f64, f64)>,
    expected_bounds: Option<Rect>,
    expected_role: &str,
    expected_label: &str,
    mode: DeliveryMode,
) -> Result<Option<(CfRef, String)>, ActionEffect> {
    check_fence()?;
    let Ok(pid_i32) = i32::try_from(pid) else {
        return Ok(None);
    };
    let deadline = Instant::now() + Duration::from_millis(300);
    let effective_pt = pt.or_else(|| expected_bounds.map(|r| r.center()));

    // Tier 1: Live hit-test at verified snapshot coordinate / bounds center.
    if let Some(hit_pt) = effective_pt {
        // SAFETY: Creates an owned AX application handle for `pid`.
        let app_el_opt = CfRef::from_owned(unsafe { AXUIElementCreateApplication(pid_i32) });
        if let Some(app_el) = app_el_opt {
        let hit = match timed_point_hit(&app_el, hit_pt, deadline) {
            Ok(found) => found,
            Err(K_AX_ERROR_CANNOT_COMPLETE) if Instant::now() < deadline => {
                thread::sleep(LIVE_ELEMENT_RETRY_SETTLE);
                check_fence()?;
                timed_point_hit(&app_el, hit_pt, deadline).ok().flatten()
            }
            Err(_) => None,
        };
        if let Some(hit_el) = hit {
            let mut cur = hit_el.clone();
            for hop in 0..MAX_REBIND_PARENT_HOPS {
                check_fence()?;
                if ax_element_pid_checked(cur.as_ptr()).ok() != Some(pid) {
                    break;
                }
                let live_role = match check_live_element_probe(cur.as_ptr(), mode) {
                    Ok(role) => role,
                    // Never mask a security refusal (e.g. a text field swapped for a password field).
                    Err(PointProbeError::Refusal(sec_eff)) => return Err(sec_eff),
                    Err(PointProbeError::Ax(..)) => break,
                };
                if element_window_id(cur.as_ptr()) == Some(expected_window_id)
                    && roles_match_ax(&live_role, expected_role)
                    && (live_label_matches_tier1(cur.as_ptr(), expected_label)
                        || (hop > 0 && live_label_matches_tier1(hit_el.as_ptr(), expected_label)))
                    && rebind_bounds_match(expected_bounds, effective_pt, read_element_bounds(cur.as_ptr()))
                    && verify_rebind_ancestors(&cur, pid, mode, deadline)?
                {
                    return Ok(Some((cur, live_role)));
                }
                match copy_ax_parent_strict(cur.as_ptr(), deadline) {
                    Ok(Some(parent)) => cur = parent,
                    _ => break,
                }
            }
        }
        }
    }

    // Tier 2: Bounded same-window BFS when a non-empty label can uniquely identify the replacement
    // node (covers fast `whole=false` observes with no cached bounds and slightly shifted rows).
    if expected_label.trim().is_empty() || Instant::now() >= deadline {
        return Ok(None);
    }
    let Some(win_el) = find_ax_window(pid, expected_window_id) else {
        return Ok(None);
    };
    if ax_element_pid_checked(win_el.as_ptr()).ok() != Some(pid)
        || ax_window_id(win_el.as_ptr()) != Some(expected_window_id)
    {
        return Ok(None);
    }

    let mut visited: HashMap<usize, Vec<CfRef>> = HashMap::new();
    let mut queue = VecDeque::new();
    mark_cf_visited(&mut visited, &win_el);
    queue.push_back(win_el);
    let mut visited_count = 0usize;
    let mut complete = true;
    let mut exact_matches: Vec<(CfRef, String)> = Vec::new();

    while let Some(cur) = queue.pop_front() {
        check_fence()?;
        if visited_count >= MAX_REBIND_WINDOW_NODES || !apply_deadline_timeout(cur.as_ptr(), deadline) {
            complete = false;
            break;
        }
        visited_count += 1;
        if ax_element_pid_checked(cur.as_ptr()).ok() != Some(pid) {
            continue;
        }
        let cur_role = copy_ax_raw(cur.as_ptr(), "AXRole").ok().flatten().and_then(|v| cf_string_to_rust(v.as_ptr()));
        if let Some(ref role) = cur_role
            && roles_match_ax(role, expected_role)
            && live_label_matches_exact(cur.as_ptr(), expected_label)
        {
            let live_role = match check_live_element_probe(cur.as_ptr(), mode) {
                Ok(r) => r,
                Err(PointProbeError::Refusal(sec_eff)) => return Err(sec_eff),
                Err(PointProbeError::Ax(..)) => continue,
            };
            if element_window_id(cur.as_ptr()) == Some(expected_window_id)
                && rebind_bounds_match(expected_bounds, effective_pt, read_element_bounds(cur.as_ptr()))
                && verify_rebind_ancestors(&cur, pid, mode, deadline)?
            {
                exact_matches.push((cur.clone(), live_role));
                if exact_matches.len() > 1 {
                    return Ok(None);
                }
            }
        }
        if cur_role.as_deref() == Some("AXWebArea") {
            // Fast single-IPC Chromium/Electron search avoids burning the 300 ms rebind budget on
            // deep DOM wrapper groups when rebinding stale buttons/checkboxes on compact reads.
            let search_q = rebind_search_query(expected_label);
            let mut hits = if search_q.is_empty() {
                Vec::new()
            } else {
                super::ax::web_area_search_predicate(cur.as_ptr(), 32, false, Some(search_q))
            };
            // Multi-child web rows (e.g. `AXCheckBox` combining name + date + subject `AXStaticText`
            // children) do not match a concatenated full-label `AXSearchText` query; fall back to
            // the leading 2-word token so Chromium locates the leaf child and enqueues its parent.
            if hits.is_empty()
                && let Some(short_q) = rebind_short_search_query(search_q)
            {
                hits = super::ax::web_area_search_predicate(cur.as_ptr(), 32, false, Some(short_q));
            }
            if !hits.is_empty() {
                for hit in hits {
                    let mut anc = hit.clone();
                    for _ in 0..4 {
                        let Ok(Some(parent)) = copy_ax_parent_strict(anc.as_ptr(), deadline) else {
                            break;
                        };
                        let parent_role = copy_ax_raw(parent.as_ptr(), "AXRole")
                            .ok()
                            .flatten()
                            .and_then(|v| cf_string_to_rust(v.as_ptr()));
                        if matches!(parent_role.as_deref(), Some("AXWebArea" | "AXWindow" | "AXApplication")) {
                            break;
                        }
                        if mark_cf_visited(&mut visited, &parent) {
                            queue.push_back(parent.clone());
                        }
                        anc = parent;
                    }
                    if mark_cf_visited(&mut visited, &hit) {
                        queue.push_back(hit);
                    }
                }
                continue;
            }
        }
        for child in copy_ax_element_array_paged(cur.as_ptr(), "AXChildren", 64) {
            if mark_cf_visited(&mut visited, &child) {
                queue.push_back(child);
            }
        }
    }

    if !complete && effective_pt.is_none() {
        // Without coordinates, require full-window uniqueness proof before rebinding.
        return Ok(None);
    }
    if exact_matches.len() == 1 {
        return Ok(exact_matches.pop());
    }
    Ok(None)
}

fn map_special_virtual_key(vk: i64) -> Option<&'static str> {
    Some(match vk {
        0x07 => "x",
        0x08 => "c",
        0x09 => "v",
        0x0C => "q",
        0x24 => "return",
        0x30 => "tab",
        0x31 => "space",
        0x33 => "backspace",
        0x35 => "escape",
        0x73 => "home",
        0x74 => "pageup",
        0x75 => "delete",
        0x77 => "end",
        0x79 => "pagedown",
        0x7A => "f1",
        0x78 => "f2",
        0x63 => "f3",
        0x76 => "f4",
        0x60 => "f5",
        0x61 => "f6",
        0x62 => "f7",
        0x64 => "f8",
        0x65 => "f9",
        0x6D => "f10",
        0x67 => "f11",
        0x6F => "f12",
        0x7B => "left",
        0x7C => "right",
        0x7D => "down",
        0x7E => "up",
        _ => return None,
    })
}

fn map_special_menu_glyph(glyph: i64) -> Option<&'static str> {
    Some(match glyph {
        0x02 | 0x03 => "tab",
        0x04 | 0x0B..=0x0D => "return",
        0x09 => "space",
        0x0A => "delete",
        0x17 => "backspace",
        0x1B => "escape",
        0x62 => "pageup",
        0x64 => "left",
        0x65 => "right",
        0x68 => "up",
        0x6A => "down",
        0x6B => "pagedown",
        0x6E => "power",
        0x6F => "f1",
        0x70 => "f2",
        0x71 => "f3",
        0x72 => "f4",
        0x73 => "f5",
        0x74 => "f6",
        0x75 => "f7",
        0x76 => "f8",
        0x77 => "f9",
        0x78 => "f10",
        0x79 => "f11",
        0x7A => "f12",
        _ => return None,
    })
}

fn join_shortcut(key: &str, mods: Option<i64>) -> String {
    let bits = mods.unwrap_or(0);
    let mut parts: Vec<&str> = Vec::new();
    if bits & (1 << 2) != 0 {
        parts.push("Control_L");
    }
    if bits & (1 << 1) != 0 {
        parts.push("Alt_L");
    }
    if bits & (1 << 0) != 0 {
        parts.push("Shift_L");
    }
    if bits & (1 << 3) == 0 {
        parts.push("Super_L");
    }
    parts.push(key);
    parts.join("+")
}

/// Decode `AXMenuItemCmdChar`, `AXMenuItemCmdVirtualKey`, and `AXMenuItemCmdGlyph` independently
/// so a printable `CmdChar` never masks a blocked virtual key or glyph while benign punctuation
/// shortcuts (`⌘,`, `⌘=`) are never falsely flagged opaque.
pub(super) fn menu_shortcut_candidates(
    cmd_char: Option<&str>,
    mods: Option<i64>,
    cmd_vk: Option<i64>,
    cmd_glyph: Option<i64>,
) -> Vec<String> {
    let mut out = Vec::with_capacity(3);
    let has_usable_char = if let Some(raw) = cmd_char.filter(|s| !s.is_empty()) {
        let mapped = match raw {
            " " => Some("space"),
            "\u{1b}" => Some("escape"),
            "\u{08}" => Some("backspace"),
            "\u{7f}" => Some("delete"),
            "\t" => Some("tab"),
            "\r" | "\n" => Some("return"),
            other => {
                let trimmed = other.trim();
                (!trimmed.is_empty()).then_some(trimmed)
            }
        };
        if let Some(k) = mapped {
            out.push(join_shortcut(k, mods));
            true
        } else {
            false
        }
    } else {
        false
    };
    if let Some(vk) = cmd_vk.filter(|&v| v != 0) {
        if let Some(k) = map_special_virtual_key(vk) {
            out.push(join_shortcut(k, mods));
        } else if !has_usable_char {
            out.push(join_shortcut("\u{E000}", mods));
        }
    }
    if let Some(g) = cmd_glyph.filter(|&v| v != 0) {
        if let Some(k) = map_special_menu_glyph(g) {
            out.push(join_shortcut(k, mods));
        } else if !has_usable_char && out.is_empty() {
            out.push(join_shortcut("\u{E000}", mods));
        }
    }
    out
}

/// Choose the canonical menu shortcut string: globally blocked candidates win over background-only
/// clipboard candidates, which in turn win over benign printable shortcuts.
pub(super) fn select_menu_shortcut(
    role: &str,
    cmd_char: Option<&str>,
    mods: Option<i64>,
    cmd_vk: Option<i64>,
    cmd_glyph: Option<i64>,
) -> Option<String> {
    let candidates = menu_shortcut_candidates(cmd_char, mods, cmd_vk, cmd_glyph);
    if let Some(globally_blocked) = candidates
        .iter()
        .find(|sc| blocked_menu_item_reason_in_mode(role, "", Some(sc), DeliveryMode::Foreground).is_some())
    {
        return Some(globally_blocked.clone());
    }
    if let Some(bg_blocked) = candidates
        .iter()
        .find(|sc| blocked_menu_item_reason_in_mode(role, "", Some(sc), DeliveryMode::Background).is_some())
    {
        return Some(bg_blocked.clone());
    }
    candidates.into_iter().next()
}

fn menu_shortcut_dispatch_attr_array() -> Option<&'static CfRef> {
    static ATTRS: OnceLock<Option<CfRef>> = OnceLock::new();
    ATTRS
        .get_or_init(|| {
            build_static_attr_array(&[
                "AXRole",
                "AXTitle",
                "AXEnabled",
                "AXMenuItemCmdChar",
                "AXMenuItemCmdModifiers",
                "AXMenuItemCmdVirtualKey",
                "AXMenuItemCmdGlyph",
            ])
        })
        .as_ref()
}

/// Outcome of scanning an application's `AXMenuBar` for a background `Cmd+<key>` menu shortcut.
pub(super) enum MenuShortcutLookup {
    Found { element: CfRef, title: String },
    Blocked(String),
    None,
}

const MENU_SHORTCUT_LOOKUP_BUDGET: Duration = Duration::from_millis(600);
const MAX_MENU_SHORTCUT_NODES: usize = 384;
const MAX_MENU_SHORTCUT_DEPTH: usize = 4;

/// Pure matcher verifying a menu item's decoded shortcut matches `target_normalized` without
/// conflating `Fn`/Globe (`1 << 4`) modifiers with plain Command shortcuts.
#[must_use]
pub(super) fn menu_item_matches_shortcut(
    target_normalized: &str,
    cmd_char: Option<&str>,
    cmd_mods: Option<i64>,
    cmd_vk: Option<i64>,
    cmd_glyph: Option<i64>,
) -> Option<String> {
    if cmd_mods.is_some_and(|m| (m & (1 << 4)) != 0) {
        return None;
    }
    let raw = select_menu_shortcut("AXMenuItem", cmd_char, cmd_mods, cmd_vk, cmd_glyph)?;
    let norm = normalize_key_chord(&raw).ok()?;
    (norm == target_normalized).then_some(raw)
}

/// Walk `pid`'s native `AXMenuBar` in menu-bar DFS order (App -> File -> Edit -> View -> ...,
/// skipping the Apple menu and unreadable top-level entries) to locate the first enabled
/// `AXMenuItem` bound to `normalized` (e.g. `cmd+s`, `cmd+z`). DFS avoids triggering lazy
/// `menuNeedsUpdate:` across unrelated later menus (e.g. LibreOffice's 12 top-level menus)
/// before reaching `File > Save` or `Edit > Undo`. Enforces menu policy blocks fail-closed.
pub(super) fn find_background_menu_shortcut_item(
    pid: u32,
    normalized: &str,
    mode: DeliveryMode,
) -> MenuShortcutLookup {
    let Ok(pid_i32) = i32::try_from(pid) else {
        return MenuShortcutLookup::None;
    };
    let Some(attrs) = menu_shortcut_dispatch_attr_array() else {
        return MenuShortcutLookup::None;
    };
    let deadline = Instant::now() + MENU_SHORTCUT_LOOKUP_BUDGET;
    // SAFETY: Creates an owned (+1) AX application handle for `pid`.
    let Some(app_el) = CfRef::from_owned(unsafe { AXUIElementCreateApplication(pid_i32) }) else {
        return MenuShortcutLookup::None;
    };
    if !apply_deadline_timeout(app_el.as_ptr(), deadline) {
        return MenuShortcutLookup::None;
    }
    let Some(bar) = copy_ax_ui_element(app_el.as_ptr(), "AXMenuBar") else {
        return MenuShortcutLookup::None;
    };
    if ax_element_pid_checked(bar.as_ptr()).ok() != Some(pid)
        || !apply_deadline_timeout(bar.as_ptr(), deadline)
    {
        return MenuShortcutLookup::None;
    }

    let mut top_items: Vec<CfRef> = Vec::new();
    for (idx, top_item) in copy_ax_element_array_paged(bar.as_ptr(), "AXChildren", 32).into_iter().enumerate() {
        if idx == 0 {
            continue;
        }
        if Instant::now() >= deadline {
            break;
        }
        if ax_element_pid_checked(top_item.as_ptr()).ok() != Some(pid) {
            continue;
        }
        let (_, skip) = classify_menubar_item(top_item.as_ptr(), deadline);
        if skip {
            continue;
        }
        top_items.push(top_item);
    }

    // DFS stack pushed in reverse order so menu-bar order (App, File, Edit, ...) is searched first.
    let mut stack: Vec<(CfRef, usize)> = top_items.into_iter().rev().map(|el| (el, 1)).collect();
    let mut visited = 0usize;
    while let Some((el, depth)) = stack.pop() {
        if visited >= MAX_MENU_SHORTCUT_NODES || Instant::now() >= deadline {
            break;
        }
        visited += 1;
        if !apply_deadline_timeout(el.as_ptr(), deadline) {
            break;
        }
        if depth >= 3
            && let Ok(batch) = copy_batch(el.as_ptr(), attrs)
            && batch_string_checked(&batch, 0).ok().flatten().as_deref() == Some("AXMenuItem")
        {
            let title = batch_string_checked(&batch, 1).ok().flatten().unwrap_or_default();
            let enabled = batch_bool(&batch, 2);
            let cmd_char = batch_string_checked(&batch, 3).ok().flatten();
            let cmd_mods = batch_i64(&batch, 4);
            let cmd_vk = batch_i64(&batch, 5);
            let cmd_glyph = batch_i64(&batch, 6);
            if let Some(raw_sc) =
                menu_item_matches_shortcut(normalized, cmd_char.as_deref(), cmd_mods, cmd_vk, cmd_glyph)
            {
                if ax_element_pid_checked(el.as_ptr()).ok() != Some(pid) {
                    continue;
                }
                if let Some(reason) = blocked_menu_item_reason_in_mode("AXMenuItem", &title, Some(&raw_sc), mode) {
                    return MenuShortcutLookup::Blocked(reason.to_string());
                }
                if enabled == Some(true) {
                    return MenuShortcutLookup::Found { element: el, title };
                }
            }
        }
        if depth >= MAX_MENU_SHORTCUT_DEPTH {
            continue;
        }
        let max_children = if depth == 1 { 4 } else { 64 };
        let children = copy_ax_element_array_paged(el.as_ptr(), "AXChildren", max_children);
        for child in children.into_iter().rev() {
            if Instant::now() >= deadline {
                break;
            }
            if depth == 1
                && (!apply_deadline_timeout(child.as_ptr(), deadline)
                    || ax_element_pid_checked(child.as_ptr()).ok() != Some(pid)
                    || copy_ax_string(child.as_ptr(), "AXRole").as_deref() != Some("AXMenu"))
            {
                continue;
            }
            stack.push((child, depth + 1));
        }
    }

    MenuShortcutLookup::None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_requires_fresh_recipient_proof_after_two_timeouts() {
        for proof in [Ok(()), Err(ActionEffect::refused(RefusalCode::CoveredTarget, "focus changed"))] {
            let mut reads = 0;
            let result = verify_typing_probe(
                || {
                    reads += 1;
                    Err(PointProbeError::Ax("attribute batch", K_AX_ERROR_CANNOT_COMPLETE))
                },
                || proof.clone(),
            );
            assert_eq!(reads, 2);
            assert_eq!(result, proof);
        }
    }

    #[test]
    fn typing_never_recovers_a_refusal_invalid_handle_or_revocation() {
        let secure = ActionEffect::refused(RefusalCode::PasswordField, "secure field");
        let never = || panic!("unexpected recipient retry");
        assert_eq!(verify_typing_probe(|| Err(secure.clone().into()), never), Err(secure.clone()));
        let invalid = || Err(PointProbeError::Ax("attribute batch", K_AX_ERROR_INVALID_UI_ELEMENT));
        let result = verify_typing_probe(invalid, never);
        assert_eq!(result.err().and_then(|e| e.refusal_code()), Some(RefusalCode::StaleElement));

        let mut second = false;
        let result = verify_typing_probe(
            || {
                if std::mem::replace(&mut second, true) {
                    return Err(secure.clone().into());
                }
                Err(PointProbeError::Ax("attribute batch", K_AX_ERROR_CANNOT_COMPLETE))
            },
            never,
        );
        assert_eq!(result, Err(secure));

        let fence = crate::driver::RevocationFence::new();
        let _scope = super::super::fence::FenceScope::install(&fence);
        let mut reads = 0;
        let result = verify_typing_probe(
            || {
                reads += 1;
                fence.revoke();
                Err(PointProbeError::Ax("attribute batch", K_AX_ERROR_CANNOT_COMPLETE))
            },
            never,
        );
        assert_eq!(reads, 1);
        assert_eq!(result, fence.check());
    }

    #[test]
    fn transient_read_restarts_the_probe_once_under_one_deadline() {
        let mut deadlines = Vec::new();
        let result = verify_point_with_recovery(
            |deadline| {
                deadlines.push(deadline);
                if deadlines.len() == 1 {
                    Err(PointProbeError::Ax("ancestor walk", K_AX_ERROR_CANNOT_COMPLETE))
                } else {
                    Ok(PointProbe::Verified)
                }
            },
            || Ok(()),
        );
        assert!(result.is_ok());
        assert_eq!(deadlines.len(), 2);
        assert_eq!(deadlines[1] - deadlines[0], POINT_RECOVERY_BUDGET - POINT_PROBE_BUDGET);
    }

    #[test]
    fn retry_never_retries_a_policy_refusal_or_runs_after_revocation() {
        let covered = ActionEffect::refused(RefusalCode::CoveredTarget, "wrong window");
        assert_eq!(
            verify_point_with_recovery(|_| Err(covered.clone().into()), || panic!("policy refusal was retried")),
            Err(covered),
        );
        let revoked = ActionEffect::refused(RefusalCode::LeaseRevoked, "permission revoked");
        let mut calls = 0;
        assert_eq!(
            verify_point_with_recovery(
                |_| {
                    calls += 1;
                    Err(PointProbeError::Ax("hit-test", K_AX_ERROR_CANNOT_COMPLETE))
                },
                || Err(revoked.clone()),
            ),
            Err(revoked),
        );
        assert_eq!(calls, 1);
    }

    #[test]
    fn an_incomplete_probe_cannot_recover_without_a_live_hit() {
        let mut calls = 0;
        let result = verify_point_with_recovery(
            |_| {
                calls += 1;
                if calls == 1 {
                    Err(PointProbeError::Ax("ancestor walk", K_AX_ERROR_CANNOT_COMPLETE))
                } else {
                    Ok(PointProbe::NoHit)
                }
            },
            || Ok(()),
        );
        assert!(matches!(result, Err(ActionEffect::Refused { code: RefusalCode::StaleElement, .. })));
        assert_eq!(calls, 2);
    }

    #[test]
    fn invalid_ui_element_ax_error_maps_cleanly_to_stale_element_without_retry() {
        let eff = PointProbeError::Ax("attribute batch", K_AX_ERROR_INVALID_UI_ELEMENT).into_effect();
        assert_eq!(eff.refusal_code(), Some(RefusalCode::StaleElement));

        let mut calls = 0;
        let res = verify_point_with_recovery(
            |_| {
                calls += 1;
                Err(PointProbeError::Ax("hit-test", K_AX_ERROR_INVALID_UI_ELEMENT))
            },
            || panic!("invalid UI element (-25202) should fail closed immediately without retry"),
        );
        assert_eq!(calls, 1);
        assert!(matches!(res, Err(ActionEffect::Refused { code: RefusalCode::StaleElement, .. })));
    }

    #[test]
    fn blocked_virtual_key_beats_benign_printable_cmd_char() {
        // CmdChar = "a" (benign), CmdVirtualKey = 0x0C (ANSI 'q'), mods = 4 (Control+Cmd+Q = Lock Screen)
        let selected = select_menu_shortcut("AXMenuItem", Some("a"), Some(4), Some(0x0C), None);
        assert_eq!(selected.as_deref(), Some("Control_L+Super_L+q"));
        // Globally blocked Empty Trash (shift+cmd+backspace, vk=0x33, mods=1) beats clipboard-only shift+cmd+v
        let trash = select_menu_shortcut("AXMenuItem", Some("v"), Some(1), Some(0x33), None);
        assert_eq!(trash.as_deref(), Some("Shift_L+Super_L+backspace"));
    }

    #[test]
    fn mid_probe_invalid_ui_element_retries_once_and_never_weakens_security() {
        // Dynamic node destroyed after hit-test succeeded (`attribute batch` / `ancestor walk`):
        // restarts the entire probe once from scratch under the recovery budget.
        for stage in ["attribute batch", "ancestor walk", "PID verification"] {
            let mut calls = 0;
            let res = verify_point_with_recovery(
                |_| {
                    calls += 1;
                    if calls == 1 {
                        Err(PointProbeError::Ax(stage, K_AX_ERROR_INVALID_UI_ELEMENT))
                    } else {
                        Ok(PointProbe::Verified)
                    }
                },
                || Ok(()),
            );
            assert!(res.is_ok(), "stage {stage} should recover on single retry");
            assert_eq!(calls, 2);
        }

        // If the replacement node is a password field, the retry propagates `PasswordField` fail-closed.
        let mut pw_calls = 0;
        let pw_res = verify_point_with_recovery(
            |_| {
                pw_calls += 1;
                if pw_calls == 1 {
                    Err(PointProbeError::Ax("attribute batch", K_AX_ERROR_INVALID_UI_ELEMENT))
                } else {
                    Err(ActionEffect::refused(RefusalCode::PasswordField, "secure field").into())
                }
            },
            || Ok(()),
        );
        assert_eq!(pw_calls, 2);
        assert_eq!(pw_res.err().and_then(|e| e.refusal_code()), Some(RefusalCode::PasswordField));

        // A persistent mid-probe failure (invalid element or AX transport) stops after one retry and fails closed
        // as `StaleElement`, never as a password or chord refusal.
        for err in [K_AX_ERROR_INVALID_UI_ELEMENT, K_AX_ERROR_CANNOT_COMPLETE] {
            let mut persist_calls = 0;
            let persist_res = verify_point_with_recovery(
                |_| {
                    persist_calls += 1;
                    Err(PointProbeError::Ax("ancestor walk", err))
                },
                || Ok(()),
            );
            assert_eq!(persist_calls, 2);
            assert_eq!(persist_res.err().and_then(|e| e.refusal_code()), Some(RefusalCode::StaleElement));
        }
    }

    #[test]
    fn rebind_bounds_match_checks_overlap_shift_tolerance_and_rejects_distant_nodes() {
        let exp = Rect { x: 100.0, y: 200.0, width: 120.0, height: 30.0 };
        // Exact same / overlapping bounds pass.
        assert!(rebind_bounds_match(Some(exp), Some((160.0, 215.0)), Some(exp)));
        // Slightly shifted dynamic list row passes (40 pt shift <= max_shift 160).
        let shifted = Rect { x: 100.0, y: 240.0, width: 120.0, height: 30.0 };
        assert!(rebind_bounds_match(Some(exp), Some((160.0, 215.0)), Some(shifted)));
        // Distant unrelated button (400 pt away) is rejected.
        let distant = Rect { x: 520.0, y: 600.0, width: 120.0, height: 30.0 };
        assert!(!rebind_bounds_match(Some(exp), Some((160.0, 215.0)), Some(distant)));
        // Point-only rebind requires live bounds covering or immediately adjacent to point.
        assert!(rebind_bounds_match(None, Some((150.0, 210.0)), Some(exp)));
        assert!(!rebind_bounds_match(None, Some((150.0, 210.0)), Some(distant)));
        // Missing live bounds fails closed when expected geometry is known.
        assert!(!rebind_bounds_match(Some(exp), Some((160.0, 215.0)), None));
        // Point-less rebind (fast `whole=false` observe) defers to unique window-wide match.
        assert!(rebind_bounds_match(None, None, Some(distant)));
    }

    #[test]
    fn rebind_label_matching_is_exact_and_never_confuses_opposites() {
        assert!(labels_match_exact("Save", "Save"));
        assert!(labels_match_exact("  Save  ", "save"));
        assert!(labels_match_exact("Open   read-only\tattachment", "open read-only attachment"));
        assert!(!labels_match_exact("Don't Save", "Save"));
        assert!(!labels_match_exact("Save", "Don't Save"));
        assert!(!labels_match_exact("Don't Allow", "Allow"));
        assert!(!labels_match_exact("Allow", "Don't Allow"));
        assert!(!labels_match_exact("Book", "OK"));
        assert!(!labels_match_exact("OK", "Book"));
        assert!(!labels_match_exact("", ""));
        // Truncated labels ending with `…` (>= 12 normalized chars before `…`) match full live labels.
        assert!(labels_match_exact(
            "Ione Pell Oct 10, 4:08 PM NAR-773 bench amplifier repair invoice",
            "Ione Pell Oct 10, 4:08 PM NAR-773 bench amplifier…"
        ));
        assert!(labels_match_exact("Project Plan Q4 draft", "project   plan\t…"));
        assert!(labels_match_exact("123456789012 trailing text", "123456789012…"));
        // Short prefixes (< 12 normalized chars before `…`) and non-matching prefixes are rejected.
        assert!(!labels_match_exact("12345678901 trailing text", "12345678901…"));
        assert!(!labels_match_exact("short label trailing text", "   short   …"));
        assert!(!labels_match_exact("Save changes now", "Save…"));
        assert!(!labels_match_exact("Don't Save changes", "Save…"));
        assert!(!labels_match_exact("Actual Prefix Text here", "Other Prefix Text…"));
        assert_eq!(rebind_search_query("Ione Pell Oct 10, 4:08 PM…"), "Ione Pell Oct 10, 4:08 PM");
        assert_eq!(rebind_short_search_query("Ione Pell Oct 10, 4:08 PM"), Some("Ione Pell"));
        assert_eq!(rebind_short_search_query("Ione Pell"), None);
    }

    #[test]
    fn menu_item_shortcut_matching_respects_modifiers_and_fn_bit() {
        assert!(menu_item_matches_shortcut("cmd+s", Some("S"), Some(0), None, None).is_some());
        assert!(menu_item_matches_shortcut("cmd+z", Some("Z"), Some(0), None, None).is_some());
        assert!(menu_item_matches_shortcut("shift+cmd+z", Some("Z"), Some(1), None, None).is_some());
        assert!(menu_item_matches_shortcut("cmd+s", Some("S"), Some(1), None, None).is_none());
        assert!(menu_item_matches_shortcut("cmd+s", Some("S"), Some(1 << 3), None, None).is_none());
        assert!(menu_item_matches_shortcut("cmd+c", Some("C"), Some(1 << 4), None, None).is_none());
    }

    #[test]
    fn detached_hit_requires_onscreen_bounds_and_no_covering_same_pid_window() {
        let win = Rect { x: 350.0, y: 150.0, width: 1180.0, height: 780.0 };
        let sibling_aside = WindowOverlayRecord {
            window_id: 88,
            owner_pid: 42,
            layer: 0,
            bounds: Rect { x: 1233.0, y: 193.0, width: 285.0, height: 89.0 },
        };
        let covering_dialog = WindowOverlayRecord {
            window_id: 99,
            owner_pid: 42,
            layer: 0,
            bounds: Rect { x: 500.0, y: 200.0, width: 400.0, height: 220.0 },
        };
        let tiny_tooltip = WindowOverlayRecord {
            window_id: 100,
            owner_pid: 42,
            layer: 3,
            bounds: Rect { x: 640.0, y: 250.0, width: 40.0, height: 20.0 },
        };
        // Uncovered point inside on-screen window with non-overlapping sibling popup passes.
        assert!(detached_hit_belongs_to_unobscured_window(42, 62, (660.0, 268.0), Some(win), &[sibling_aside]));
        // Tiny non-window tooltip does not falsely block.
        assert!(detached_hit_belongs_to_unobscured_window(42, 62, (660.0, 268.0), Some(win), &[tiny_tooltip]));
        // Real same-PID dialog covering the point fails closed.
        assert!(!detached_hit_belongs_to_unobscured_window(42, 62, (660.0, 268.0), Some(win), &[covering_dialog]));
        // Off-screen / inactive-Space window (`None` bounds) fails closed.
        assert!(!detached_hit_belongs_to_unobscured_window(42, 62, (660.0, 268.0), None, &[]));
        // Point outside window bounds fails closed.
        assert!(!detached_hit_belongs_to_unobscured_window(42, 62, (100.0, 100.0), Some(win), &[]));
    }
}
