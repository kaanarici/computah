//! macOS background zero-focus-steal & foreground input dispatch with exact CGEvent fields
//! (`7=3` background-only, `41=self_pid`, `51/91/92=window_id`, paired `0`/`58` mouse event number),
//! mutation-scoped focus preservation, live dispatch-time AX geometry fallback, a fenced dispatch
//! path, and a drop guard that always releases a pressed mouse button.

#![allow(unsafe_code, reason = "isolated macOS CoreGraphics/AX input FFI")]

use std::ffi::c_void;
use std::ptr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::driver::ActionContext;
use crate::policy::normalize_key_chord;
use crate::protocol::{ActionKind, DeliveryMode, ElementSummary, MouseButton, Rect, ScrollDirection};
use crate::receipt::{ActionEffect, ReadbackEvidence, RefusalCode, TextWant, text_readback};

use super::ax::{
    check_live_element, check_live_point_target_hit, copy_ax_bool_or_int, copy_ax_string,
    read_checked_state, read_element_bounds, rebind_stale_ax_element, set_ax_timeout_secs,
};
use super::ax_actions::{
    action_definitely_unrun, button_in_window, check_element_not_occluded_by_modal, classify_scroll_readback, clear_grid_range,
    is_background_popup_trigger_role, is_element_in_modal, perform_ax_action_with_readback, perform_ax_set_value,
    perform_menu_press, perform_select_option, perform_select_text, perform_set_checked,
    perform_set_expanded, poll_toggle_or_selected_change, read_scroll_metric, try_select_via_parent_selected_children,
    try_selection_click, try_semantic_click,
};
use super::ax_filters::CheckedState;
use super::cf_helpers::{cf_string, frontmost_application_pid, optional_spis};
use super::fence::check_fence;
use super::ffi::{
    AXUIElementPerformAction, CGEventCreateCopy, CGEventCreateMouseEvent, CGEventGetIntegerValueField,
    CGEventPostToPid, CGEventRef, CGEventSetFlags, CGEventSetIntegerValueField, CGEventSetLocation,
    CGEventSourceCreate, CGPoint, CfRef, K_AX_ERROR_SUCCESS, K_CG_EVENT_FLAG_MASK_COMMAND, K_CG_EVENT_LEFT_MOUSE_DOWN,
    K_CG_EVENT_LEFT_MOUSE_DRAGGED, K_CG_EVENT_LEFT_MOUSE_UP, K_CG_EVENT_MOUSE_ENTERED, K_CG_EVENT_MOUSE_MOVED,
    K_CG_EVENT_OTHER_MOUSE_DOWN, K_CG_EVENT_OTHER_MOUSE_UP, K_CG_EVENT_RIGHT_MOUSE_DOWN, K_CG_EVENT_RIGHT_MOUSE_UP,
    K_CG_EVENT_SOURCE_STATE_HID_SYSTEM, K_CG_EVENT_SOURCE_UNIX_PROCESS_ID, K_CG_EVENT_SOURCE_USER_DATA,
    K_CG_EVENT_WINDOW_ID, COMPUTAH_SYNTHETIC_EVENT_MAGIC,
    K_CG_MOUSE_BUTTON_CENTER, K_CG_MOUSE_BUTTON_LEFT, K_CG_MOUSE_BUTTON_RIGHT, K_CG_MOUSE_EVENT_BUTTON_NUMBER,
    K_CG_MOUSE_EVENT_CLICK_STATE, K_CG_MOUSE_EVENT_DELTA_X, K_CG_MOUSE_EVENT_DELTA_Y, K_CG_MOUSE_EVENT_NUMBER,
    K_CG_MOUSE_EVENT_PAIR_NUMBER, K_CG_MOUSE_EVENT_SUBTYPE, K_CG_MOUSE_EVENT_WINDOW_UNDER_POINTER,
    K_CG_MOUSE_EVENT_WINDOW_UNDER_POINTER_CAN_HANDLE, K_CG_MOUSE_SUBTYPE_TOUCH,
};
use super::focus::{BackgroundFocusScope, MakeKeyState, restore_user_z_order_if_jumped};
use super::keyboard::{
    acquire_keyboard_target, modifiers_to_cg_flags, post_key_chord, post_key_pair, post_unicode_text,
    post_unicode_text_acquired,
};
use super::objc_rt::{AutoreleasePool, ensure_appkit_loaded, objc_class, objc_msgSend, objc_sel};
use super::paste::perform_paste;
use super::pointer::{perform_drag, post_scroll_event};
use super::verify::{
    ensure_foreground_mouse_target, focused_is_virtual_table_container, perform_window_op, recheck_keyboard_recipient,
};

static NEXT_MOUSE_EVENT_NUMBER: AtomicI64 = AtomicI64::new(1);

/// `kCGEventSourceStatePrivate` (`CGEventTypes.h`): isolates synthetic keyboard/mouse/scroll
/// events from the user's live physical HID modifier and button state.
const K_CG_EVENT_SOURCE_STATE_PRIVATE: i32 = -1;

/// Create a private `CGEventSourceRef` so synthetic events never inherit physical HID modifiers
/// held by the user in another app, falling back to `HID_SYSTEM` only if private creation fails.
pub(super) unsafe fn create_synthetic_event_source() -> Option<CfRef> {
    // SAFETY: `CGEventSourceCreate` returns a newly owned (+1) `CGEventSourceRef` or NULL.
    unsafe {
        CfRef::from_owned(CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_PRIVATE).cast_const())
            .or_else(|| CfRef::from_owned(CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM).cast_const()))
    }
}

/// Monotonically allocate the next mouse event number shared by paired down/drag/up events.
#[must_use]
pub fn next_mouse_event_number() -> i64 {
    NEXT_MOUSE_EVENT_NUMBER.fetch_add(1, Ordering::Relaxed)
}

/// Snapshot of CGEvent integer fields constructed for a mouse event (used in live verification tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MouseEventFieldSnapshot {
    pub field_0_mouse_event_number: i64,
    pub field_7_subtype: i64,
    pub field_41_source_pid: i64,
    pub field_51_window_id: i64,
    pub field_58_event_number: i64,
    pub field_91_under_pointer: i64,
    pub field_92_can_handle: i64,
}

/// Construct a real `CGEventRef` for testing field stamping without posting it to the OS.
#[must_use]
pub fn inspect_mouse_event_fields_for_test(
    window_id: u64,
    win_bounds: Rect,
    event_type: u32,
    button: u32,
    pt: (f64, f64),
    event_number: Option<i64>,
    mode: DeliveryMode,
) -> Option<MouseEventFieldSnapshot> {
    let ev = build_mouse_event(window_id, win_bounds, event_type, button, pt, 1, 0, event_number, None, mode).ok()?;
    let field = |f: u32| {
        // SAFETY: `ev` is an owned live CGEventRef.
        unsafe { CGEventGetIntegerValueField(ev.as_mut_ptr(), f) }
    };
    Some(MouseEventFieldSnapshot {
        field_0_mouse_event_number: field(K_CG_MOUSE_EVENT_NUMBER),
        field_7_subtype: field(K_CG_MOUSE_EVENT_SUBTYPE),
        field_41_source_pid: field(K_CG_EVENT_SOURCE_UNIX_PROCESS_ID),
        field_51_window_id: field(K_CG_EVENT_WINDOW_ID),
        field_58_event_number: field(K_CG_MOUSE_EVENT_PAIR_NUMBER),
        field_91_under_pointer: field(K_CG_MOUSE_EVENT_WINDOW_UNDER_POINTER),
        field_92_can_handle: field(K_CG_MOUSE_EVENT_WINDOW_UNDER_POINTER_CAN_HANDLE),
    })
}

/// Resolve a point from snapshot coordinates, falling back to live `AXPosition`+`AXSize` on the
/// retained `AXUIElementRef` when fast `whole == false` observe omitted element geometry. Both the
/// snapshot point and the live fallback pass the same finite, in-window `contained_point` check.
fn resolve_point_or_live_bounds(
    resolved_point: Option<(f64, f64)>,
    ax_element: Option<&CfRef>,
    win_bounds: Rect,
) -> Option<(f64, f64)> {
    resolved_point.and_then(|pt| win_bounds.contained_point(pt)).or_else(|| {
        let live = ax_element.and_then(|el| read_element_bounds(el.as_ptr()))?.center();
        win_bounds.contained_point(live)
    })
}

/// Enter the background focus guard when delivering in background mode.
pub(super) fn background_scope(
    mode: DeliveryMode,
    pid: u32,
    window_id: u64,
    key_focus: bool,
) -> Result<Option<BackgroundFocusScope>, ActionEffect> {
    if mode == DeliveryMode::Background {
        BackgroundFocusScope::enter(pid, window_id, key_focus).map(Some)
    } else {
        Ok(None)
    }
}

fn dispatch_ax_scroll_pages(amount: f64, mut perform: impl FnMut() -> i32) -> Result<bool, ActionEffect> {
    let pages = amount.round().clamp(1.0, 20.0) as u32;
    for delivered in 0..pages {
        if let Err(eff) = check_fence() {
            return if delivered == 0 {
                Err(eff)
            } else {
                Err(ActionEffect::partial(delivered, "scroll interrupted after page delivery")
                    .unwrap_or_else(|err| ActionEffect::unverifiable(err.to_string())))
            };
        }
        let rc = perform();
        if rc == K_AX_ERROR_SUCCESS {
            continue;
        }
        if !action_definitely_unrun(rc) {
            return Err(ActionEffect::unverifiable(format!(
                "AX scroll returned AXError {rc} after {delivered} accepted page requests; observe before retrying"
            )));
        }
        if delivered == 0 {
            return Ok(false);
        }
        return Err(ActionEffect::partial(delivered, "remaining AX scroll pages were not sent")
            .unwrap_or_else(|err| ActionEffect::unverifiable(err.to_string())));
    }
    Ok(true)
}

/// Verify `el` is still live and policy-clean; if it was invalidated (`StaleElement` / `-25202`)
/// by a dynamic DOM/Electron/GTK/AppKit re-render, safely rebind (with one brief 35 ms settle
/// retry when an in-flight Electron/Chromium DOM frame hasn't finished swapping yet).
fn resolve_live_or_rebind(
    pid: u32,
    window_id: u64,
    win_bounds: Rect,
    el: &CfRef,
    explicit_pt: Option<(f64, f64)>,
    summary: Option<&ElementSummary>,
    mode: DeliveryMode,
) -> Result<(CfRef, String), ActionEffect> {
    set_ax_timeout_secs(el.as_ptr(), 0.25);
    match check_live_element(el.as_ptr(), mode) {
        Ok(role) => Ok((el.clone(), role)),
        Err(eff) if eff.refusal_code() == Some(RefusalCode::StaleElement) => {
            match try_mid_dispatch_rebind(pid, window_id, win_bounds, explicit_pt, None, summary.map(|s| (s, el)), mode)? {
                Some((fresh, role)) => Ok((fresh, role)),
                None => Err(eff),
            }
        }
        Err(eff) => Err(eff),
    }
}

fn verify_rebound_identity(role: &str, original: &CfRef, fresh: &CfRef) -> Result<(), ActionEffect> {
    // Matching labels and bounds locate a candidate, but cannot identify a replacement row.
    if !super::verify::same_element(original, fresh) {
        return Err(ActionEffect::refused(
            RefusalCode::StaleElement,
            format!("stale {role}, read the window and re-find the intended control"),
        ));
    }
    Ok(())
}

/// Attempt a safe rebind when an already-verified handle went stale (`StaleElement` / `-25202`)
/// mid-dispatch (between pre-check and the AX call), retrying once after a brief 35 ms settle for
/// dynamic Chromium/Electron re-renders.
fn try_mid_dispatch_rebind(
    pid: u32,
    window_id: u64,
    win_bounds: Rect,
    explicit_pt: Option<(f64, f64)>,
    live_bounds: Option<Rect>,
    target: Option<(&ElementSummary, &CfRef)>,
    mode: DeliveryMode,
) -> Result<Option<(CfRef, String)>, ActionEffect> {
    let Some((summary, original)) = target else {
        return Ok(None);
    };
    let expected_bounds = summary.bounds.or(live_bounds);
    let pt = explicit_pt.or_else(|| expected_bounds.and_then(|r| win_bounds.contained_point(r.center())));
    for attempt in 0..2 {
        if attempt > 0 {
            check_fence()?;
            thread::sleep(Duration::from_millis(35));
            check_fence()?;
        }
        let rebound =
            rebind_stale_ax_element(pid, window_id, pt, expected_bounds, &summary.role, &summary.label, mode)?;
        if let Some((ref fresh, _)) = rebound {
            verify_rebound_identity(&summary.role, original, fresh)?;
            set_ax_timeout_secs(fresh.as_ptr(), 0.25);
            return Ok(rebound);
        }
    }
    Ok(None)
}

fn show_ui(el: &CfRef, action: &str) -> Result<(), ActionEffect> {
    let name = cf_string(action).ok_or_else(|| crate::platform::hover::unavailable("Cannot allocate AX action", None))?;
    check_fence()?;
    // SAFETY: the AX handle and CFString are retained for this call.
    let rc = unsafe { AXUIElementPerformAction(el.as_ptr(), name.as_ptr()) };
    if rc != K_AX_ERROR_SUCCESS {
        return Err(crate::platform::hover::unavailable(&format!("{action} returned AXError {rc}"), None));
    }
    Ok(())
}

pub(super) fn end_hover(driver: &super::MacOsDriver, lease: &str) {
    let previous = driver.alternate_ui.lock().ok().and_then(|mut items| items.remove(lease));
    if let Some(el) = previous
        && super::ax_actions::advertises(el.as_ptr(), "AXShowDefaultUI")
    {
        drop(show_ui(&el, "AXShowDefaultUI"));
    }
}

fn background_hover(
    driver: &super::MacOsDriver,
    ctx: &ActionContext<'_>,
    target: &MouseTarget,
    pt: (f64, f64),
    element: Option<&CfRef>,
) -> ActionEffect {
    use super::ax_actions::advertises;
    use super::ax_filters::{ax_element_pid, copy_ax_ui_element};
    use crate::platform::hover;

    let lease = &ctx.lease.lease_id;
    end_hover(driver, lease);
    let mut node = match element {
        Some(el) => Some(el.clone()),
        None if ctx.resolved_element.is_some() => {
            return ActionEffect::refused(RefusalCode::StaleElement, "hover element is no longer retained");
        }
        None => match check_live_point_target_hit(target.pid, target.window_id, pt, target.mode) {
            Ok(hit) => hit.map(|(el, _)| el),
            Err(e) => return e,
        },
    };
    let mut help = None;
    let mut alternate = None;
    for _ in 0..8 {
        let Some(el) = node else { break };
        let ptr = el.as_ptr();
        if ax_element_pid(ptr) != Some(target.pid) || super::ax::element_window_id(ptr) != Some(target.window_id) {
            break;
        }
        let role = match check_live_element(ptr, target.mode) {
            Ok(role) => role,
            Err(e) => return e,
        };
        if matches!(role.as_str(), "AXWindow" | "AXApplication" | "AXWebArea") { break; }
        if help.is_none() {
            help = copy_ax_string(ptr, "AXHelp").or_else(|| copy_ax_string(ptr, "AXToolTip"));
        }
        if advertises(ptr, "AXShowAlternateUI") {
            alternate = Some(el);
            break;
        }
        node = copy_ax_ui_element(ptr, "AXParent");
    }
    hover::verify(driver, ctx, pt, help.as_deref(), || {
        if let Some(el) = alternate {
            let ptr = el.as_ptr();
            if ax_element_pid(ptr) != Some(target.pid) || super::ax::element_window_id(ptr) != Some(target.window_id) {
                return Err(ActionEffect::refused(RefusalCode::StaleElement, "hover target changed windows"));
            }
            check_live_element(ptr, target.mode)?;
            show_ui(&el, "AXShowAlternateUI")?;
            if let Ok(mut items) = driver.alternate_ui.lock() {
                items.insert(lease.clone(), el);
            }
            return Ok(());
        }
        check_live_point_target_hit(target.pid, target.window_id, pt, target.mode)?;
        post_background_mouse_entered(target, pt, &driver.last_self_input)?;
        target.post(K_CG_EVENT_MOUSE_MOVED, K_CG_MOUSE_BUTTON_LEFT, pt, 0, 0, None, &driver.last_self_input)
    })
}

/// Dispatch an action using background semantic AX / `CGEventPostToPid` or explicit foreground HID.
pub(super) fn dispatch_action(
    driver: &super::MacOsDriver,
    ctx: &ActionContext<'_>,
    primary: Option<&super::ax::RetainedElement>,
    secondary: Option<&super::ax::RetainedElement>,
) -> ActionEffect {
    let last_self_input = &driver.last_self_input;
    let make_key = &driver.make_key;
    if let Err(eff) = check_fence() {
        return eff;
    }
    if let Err(eff) = super::settings::check(ctx, [primary, secondary].map(|item| item.map(|item| &item.handle))) {
        return eff;
    }
    let mode = ctx.delivery_mode;
    let pid = ctx.lease.app.pid;
    let window_id = ctx.snapshot.window_id;
    let win_bounds = ctx.snapshot.window_bounds;

    // Reset any tiny leftover timeout from the observe walk (as low as 1 ms) to a clean 0.25 s read
    // timeout before dispatch-time live security checks, and capture the verified live primary role.
    // If a dynamic web/Electron/GTK/AppKit UI invalidated either handle (`StaleElement` / `-25202`),
    // safely rebind once (verifying PID, window, security policy, role, label, bounds) before failing closed.
    let text_stamp = primary.and_then(|item| item.text_stamp);
    let resolve = |item: &super::ax::RetainedElement, point, summary| {
        let (live, role) = resolve_live_or_rebind(pid, window_id, win_bounds, &item.handle, point, summary, mode)?;
        if let Some(expected) = item.table_stamp {
            let table = match role.as_str() {
                "AXTextField" => super::ax_filters::copy_ax_ui_element(live.as_ptr(), "AXParent")
                    .filter(|parent| matches!(copy_ax_string(parent.as_ptr(), "AXRole").as_deref(), Some("AXTable" | "AXGrid"))),
                "AXTable" | "AXGrid" => Some(live.clone()),
                _ => None,
            };
            let title = table.and_then(|parent| copy_ax_string(parent.as_ptr(), "AXTitle"));
            if title.as_deref().map(super::ax::text_stamp) != Some(expected) {
                return Err(ActionEffect::refused(RefusalCode::StaleElement, "The table changed. Read the current sheet before editing."));
            }
        }
        Ok((live, role))
    };
    let mut primary_result = primary.map(|item| resolve(item, ctx.resolved_point, ctx.resolved_element)).transpose();
    if matches!(ctx.kind, ActionKind::Click { .. })
        && let Some(summary) = ctx.resolved_element
        && summary.role == "AXButton" && ctx.snapshot.root_kind == crate::protocol::RootKind::Window
    {
        let Some(item) = primary else {
            return ActionEffect::refused(RefusalCode::StaleElement, "button handle no longer retained");
        };
        let attached = |el: &CfRef| item.button_root.as_ref().is_some_and(|root| button_in_window(el, pid, root));
        if let Ok(Some((el, _))) = &primary_result && !attached(el) {
            primary_result = Err(ActionEffect::refused(RefusalCode::StaleElement, "stale button, re-find it in its window"));
        }
        // Before any delivery only. Never replay a possibly delivered click or switch a point target.
        if matches!(ctx.kind, ActionKind::Click { button: MouseButton::Left, click_count: 1, modifiers, .. } if modifiers.is_empty())
            && primary_result.as_ref().err().and_then(ActionEffect::refusal_code) == Some(RefusalCode::StaleElement)
            && let Some(el) = super::ax::refreshed_button(pid, window_id, item, &summary.label)
            && attached(&el)
        {
            match check_live_element(el.as_ptr(), mode) {
                Ok(role) if role == summary.role => primary_result = Ok(Some((el, role))),
                Err(effect) => return effect,
                _ => {}
            }
        }
    }
    let primary_owned = match primary_result {
        Ok(target) => target,
        Err(effect) => return effect,
    };
    let secondary_owned = match secondary.map(|item| resolve(item, ctx.secondary_point, ctx.secondary_element)).transpose() {
        Ok(target) => target,
        Err(effect) => return effect,
    };
    let ax_element = primary_owned.as_ref().map(|(handle, _)| handle);
    let live_primary_role = primary_owned.as_ref().map(|(_, role)| role.as_str());
    let secondary_ax_element = secondary_owned.as_ref().map(|(handle, _)| handle);

    // Protect ALL element-targeted mutations (not only AXButton) from silently acting behind an
    // attached modal sheet, covering same-app panel, or in-window modal dialog/overlay.
    let mut live_primary_bounds = None;
    if matches!(
        ctx.kind,
        ActionKind::SetValue { .. }
            | ActionKind::SelectOption { .. }
            | ActionKind::SetChecked { .. }
            | ActionKind::SetExpanded { .. }
            | ActionKind::SelectText { .. }
            | ActionKind::TypeText { .. }
            | ActionKind::PressKey { .. }
            | ActionKind::Paste { .. }
            | ActionKind::Click { .. }
            | ActionKind::Hover { .. }
            | ActionKind::SecondaryAction { .. }
    ) && let (Some(el), Some(summary)) = (ax_element, ctx.resolved_element)
    {
        let role_str = live_primary_role.unwrap_or(summary.role.as_str());
        match check_element_not_occluded_by_modal(el, summary.element_id, role_str, ctx) {
            Ok(bounds) => live_primary_bounds = bounds,
            Err(eff) => return eff,
        }
        let moves_cursor = match ctx.kind {
            ActionKind::Click { modifiers, .. } => modifiers.is_empty(),
            ActionKind::SetValue { .. } | ActionKind::TypeText { .. } | ActionKind::PressKey { .. } | ActionKind::Paste { .. } => true,
            _ => false,
        };
        if moves_cursor && let Err(effect) = clear_grid_range(el.as_ptr()) {
            return effect;
        }
    }

    let rebind_primary_once = || {
        if primary.is_some_and(|item| item.table_stamp.is_some()) { return Ok(None); }
        try_mid_dispatch_rebind(
            pid, window_id, win_bounds, ctx.resolved_point, live_primary_bounds,
            ctx.resolved_element.zip(ax_element), mode,
        )
    };

    let popup_target = MouseTarget { pid, window_id, win_bounds, mode };
    let point = |p, el| resolve_point_or_live_bounds(p, el, win_bounds);
    // A combo box takes text through its inner editor. Focus on the box itself reaches nothing.
    let combo_editor = |el: &CfRef| -> Result<Option<CfRef>, ActionEffect> {
        let Some(editor) = primary.and_then(|item| item.editor.as_ref()) else { return Ok(None) };
        set_ax_timeout_secs(editor.as_ptr(), 0.25);
        let parent = super::ax_filters::copy_ax_ui_element(editor.as_ptr(), "AXParent");
        if live_primary_role != Some("AXComboBox") || super::ax::element_window_id(editor.as_ptr()) != Some(window_id)
            || !parent.is_some_and(|parent| super::verify::same_element(&parent, el))
            || copy_ax_string(editor.as_ptr(), "AXRole").as_deref() != Some("AXTextArea")
        {
            return Err(ActionEffect::refused(RefusalCode::StaleSnapshot, "Combo editor changed since the read. Read it again."));
        }
        Ok(Some(editor.clone()))
    };
    let stale = |id: u32| ActionEffect::refused(RefusalCode::StaleElement, format!("element [{id}] handle is no longer retained"));

    match ctx.kind {
        ActionKind::SetValue { target, value } => {
            let Some(el) = ax_element else { return stale(target.element_id); };
            let mut active_el = el.clone();
            // An address box follows the cursor, so its text may differ from the read when a whole jump replaces it.
            let text_stamp = text_stamp.filter(|_| !(is_jump(value)
                && copy_ax_string(el.as_ptr(), "AXValue").is_some_and(|now| is_cell_address(&now))));
            let set = |element: &CfRef| perform_ax_set_value(element.as_ptr(), target.element_id, value, mode, text_stamp);
            let embedded = match combo_editor(el) {
                Ok(editor) => editor,
                Err(effect) => return effect,
            };
            if let Some(editor) = &embedded {
                if text_stamp.is_some() && copy_ax_string(el.as_ptr(), "AXValue").as_deref().map(super::ax::text_stamp) != text_stamp {
                    return ActionEffect::refused(RefusalCode::StaleSnapshot, "Combo editor changed since the read. Read it again.");
                }
                active_el = editor.clone();
            }
            let chromium = ctx.resolved_element.filter(|_| embedded.is_none() && super::ax::is_chromium_or_electron_pid(pid));
            if let Some(summary) = chromium.filter(|summary| summary.role == "AXDateField") {
                let Some(parts) = date_parts(el, value) else {
                    return ActionEffect::refused(
                        RefusalCode::InvalidAction,
                        "Give a date as YYYY-MM-DD, or type into its day, month and year fields.",
                    );
                };
                for (part, digits) in &parts {
                    let typed = fallback_set_value_via_keys(
                        pid, window_id, win_bounds, part, summary, digits, None, mode, last_self_input, make_key,
                        ActionEffect::suspected_noop("The date field did not take the caret."),
                    );
                    if !typed.is_confirmed() {
                        return typed;
                    }
                }
                return ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
                    element_id: target.element_id,
                    observed_value: value.clone(),
                    expected_value: Some(value.clone()),
                });
            }
            // Chromium writes AXValue into a rich text box without telling the page, so an editor would lose the text.
            // Real keys do tell it. An empty box looks like a plain text area until it holds something.
            let rich = |el: &CfRef| chromium.is_some_and(|summary| summary.role == "AXTextArea") && holds_rich_text(el);
            let unheard = || ActionEffect::suspected_noop("The page did not take the text.");
            let mut ax_effect = if rich(el) { unheard() } else { set(&active_el) };
            if embedded.is_none() && ax_effect.refusal_code() == Some(RefusalCode::StaleElement) {
                match rebind_primary_once() {
                    Ok(Some((fresh, _))) => {
                        active_el = fresh;
                        ax_effect = set(&active_el);
                    }
                    Ok(None) => {}
                    Err(sec_eff) => return sec_eff,
                }
            }
            if ax_effect.refusal_code().is_none() && rich(&active_el) {
                ax_effect = unheard();
            }
            // A one-line field takes everything but the line break at the end, which was meant as Return.
            let wants_return = |effect: &ActionEffect, el: &CfRef| {
                matches!(effect, ActionEffect::Partial { .. } | ActionEffect::SuspectedNoop { .. })
                    && value.strip_suffix('\n').is_some_and(|line| !line.is_empty() && !line.contains(['\n', '\r'])
                        && copy_ax_string(el.as_ptr(), "AXValue").as_deref() == Some(line))
            };
            let press_return = |el: &CfRef| post_key_chord(pid, window_id, win_bounds, "return", mode, last_self_input, make_key, Some(el));
            if !rich(&active_el) && wants_return(&ax_effect, &active_el) {
                return press_return(&active_el);
            }
            if matches!(ax_effect, ActionEffect::SuspectedNoop { .. })
                && let Some(summary) = ctx.resolved_element
            {
                ax_effect = fallback_set_value_via_keys(
                    pid, window_id, win_bounds, &active_el, summary, value,
                    point(ctx.resolved_point.filter(|_| embedded.is_none()), Some(&active_el)), mode, last_self_input, make_key, ax_effect,
                );
            }
            if matches!(ax_effect, ActionEffect::Partial { .. }) && wants_return(&ax_effect, &active_el) {
                return press_return(&active_el);
            }
            ax_effect
        }
        ActionKind::SelectOption { target, value } => {
            let Some(el) = ax_element else { return stale(target.element_id); };
            let select = |item: &CfRef| perform_select_option(item, target.element_id, value, &popup_target, last_self_input, text_stamp);
            let eff = select(el);
            if eff.refusal_code() != Some(RefusalCode::StaleElement) { return eff; }
            match rebind_primary_once() {
                Ok(Some((fresh, _))) => select(&fresh),
                Ok(None) => eff,
                Err(refusal) => refusal,
            }
        }
        ActionKind::SecondaryAction { target, action_name } => {
            let Some(el) = ax_element else { return stale(target.element_id); };
            if mode == DeliveryMode::Background && action_name == "AXShowMenu" {
                return ActionEffect::refused(
                    RefusalCode::BackgroundUnavailable,
                    "secondary_action(AXShowMenu) opens a modal menu that steals user focus in background mode; \
                     use select(ref, value) for pop-up menus or call foreground() first",
                );
            }
            let _scope = match background_scope(mode, pid, window_id, false) {
                Ok(scope) => scope,
                Err(eff) => return eff,
            };
            let eff = perform_ax_action_with_readback(el.as_ptr(), target.element_id, action_name);
            if eff.refusal_code() == Some(RefusalCode::StaleElement) {
                match rebind_primary_once() {
                    Ok(Some((fresh, _))) => {
                        return perform_ax_action_with_readback(fresh.as_ptr(), target.element_id, action_name);
                    }
                    Ok(None) => {}
                    Err(sec_eff) => return sec_eff,
                }
            }
            eff
        }
        ActionKind::SetChecked { target, checked } => {
            let Some(el) = ax_element else { return stale(target.element_id); };
            let mut active_el = el.clone();
            let mut eff = perform_set_checked(active_el.as_ptr(), target.element_id, *checked);
            if eff.refusal_code() == Some(RefusalCode::StaleElement) {
                match rebind_primary_once() {
                    Ok(Some((fresh, _))) => {
                        active_el = fresh;
                        eff = perform_set_checked(active_el.as_ptr(), target.element_id, *checked);
                    }
                    Ok(None) => {}
                    Err(sec_eff) => return sec_eff,
                }
            }
            if matches!(eff, ActionEffect::SuspectedNoop { .. })
                && let (Some(pt), Some(summary)) = (point(ctx.resolved_point, Some(&active_el)), ctx.resolved_element)
                && matches!(read_checked_state(active_el.as_ptr()), Some(CheckedState::Checked | CheckedState::Unchecked))
            {
                let target_mouse = MouseTarget { pid, window_id, win_bounds, mode };
                return perform_pointer_click(
                    &target_mouse,
                    pt,
                    MouseButton::Left,
                    1,
                    0,
                    last_self_input,
                    make_key,
                    Some((&active_el, summary)),
                );
            }
            eff
        }
        ActionKind::SetExpanded { target, expanded } => {
            let Some((el, role)) = &primary_owned else { return stale(target.element_id); };
            let expand = |item: &CfRef, role: &str| perform_set_expanded(item, target.element_id, *expanded, role, &popup_target, last_self_input);
            let eff = expand(el, role);
            if eff.refusal_code() == Some(RefusalCode::StaleElement) {
                match rebind_primary_once() {
                    Ok(Some((fresh, role))) => return expand(&fresh, &role),
                    Ok(None) => {}
                    Err(sec_eff) => return sec_eff,
                }
            }
            eff
        }
        ActionKind::SelectText { target, text, prefix, suffix, mode: selection_mode } => {
            let Some(el) = ax_element else { return stale(target.element_id); };
            let eff = perform_select_text(
                el.as_ptr(),
                target.element_id,
                text,
                prefix.as_deref(),
                suffix.as_deref(),
                *selection_mode,
                mode,
            );
            if eff.refusal_code() == Some(RefusalCode::StaleElement) {
                match rebind_primary_once() {
                    Ok(Some((fresh, _))) => {
                        return perform_select_text(
                            fresh.as_ptr(),
                            target.element_id,
                            text,
                            prefix.as_deref(),
                            suffix.as_deref(),
                            *selection_mode,
                            mode,
                        );
                    }
                    Ok(None) => {}
                    Err(sec_eff) => return sec_eff,
                }
            }
            eff
        }
        ActionKind::Click { button, click_count, modifiers, .. } => {
            if mode == DeliveryMode::Background
                && let Some(summary) = ctx.resolved_element
                && is_background_popup_trigger_role(&summary.role)
            {
                return ActionEffect::refused(
                    RefusalCode::BackgroundUnavailable,
                    format!(
                        "{} [{}] would take focus. Use select(ref, value) or foreground().",
                        summary.role, summary.element_id
                    ),
                );
            }
            let mut active_el = ax_element.cloned();
            if *button == MouseButton::Left
                && *click_count == 1
                && modifiers.is_empty()
                && let (Some(el), Some(summary)) = (active_el.as_ref(), ctx.resolved_element)
            {
                if mode == DeliveryMode::Background {
                    let role_str = live_primary_role.unwrap_or(summary.role.as_str());
                    let user_pid = frontmost_application_pid().filter(|&u| u != pid && u != std::process::id());
                    let clicked_in_modal = role_str == "AXButton"
                        && (is_element_in_modal(el.as_ptr())
                            || super::capture::find_nonnegative_layer_window_by_id(pid, window_id)
                                .ok()
                                .flatten()
                                .is_some_and(|w| w.layer > 0));
                    let _menu_scope = if role_str == "AXMenuBarItem" {
                        match background_scope(mode, pid, window_id, false) {
                            Ok(scope) => scope,
                            Err(eff) => return eff,
                        }
                    } else {
                        None
                    };
                    let mut semantic_res = try_semantic_click(el.as_ptr(), summary.element_id, role_str);
                    if semantic_res.as_ref().and_then(ActionEffect::refusal_code) == Some(RefusalCode::StaleElement) {
                        match rebind_primary_once() {
                            Ok(Some((fresh, fresh_role))) => {
                                active_el = Some(fresh);
                                if let Some(ref fresh_el) = active_el {
                                    semantic_res =
                                        try_semantic_click(fresh_el.as_ptr(), summary.element_id, &fresh_role);
                                }
                            }
                            Ok(None) => {}
                            Err(sec_eff) => return sec_eff,
                        }
                    }
                    if let Some(effect) = semantic_res {
                        if let Some(u_pid) = user_pid {
                            restore_user_z_order_if_jumped(u_pid, pid, window_id);
                            if clicked_in_modal && check_fence().is_ok() {
                                // Dismissing an AppKit NSAlert sheet can order its parent window
                                // forward on the next run-loop turn; re-check Z-order once.
                                thread::sleep(Duration::from_millis(25));
                                restore_user_z_order_if_jumped(u_pid, pid, window_id);
                            }
                        }
                        // Some non-Cocoa toolkits (e.g. custom tab bars exposed as AXRadioButton
                        // or custom checkboxes) ignore AXPress or return an AXError without changing state.
                        // When live readback proves neither AXValue nor AXSelected changed, fall back to a
                        // pointer click cleanly.
                        let toggle_or_tab_noop = matches!(effect, ActionEffect::SuspectedNoop { .. })
                            && (summary.role.contains("Radio")
                                || summary.role.contains("CheckBox")
                                || matches!(summary.role.as_str(), "AXTab" | "AXTabButton"))
                            && point(ctx.resolved_point, active_el.as_ref()).is_some();
                        if !toggle_or_tab_noop {
                            return effect;
                        }
                    } else if let Some(ref cur_el) = active_el && primary.is_none_or(|item| item.table_stamp.is_none()) {
                        // For non-pressable grid/list items (e.g. virtual spreadsheet cells inside
                        // an AXTable), prefer standard `AXSelectedChildren = [el]` on the direct
                        // container when settable so background selection works even in toolkits
                        // whose pointer handlers read global cursor position.
                        if let Some(effect) = try_selection_click(
                            cur_el.as_ptr(), summary.element_id, &["AXTable", "AXOutline", "AXList"], 1,
                        ) {
                            return effect;
                        }
                    }
                }
                if mode == DeliveryMode::Foreground
                    && crate::policy::is_menu_role(&summary.role)
                    && let Some(ref cur_el) = active_el
                {
                    let Some(live_role) = live_primary_role else {
                        return ActionEffect::refused(
                            RefusalCode::StaleElement,
                            format!("menu element [{}] live role could not be confirmed", summary.element_id),
                        );
                    };
                    if !crate::policy::is_menu_role(live_role) {
                        return ActionEffect::refused(
                            RefusalCode::StaleElement,
                            format!(
                                "element [{}] changed from {} to {live_role}; refusing foreground menu click",
                                summary.element_id, summary.role
                            ),
                        );
                    }
                    if frontmost_application_pid() == Some(pid) {
                        let mut effect = perform_menu_press(cur_el.as_ptr(), &format!("{live_role} [{}]", summary.element_id));
                        if effect.as_ref().and_then(ActionEffect::refusal_code) == Some(RefusalCode::StaleElement) {
                            match rebind_primary_once() {
                                Ok(Some((fresh, fresh_role))) if crate::policy::is_menu_role(&fresh_role) => {
                                    effect = perform_menu_press(fresh.as_ptr(), &format!("{fresh_role} [{}]", summary.element_id));
                                }
                                Ok(_) => {}
                                Err(sec_eff) => return sec_eff,
                            }
                        }
                        if let Some(effect) = effect {
                            return effect;
                        }
                    }
                }
            }
            let Some(pt) = point(ctx.resolved_point, active_el.as_ref()) else {
                return ActionEffect::refused(
                    RefusalCode::InvalidCoordinate,
                    "target element has no in-window screen bounds for pointer click",
                );
            };
            let target = MouseTarget { pid, window_id, win_bounds, mode };
            let flags = modifiers_to_cg_flags(modifiers);
            perform_pointer_click(
                &target,
                pt,
                *button,
                *click_count,
                flags,
                last_self_input,
                make_key,
                active_el.as_ref().zip(ctx.resolved_element),
            )
        }
        ActionKind::Hover { .. } => {
            let Some(pt) = point(ctx.resolved_point, ax_element) else {
                return ActionEffect::refused(
                    RefusalCode::InvalidCoordinate,
                    "hover target has no resolvable in-window coordinates",
                );
            };
            let target = MouseTarget { pid, window_id, win_bounds, mode };
            if mode == DeliveryMode::Background {
                return background_hover(driver, ctx, &target, pt, ax_element);
            }
            // Short in-window approach triggers NSTrackingArea.mouseEntered and NSToolTipManager dwell.
            let approach = foreground_hover_approach(win_bounds, pt);
            let mut prev = approach[0];
            for (idx, step_pt) in approach.into_iter().enumerate() {
                let delta = if idx == 0 {
                    None
                } else {
                    Some(((step_pt.0 - prev.0).round() as i64, (step_pt.1 - prev.1).round() as i64))
                };
                if let Err(eff) = target.post_with_delta(
                    K_CG_EVENT_MOUSE_MOVED,
                    K_CG_MOUSE_BUTTON_LEFT,
                    step_pt,
                    0,
                    0,
                    None,
                    delta,
                    last_self_input,
                ) {
                    return eff;
                }
                prev = step_pt;
                if idx + 1 < 3 {
                    thread::sleep(Duration::from_millis(10));
                }
            }
            ActionEffect::unverifiable("hover event dispatched; cursor hover has no AX readback")
        }
        ActionKind::Scroll { direction, amount, .. } => {
            if mode == DeliveryMode::Background
                && let (Some(el), Some(summary)) = (ax_element, ctx.resolved_element)
                && (summary.flags.iter().any(|flag| flag == "scrollable")
                    || matches!(summary.role.as_str(), "AXTable" | "AXOutline" | "AXList" | "AXScrollBar"))
            {
                let ax_action = match direction {
                    ScrollDirection::Up => "AXScrollUpByPage",
                    ScrollDirection::Down => "AXScrollDownByPage",
                    ScrollDirection::Left => "AXScrollLeftByPage",
                    ScrollDirection::Right => "AXScrollRightByPage",
                };
                if let Some(cf_act) = cf_string(ax_action) {
                    let before_scroll = read_scroll_metric(el.as_ptr(), *direction);
                    match dispatch_ax_scroll_pages(*amount, || {
                        // SAFETY: el and cf_act are live CF objects.
                        unsafe { AXUIElementPerformAction(el.as_ptr(), cf_act.as_ptr()) }
                    }) {
                        Ok(true) => {
                            thread::sleep(Duration::from_millis(20));
                            let after_scroll = read_scroll_metric(el.as_ptr(), *direction);
                            return classify_scroll_readback(summary.element_id, before_scroll, after_scroll);
                        }
                        Ok(false) => {}
                        Err(eff) => return eff,
                    }
                }
            }
            let pt = if ctx.resolved_element.is_some() || ctx.resolved_point.is_some() {
                let Some(pt) = point(ctx.resolved_point, ax_element) else {
                    return ActionEffect::refused(
                        RefusalCode::InvalidCoordinate,
                        "scroll target has no resolvable in-window screen bounds",
                    );
                };
                pt
            } else {
                let Some(center) = win_bounds.contained_point(win_bounds.center()) else {
                    return ActionEffect::refused(
                        RefusalCode::InvalidCoordinate,
                        "window bounds are degenerate; cannot compute scroll target point",
                    );
                };
                center
            };
            let target = MouseTarget { pid, window_id, win_bounds, mode };
            post_scroll_event(&target, pt, *direction, *amount, last_self_input, ax_element.zip(ctx.resolved_element))
        }
        // Always the verified keyboard path: never a read-modify-write of `AXValue`.
        ActionKind::TypeText { text, newline_mode, .. } => {
            // AXSelectedChildren creates a one-cell range in Calc. Tab and
            // Return then overwrite that cell instead of moving through the grid.
            if let Some((el, summary)) = ax_element.zip(ctx.resolved_element)
                && primary.is_some_and(|item| item.table_stamp.is_some())
                && summary.role == "AXTextField" && text.contains(['\t', '\n', '\r'])
            {
                if copy_ax_bool_or_int(el.as_ptr(), "AXFocused") != Some(true) {
                    let Some(pt) = point(None, Some(el)) else {
                        return ActionEffect::refused(RefusalCode::InvalidCoordinate, "Grid cell is outside the window.");
                    };
                    match check_live_point_target_hit(pid, window_id, pt, mode) {
                        Ok(Some((hit, _))) if super::verify::element_matches_or_descends_from(&hit, el) => {}
                        Err(effect) => return effect,
                        _ => return ActionEffect::refused(RefusalCode::CoveredTarget, "Cannot verify the starting grid cell."),
                    }
                    let target = MouseTarget { pid, window_id, win_bounds, mode };
                    let click = perform_pointer_click(
                        &target, pt, MouseButton::Left, 1, 0, last_self_input, make_key, Some((el, summary)),
                    );
                    if matches!(click, ActionEffect::Unverifiable { .. }) {
                        return ActionEffect::suspected_noop("Grid click unverified. No text sent.");
                    }
                    if !click.is_confirmed() {
                        return click;
                    }
                }
            } else if let Some(el) = ax_element
                && super::verify::element_inside_virtual_table(el)
                && copy_ax_bool_or_int(el.as_ptr(), "AXSelected") == Some(false)
                && let Err(effect) =
                    try_select_via_parent_selected_children(el.as_ptr(), Some(&["AXTable", "AXOutline", "AXGrid"]), 1)
            {
                return effect;
            }
            let editor = match ax_element.map_or(Ok(None), combo_editor) {
                Ok(editor) => editor,
                Err(effect) => return effect,
            };
            let eff = post_unicode_text(
                pid,
                window_id,
                win_bounds,
                text,
                *newline_mode,
                mode,
                last_self_input,
                make_key,
                editor.as_ref().or(ax_element).zip(ctx.resolved_element),
            );
            if eff.refusal_code() == Some(RefusalCode::StaleElement) && ax_element.is_some() {
                match rebind_primary_once() {
                    Ok(Some((fresh, _))) => {
                        return post_unicode_text(
                            pid,
                            window_id,
                            win_bounds,
                            text,
                            *newline_mode,
                            mode,
                            last_self_input,
                            make_key,
                            Some(&fresh).zip(ctx.resolved_element),
                        );
                    }
                    Ok(None) => {}
                    Err(sec_eff) => return sec_eff,
                }
            }
            eff
        }
        ActionKind::Paste { text, .. } => {
            let eff = perform_paste(
                pid,
                window_id,
                win_bounds,
                text,
                mode,
                last_self_input,
                make_key,
                ax_element.zip(ctx.resolved_element),
            );
            if eff.refusal_code() == Some(RefusalCode::StaleElement) && ax_element.is_some() {
                match rebind_primary_once() {
                    Ok(Some((fresh, _))) => {
                        return perform_paste(
                            pid,
                            window_id,
                            win_bounds,
                            text,
                            mode,
                            last_self_input,
                            make_key,
                            Some(&fresh).zip(ctx.resolved_element),
                        );
                    }
                    Ok(None) => {}
                    Err(sec_eff) => return sec_eff,
                }
            }
            eff
        }
        ActionKind::PressKey { chord, .. } => {
            let Ok(normalized) = normalize_key_chord(chord) else {
                return ActionEffect::refused(RefusalCode::BlockedKeyChord, format!("invalid key chord \"{chord}\""));
            };
            let eff =
                post_key_chord(pid, window_id, win_bounds, &normalized, mode, last_self_input, make_key, ax_element);
            if eff.refusal_code() == Some(RefusalCode::StaleElement) && ax_element.is_some() {
                match rebind_primary_once() {
                    Ok(Some((fresh, _))) => {
                        return post_key_chord(
                            pid,
                            window_id,
                            win_bounds,
                            &normalized,
                            mode,
                            last_self_input,
                            make_key,
                            Some(&fresh),
                        );
                    }
                    Ok(None) => {}
                    Err(sec_eff) => return sec_eff,
                }
            }
            eff
        }
        ActionKind::Input { events } => super::batch::execute(ctx, events),
        ActionKind::Drag { .. } => {
            let (Some(from), Some(to)) =
                (point(ctx.resolved_point, ax_element), point(ctx.secondary_point, secondary_ax_element))
            else {
                return ActionEffect::refused(
                    RefusalCode::InvalidCoordinate,
                    "drag requires valid in-window start and end coordinates",
                );
            };
            let elements = ax_element.zip(secondary_ax_element).zip(ctx.secondary_element)
                .map(|((source, destination), summary)| (source, destination, summary.element_id));
            perform_drag(&MouseTarget { pid, window_id, win_bounds, mode }, from, to, last_self_input, elements)
        }
        ActionKind::InvokeMenu { target, path } => {
            let Some(el) = ax_element else { return stale(target.element_id); };
            super::menu::invoke(ctx, el, path).unwrap_or_else(|e| e)
        }
        ActionKind::WindowOp { operation } => perform_window_op(pid, window_id, operation),
    }
}

/// Pinned `(pid, window, bounds, mode)` every mouse event of one action is routed to.
pub(super) struct MouseTarget {
    pub(super) pid: u32,
    pub(super) window_id: u64,
    pub(super) win_bounds: Rect,
    pub(super) mode: DeliveryMode,
}

impl MouseTarget {
    /// Post one mouse event. Every event except a button release passes the revocation fence first.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn post(
        &self,
        event_type: u32,
        button: u32,
        pt: (f64, f64),
        click_state: i64,
        flags: u64,
        event_number: Option<i64>,
        last_self_input: &Mutex<Option<Instant>>,
    ) -> Result<(), ActionEffect> {
        self.post_with_delta(event_type, button, pt, click_state, flags, event_number, None, last_self_input)
    }

    /// Post one mouse event with explicit `(delta_x, delta_y)` pixel deltas (`fields 4, 5`).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn post_with_delta(
        &self,
        event_type: u32,
        button: u32,
        pt: (f64, f64),
        click_state: i64,
        flags: u64,
        event_number: Option<i64>,
        delta: Option<(i64, i64)>,
        last_self_input: &Mutex<Option<Instant>>,
    ) -> Result<(), ActionEffect> {
        if !is_mouse_up(event_type) {
            check_fence()?;
        }
        if self.mode == DeliveryMode::Background {
            if optional_spis().cg_event_set_window_location.is_none() {
                return Err(ActionEffect::refused(
                    RefusalCode::BackgroundUnavailable,
                    "background window-relative coordinate routing SPI unavailable; refusing silent focus steal",
                ));
            }
        } else {
            ensure_foreground_mouse_target(self.pid, self.window_id, pt)?;
        }
        let ev = build_mouse_event(
            self.window_id,
            self.win_bounds,
            event_type,
            button,
            pt,
            click_state,
            flags,
            event_number,
            delta,
            self.mode,
        )?;
        #[cfg(test)]
        tests::run_after_preflight();
        // Activation/verification above can take tens of ms: re-check right before the post.
        if !is_mouse_up(event_type) {
            check_fence()?;
        }
        self.post_raw(&ev)?;
        if let Ok(mut guard) = last_self_input.lock() {
            *guard = Some(Instant::now());
        }
        Ok(())
    }

    /// Post an already-built event without target verification (used for button-release cleanup).
    pub(super) fn post_raw(&self, ev: &CfRef) -> Result<(), ActionEffect> {
        let Ok(pid_i32) = i32::try_from(self.pid) else {
            return Err(ActionEffect::refused(RefusalCode::InvalidAction, "invalid target pid"));
        };
        #[cfg(test)]
        let deliver = tests::record_native_post(ev);
        #[cfg(not(test))]
        let deliver = true;
        if deliver {
            super::foreground::record_self_input();
            // SAFETY: `ev` is an owned live CGEventRef ready for dispatch.
            unsafe {
                if self.mode == DeliveryMode::Background {
                    CGEventPostToPid(pid_i32, ev.as_mut_ptr());
                } else {
                    super::foreground::post_hid(ev);
                }
            }
        }
        Ok(())
    }
}

fn is_mouse_up(event_type: u32) -> bool {
    matches!(event_type, K_CG_EVENT_LEFT_MOUSE_UP | K_CG_EVENT_RIGHT_MOUSE_UP | K_CG_EVENT_OTHER_MOUSE_UP)
}

/// Sends the matching button release on drop unless disarmed, so a pressed button is never left
/// stuck by an error path, a revoked fence, or a failed final mouse-up.
pub(super) struct PressedButton<'a> {
    target: &'a MouseTarget,
    up_type: u32,
    button: u32,
    event_number: i64,
    pub(super) at: (f64, f64),
    armed: bool,
}

impl<'a> PressedButton<'a> {
    pub(super) fn new(target: &'a MouseTarget, up_type: u32, button: u32, event_number: i64, at: (f64, f64)) -> Self {
        Self { target, up_type, button, event_number, at, armed: true }
    }

    /// Post the verified mouse-up; disarms only once the release was actually delivered.
    pub(super) fn release(
        &mut self,
        click_state: i64,
        flags: u64,
        last_self_input: &Mutex<Option<Instant>>,
    ) -> Result<(), ActionEffect> {
        // After revocation never re-verify/activate the target; `Drop` sends the raw release instead.
        check_fence()?;
        let res = self.target.post(
            self.up_type,
            self.button,
            self.at,
            click_state,
            flags,
            Some(self.event_number),
            last_self_input,
        );
        self.armed = res.is_err();
        res
    }
}

impl Drop for PressedButton<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let t = self.target;
        if let Ok(ev) = build_mouse_event(
            t.window_id,
            t.win_bounds,
            self.up_type,
            self.button,
            self.at,
            1,
            0,
            Some(self.event_number),
            None,
            t.mode,
        ) {
            drop(t.post_raw(&ev));
        }
    }
}

/// Helper used by `make_key` to send a single background left-click with a paired event number.
pub(super) fn post_single_background_click(
    pid: u32,
    window_id: u64,
    win_bounds: Rect,
    pt: (f64, f64),
    button: MouseButton,
    click_count: u8,
    last_self_input: &Mutex<Option<Instant>>,
) -> Result<(), ActionEffect> {
    let target = MouseTarget { pid, window_id, win_bounds, mode: DeliveryMode::Background };
    target.post(K_CG_EVENT_MOUSE_MOVED, K_CG_MOUSE_BUTTON_LEFT, pt, 0, 0, None, last_self_input)?;
    thread::sleep(Duration::from_millis(12));
    click_sequence(&target, pt, button, click_count, 0, last_self_input)
}

/// Click a verified non-secure target element once to move toolkit focus/cell selection when
/// `AXFocused = true` alone did not move `AXFocusedUIElement` onto the element.
pub(super) fn post_single_focus_click(
    pid: u32,
    window_id: u64,
    win_bounds: Rect,
    pt: (f64, f64),
    mode: DeliveryMode,
    last_self_input: &Mutex<Option<Instant>>,
    selected: Option<&CfRef>,
) -> Result<(), ActionEffect> {
    let hit = check_live_point_target_hit(pid, window_id, pt, mode)?;
    if let Some(expected) = selected
        && (super::ax::ax_focused_window_id(pid) != Some(window_id)
            || !hit.is_some_and(|(el, _)| super::verify::element_matches_or_descends_from(&el, expected)))
    {
        return Err(ActionEffect::refused(RefusalCode::CoveredTarget, "Selected element is no longer the focus-click target"));
    }
    let target = MouseTarget { pid, window_id, win_bounds, mode };
    target.post(K_CG_EVENT_MOUSE_MOVED, K_CG_MOUSE_BUTTON_LEFT, pt, 0, 0, None, last_self_input)?;
    thread::sleep(Duration::from_millis(12));
    click_sequence(&target, pt, MouseButton::Left, 1, 0, last_self_input)
}

pub(super) fn mouse_button_codes(button: MouseButton) -> (u32, u32, u32) {
    match button {
        MouseButton::Left => (K_CG_EVENT_LEFT_MOUSE_DOWN, K_CG_EVENT_LEFT_MOUSE_UP, K_CG_MOUSE_BUTTON_LEFT),
        MouseButton::Right => (K_CG_EVENT_RIGHT_MOUSE_DOWN, K_CG_EVENT_RIGHT_MOUSE_UP, K_CG_MOUSE_BUTTON_RIGHT),
        MouseButton::Middle => (K_CG_EVENT_OTHER_MOUSE_DOWN, K_CG_EVENT_OTHER_MOUSE_UP, K_CG_MOUSE_BUTTON_CENTER),
    }
}

/// `click_count` paired down/up presses; every press is released even if the fence trips mid-click.
fn click_sequence(
    target: &MouseTarget,
    pt: (f64, f64),
    button: MouseButton,
    click_count: u8,
    flags: u64,
    last_self_input: &Mutex<Option<Instant>>,
) -> Result<(), ActionEffect> {
    let (down_type, up_type, cg_btn) = mouse_button_codes(button);
    for idx in 1..=click_count.max(1) {
        let ev_num = next_mouse_event_number();
        if let Err(eff) = target.post(down_type, cg_btn, pt, i64::from(idx), flags, Some(ev_num), last_self_input) {
            return if idx == 1 {
                Err(eff)
            } else {
                Err(ActionEffect::partial(u32::from(idx - 1), "remaining clicks were not sent")
                    .unwrap_or_else(|err| ActionEffect::unverifiable(err.to_string())))
            };
        }
        let mut pressed = PressedButton::new(target, up_type, cg_btn, ev_num, pt);
        if target.mode == DeliveryMode::Background || button != MouseButton::Left || click_count != 1 || flags != 0 {
            thread::sleep(Duration::from_millis(10));
        }
        if pressed.release(i64::from(idx), flags, last_self_input).is_err() {
            return Err(ActionEffect::unverifiable("click interrupted after mouse-down; verify before retrying"));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn perform_pointer_click(
    target: &MouseTarget,
    pt: (f64, f64),
    button: MouseButton,
    click_count: u8,
    flags: u64,
    last_self_input: &Mutex<Option<Instant>>,
    make_key: &MakeKeyState,
    readback_target: Option<(&CfRef, &ElementSummary)>,
) -> ActionEffect {
    let verified_hit = match check_live_point_target_hit(target.pid, target.window_id, pt, target.mode) {
        Ok(hit) => hit,
        Err(eff) => return eff,
    };
    let hit_text_before_focused = if readback_target.is_none()
        && target.mode == DeliveryMode::Background
        && button == MouseButton::Left
        && click_count == 1
        && flags == 0
    {
        verified_hit
            .as_ref()
            .filter(|(_, role)| crate::policy::is_text_input_role(role))
            .map(|(el, _)| copy_ax_bool_or_int(el.as_ptr(), "AXFocused").unwrap_or(false))
    } else {
        None
    };
    let before_checked = readback_target.and_then(|(el, summary)| {
        if summary.role.contains("CheckBox") || summary.role.contains("Radio") {
            match read_checked_state(el.as_ptr()) {
                Some(CheckedState::Checked) => Some(true),
                Some(CheckedState::Unchecked) => Some(false),
                Some(CheckedState::Mixed) | None => None,
            }
        } else {
            None
        }
    });
    let before_selected = readback_target.and_then(|(el, summary)| {
        if summary.role.contains("Radio") || matches!(summary.role.as_str(), "AXTab" | "AXTabButton") {
            copy_ax_bool_or_int(el.as_ptr(), "AXSelected")
        } else {
            None
        }
    });
    let before_val = readback_target.and_then(|(el, _)| copy_ax_string(el.as_ptr(), "AXValue"));
    let before_focused =
        readback_target.and_then(|(el, _)| copy_ax_bool_or_int(el.as_ptr(), "AXFocused")).unwrap_or(false);
    let _scope = match background_scope(target.mode, target.pid, target.window_id, true) {
        Ok(scope) => scope,
        Err(eff) => return eff,
    };
    let _z_guard = _scope.as_ref().and_then(BackgroundFocusScope::start_popup_z_order_guard);
    if target.mode == DeliveryMode::Background
        && let Err(eff) = make_key.make_key_window(
            target.pid,
            target.window_id,
            target.win_bounds,
            true,
            |act_pt, btn, count| {
                post_single_background_click(
                    target.pid,
                    target.window_id,
                    target.win_bounds,
                    act_pt,
                    btn,
                    count,
                    last_self_input,
                )
            },
        )
    {
        return eff;
    }

    // Prime pointer before press (12 ms settle). In background mode, post a synthetic
    // window-targeted `mouseEntered` before `mouseMoved` so toolkits that gate motion/hover
    // tracking on window entry (e.g. GTK3 GtkTreeView expanders, NSTrackingArea) receive
    // prelight/motion events without moving the user's hardware cursor.
    if target.mode == DeliveryMode::Background
        && let Err(eff) = post_background_mouse_entered(target, pt, last_self_input)
    {
        return eff;
    }
    if let Err(eff) = target.post(K_CG_EVENT_MOUSE_MOVED, K_CG_MOUSE_BUTTON_LEFT, pt, 0, 0, None, last_self_input) {
        return eff;
    }
    thread::sleep(Duration::from_millis(12));
    if let Err(eff) = click_sequence(target, pt, button, click_count, flags, last_self_input) {
        return eff;
    }

    if let Some((el, summary)) = readback_target {
        if before_checked.is_some() || before_selected == Some(false) {
            let (mut after_checked, mut after_selected) =
                poll_toggle_or_selected_change(el.as_ptr(), before_checked, before_selected);
            // Non-Cocoa toolkits whose content views return `acceptsFirstMouse: NO` can consume
            // the first background click to activate the view without switching selection. When
            // live readback proves `AXSelected` stayed `false`, send one follow-up click inside
            // the same active focus scope and re-poll.
            if target.mode == DeliveryMode::Background
                && before_selected == Some(false)
                && after_selected == Some(false)
                && button == MouseButton::Left
                && click_count == 1
                && flags == 0
                && check_fence().is_ok()
            {
                thread::sleep(Duration::from_millis(30));
                if check_fence().is_ok()
                    && click_sequence(target, pt, button, 1, 0, last_self_input).is_ok()
                {
                    (after_checked, after_selected) =
                        poll_toggle_or_selected_change(el.as_ptr(), before_checked, before_selected);
                }
            }
            if before_selected == Some(false) && after_selected == Some(true) {
                return ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
                    element_id: summary.element_id,
                    observed_value: "selected".to_string(),
                    expected_value: Some("selected".to_string()),
                });
            }
            if let Some(prev_ck) = before_checked {
                match after_checked {
                    Some(CheckedState::Checked) if !prev_ck => {
                        return ActionEffect::confirmed_one(ReadbackEvidence::CheckedFlipped {
                            element_id: summary.element_id,
                            before: prev_ck,
                            after: true,
                        });
                    }
                    Some(CheckedState::Unchecked) if prev_ck => {
                        return ActionEffect::confirmed_one(ReadbackEvidence::CheckedFlipped {
                            element_id: summary.element_id,
                            before: prev_ck,
                            after: false,
                        });
                    }
                    _ => {}
                }
            }
            if before_selected == Some(true) && after_selected == Some(true) {
                return ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
                    element_id: summary.element_id,
                    observed_value: "selected".to_string(),
                    expected_value: Some("selected".to_string()),
                });
            }
            if after_selected == Some(false) || after_checked.is_some() {
                return ActionEffect::suspected_noop(
                    "pointer click delivered but checkbox/radio/tab state did not change on read-back",
                );
            }
        }
        let after_val = copy_ax_string(el.as_ptr(), "AXValue");
        if after_val != before_val
            && let Some(observed) = after_val
        {
            return ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
                element_id: summary.element_id,
                observed_value: observed,
                expected_value: None,
            });
        }
        let after_focused = copy_ax_bool_or_int(el.as_ptr(), "AXFocused").unwrap_or(false);
        if !before_focused && after_focused {
            return ActionEffect::confirmed_one(ReadbackEvidence::FocusChanged {
                element_id: Some(summary.element_id),
                observed_role: Some(summary.role.clone()),
                observed_label: Some(summary.label.clone()),
            });
        }
        if !before_focused && !after_focused && crate::policy::is_text_input_role(&summary.role) {
            if flags == 0 && super::ax_actions::try_focus_element_background(el.as_ptr()) {
                return ActionEffect::confirmed_one(ReadbackEvidence::FocusChanged {
                    element_id: Some(summary.element_id),
                    observed_role: Some(summary.role.clone()),
                    observed_label: Some(summary.label.clone()),
                });
            }
            if target.mode == DeliveryMode::Background {
                return ActionEffect::suspected_noop(if flags == 0 {
                    "pointer click did not focus text input; use type(ref, text) directly or call foreground()"
                } else {
                    "the modified click changed nothing; click without it, then extend with Shift+arrow keys, or call foreground()"
                });
            }
        }
    } else if let (Some(false), Some((hit_el, hit_role))) = (hit_text_before_focused, verified_hit.as_ref()) {
        let after_focused = copy_ax_bool_or_int(hit_el.as_ptr(), "AXFocused").unwrap_or(false);
        if after_focused || super::ax_actions::try_focus_element_background(hit_el.as_ptr()) {
            return ActionEffect::confirmed_one(ReadbackEvidence::FocusChanged {
                element_id: None,
                observed_role: Some(hit_role.clone()),
                observed_label: copy_ax_string(hit_el.as_ptr(), "AXTitle"),
            });
        }
    }
    if target.mode == DeliveryMode::Background && readback_target.is_none()
        && verified_hit.is_none_or(|(_, role)| matches!(role.as_str(), "AXWindow" | "AXApplication"))
    {
        return ActionEffect::unverifiable("Click sent, no control verified. Some apps use the real pointer. Check the screenshot before typing; use foreground() only if allowed.");
    }
    ActionEffect::unverifiable("pointer click sent; observe again to verify the result")
}

/// Compute a 3-point in-window foreground hover approach into `pt` so `NSTrackingArea.mouseEntered`
/// and `NSToolTipManager` dwell start cleanly without ever leaving `win_bounds`.
fn foreground_hover_approach(win_bounds: Rect, pt: (f64, f64)) -> [(f64, f64); 3] {
    let min_x = win_bounds.x + 1.0;
    let max_x = (win_bounds.x + win_bounds.width - 1.0).max(min_x);
    let min_y = win_bounds.y + 1.0;
    let max_y = (win_bounds.y + win_bounds.height - 1.0).max(min_y);
    let sign = if pt.0 - 12.0 >= min_x { -1.0 } else { 1.0 };
    let p0 = ((pt.0 + sign * 12.0).clamp(min_x, max_x), pt.1.clamp(min_y, max_y));
    let p1 = ((pt.0 + sign * 4.0).clamp(min_x, max_x), pt.1.clamp(min_y, max_y));
    [p0, p1, pt]
}

/// Chromium lists the text inside a rich text box as children. A plain text area has none.
fn holds_rich_text(el: &CfRef) -> bool {
    !super::ax_filters::copy_ax_element_array_paged(el.as_ptr(), "AXChildren", 1).is_empty()
}

/// The day, month and year fields inside a Chromium date input, each with the digits `date` (YYYY-MM-DD) gives it.
fn date_parts(field: &CfRef, date: &str) -> Option<Vec<(CfRef, String)>> {
    let [year, month, day] = crate::platform::planner::iso_date(date)?;
    let children = |el: &CfRef| super::ax_filters::copy_ax_element_array_paged(el.as_ptr(), "AXChildren", 16);
    let mut level = children(field);
    for _ in 0..4 {
        let parts = level.iter()
            .filter(|el| copy_ax_string(el.as_ptr(), "AXRole").as_deref() == Some("AXIncrementor"))
            .filter_map(|el| {
                let number = match super::ax::copy_ax_f64(el.as_ptr(), "AXMaxValue")? {
                    max if max <= 12.0 => month,
                    max if max <= 31.0 => day,
                    _ => year,
                };
                Some((el.clone(), number.to_string()))
            })
            .collect::<Vec<_>>();
        if !parts.is_empty() {
            return (parts.len() == 3).then_some(parts);
        }
        level = level.iter().flat_map(children).collect();
    }
    None
}

/// `B7` or `C2:E2`, as a spreadsheet's address box shows and takes them.
fn is_cell_address(text: &str) -> bool {
    let cell = |part: &str| {
        let digits = part.trim_start_matches(|c: char| c.is_ascii_alphabetic());
        (1..=3).contains(&(part.len() - digits.len())) && (1..=7).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
    };
    text.split_once(':').map_or_else(|| cell(text), |(first, last)| cell(first) && cell(last))
}

/// An address with Return after it: the whole jump in one go.
fn is_jump(text: &str) -> bool {
    text.strip_suffix('\n').is_some_and(is_cell_address)
}

/// Fallback when Electron/React controlled inputs ignore or revert `AXSetValue`:
/// focus the element (falling back to a single pointer click if `AXFocused` alone didn't stick),
/// select all (`Cmd+A`), clear or type the desired text via verified keyboard events, and poll
/// `AXValue` readback.
#[allow(clippy::too_many_arguments)]
fn fallback_set_value_via_keys(
    pid: u32,
    window_id: u64,
    win_bounds: Rect,
    el: &CfRef,
    summary: &ElementSummary,
    value: &str,
    fallback_pt: Option<(f64, f64)>,
    mode: DeliveryMode,
    last_self_input: &Mutex<Option<Instant>>,
    make_key: &MakeKeyState,
    original_noop: ActionEffect,
) -> ActionEffect {
    const KEYCODE_A: u16 = 0;
    const KEYCODE_BACKSPACE: u16 = 51;

    let read = || super::ax_filters::copy_ax_value_text(el.as_ptr()).map(|text| super::keyboard::plain_spaces(text, value));
    let before_val = read();
    let acquire = || acquire_keyboard_target(
        pid, window_id, win_bounds, mode, last_self_input, make_key, Some(el), "set_value fallback",
    );
    let selected = || copy_ax_bool_or_int(el.as_ptr(), "AXSelected");
    // Calc's cursor sits on a cell without selecting it.
    let placed = || selected() == Some(true) || copy_ax_bool_or_int(el.as_ptr(), "AXFocused") == Some(true);
    let cell = super::verify::element_inside_virtual_table(el) && selected().is_some();
    if cell && value.contains(['\t', '\n', '\r']) {
        return ActionEffect::refused(RefusalCode::InvalidAction, "a cell edit cannot navigate; set one value per cell");
    }
    if cell && selected() == Some(false)
        && let Err(effect) = try_select_via_parent_selected_children(el.as_ptr(), Some(&["AXTable", "AXOutline", "AXGrid"]), 1)
    {
        return effect;
    }
    let scope = match acquire() {
        Ok(scope) if !cell || placed() => scope,
        Err(effect) if effect.refusal_code() != Some(RefusalCode::BackgroundUnavailable) => return effect,
        retry => {
            drop(retry);
            let Some(pt) = fallback_pt else { return original_noop; };
            let target = MouseTarget { pid, window_id, win_bounds, mode };
            let click_res = perform_pointer_click(&target, pt, MouseButton::Left, 1, 0, last_self_input, make_key, Some((el, summary)));
            if click_res.refusal_code().is_some() {
                return click_res;
            }
            if cell {
                if poll_toggle_or_selected_change(el.as_ptr(), None, Some(false)).1 != Some(true) && !placed() {
                    return ActionEffect::refused(RefusalCode::CoveredTarget, "could not verify the selected cell");
                }
            } else {
                thread::sleep(Duration::from_millis(25));
            }
            match acquire() {
                Ok(scope) => scope,
                Err(effect) => return effect,
            }
        }
    };
    let background = mode == DeliveryMode::Background;
    // Enter would send a half-typed message in a chat box, and Tab would leave the field.
    let rich = summary.role == "AXTextArea" && super::ax::is_chromium_or_electron_pid(pid);
    if rich && value.contains('\t') {
        return ActionEffect::refused(RefusalCode::InvalidAction, "Tab would leave this field. Paste text that contains tabs.");
    }
    let newline_mode = if rich { crate::protocol::NewlineMode::ShiftEnter } else { crate::protocol::NewlineMode::Enter };
    if let Err(effect) = recheck_keyboard_recipient(pid, window_id, background, Some(el)) {
        return effect;
    }
    if cell && !placed() {
        return original_noop;
    }
    let in_virtual_table = cell || focused_is_virtual_table_container(pid, mode, el);
    if !in_virtual_table {
        if let Err(eff) = post_key_pair(pid, window_id, mode, KEYCODE_A, K_CG_EVENT_FLAG_MASK_COMMAND, None) {
            return eff;
        }
        thread::sleep(Duration::from_millis(15));
    }
    if value.is_empty() {
        if let Err(eff) = recheck_keyboard_recipient(pid, window_id, background, Some(el))
            .and_then(|()| post_key_pair(pid, window_id, mode, KEYCODE_BACKSPACE, 0, None)) {
            return eff;
        }
        if let Ok(mut guard) = last_self_input.lock() {
            *guard = Some(Instant::now());
        }
        drop(scope);
    } else {
        // Reuse the already-acquired `BackgroundFocusScope` and verified target so we never
        // spawn a second `MutationTap` or double-click `make_key` mid-fallback.
        let commit_text;
        let payload = if in_virtual_table && !value.ends_with('\n') && !value.ends_with('\r') {
            commit_text = format!("{value}\n");
            commit_text.as_str()
        } else {
            value
        };
        let typed = post_unicode_text_acquired(
            pid, window_id, payload, newline_mode, mode, last_self_input, Some((el, summary)),
        );
        drop(scope);
        // Typing confirms only that the text landed; whether it replaced the old value is judged below. Its own count of
        // what was selected can be off in rich text, so a field that holds exactly the value was not cut short.
        if typed.refusal_code().is_some()
            || (matches!(typed, ActionEffect::Partial { .. }) && read().as_deref() != Some(value))
        {
            return typed;
        }
        // Return moved the cursor down. Leave it on the cell just set, so a Tab goes to the next one.
        let _ = super::ax_actions::place_grid_cursor(el.as_ptr());
    }

    let want = TextWant::Exact(value);
    let equiv = |o: &str| in_virtual_table && before_val.as_deref() != Some(o) && super::verify::values_format_equivalent(value, o);
    let deadline = Instant::now() + Duration::from_millis(400);
    loop {
        if check_fence().is_err() {
            return ActionEffect::unverifiable("set_value keyboard fallback dispatched before lease revocation");
        }
        let obs = read();
        if obs.as_deref().is_none_or(|o| want.holds(o) || equiv(o)) || Instant::now() >= deadline {
            if let Some(id) = super::ax::ax_focused_window_id(pid)
                && id != window_id
            {
                return ActionEffect::Unverifiable {
                    reason: format!("Focus moved to window {id} after editing window {window_id}; inspect both before retrying"),
                    delivery_uncertain: true,
                };
            }
            if let Some(ref observed) = obs
                && equiv(observed)
            {
                return ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
                    element_id: summary.element_id,
                    observed_value: observed.clone(),
                    expected_value: Some(value.to_string()),
                });
            }
            return text_readback(summary.element_id, &want, before_val.as_deref(), obs);
        }
        thread::sleep(Duration::from_millis(15));
    }
}

/// Build a background window-targeted `NSEventTypeMouseEntered` (`type = 8`) event stamped with
/// `field 41 = self_pid`, `fields 51/91/92 = window_id`, and `CGEventSetWindowLocation`.
fn build_background_mouse_entered_event(window_id: u64, win_bounds: Rect, pt: (f64, f64)) -> Option<CfRef> {
    let _pool = AutoreleasePool::new();
    if !ensure_appkit_loaded() {
        return None;
    }
    let local_x = pt.0 - win_bounds.x;
    let local_y = (win_bounds.height - (pt.1 - win_bounds.y)).max(0.0);
    let win_num = isize::try_from(window_id).unwrap_or(0);
    let ev_num = isize::try_from(next_mouse_event_number()).unwrap_or(0);
    // SAFETY: Invokes documented AppKit `+[NSEvent enterExitEventWithType:...]` and copies its
    // `CGEvent` into an owned `CfRef` inside an active autorelease pool.
    unsafe {
        let timestamp = objc_class("NSProcessInfo")
            .and_then(|cls| {
                let sel_info = objc_sel("processInfo")?;
                let sel_uptime = objc_sel("systemUptime")?;
                let send_id: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
                    std::mem::transmute(objc_msgSend as *const c_void);
                let send_f64: extern "C" fn(*mut c_void, *mut c_void) -> f64 =
                    std::mem::transmute(objc_msgSend as *const c_void);
                let info = send_id(cls, sel_info);
                (!info.is_null()).then(|| send_f64(info, sel_uptime))
            })
            .unwrap_or(0.0);
        let cls_nsevent = objc_class("NSEvent")?;
        let sel_enter = objc_sel(
            "enterExitEventWithType:location:modifierFlags:timestamp:windowNumber:context:eventNumber:trackingNumber:userData:",
        )?;
        let sel_cg_event = objc_sel("CGEvent")?;
        let send_enter: extern "C" fn(
            *mut c_void,
            *mut c_void,
            usize,
            CGPoint,
            usize,
            f64,
            isize,
            *mut c_void,
            isize,
            isize,
            *mut c_void,
        ) -> *mut c_void = std::mem::transmute(objc_msgSend as *const c_void);
        let ns_ev = send_enter(
            cls_nsevent,
            sel_enter,
            usize::try_from(K_CG_EVENT_MOUSE_ENTERED).ok()?,
            CGPoint { x: local_x, y: local_y },
            0,
            timestamp,
            win_num,
            ptr::null_mut(),
            ev_num,
            0,
            ptr::null_mut(),
        );
        if ns_ev.is_null() {
            return None;
        }
        let send_cg: extern "C" fn(*mut c_void, *mut c_void) -> CGEventRef =
            std::mem::transmute(objc_msgSend as *const c_void);
        let raw_cg = send_cg(ns_ev, sel_cg_event);
        if raw_cg.is_null() {
            return None;
        }
        let ev = CfRef::from_owned(CGEventCreateCopy(raw_cg).cast_const())?;
        CGEventSetIntegerValueField(ev.as_mut_ptr(), K_CG_EVENT_SOURCE_UNIX_PROCESS_ID, i64::from(std::process::id()));
        CGEventSetIntegerValueField(ev.as_mut_ptr(), K_CG_EVENT_SOURCE_USER_DATA, COMPUTAH_SYNTHETIC_EVENT_MAGIC);
        CGEventSetLocation(ev.as_mut_ptr(), CGPoint { x: pt.0, y: pt.1 });
        stamp_background_routing(&ev, window_id, win_bounds, pt);
        Some(ev)
    }
}

fn post_background_mouse_entered(
    target: &MouseTarget,
    pt: (f64, f64),
    last_self_input: &Mutex<Option<Instant>>,
) -> Result<(), ActionEffect> {
    check_fence()?;
    if let Some(ev) = build_background_mouse_entered_event(target.window_id, target.win_bounds, pt) {
        check_fence()?;
        target.post_raw(&ev)?;
        if let Ok(mut guard) = last_self_input.lock() {
            *guard = Some(Instant::now());
        }
    }
    Ok(())
}

/// Build a background mouse `CGEventRef` via `+[NSEvent mouseEventWithType:location:modifierFlags:
/// timestamp:windowNumber:context:eventNumber:clickCount:pressure:]` so AppKit/Electron internal
/// Mach and window fields are populated identically to real AppKit mouse events.
#[allow(clippy::too_many_arguments)]
fn build_background_mouse_event_via_nsevent(
    window_id: u64,
    win_bounds: Rect,
    event_type: u32,
    pt: (f64, f64),
    click_state: i64,
    flags: u64,
    event_number: Option<i64>,
) -> Option<CfRef> {
    let _pool = AutoreleasePool::new();
    if !ensure_appkit_loaded() {
        return None;
    }
    let local_x = pt.0 - win_bounds.x;
    let local_y = (win_bounds.height - (pt.1 - win_bounds.y)).max(0.0);
    let pressure = if matches!(
        event_type,
        K_CG_EVENT_LEFT_MOUSE_DOWN
            | K_CG_EVENT_RIGHT_MOUSE_DOWN
            | K_CG_EVENT_OTHER_MOUSE_DOWN
            | K_CG_EVENT_LEFT_MOUSE_DRAGGED
    ) {
        1.0_f32
    } else {
        0.0_f32
    };
    let win_num = isize::try_from(window_id).unwrap_or(0);
    let ev_num = isize::try_from(event_number.unwrap_or(0)).unwrap_or(0);
    let clicks = isize::try_from(click_state).unwrap_or(0);
    let mod_flags = usize::try_from(flags).unwrap_or(0);
    // SAFETY: Invokes documented AppKit `+[NSEvent mouseEventWithType:...]` and copies its `CGEvent`
    // into an owned `CfRef` inside an active autorelease pool.
    unsafe {
        let timestamp = objc_class("NSProcessInfo")
            .and_then(|cls| {
                let sel_info = objc_sel("processInfo")?;
                let sel_uptime = objc_sel("systemUptime")?;
                let send_id: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
                    std::mem::transmute(objc_msgSend as *const c_void);
                let send_f64: extern "C" fn(*mut c_void, *mut c_void) -> f64 =
                    std::mem::transmute(objc_msgSend as *const c_void);
                let info = send_id(cls, sel_info);
                (!info.is_null()).then(|| send_f64(info, sel_uptime))
            })
            .unwrap_or(0.0);
        let cls_nsevent = objc_class("NSEvent")?;
        let sel_mouse = objc_sel(
            "mouseEventWithType:location:modifierFlags:timestamp:windowNumber:context:eventNumber:clickCount:pressure:",
        )?;
        let sel_cg_event = objc_sel("CGEvent")?;
        let send_mouse: extern "C" fn(
            *mut c_void,
            *mut c_void,
            usize,
            CGPoint,
            usize,
            f64,
            isize,
            *mut c_void,
            isize,
            isize,
            f32,
        ) -> *mut c_void = std::mem::transmute(objc_msgSend as *const c_void);
        let ns_ev = send_mouse(
            cls_nsevent,
            sel_mouse,
            usize::try_from(event_type).ok()?,
            CGPoint { x: local_x, y: local_y },
            mod_flags,
            timestamp,
            win_num,
            ptr::null_mut(),
            ev_num,
            clicks,
            pressure,
        );
        if ns_ev.is_null() {
            return None;
        }
        let send_cg: extern "C" fn(*mut c_void, *mut c_void) -> CGEventRef =
            std::mem::transmute(objc_msgSend as *const c_void);
        let raw_cg = send_cg(ns_ev, sel_cg_event);
        if raw_cg.is_null() {
            return None;
        }
        CfRef::from_owned(CGEventCreateCopy(raw_cg).cast_const())
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_mouse_event(
    window_id: u64,
    win_bounds: Rect,
    event_type: u32,
    button: u32,
    pt: (f64, f64),
    click_state: i64,
    flags: u64,
    event_number: Option<i64>,
    delta: Option<(i64, i64)>,
    mode: DeliveryMode,
) -> Result<CfRef, ActionEffect> {
    // SAFETY: Creates background mouse events via `NSEvent.mouseEvent(...)?.cgEvent` (falling back
    // to `CGEventCreateMouseEvent`) and foreground events via `CGEventCreateMouseEvent`, then
    // stamps exact background or foreground fields.
    unsafe {
        let loc = CGPoint { x: pt.0, y: pt.1 };
        let ev = if mode == DeliveryMode::Background {
            build_background_mouse_event_via_nsevent(
                window_id,
                win_bounds,
                event_type,
                pt,
                click_state,
                flags,
                event_number,
            )
        } else {
            None
        };
        let ev = match ev {
            Some(ev) => ev,
            None => {
                let src = create_synthetic_event_source().ok_or_else(|| {
                    ActionEffect::refused(RefusalCode::PermissionDenied, "CGEventSourceCreate failed")
                })?;
                CfRef::from_owned(CGEventCreateMouseEvent(src.as_mut_ptr(), event_type, loc, button).cast_const())
                    .ok_or_else(|| {
                        ActionEffect::refused(RefusalCode::InvalidAction, "CGEventCreateMouseEvent failed")
                    })?
            }
        };

        CGEventSetIntegerValueField(ev.as_mut_ptr(), K_CG_EVENT_SOURCE_UNIX_PROCESS_ID, i64::from(std::process::id()));
        CGEventSetIntegerValueField(ev.as_mut_ptr(), K_CG_EVENT_SOURCE_USER_DATA, COMPUTAH_SYNTHETIC_EVENT_MAGIC);
        CGEventSetIntegerValueField(ev.as_mut_ptr(), K_CG_MOUSE_EVENT_CLICK_STATE, click_state);
        if let Some((dx, dy)) = delta {
            CGEventSetIntegerValueField(ev.as_mut_ptr(), K_CG_MOUSE_EVENT_DELTA_X, dx);
            CGEventSetIntegerValueField(ev.as_mut_ptr(), K_CG_MOUSE_EVENT_DELTA_Y, dy);
        }
        if let Some(ev_num) = event_number {
            CGEventSetIntegerValueField(ev.as_mut_ptr(), K_CG_MOUSE_EVENT_NUMBER, ev_num);
            CGEventSetIntegerValueField(ev.as_mut_ptr(), K_CG_MOUSE_EVENT_PAIR_NUMBER, ev_num);
        }
        if button == K_CG_MOUSE_BUTTON_CENTER {
            CGEventSetIntegerValueField(ev.as_mut_ptr(), K_CG_MOUSE_EVENT_BUTTON_NUMBER, 2);
        }
        // Always stamp flags unconditionally (including `0`) so physical modifiers held by the user
        // cannot corrupt zero-modifier clicks, drags, or hovers.
        CGEventSetFlags(ev.as_mut_ptr(), flags);
        CGEventSetLocation(ev.as_mut_ptr(), loc);

        if mode == DeliveryMode::Background {
            stamp_background_routing(&ev, window_id, win_bounds, pt);
            CGEventSetIntegerValueField(ev.as_mut_ptr(), K_CG_MOUSE_EVENT_SUBTYPE, K_CG_MOUSE_SUBTYPE_TOUCH);
        }
        Ok(ev)
    }
}

/// Stamp fields `51/91/92 = window_id` and the window-relative location for background routing.
pub(super) fn stamp_background_routing(ev: &CfRef, window_id: u64, win_bounds: Rect, pt: (f64, f64)) {
    let wid_i64 = i64::try_from(window_id).unwrap_or(0);
    // SAFETY: `ev` is a live owned CGEventRef.
    unsafe {
        CGEventSetIntegerValueField(ev.as_mut_ptr(), K_CG_EVENT_WINDOW_ID, wid_i64);
        CGEventSetIntegerValueField(ev.as_mut_ptr(), K_CG_MOUSE_EVENT_WINDOW_UNDER_POINTER, wid_i64);
        CGEventSetIntegerValueField(ev.as_mut_ptr(), K_CG_MOUSE_EVENT_WINDOW_UNDER_POINTER_CAN_HANDLE, wid_i64);
        if let Some(set_win_loc) = optional_spis().cg_event_set_window_location {
            set_win_loc(ev.as_mut_ptr(), CGPoint { x: pt.0 - win_bounds.x, y: pt.1 - win_bounds.y });
        }
    }
}

#[cfg(test)]
pub(super) use tests::take_native_post_locations;

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::sync::Mutex;

    use super::super::fence::FenceScope;
    use super::super::ffi::{CGEventGetLocation, CfRef};
    use super::super::verify::ensure_foreground_mouse_target;
    use super::{K_CG_EVENT_LEFT_MOUSE_UP, K_CG_EVENT_MOUSE_MOVED, K_CG_MOUSE_BUTTON_LEFT, MouseTarget, PressedButton, is_cell_address, is_jump};
    use crate::driver::RevocationFence;
    use crate::protocol::{DeliveryMode, Rect};
    use crate::receipt::{ActionEffect, RefusalCode};

    #[test]
    fn only_a_whole_jump_skips_the_changed_since_read_check() {
        assert!(["B2", "a1", "C2:E12", "XFD1048576"].into_iter().all(is_cell_address));
        assert!(["", "B", "12", "Room 4", "B2 ", "B2:", "ABCD1", "2026-04-07", "B2A1x"].into_iter().all(|text| !is_cell_address(text)));
        assert!(is_jump("B2\n") && !is_jump("B2") && !is_jump("Room 4\n"));
    }

    #[test]
    fn stale_checkbox_cannot_switch_ax_objects() -> Result<(), &'static str> {
        use super::super::ffi::AXUIElementCreateApplication;
        // SAFETY: AX creates owned references for the two process IDs.
        let app = |pid| CfRef::from_owned(unsafe { AXUIElementCreateApplication(pid) }).ok_or("no AX handle");
        let original = app(1)?;
        let other = app(2)?;
        assert!(super::verify_rebound_identity("AXCheckBox", &original, &original).is_ok());
        assert!(matches!(super::verify_rebound_identity("AXCheckBox", &original, &other),
            Err(ActionEffect::Refused { code: RefusalCode::StaleElement, .. })));
        Ok(())
    }

    #[test]
    fn ax_scroll_only_allows_a_fallback_if_no_page_could_have_run() {
        use super::super::ffi::{K_AX_ERROR_ACTION_UNSUPPORTED, K_AX_ERROR_CANNOT_COMPLETE, K_AX_ERROR_SUCCESS};
        use super::dispatch_ax_scroll_pages;

        let count = Cell::new(0);
        assert_eq!(
            dispatch_ax_scroll_pages(3.0, || {
                count.set(count.get() + 1);
                K_AX_ERROR_SUCCESS
            }),
            Ok(true)
        );
        assert_eq!(count.get(), 3);
        assert_eq!(dispatch_ax_scroll_pages(3.0, || K_AX_ERROR_ACTION_UNSUPPORTED), Ok(false));
        assert!(matches!(
            dispatch_ax_scroll_pages(3.0, || K_AX_ERROR_CANNOT_COMPLETE),
            Err(ActionEffect::Unverifiable { .. })
        ));

        let fence = RevocationFence::new();
        let _scope = FenceScope::install(&fence);
        let stopped = dispatch_ax_scroll_pages(3.0, || {
            fence.revoke();
            K_AX_ERROR_SUCCESS
        });
        assert!(matches!(stopped, Err(ActionEffect::Partial { delivered_count, .. }) if delivered_count.get() == 1));
    }

    /// A pid no process can hold: nothing here ever reaches a real app.
    const NO_SUCH_PID: u32 = 0x7fff_fff0;
    const BOUNDS: Rect = Rect { x: 0.0, y: 0.0, width: 400.0, height: 300.0 };

    thread_local! {
        static AFTER_PREFLIGHT: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) };
        static NATIVE_POSTS: Cell<usize> = const { Cell::new(0) };
        static NATIVE_POST_LOCATIONS: RefCell<Vec<(f64, f64)>> = const { RefCell::new(Vec::new()) };
    }

    pub(super) fn run_after_preflight() {
        AFTER_PREFLIGHT.with(|hook| {
            if let Some(f) = hook.borrow().as_ref() {
                f();
            }
        });
    }

    /// Unit tests record native posts instead of delivering them.
    pub(super) fn record_native_post(event: &CfRef) -> bool {
        NATIVE_POSTS.with(|n| n.set(n.get() + 1));
        // SAFETY: The borrowed CGEvent is live through the call.
        let point = unsafe { CGEventGetLocation(event.as_mut_ptr()) };
        NATIVE_POST_LOCATIONS.with(|trace| trace.borrow_mut().push((point.x, point.y)));
        false
    }

    pub(in crate::platform::macos) fn take_native_post_locations() -> Vec<(f64, f64)> {
        NATIVE_POST_LOCATIONS.with(|trace| std::mem::take(&mut *trace.borrow_mut()))
    }

    fn posts() -> usize {
        NATIVE_POSTS.with(Cell::get)
    }

    fn target(mode: DeliveryMode) -> MouseTarget {
        MouseTarget { pid: NO_SUCH_PID, window_id: 1, win_bounds: BOUNDS, mode }
    }

    fn move_mouse(mode: DeliveryMode) -> Result<(), ActionEffect> {
        let (moved, at) = (K_CG_EVENT_MOUSE_MOVED, (10.0, 10.0));
        target(mode).post(moved, K_CG_MOUSE_BUTTON_LEFT, at, 0, 0, None, &Mutex::new(None))
    }

    #[test]
    fn fence_tripped_during_preflight_blocks_the_native_post() {
        let fence = RevocationFence::new();
        let _scope = FenceScope::install(&fence);
        let tripper = fence.clone();
        AFTER_PREFLIGHT.with(|hook| *hook.borrow_mut() = Some(Box::new(move || tripper.revoke())));
        let before = posts();
        let res = move_mouse(DeliveryMode::Background);
        AFTER_PREFLIGHT.with(|hook| *hook.borrow_mut() = None);
        assert_eq!(res.err().and_then(|e| e.refusal_code()), Some(RefusalCode::LeaseRevoked));
        assert_eq!(posts(), before, "a fence tripped after preflight must stop the post");
    }

    #[test]
    fn revoked_fence_refuses_foreground_activation_before_any_ax_mutation() {
        let fence = RevocationFence::new();
        let _scope = FenceScope::install(&fence);
        fence.revoke();
        let before = posts();
        // Not frontmost, so the only way forward is activation (`AXFrontmost` / `AXRaise`).
        let res = ensure_foreground_mouse_target(NO_SUCH_PID, 1, (10.0, 10.0));
        assert_eq!(res.err().and_then(|e| e.refusal_code()), Some(RefusalCode::LeaseRevoked));
        let res = move_mouse(DeliveryMode::Foreground);
        assert_eq!(res.err().and_then(|e| e.refusal_code()), Some(RefusalCode::LeaseRevoked));
        assert_eq!(posts(), before);
    }

    #[test]
    fn mouse_events_unconditionally_stamp_zero_and_explicit_modifier_flags() -> Result<(), String> {
        use super::super::ffi::{
            CGEventRef, K_CG_EVENT_FLAG_MASK_ALTERNATE, K_CG_EVENT_FLAG_MASK_COMMAND, K_CG_EVENT_FLAG_MASK_CONTROL,
            K_CG_EVENT_FLAG_MASK_SHIFT, K_CG_EVENT_LEFT_MOUSE_DOWN,
        };
        use super::build_mouse_event;

        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGEventGetFlags(event: CGEventRef) -> u64;
        }

        let mod_mask = K_CG_EVENT_FLAG_MASK_SHIFT
            | K_CG_EVENT_FLAG_MASK_CONTROL
            | K_CG_EVENT_FLAG_MASK_ALTERNATE
            | K_CG_EVENT_FLAG_MASK_COMMAND;

        for mode in [DeliveryMode::Background, DeliveryMode::Foreground] {
            let flags = |flags| {
                let (down, left, at) = (K_CG_EVENT_LEFT_MOUSE_DOWN, K_CG_MOUSE_BUTTON_LEFT, (20.0, 30.0));
                build_mouse_event(1, BOUNDS, down, left, at, 1, flags, Some(1), None, mode)
                    // SAFETY: the event is a live owned CGEventRef.
                    .map(|ev| unsafe { CGEventGetFlags(ev.as_mut_ptr()) })
                    .map_err(|e| format!("{e:?}"))
            };
            assert_eq!(flags(0)?, 0, "{mode:?} click must explicitly set flags=0");
            let explicit = K_CG_EVENT_FLAG_MASK_SHIFT | K_CG_EVENT_FLAG_MASK_COMMAND;
            assert_eq!(flags(explicit)? & mod_mask, explicit, "{mode:?} click must preserve explicit modifier flags");
        }
        Ok(())
    }

    #[test]
    fn pressed_button_is_still_released_after_the_fence_trips() {
        let fence = RevocationFence::new();
        let _scope = FenceScope::install(&fence);
        let t = target(DeliveryMode::Background);
        let before = posts();
        let mut pressed = PressedButton::new(&t, K_CG_EVENT_LEFT_MOUSE_UP, K_CG_MOUSE_BUTTON_LEFT, 7, (5.0, 5.0));
        fence.revoke();
        let res = pressed.release(1, 0, &Mutex::new(None));
        assert_eq!(res.err().and_then(|e| e.refusal_code()), Some(RefusalCode::LeaseRevoked));
        drop(pressed);
        assert_eq!(posts(), before + 1, "the raw mouse-up for an issued press is never fenced");
    }

    #[test]
    fn background_mouse_entered_event_stamps_self_pid_window_routing_and_location() -> Result<(), String> {
        use super::super::ffi::{
            CGEventGetIntegerValueField, K_CG_EVENT_SOURCE_UNIX_PROCESS_ID, K_CG_EVENT_WINDOW_ID,
        };
        use super::build_background_mouse_entered_event;

        let wid = 4242_u64;
        let pt = (24.0, 36.0);
        let ev = build_background_mouse_entered_event(wid, BOUNDS, pt)
            .ok_or_else(|| "mouseEntered CGEvent should build".to_string())?;
        // SAFETY: `ev` is an owned live CGEventRef.
        unsafe {
            assert_eq!(
                CGEventGetIntegerValueField(ev.as_mut_ptr(), K_CG_EVENT_SOURCE_UNIX_PROCESS_ID),
                i64::from(std::process::id())
            );
            assert_eq!(CGEventGetIntegerValueField(ev.as_mut_ptr(), K_CG_EVENT_WINDOW_ID), wid as i64);
            let loc = CGEventGetLocation(ev.as_mut_ptr());
            assert!((loc.x - pt.0).abs() < 0.01 && (loc.y - pt.1).abs() < 0.01);
        }
        Ok(())
    }
}
