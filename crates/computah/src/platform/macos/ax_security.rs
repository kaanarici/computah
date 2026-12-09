//! Live macOS Accessibility security verification & menu-shortcut decoding:
//! fail-closed element/ancestor checks, pointer hit-tests, Apple menu-bar filtering, and
//! Carbon virtual-key/glyph shortcut resolution.

#![allow(unsafe_code, reason = "isolated macOS Accessibility security hit-test and CFTypeID FFI")]

use std::ptr;
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use crate::platform::planner::is_same_pid_foreground_target;
use crate::policy::{
    blocked_menu_item_reason_in_mode, is_apple_menu_label, is_menu_role, is_password_node, is_sensitive_field_label,
    is_text_input_role,
};
use crate::protocol::DeliveryMode;
use crate::receipt::{ActionEffect, RefusalCode};

use super::ax::{attached_sheet_window_ids, element_window_id};
use super::ax_filters::{
    apply_deadline_timeout, ax_element_pid_checked, batch_i64_checked, batch_optional_label_checked,
    batch_string_checked, batch_subrole_checked, copy_ax_raw, is_attr_settable,
};
use super::capture::query_above_window_records;
use super::cf_helpers::{ax_window_id, cf_array_from_refs, cf_string, cf_string_to_rust};
use super::fence::check_fence;
use super::ffi::{
    AXUIElementCopyAttributeValue, AXUIElementCopyElementAtPosition, AXUIElementCopyMultipleAttributeValues,
    AXUIElementCreateApplication, AXUIElementGetTypeID, AXUIElementRef, AXUIElementSetMessagingTimeout, CFGetTypeID,
    CFTypeRef, CfRef, K_AX_ERROR_CANNOT_COMPLETE, K_AX_ERROR_INVALID_UI_ELEMENT, K_AX_ERROR_NO_VALUE,
    K_AX_ERROR_SUCCESS,
};

const HIT_PARENT_TIMEOUT_SECS: f32 = 0.35;
const MAX_HIT_PARENT_HOPS: usize = 24;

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

fn verify_point_with_recovery(
    mut probe: impl FnMut(Instant) -> Result<PointProbe, PointProbeError>,
    before_retry: impl FnOnce() -> Result<(), ActionEffect>,
) -> Result<(), ActionEffect> {
    let start = Instant::now();
    match probe(start + POINT_PROBE_BUDGET) {
        Err(PointProbeError::Ax(_, K_AX_ERROR_CANNOT_COMPLETE)) if Instant::now() < start + POINT_RECOVERY_BUDGET => {
            // A busy app can interrupt a read before any input is sent. Redo the entire probe
            // under one hard budget so a refreshed hit is never combined with old ancestors.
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

/// Hit-test a pointer coordinate against `pid`'s live AX tree and verify the hit element, its
/// window identity (for non-menu hits), and up to 8 `AXParent` hops (checking password roles and
/// menu-item policy on ancestors without falsely blocking whole windows for sensitive page titles).
pub(super) fn check_live_point_target(
    pid: u32,
    expected_window_id: u64,
    pt: (f64, f64),
    mode: DeliveryMode,
) -> Result<(), ActionEffect> {
    verify_point_with_recovery(
        |deadline| check_live_point_target_once(pid, expected_window_id, pt, mode, deadline),
        check_fence,
    )
}

fn check_live_point_target_once(
    pid: u32,
    expected_window_id: u64,
    pt: (f64, f64),
    mode: DeliveryMode,
    deadline: Instant,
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
        let hit_wid = element_window_id(hit.as_ptr());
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
            let overlay_ok = resolved_wid.is_some_and(|wid| {
                let above = u32::try_from(expected_window_id).ok().map(query_above_window_records).unwrap_or_default();
                let sheets = attached_sheet_window_ids(pid, expected_window_id);
                is_same_pid_foreground_target(pid, expected_window_id, Some((pid, wid)), &above, &sheets)
            });
            if !overlay_ok {
                return Err(ActionEffect::refused(
                    RefusalCode::CoveredTarget,
                    format!(
                        "live pointer hit-test resolved window {resolved_wid:?}, not leased window {expected_window_id}"
                    ),
                )
                .into());
            }
        }
    }
    Ok(PointProbe::Verified)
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
    match check_live_element_probe(el, mode) {
        Err(PointProbeError::Ax(_, K_AX_ERROR_CANNOT_COMPLETE)) => {
            // A busy app can briefly fail a live AX batch with kAXErrorCannotComplete (-25204)
            // during layout or recalculation; retry once under the revocation fence, still failing
            // closed on any persistent error or security refusal.
            thread::sleep(LIVE_ELEMENT_RETRY_SETTLE);
            check_fence()?;
            check_live_element_probe(el, mode).map_err(PointProbeError::into_effect)
        }
        other => other.map_err(PointProbeError::into_effect),
    }
}

fn roles_match_ax(live_role: &str, expected_role: &str) -> bool {
    let norm = |r: &str| {
        let lower = r.trim().to_ascii_lowercase();
        lower.strip_prefix("ax").unwrap_or(&lower).to_string()
    };
    !live_role.trim().is_empty() && norm(live_role) == norm(expected_role)
}

fn live_label_matches_expected(el: AXUIElementRef, expected_label: &str) -> bool {
    let want = expected_label.trim();
    if want.is_empty() {
        return true;
    }
    let want_lower = want.to_ascii_lowercase();
    let want_prefix: String = want_lower.chars().take(24).collect();
    for attr in ["AXTitle", "AXDescription", "AXHelp", "AXValue"] {
        if let Ok(Some(raw)) = copy_ax_raw(el, attr)
            && let Some(val) = cf_string_to_rust(raw.as_ptr())
        {
            let got = val.trim().to_ascii_lowercase();
            if !got.is_empty()
                && (got == want_lower
                    || got.contains(&want_lower)
                    || want_lower.contains(&got)
                    || (want_prefix.len() >= 8 && got.contains(&want_prefix)))
            {
                return true;
            }
        }
    }
    false
}

/// Safely rebind an invalidated (`kAXErrorInvalidUIElement` / `-25202`) element handle in dynamic
/// web/Electron lists by hit-testing the snapshot's verified in-window center and verifying PID,
/// window ownership, live security policy, role, and label before returning the fresh `CfRef`.
pub(super) fn rebind_stale_ax_element(
    pid: u32,
    expected_window_id: u64,
    pt: (f64, f64),
    expected_role: &str,
    expected_label: &str,
    mode: DeliveryMode,
) -> Option<(CfRef, String)> {
    let pid_i32 = i32::try_from(pid).ok()?;
    let deadline = Instant::now() + Duration::from_millis(300);
    // SAFETY: Creates an owned AX application handle for `pid`.
    let app_el = CfRef::from_owned(unsafe { AXUIElementCreateApplication(pid_i32) })?;
    let hit = timed_point_hit(&app_el, pt, deadline).ok().flatten()?;
    let mut cur = hit;
    for _ in 0..5 {
        if ax_element_pid_checked(cur.as_ptr()).ok() != Some(pid) {
            return None;
        }
        if element_window_id(cur.as_ptr()) == Some(expected_window_id)
            && let Ok(live_role) = check_live_element_probe(cur.as_ptr(), mode)
            && roles_match_ax(&live_role, expected_role)
            && live_label_matches_expected(cur.as_ptr(), expected_label)
        {
            return Some((cur, live_role));
        }
        cur = copy_ax_parent_strict(cur.as_ptr(), deadline).ok().flatten()?;
    }
    None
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn persistent_ax_transport_failure_stops_after_one_retry() {
        let mut calls = 0;
        let result = verify_point_with_recovery(
            |_| {
                calls += 1;
                Err(PointProbeError::Ax("hit-test", K_AX_ERROR_CANNOT_COMPLETE))
            },
            || Ok(()),
        );
        assert!(matches!(result, Err(ActionEffect::Refused { code: RefusalCode::StaleElement, .. })));
        assert_eq!(calls, 2);
    }

    #[test]
    fn transient_ax_errors_never_map_to_password_or_blocked_chord() {
        let eff = PointProbeError::Ax("hit-test", K_AX_ERROR_CANNOT_COMPLETE).into_effect();
        assert_eq!(eff.refusal_code(), Some(RefusalCode::StaleElement));
        assert_ne!(eff.refusal_code(), Some(RefusalCode::PasswordField));
        assert_ne!(eff.refusal_code(), Some(RefusalCode::BlockedKeyChord));
        assert_eq!(MAX_HIT_PARENT_HOPS, 24);
    }

    #[test]
    fn invalid_ui_element_ax_error_maps_cleanly_to_stale_element_without_retry() {
        assert_eq!(K_AX_ERROR_INVALID_UI_ELEMENT, -25202);
        let eff = PointProbeError::Ax("attribute batch", K_AX_ERROR_INVALID_UI_ELEMENT).into_effect();
        assert_eq!(eff.refusal_code(), Some(RefusalCode::StaleElement));
        assert_ne!(eff.refusal_code(), Some(RefusalCode::PasswordField));
        assert_ne!(eff.refusal_code(), Some(RefusalCode::BlockedKeyChord));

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
}
