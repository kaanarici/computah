//! macOS semantic Accessibility actions (background AXPress, AXSetValue, secondary actions,
//! and real before/after scroll read-back metrics). Each AX mutation passes the revocation fence.

#![allow(unsafe_code, reason = "isolated macOS Accessibility action dispatch FFI")]

use std::ptr;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use crate::policy::plain_label;
use crate::protocol::{ActionKind, DeliveryMode, ScrollDirection, TextSelectionMode};
use crate::receipt::{ActionEffect, ReadbackEvidence, RefusalCode};

use super::ax::{
    check_live_element, copy_ax_bool_or_int, copy_ax_element, copy_ax_f64, copy_ax_string, copy_ax_value_text, element_window_id,
    is_attr_settable, read_checked_state, read_element_bounds, set_ax_timeout_secs,
};
use super::capture::{find_nonnegative_layer_window_by_id, query_above_window_records};
use super::ax_filters::{CheckedState, ax_element_pid, ax_element_pid_checked, copy_ax_element_array_paged, copy_ax_parent};
use super::cf_helpers::{ax_create_range, ax_value_range, cf_array_from_refs, cf_string};
use super::fence::check_fence;
use super::ffi::{
    AXUIElementCopyAttributeValue, AXUIElementCopyElementAtPosition, AXUIElementCreateApplication,
    AXUIElementPerformAction, AXUIElementRef, AXUIElementSetAttributeValue, AXUIElementSetMessagingTimeout, CFEqual,
    CFRange, CfRef, K_AX_ERROR_ACTION_UNSUPPORTED, K_AX_ERROR_ATTRIBUTE_UNSUPPORTED, K_AX_ERROR_CANNOT_COMPLETE,
    K_AX_ERROR_INVALID_UI_ELEMENT, K_AX_ERROR_NOT_IMPLEMENTED, K_AX_ERROR_SUCCESS, kCFBooleanFalse, kCFBooleanTrue,
};
use super::input::{MouseTarget, background_scope, post_single_focus_click};

const DISPATCH_READ_TIMEOUT_SECS: f32 = 0.25;
const DISPATCH_MUTATE_TIMEOUT_SECS: f32 = 1.0;

/// Roles for which macOS `AXPress` performs a genuine semantic activation in background mode.
/// Text inputs, table rows/cells, static text, images, and generic containers often return
/// `kAXErrorSuccess` to `AXPress` as a silent no-op without focusing the caret or selecting
/// the row, so they take the background pointer-click path instead.
/// `AXPopUpButton` and `AXMenuButton` are excluded because pressing them in background mode opens
/// a modal `NSMenu` that stays up across turns and steals key-window focus; callers must use
/// `select_option` (protected by `background_scope` + popup Z-order guard) or `foreground()`.
#[must_use]
pub(super) fn is_semantic_press_role(role: &str) -> bool {
    matches!(
        role,
        "AXButton"
            | "AXCheckBox"
            | "AXRadioButton"
            | "AXSwitch"
            | "AXMenuItem"
            | "AXMenuBarItem"
            | "AXLink"
            | "AXDisclosureTriangle"
            | "AXTabButton"
            | "AXTab"
            | "AXIncrementor"
    )
}

/// Roles whose direct activation opens a modal `NSMenu` that steals user key-window focus if left
/// open across background calls; callers should use `select_option` or enter `foreground()`.
#[must_use]
pub(super) fn is_background_popup_trigger_role(role: &str) -> bool {
    matches!(role, "AXPopUpButton" | "AXMenuButton")
}

pub(super) fn action_definitely_unrun(rc: i32) -> bool {
    matches!(rc, K_AX_ERROR_ACTION_UNSUPPORTED | K_AX_ERROR_ATTRIBUTE_UNSUPPORTED | K_AX_ERROR_NOT_IMPLEMENTED)
}

/// A scrollbar value is tied to a particular axis. Visible text ranges and a
/// container's first visible child can stay fixed or change identity as it scrolls.
pub(super) fn read_scroll_metric(el: AXUIElementRef, direction: ScrollDirection) -> Option<f64> {
    let bar_attr = match direction {
        ScrollDirection::Up | ScrollDirection::Down => "AXVerticalScrollBar",
        ScrollDirection::Left | ScrollDirection::Right => "AXHorizontalScrollBar",
    };
    let bar = copy_ax_element(el, bar_attr)?;
    copy_ax_f64(bar.as_ptr(), "AXValue").filter(|value| value.is_finite())
}

pub(super) fn classify_scroll_readback(element_id: u32, before: Option<f64>, after: Option<f64>) -> ActionEffect {
    match (before, after) {
        (Some(b), Some(a)) if (a - b).abs() > 1e-6 => ActionEffect::confirmed_one(ReadbackEvidence::ScrollChanged {
            element_id,
            before_scroll: Some(b),
            after_scroll: Some(a),
        }),
        (Some(_), Some(_)) => ActionEffect::unverifiable("scroll dispatched; scrollbar movement was not observed"),
        _ => ActionEffect::unverifiable("scroll dispatched; element exposes no readable scroll offset"),
    }
}

/// A single fenced press. None means the provider definitely did not run the command.
pub(super) fn perform_menu_press(el: AXUIElementRef, description: &str) -> Option<ActionEffect> {
    let act = cf_string("AXPress")?;
    if let Err(eff) = check_fence() {
        return Some(eff);
    }
    set_ax_timeout_secs(el, DISPATCH_MUTATE_TIMEOUT_SECS);
    // SAFETY: `el` and `act` are live CF objects.
    let rc = unsafe { AXUIElementPerformAction(el, act.as_ptr()) };
    set_ax_timeout_secs(el, DISPATCH_READ_TIMEOUT_SECS);
    if rc == K_AX_ERROR_SUCCESS {
        return Some(ActionEffect::unverifiable(format!("AXPress dispatched on {description}")));
    }
    if rc == K_AX_ERROR_INVALID_UI_ELEMENT {
        return Some(ActionEffect::refused(
            RefusalCode::StaleElement,
            format!("{description} became invalid before AXPress (kAXErrorInvalidUIElement / AXError {rc})"),
        ));
    }
    if action_definitely_unrun(rc) {
        return None;
    }
    Some(ActionEffect::unverifiable(format!(
        "AXPress on {description} returned AXError {rc}; refusing HID fallback to avoid double-trigger"
    )))
}

/// Poll checked (`AXValue`) and/or selected (`AXSelected`) state up to 120 ms in a single pass
/// so controls and sheet/view tabs that update asynchronously on the app's main loop (Electron,
/// Qt, and other cross-platform toolkits) are observed accurately without double-waiting or
/// misreporting no-ops.
pub(super) fn poll_toggle_or_selected_change(
    el: AXUIElementRef,
    before_checked: Option<bool>,
    before_selected: Option<bool>,
) -> (Option<CheckedState>, Option<bool>) {
    let want_checked = before_checked.map(|prev| if prev { CheckedState::Unchecked } else { CheckedState::Checked });
    let want_selected = before_selected == Some(false);
    // Callers click a control that did not change. A slow checkbox would be flipped back by that second press.
    let slow = before_checked.is_some() && copy_ax_string(el, "AXRole").as_deref() == Some("AXCheckBox");
    let deadline = Instant::now() + Duration::from_millis(if slow { 1000 } else { 120 });
    let mut last_checked = before_checked.and_then(|_| read_checked_state(el));
    let mut last_selected = before_selected.and_then(|_| copy_ax_bool_or_int(el, "AXSelected"));
    loop {
        let checked_flipped = want_checked.is_some() && last_checked == want_checked;
        let selected_flipped = want_selected && last_selected == Some(true);
        let unreadable = (before_checked.is_none() || last_checked.is_none())
            && (before_selected.is_none() || last_selected.is_none());
        if checked_flipped || selected_flipped || unreadable || check_fence().is_err() {
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        thread::sleep(remaining.min(Duration::from_millis(15)));
        if before_checked.is_some() {
            last_checked = read_checked_state(el);
        }
        if before_selected.is_some() {
            last_selected = copy_ax_bool_or_int(el, "AXSelected");
        }
    }
    (last_checked, last_selected)
}

/// Poll `read_checked_state` so controls that toggle asynchronously on the app's
/// main loop (e.g. Electron, Qt, and other cross-platform toolkits) are observed accurately
/// without misreporting `suspected_noop`.
pub(super) fn poll_checked_state_change(el: AXUIElementRef, prev_checked: bool) -> Option<CheckedState> {
    poll_toggle_or_selected_change(el, Some(prev_checked), None).0
}

fn poll_expanded_state_change(el: AXUIElementRef, desired: bool, timeout_ms: u64) -> Option<bool> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut last = copy_ax_bool_or_int(el, "AXExpanded");
    while last != Some(desired) && last.is_some() {
        if check_fence().is_err() {
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        thread::sleep(remaining.min(Duration::from_millis(15)));
        last = copy_ax_bool_or_int(el, "AXExpanded");
    }
    last
}

fn poll_value_change(el: AXUIElementRef, before: Option<&str>) -> Option<String> {
    let deadline = Instant::now() + Duration::from_millis(120);
    let mut last = copy_ax_string(el, "AXValue");
    while last.as_deref() == before {
        if check_fence().is_err() {
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        thread::sleep(remaining.min(Duration::from_millis(15)));
        last = copy_ax_string(el, "AXValue");
    }
    last
}

fn is_modal_role_or_subrole(el: AXUIElementRef) -> bool {
    if copy_ax_string(el, "AXRole").is_some_and(|r| matches!(r.as_str(), "AXSheet" | "AXDialog")) {
        return true;
    }
    copy_ax_string(el, "AXSubrole").is_some_and(|sub| {
        let lower = sub.to_ascii_lowercase();
        lower.contains("dialog") || lower.contains("alert") || lower.contains("modal")
    })
}

/// True when `el` itself or any ancestor up to 16 hops is an `AXSheet` / `AXDialog` / modal alert.
pub(super) fn is_element_in_modal(el: AXUIElementRef) -> bool {
    is_modal_role_or_subrole(el) || modal_ancestor(el).is_some()
}

fn modal_ancestor(el: AXUIElementRef) -> Option<CfRef> {
    let deadline = Instant::now() + Duration::from_millis(60);
    let mut cur = copy_ax_parent(el, deadline).ok()??;
    for _ in 0..16 {
        if is_modal_role_or_subrole(cur.as_ptr()) {
            return Some(cur);
        }
        cur = copy_ax_parent(cur.as_ptr(), deadline).ok()??;
    }
    None
}

/// Check the tree that actually supplied the button. A popup can have its own window
/// and a sheet can expose a proxy window ID, so verify AX ancestry as well.
pub(super) fn button_in_window(el: &CfRef, pid: u32, root: &CfRef) -> bool {
    ax_element_pid(el.as_ptr()) == Some(pid)
        && ax_element_pid(root.as_ptr()) == Some(pid)
        && (super::verify::element_matches_or_descends_from(el, root)
            || super::cf_helpers::ax_window_id(root.as_ptr())
                .is_some_and(|wid| element_window_id(el.as_ptr()) == Some(wid)))
}

/// The app's window with `AXModal` set, as `(window id, title)`.
fn app_modal_window(pid: u32) -> Option<(u64, String)> {
    let pid_i32 = i32::try_from(pid).ok()?;
    // SAFETY: Creates an owned AX application handle for read-only attribute queries.
    let app_el = CfRef::from_owned(unsafe { AXUIElementCreateApplication(pid_i32) })?;
    set_ax_timeout_secs(app_el.as_ptr(), 0.15);
    let (wid, win) = copy_ax_element_array_paged(app_el.as_ptr(), "AXWindows", 32).into_iter()
        .filter(|win| {
            set_ax_timeout_secs(win.as_ptr(), 0.05);
            copy_ax_bool_or_int(win.as_ptr(), "AXModal") == Some(true)
        })
        .filter_map(|win| Some((element_window_id(win.as_ptr())?, win)))
        .min_by_key(|(_, win)| copy_ax_bool_or_int(win.as_ptr(), "AXFocused") != Some(true))?;
    Some((wid, copy_ax_string(win.as_ptr(), "AXTitle").unwrap_or_default()))
}

/// Before dispatching a semantic mutation on a visible in-window element, verify it is not
/// blocked by an attached `AXSheet`, a covering same-app floating/modal window, or an in-window
/// modal dialog / overlay backdrop (e.g. confirmation modal or consent wall that appeared after
/// the last read). Scrolled off-screen controls and controls inside the modal/sheet itself remain
/// actionable.
pub(super) fn check_element_not_occluded_by_modal(
    element: &CfRef,
    element_id: u32,
    role: &str,
    ctx: &crate::driver::ActionContext<'_>,
) -> Result<Option<crate::protocol::Rect>, ActionEffect> {
    let el = element.as_ptr();
    let pid = ctx.lease.app.pid;
    let window_id = ctx.snapshot.window_id;
    let win_bounds = ctx.snapshot.window_bounds;
    if matches!(role, "AXMenuItem" | "AXMenuBarItem" | "AXMenu" | "AXMenuBar") {
        return Ok(None);
    }
    if win_bounds.width <= 0.0 || win_bounds.height <= 0.0 {
        return Ok(None);
    }
    // Native window chrome traffic-light buttons (Close / Minimize / Zoom / FullScreen) sit under
    // macOS 26's 66x20 traffic-light hover overlay window; never treat that chrome overlay as a
    // modal dialog blocking AXPress on the window's own close/zoom controls.
    if matches!(
        copy_ax_string(el, "AXSubrole").as_deref(),
        Some("AXCloseButton" | "AXMinimizeButton" | "AXZoomButton" | "AXFullScreenButton")
    ) {
        return Ok(None);
    }
    if let Some((modal_wid, title)) = app_modal_window(pid)
        && element_window_id(el) != Some(modal_wid)
    {
        return Err(ActionEffect::refused(
            RefusalCode::CoveredTarget,
            format!(
                "{role} [{element_id}] is blocked by app-modal window {modal_wid} (\"{title}\"); call \
                 read({{ windowId: {modal_wid} }}) to inspect or dismiss it"
            ),
        ));
    }
    if is_element_in_modal(el) {
        return Ok(None);
    }
    // Fast-path check for attached `AXSheets` (e.g. Save/Open/Confirm sheet blocking the entire
    // parent window, even for controls outside the sheet's bounding box). Only incurs AX IPC when
    // another same-PID window actually sits above `window_id` in WindowServer Z-order.
    // Window 0 would list every on-screen window as "above" and send the sheet probe hunting for a
    // window that does not exist.
    let above = u32::try_from(window_id).ok().filter(|&w| w != 0).map(query_above_window_records).unwrap_or_default();
    let has_same_pid_above = above.iter().any(|rec| rec.owner_pid == pid && u64::from(rec.window_id) != window_id);
    if has_same_pid_above {
        let sheets = super::ax::attached_sheet_window_ids(pid, window_id);
        let el_wid = element_window_id(el);
        if let Some(&sheet_wid) = sheets.first()
            && el_wid != Some(sheet_wid)
        {
            return Err(ActionEffect::refused(
                RefusalCode::CoveredTarget,
                format!(
                    "{role} [{element_id}] is blocked by an attached sheet (window {sheet_wid}); call read(\"sheet\") \
                     or read({{ windowId: {sheet_wid} }}) to inspect or dismiss it"
                ),
            ));
        }
    }
    let Some(el_bounds) = read_element_bounds(el) else {
        return Ok(None);
    };
    let Some(vis) = el_bounds.intersection(&win_bounds) else {
        return Ok(Some(el_bounds));
    };
    let Ok(pid_i32) = i32::try_from(pid) else {
        return Ok(Some(el_bounds));
    };
    let (cx, cy) = vis.center();
    // SAFETY: Creates an owned AX application handle with a short timeout and hit-tests `(cx, cy)`.
    let Some(app_el) = CfRef::from_owned(unsafe { AXUIElementCreateApplication(pid_i32) }) else {
        return Ok(Some(el_bounds));
    };
    // SAFETY: `app_el` is a live AXUIElementRef; bounds the hit-test IPC to 80 ms.
    unsafe {
        let _ = AXUIElementSetMessagingTimeout(app_el.as_ptr(), 0.08);
    }
    let mut hit_raw: AXUIElementRef = ptr::null();
    // SAFETY: `app_el` is live and `hit_raw` receives an owned (+1) AXUIElementRef on success.
    if unsafe { AXUIElementCopyElementAtPosition(app_el.as_ptr(), cx as f32, cy as f32, &mut hit_raw) }
        != K_AX_ERROR_SUCCESS
    {
        return Ok(Some(el_bounds));
    }
    let Some(hit) = CfRef::from_owned(hit_raw) else {
        return Ok(Some(el_bounds));
    };
    // SAFETY: Both `hit` and `el` are live CF objects.
    if unsafe { CFEqual(hit.as_ptr(), el) != 0 } {
        return Ok(Some(el_bounds));
    }
    // If hit-testing at `el`'s center landed on a DIFFERENT same-app window that is ACTUALLY
    // stacked ABOVE `el`'s window in WindowServer Z-order (e.g. a floating notification panel or
    // sheet covering a main window — never a parent document window behind an attached AXSheet,
    // nor a tiny non-selectable tooltip/chrome overlay like macOS 26's 66x20 traffic-light strip),
    // refuse with its exact windowId and title so callers can immediately `read({ windowId })`.
    if let (Some(el_wid), Some(hit_wid)) = (element_window_id(el), element_window_id(hit.as_ptr()))
        && hit_wid != el_wid
        && !(hit_wid == window_id && ctx.delivery_mode == DeliveryMode::Foreground
            && super::verify::is_panel_child(element, pid, window_id, el_wid, ax_element_pid(el)))
        && !(hit_wid == window_id && super::settings::is_usable_pane_window(pid, window_id, el_wid))
        && u32::try_from(el_wid)
            .ok()
            .is_some_and(|w| query_above_window_records(w).iter().any(|rec| u64::from(rec.window_id) == hit_wid))
        && let Ok(Some(cover)) = find_nonnegative_layer_window_by_id(pid, hit_wid)
        && super::capture::is_supported_cg_window(&cover)
    {
        // Another document of the app lying over this one blocks no text that accessibility sets directly.
        if matches!(ctx.kind, ActionKind::SelectText { .. } | ActionKind::SetValue { .. })
            && el_wid == window_id && !is_element_in_modal(hit.as_ptr())
            && let Some(panel) = super::ax::find_ax_window(pid, hit_wid)
            && element_window_id(panel.as_ptr()) == Some(hit_wid)
            && copy_ax_bool_or_int(panel.as_ptr(), "AXModal") == Some(false)
            && matches!(copy_ax_string(panel.as_ptr(), "AXSubrole").as_deref(), Some("AXFloatingWindow" | "AXStandardWindow"))
        {
            return Ok(Some(el_bounds));
        }
        // An untitled, non-modal popup overlay (such as Chrome's omnibox autocomplete dropdown)
        // spawned while editing a text field must not block typing or AXValue assignment into
        // that text field. Real dialogs, sheets, and titled floating windows remain refused.
        if matches!(ctx.kind, ActionKind::SetValue { .. } | ActionKind::TypeText { .. } | ActionKind::PressKey { .. })
            && matches!(role, "AXTextField" | "AXComboBox" | "AXSearchField")
            && el_wid == window_id
            && cover.title.is_empty()
            && !is_element_in_modal(hit.as_ptr())
            && super::ax::find_ax_window(pid, hit_wid).is_none_or(|popup| {
                copy_ax_bool_or_int(popup.as_ptr(), "AXModal") != Some(true)
                    && !matches!(
                        copy_ax_string(popup.as_ptr(), "AXSubrole").as_deref(),
                        Some("AXDialog" | "AXSystemDialog" | "AXSheet")
                    )
            })
        {
            return Ok(Some(el_bounds));
        }
        let cover_title = cover.title;
        return Err(ActionEffect::refused(
            RefusalCode::CoveredTarget,
            format!(
                "{role} [{element_id}] is covered by same-app window {hit_wid} (\"{cover_title}\"); call \
                 read({{ windowId: {hit_wid} }}) to inspect or dismiss it"
            ),
        ));
    }
    let hit_role = copy_ax_string(hit.as_ptr(), "AXRole").unwrap_or_default();
    // Window/web/scroll containers are never modal overlays; hitting one usually means the control
    // is scrolled out of an inner viewport or deep in a Chromium/Electron AX hierarchy.
    if matches!(hit_role.as_str(), "AXWindow" | "AXWebArea" | "AXScrollArea" | "AXSplitGroup") {
        return Ok(Some(el_bounds));
    }

    let deadline = Instant::now() + Duration::from_millis(120);
    let mut hit_in_modal = is_modal_role_or_subrole(hit.as_ptr());
    let mut cur = hit.clone();
    for _ in 0..64 {
        match copy_ax_parent(cur.as_ptr(), deadline) {
            Ok(Some(parent)) => {
                // SAFETY: Both `parent` and `el` are live CF objects.
                if unsafe { CFEqual(parent.as_ptr(), el) != 0 } {
                    return Ok(Some(el_bounds));
                }
                if !hit_in_modal && is_modal_role_or_subrole(parent.as_ptr()) {
                    hit_in_modal = true;
                }
                cur = parent;
            }
            _ => break,
        }
    }

    // If `hit` is an ancestor container of `el` (e.g. `AXWebArea` / parent `AXGroup` up to 64 hops
    // in Chromium/Electron DOMs) or `el` itself lives inside a modal dialog, `el` is not occluded.
    let mut el_cur = match copy_ax_parent(el, deadline) {
        Ok(Some(parent)) => parent,
        _ => return Ok(Some(el_bounds)),
    };
    for _ in 0..64 {
        // SAFETY: Both `el_cur` and `hit` are live CF objects.
        if unsafe { CFEqual(el_cur.as_ptr(), hit.as_ptr()) != 0 } || is_modal_role_or_subrole(el_cur.as_ptr()) {
            return Ok(Some(el_bounds));
        }
        match copy_ax_parent(el_cur.as_ptr(), deadline) {
            Ok(Some(parent)) => el_cur = parent,
            _ => break,
        }
    }

    if hit_in_modal {
        return Err(ActionEffect::refused(
            RefusalCode::CoveredTarget,
            format!(
                "{role} [{element_id}] is covered by an in-window modal or overlay; dismiss the overlay and re-read \
                 before acting"
            ),
        ));
    }
    Ok(Some(el_bounds))
}

/// Check whether `el` appears in `container`'s `AXSelectedChildren` (capped at 8 items).
fn element_in_selected_children(container: AXUIElementRef, el: AXUIElementRef) -> bool {
    copy_ax_element_array_paged(container, "AXSelectedChildren", 8).iter().any(|child| {
        // SAFETY: Both `child` and `el` are live CF objects.
        unsafe { CFEqual(child.as_ptr(), el) != 0 }
    })
}

enum ChildSelection {
    Skipped,
    Verified,
    Unverified(i32),
}

pub(super) fn try_select_via_parent_selected_children(
    el: AXUIElementRef,
    allowed_parent_roles: Option<&[&str]>,
    max_hops: usize,
) -> Result<bool, ActionEffect> {
    if place_grid_cursor(el)? {
        return Ok(true);
    }
    match select_child(el, allowed_parent_roles, max_hops)? {
        ChildSelection::Skipped => Ok(false),
        ChildSelection::Verified => Ok(true),
        ChildSelection::Unverified(_) => Err(ActionEffect::refused(
            RefusalCode::SurfaceIdentityUnproven, "Selection could not be verified; keyboard input not sent.",
        )),
    }
}

pub(super) fn try_selection_click(el: AXUIElementRef, element_id: u32, roles: &[&str], hops: usize) -> Option<ActionEffect> {
    match select_child(el, Some(roles), hops) {
        Ok(ChildSelection::Skipped) => None,
        Ok(ChildSelection::Verified) => Some(ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
            element_id,
            observed_value: "selected".to_string(),
            expected_value: Some("selected".to_string()),
        })),
        Ok(ChildSelection::Unverified(rc)) => Some(ActionEffect::Unverifiable {
            reason: format!("AXSelectedChildren returned {rc}; selection unverified. Check the selection before retrying."),
            delivery_uncertain: true,
        }),
        Err(effect) => Some(effect),
    }
}

fn select_child(el: AXUIElementRef, roles: Option<&[&str]>, max_hops: usize) -> Result<ChildSelection, ActionEffect> {
    let Some(attr) = cf_string("AXSelectedChildren") else {
        return Ok(ChildSelection::Skipped);
    };
    let deadline = Instant::now() + Duration::from_millis(120);
    let mut parent: Option<CfRef> = None;
    for _ in 0..max_hops {
        let Ok(Some(cur)) = copy_ax_parent(parent.as_ref().map_or(el, CfRef::as_ptr), deadline) else {
            break;
        };
        if roles.is_none_or(|allowed| copy_ax_string(cur.as_ptr(), "AXRole").as_deref().is_some_and(|r| allowed.contains(&r)))
            && is_attr_settable(cur.as_ptr(), "AXSelectedChildren")
            && let Some(selection) = cf_array_from_refs(&[el])
        {
            check_fence()?;
            set_ax_timeout_secs(cur.as_ptr(), DISPATCH_MUTATE_TIMEOUT_SECS);
            // SAFETY: `cur`, `attr`, and `selection` are live CF objects.
            let rc = unsafe { AXUIElementSetAttributeValue(cur.as_ptr(), attr.as_ptr(), selection.as_ptr()) };
            set_ax_timeout_secs(cur.as_ptr(), DISPATCH_READ_TIMEOUT_SECS);
            if poll_toggle_or_selected_change(el, None, Some(false)).1 == Some(true)
                || element_in_selected_children(cur.as_ptr(), el)
            {
                return Ok(ChildSelection::Verified);
            }
            return Ok(ChildSelection::Unverified(rc));
        }
        parent = Some(cur);
    }
    Ok(ChildSelection::Skipped)
}

fn web_area(el: AXUIElementRef) -> Result<Option<CfRef>, ()> {
    let deadline = Instant::now() + Duration::from_millis(60);
    let mut cur = copy_ax_parent(el, deadline).map_err(|_| ())?.ok_or(())?;
    for _ in 0..40 {
        match copy_ax_string(cur.as_ptr(), "AXRole").as_deref() {
            Some("AXWebArea") => return Ok(Some(cur)),
            Some("AXWindow" | "AXApplication") => return Ok(None),
            None => return Err(()),
            Some(_) => {}
        }
        cur = copy_ax_parent(cur.as_ptr(), deadline).map_err(|_| ())?.ok_or(())?;
    }
    Err(())
}

/// True when `el`'s live `AXUIElementCopyActionNames` includes the requested action.
pub(super) fn advertises(el: AXUIElementRef, action: &str) -> bool {
    let mut raw: super::ffi::CFArrayRef = ptr::null();
    set_ax_timeout_secs(el, DISPATCH_READ_TIMEOUT_SECS);
    // SAFETY: `el` is a live AXUIElementRef; `raw` receives a retained CFArray of CFStrings on success.
    let rc = unsafe { super::ffi::AXUIElementCopyActionNames(el, &mut raw) };
    if rc != K_AX_ERROR_SUCCESS || raw.is_null() {
        return false;
    }
    let Some(arr) = CfRef::from_owned(raw) else {
        return false;
    };
    // SAFETY: `arr` is a valid CFArray of CFString action names.
    let count = unsafe { super::ffi::CFArrayGetCount(arr.as_ptr()) }.clamp(0, 32);
    for idx in 0..count {
        // SAFETY: `idx` is within `0..count`.
        let item = unsafe { super::ffi::CFArrayGetValueAtIndex(arr.as_ptr(), idx) };
        if super::cf_helpers::cf_string_to_rust(item).as_deref() == Some(action) {
            return true;
        }
    }
    false
}

/// The table a Calc cell sits in directly. AppKit tables put rows and cells in between.
fn in_grid(cell: AXUIElementRef) -> Option<CfRef> {
    let grid = copy_ax_parent(cell, Instant::now() + Duration::from_millis(120)).ok().flatten()?;
    let role = |el| copy_ax_string(el, "AXRole");
    (role(cell).as_deref() == Some("AXTextField") && matches!(role(grid.as_ptr()).as_deref(), Some("AXTable" | "AXGrid")))
        .then_some(grid)
}

/// Drop the range a grid still has selected. Calc moves its cursor on a background click but keeps the old range,
/// so Delete, Tab and Return would act there instead of on the clicked cell.
pub(super) fn clear_grid_range(cell: AXUIElementRef) -> Result<(), ActionEffect> {
    let Some(grid) = in_grid(cell) else { return Ok(()) };
    let ranged = || !copy_ax_element_array_paged(grid.as_ptr(), "AXSelectedChildren", 1).is_empty();
    if !ranged() || !is_attr_settable(grid.as_ptr(), "AXSelectedChildren") {
        return Ok(());
    }
    let (Some(attr), Some(none)) = (cf_string("AXSelectedChildren"), cf_array_from_refs(&[])) else {
        return Ok(());
    };
    check_fence()?;
    // SAFETY: `grid`, `attr`, and `none` are live CF objects.
    unsafe { AXUIElementSetAttributeValue(grid.as_ptr(), attr.as_ptr(), none.as_ptr()) };
    if ranged() {
        return Err(ActionEffect::refused(
            RefusalCode::BackgroundUnavailable,
            "An earlier cell range is still selected, so keys would go there. Press an arrow key, then read again.",
        ));
    }
    Ok(())
}

/// Put Calc's cursor on a cell. Selecting the cell instead makes a one-cell range that Tab and Return cannot leave.
pub(super) fn place_grid_cursor(cell: AXUIElementRef) -> Result<bool, ActionEffect> {
    if in_grid(cell).is_none() {
        return Ok(false);
    }
    clear_grid_range(cell)?;
    Ok(try_focus_element_background(cell))
}

/// Attempt setting `AXFocused = true` directly on a focusable control and confirm within 80 ms.
pub(super) fn try_focus_element_background(el: AXUIElementRef) -> bool {
    if !is_attr_settable(el, "AXFocused") {
        return false;
    }
    let Some(attr) = cf_string("AXFocused") else {
        return false;
    };
    if check_fence().is_err() {
        return false;
    }
    set_ax_timeout_secs(el, DISPATCH_MUTATE_TIMEOUT_SECS);
    // SAFETY: `el`, `attr`, and `kCFBooleanTrue` are live CF objects.
    let rc = unsafe { AXUIElementSetAttributeValue(el, attr.as_ptr(), kCFBooleanTrue) };
    set_ax_timeout_secs(el, DISPATCH_READ_TIMEOUT_SECS);
    if action_definitely_unrun(rc) {
        return false;
    }
    let deadline = Instant::now() + Duration::from_millis(80);
    loop {
        if copy_ax_bool_or_int(el, "AXFocused") == Some(true) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(15));
    }
}

/// Callers must already have run `check_element_not_occluded_by_modal` against the leased window.
pub(super) fn try_semantic_click(el: AXUIElementRef, element_id: u32, role: &str) -> Option<ActionEffect> {
    if is_background_popup_trigger_role(role) {
        return None;
    }
    let in_web_pressable = !is_semantic_press_role(role) && matches!(web_area(el), Ok(Some(_))) && advertises(el, "AXPress");
    if !is_semantic_press_role(role) && !in_web_pressable {
        return None;
    }
    let is_tab_or_radio = role.contains("Radio") || matches!(role, "AXTab" | "AXTabButton");
    let before_checked = if role.contains("CheckBox") || role.contains("Radio") {
        match read_checked_state(el) {
            Some(CheckedState::Checked) => Some(true),
            Some(CheckedState::Unchecked) => Some(false),
            Some(CheckedState::Mixed) | None => None,
        }
    } else {
        None
    };
    let before_selected = if is_tab_or_radio { copy_ax_bool_or_int(el, "AXSelected") } else { None };
    let before_val = copy_ax_string(el, "AXValue");
    let before_focused = copy_ax_bool_or_int(el, "AXFocused").unwrap_or(false);

    // Some toolkits expose tabs/radios with a settable `AXSelected` attribute even when `AXPress`
    // is a no-op; try semantic `AXSelected = true` first before falling through to `AXPress`.
    if is_tab_or_radio
        && before_selected == Some(false)
        && is_attr_settable(el, "AXSelected")
        && let Some(attr) = cf_string("AXSelected")
    {
        if let Err(eff) = check_fence() {
            return Some(eff);
        }
        set_ax_timeout_secs(el, DISPATCH_MUTATE_TIMEOUT_SECS);
        // SAFETY: `el`, `attr`, and `kCFBooleanTrue` are valid live CF objects.
        let set_rc = unsafe { AXUIElementSetAttributeValue(el, attr.as_ptr(), kCFBooleanTrue) };
        set_ax_timeout_secs(el, DISPATCH_READ_TIMEOUT_SECS);
        if set_rc == K_AX_ERROR_INVALID_UI_ELEMENT {
            return Some(ActionEffect::refused(
                RefusalCode::StaleElement,
                format!("element [{element_id}] became invalid before AXSelected (kAXErrorInvalidUIElement / AXError {set_rc})"),
            ));
        }
        if !action_definitely_unrun(set_rc) && poll_toggle_or_selected_change(el, None, before_selected).1 == Some(true)
        {
            return Some(ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
                element_id,
                observed_value: "selected".to_string(),
                expected_value: Some("selected".to_string()),
            }));
        }
    }

    // Standard macOS selection containers (AXTabGroup, AXRadioGroup, AXTabBar, AXTable, AXList,
    // AXOutline, and tab-bar AXGroup containers) expose settable `AXSelectedChildren` on the
    // parent even when child `AXSelected` or `AXPress` is read-only/unsupported.
    if is_tab_or_radio && before_selected != Some(true) {
        const TAB_CONTAINERS: &[&str] =
            &["AXTabGroup", "AXRadioGroup", "AXTabBar", "AXTable", "AXOutline", "AXList", "AXGroup"];
        if let Some(effect) = try_selection_click(el, element_id, TAB_CONTAINERS, 2) {
            return Some(effect);
        }
    }

    let act = cf_string("AXPress")?;
    if let Err(eff) = check_fence() {
        return Some(eff);
    }
    set_ax_timeout_secs(el, DISPATCH_MUTATE_TIMEOUT_SECS);
    // SAFETY: `el` and `act` are live CF objects.
    let mut rc = unsafe { AXUIElementPerformAction(el, act.as_ptr()) };
    set_ax_timeout_secs(el, DISPATCH_READ_TIMEOUT_SECS);
    if action_definitely_unrun(rc)
        && let Some(pick_act) = cf_string("AXPick")
    {
        if let Err(eff) = check_fence() {
            return Some(eff);
        }
        set_ax_timeout_secs(el, DISPATCH_MUTATE_TIMEOUT_SECS);
        // SAFETY: `el` and `pick_act` are live CF objects.
        rc = unsafe { AXUIElementPerformAction(el, pick_act.as_ptr()) };
        set_ax_timeout_secs(el, DISPATCH_READ_TIMEOUT_SECS);
    }
    if rc == K_AX_ERROR_INVALID_UI_ELEMENT {
        return Some(ActionEffect::refused(
            RefusalCode::StaleElement,
            format!("element [{element_id}] became invalid before AXPress (kAXErrorInvalidUIElement / AXError {rc})"),
        ));
    }
    if action_definitely_unrun(rc) {
        return None;
    }
    let ambiguous = rc != K_AX_ERROR_SUCCESS;

    if before_checked.is_some() || before_selected == Some(false) {
        let (after_checked, after_selected) = poll_toggle_or_selected_change(el, before_checked, before_selected);
        if before_selected == Some(false) && after_selected == Some(true) {
            return Some(ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
                element_id,
                observed_value: "selected".to_string(),
                expected_value: Some("selected".to_string()),
            }));
        }
        if let Some(prev_ck) = before_checked {
            match after_checked {
                Some(CheckedState::Checked) if !prev_ck => {
                    return Some(ActionEffect::confirmed_one(ReadbackEvidence::CheckedFlipped {
                        element_id,
                        before: prev_ck,
                        after: true,
                    }));
                }
                Some(CheckedState::Unchecked) if prev_ck => {
                    return Some(ActionEffect::confirmed_one(ReadbackEvidence::CheckedFlipped {
                        element_id,
                        before: prev_ck,
                        after: false,
                    }));
                }
                _ => {}
            }
        }
        if before_selected == Some(true) && after_selected == Some(true) {
            return Some(ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
                element_id,
                observed_value: "selected".to_string(),
                expected_value: Some("selected".to_string()),
            }));
        }
        // Live read-back proved the toggle/tab element is still alive and neither AXSelected nor
        // AXValue changed — even when AXPress returned a non-zero AXError without switching state.
        if after_selected == Some(false) || after_checked.is_some() {
            return Some(ActionEffect::suspected_noop(
                "AXPress did not change checkbox/radio/tab state on live read-back",
            ));
        }
        return Some(ActionEffect::unverifiable("AXPress dispatched but checkbox/tab state could not be read back"));
    }

    let after_val = copy_ax_string(el, "AXValue");
    if after_val != before_val
        && let Some(observed) = after_val
    {
        return Some(ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
            element_id,
            observed_value: observed,
            expected_value: None,
        }));
    }

    let after_focused = copy_ax_bool_or_int(el, "AXFocused").unwrap_or(false);
    if !before_focused && after_focused {
        return Some(ActionEffect::confirmed_one(ReadbackEvidence::FocusChanged {
            element_id: Some(element_id),
            observed_role: Some(role.to_string()),
            observed_label: copy_ax_string(el, "AXTitle"),
        }));
    }

    if ambiguous {
        return Some(ActionEffect::unverifiable(format!(
            "AXPress returned AXError {rc}; refusing pointer fallback to avoid double-trigger"
        )));
    }
    Some(ActionEffect::unverifiable(
        "AXPress dispatched; element exposes no post-press value or focus transition to verify",
    ))
}

pub(super) fn perform_ax_set_value(
    el: AXUIElementRef,
    element_id: u32,
    value: &str,
    mode: DeliveryMode,
    expected: Option<u64>,
) -> ActionEffect {
    if let Err(eff) = check_live_element(el, mode) {
        return eff;
    }
    if !is_attr_settable(el, "AXValue") {
        return ActionEffect::refused(
            RefusalCode::BackgroundUnavailable,
            format!("element [{element_id}] AXValue attribute is not settable"),
        );
    }
    let before_val = if let Some(stamp) = expected {
        let too_long = super::ax::copy_ax_i64(el, "AXNumberOfCharacters")
            .is_some_and(|total| total > super::ax::LONG_TEXT_THRESHOLD);
        let cur = (!too_long).then(|| copy_ax_value_text(el)).flatten();
        if too_long || cur.as_deref().map(super::ax::text_stamp) != Some(stamp) {
            return ActionEffect::refused(
                RefusalCode::StaleSnapshot,
                "Field changed since the read or cannot be verified. Inspect the current text before replacing it.",
            );
        }
        cur
    } else {
        copy_ax_value_text(el)
    };
    let (Some(attr), Some(cf_val)) = (cf_string("AXValue"), cf_string(value)) else {
        return ActionEffect::refused(RefusalCode::InvalidAction, "failed to allocate CFString");
    };
    if let Err(eff) = check_fence() {
        return eff;
    }
    // WebKit puts a new AXValue into whichever page field holds the caret, not into `el`, so an unfocused field would
    // overwrite the last one edited. Move the caret first, and send nothing by AXValue when it did not move.
    if copy_ax_bool_or_int(el, "AXFocused") != Some(true)
        && ax_element_pid(el).is_none_or(|pid| !super::ax::is_chromium_or_electron_pid(pid))
        && !matches!(web_area(el), Ok(None))
        && !try_focus_element_background(el)
    {
        return ActionEffect::suspected_noop("the page field did not take the caret, so AXSetValue was not sent");
    }
    set_ax_timeout_secs(el, DISPATCH_MUTATE_TIMEOUT_SECS);
    // SAFETY: `el`, `attr`, and `cf_val` are valid live CF objects.
    let rc = unsafe { AXUIElementSetAttributeValue(el, attr.as_ptr(), cf_val.as_ptr()) };
    set_ax_timeout_secs(el, DISPATCH_READ_TIMEOUT_SECS);
    if rc == K_AX_ERROR_INVALID_UI_ELEMENT {
        return ActionEffect::refused(
            RefusalCode::StaleElement,
            format!("element [{element_id}] became invalid during AXSetValue (kAXErrorInvalidUIElement / AXError {rc})"),
        );
    }
    if rc != K_AX_ERROR_SUCCESS && rc != K_AX_ERROR_CANNOT_COMPLETE {
        return ActionEffect::refused(
            RefusalCode::BackgroundUnavailable,
            format!("AXSetValue failed with AXError {rc}"),
        );
    }
    let formatted_cell = CfRef::retain_borrowed(el).as_ref().is_some_and(super::verify::element_inside_virtual_table);
    let is_number_field = copy_ax_string(el, "AXRole").as_deref() == Some("AXIncrementor");
    let matches_want = |obs: &str| {
        obs == value
            || obs.parse::<f64>().is_ok_and(|n| is_number_field && value.trim().parse() == Ok(n))
            || (formatted_cell && before_val.as_deref() != Some(obs) && super::verify::values_format_equivalent(value, obs))
    };
    // A remote renderer can acknowledge AXSetValue before publishing its new accessibility value,
    // or a React controlled input can snap back on its next render frame. Poll up to 120 ms and
    // verify once after a 25 ms settle to catch immediate controlled-input reversion.
    let readback_deadline = Instant::now() + Duration::from_millis(120);
    let mut attempt = 0u32;
    let mut observed = loop {
        if check_fence().is_err() {
            set_ax_timeout_secs(el, DISPATCH_READ_TIMEOUT_SECS);
            return ActionEffect::unverifiable("AXSetValue dispatched before its lease was revoked");
        }
        let remaining = readback_deadline.saturating_duration_since(Instant::now());
        set_ax_timeout_secs(el, remaining.as_secs_f32().max(0.001));
        let obs = copy_ax_value_text(el);
        let remaining = readback_deadline.saturating_duration_since(Instant::now());
        if obs.as_deref().is_some_and(matches_want) || remaining.is_zero() {
            break obs;
        }
        attempt += 1;
        thread::sleep(remaining.min(Duration::from_millis(15)));
    };
    if attempt == 0 && observed.as_deref().is_some_and(matches_want) && check_fence().is_ok() {
        thread::sleep(Duration::from_millis(25));
        set_ax_timeout_secs(el, DISPATCH_READ_TIMEOUT_SECS);
        observed = copy_ax_value_text(el);
    }
    set_ax_timeout_secs(el, DISPATCH_READ_TIMEOUT_SECS);
    match observed {
        Some(observed) if matches_want(&observed) => {
            // Focus single-line inputs (e.g. address bars, spreadsheet Name Boxes, search fields)
            // after confirmed AXSetValue so a follow-up `press("Enter")` submits this field rather
            // than the previously focused control. Best-effort and strictly in-window (no activation).
            if check_fence().is_ok()
                && !value.contains('\n')
                && matches!(
                    copy_ax_string(el, "AXRole").as_deref(),
                    Some("AXComboBox" | "AXTextField" | "AXSearchField" | "AXTextArea")
                )
                && is_attr_settable(el, "AXFocused")
                && let Some(focus_attr) = cf_string("AXFocused")
            {
                // SAFETY: `el`, `focus_attr`, and `kCFBooleanTrue` are valid live CF objects.
                let _ = unsafe { AXUIElementSetAttributeValue(el, focus_attr.as_ptr(), kCFBooleanTrue) };
            }
            ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
                element_id,
                observed_value: observed,
                expected_value: Some(value.to_string()),
            })
        }
        Some(observed) if !formatted_cell && Some(&observed) != before_val.as_ref() => ActionEffect::Unverifiable {
            reason: "The field changed to a different value. Inspect it before replacing the text.".into(),
            delivery_uncertain: true,
        },
        Some(observed) => {
            ActionEffect::suspected_noop(format!("AXSetValue returned success, but read-back returned \"{observed}\""))
        }
        None => ActionEffect::Unverifiable {
            reason: "Could not read the field after setting it. Inspect the field before retrying.".into(),
            delivery_uncertain: true,
        },
    }
}

pub(super) fn perform_ax_action_with_readback(el: AXUIElementRef, element_id: u32, action_name: &str) -> ActionEffect {
    let Some(cf_act) = cf_string(action_name) else {
        return ActionEffect::refused(RefusalCode::InvalidAction, "invalid action name");
    };
    let before = copy_ax_string(el, "AXValue");
    if let Err(eff) = check_fence() {
        return eff;
    }
    set_ax_timeout_secs(el, DISPATCH_MUTATE_TIMEOUT_SECS);
    // SAFETY: `el` and `cf_act` are live CF objects.
    let rc = unsafe { AXUIElementPerformAction(el, cf_act.as_ptr()) };
    set_ax_timeout_secs(el, DISPATCH_READ_TIMEOUT_SECS);
    if rc == K_AX_ERROR_INVALID_UI_ELEMENT {
        return ActionEffect::refused(
            RefusalCode::StaleElement,
            format!(
                "element [{element_id}] became invalid during AXPerformAction({action_name}) (kAXErrorInvalidUIElement / AXError {rc})"
            ),
        );
    }
    if rc != K_AX_ERROR_SUCCESS && rc != K_AX_ERROR_CANNOT_COMPLETE {
        return ActionEffect::refused(
            RefusalCode::BackgroundUnavailable,
            format!("AXPerformAction({action_name}) failed with AXError {rc}"),
        );
    }
    let after = poll_value_change(el, before.as_deref());
    if after != before
        && let Some(val) = after
    {
        return ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
            element_id,
            observed_value: val,
            expected_value: None,
        });
    }
    if rc == K_AX_ERROR_CANNOT_COMPLETE {
        return ActionEffect::unverifiable(format!(
            "AXPerformAction({action_name}) returned CannotComplete; action may have already executed"
        ));
    }
    ActionEffect::unverifiable(format!("AXPerformAction({action_name}) dispatched"))
}

/// Idempotent stateful checkbox/switch/toggle transition using exact 3-state live `AXValue` read-back.
pub(super) fn perform_set_checked(el: AXUIElementRef, element_id: u32, desired: bool) -> ActionEffect {
    let expected = if desired { "checked" } else { "unchecked" };
    let before = match read_checked_state(el) {
        Some(CheckedState::Checked) => true,
        Some(CheckedState::Unchecked) => false,
        Some(CheckedState::Mixed) => {
            return ActionEffect::refused(
                RefusalCode::BackgroundUnavailable,
                format!("element [{element_id}] is in mixed/indeterminate state; click directly and re-observe"),
            );
        }
        None => {
            if ax_element_pid_checked(el) == Err(K_AX_ERROR_INVALID_UI_ELEMENT) {
                return ActionEffect::refused(
                    RefusalCode::StaleElement,
                    format!(
                        "element [{element_id}] became invalid before set_checked read (kAXErrorInvalidUIElement / AXError {K_AX_ERROR_INVALID_UI_ELEMENT})"
                    ),
                );
            }
            return ActionEffect::refused(
                RefusalCode::BackgroundUnavailable,
                format!("element [{element_id}] exposes no live binary AXValue checked state"),
            );
        }
    };
    if before == desired {
        return ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
            element_id,
            observed_value: expected.to_string(),
            expected_value: Some(expected.to_string()),
        });
    }
    let Some(act) = cf_string("AXPress") else {
        return ActionEffect::refused(RefusalCode::InvalidAction, "failed to allocate AXPress action name");
    };
    if let Err(eff) = check_fence() {
        return eff;
    }
    set_ax_timeout_secs(el, DISPATCH_MUTATE_TIMEOUT_SECS);
    // SAFETY: `el` and `act` are valid live CF objects.
    let rc = unsafe { AXUIElementPerformAction(el, act.as_ptr()) };
    set_ax_timeout_secs(el, DISPATCH_READ_TIMEOUT_SECS);
    if rc == K_AX_ERROR_INVALID_UI_ELEMENT {
        return ActionEffect::refused(
            RefusalCode::StaleElement,
            format!(
                "element [{element_id}] became invalid during set_checked AXPress (kAXErrorInvalidUIElement / AXError {rc})"
            ),
        );
    }
    if rc != K_AX_ERROR_SUCCESS && rc != K_AX_ERROR_CANNOT_COMPLETE {
        return ActionEffect::refused(
            RefusalCode::BackgroundUnavailable,
            format!("AXPress for set_checked failed with AXError {rc}"),
        );
    }
    let expected_state = if desired { CheckedState::Checked } else { CheckedState::Unchecked };
    match poll_checked_state_change(el, before) {
        Some(after) if after == expected_state => {
            ActionEffect::confirmed_one(ReadbackEvidence::CheckedFlipped { element_id, before, after: desired })
        }
        Some(_) if rc == K_AX_ERROR_CANNOT_COMPLETE => {
            ActionEffect::unverifiable("AXPress for set_checked returned CannotComplete; click may have fired")
        }
        Some(_) => ActionEffect::suspected_noop(format!("AXPress succeeded but element did not become {expected}")),
        None => ActionEffect::unverifiable("AXPress dispatched but checked state could not be read back"),
    }
}

fn web_popup_host(el: AXUIElementRef, role: &str) -> Result<Option<CfRef>, ActionEffect> {
    if role != "AXPopUpButton" {
        return Ok(None);
    }
    let unknown = || ActionEffect::refused(RefusalCode::StaleSnapshot, "Cannot identify the dropdown host. Read it again.");
    let Some(area) = web_area(el).map_err(|()| unknown())? else {
        return Ok(None);
    };
    if copy_ax_string(el, "AXPopupValue").as_deref() != Some("menu") {
        return Err(unknown());
    }
    copy_ax_element(area.as_ptr(), "AXParent")
        .filter(|parent| copy_ax_string(parent.as_ptr(), "AXRole").as_deref() == Some("AXScrollArea"))
        .map(Some)
        .ok_or_else(unknown)
}

const WEB_SELECT_TYPEAHEAD_RESET: Duration = Duration::from_millis(1_050);

// Read-relative ids change on every snapshot. Chromium keeps its type-ahead
// buffer on the control, even across a blur, so key the delay by AX identity.
static RECENT_WEB_SELECTIONS: Mutex<Vec<(CfRef, Instant)>> = Mutex::new(Vec::new());

/// Extract the leading non-space, non-colon type-ahead prefix for a web `<select>`.
#[must_use]
fn web_select_typeahead_prefix(want: &str) -> &str {
    want.split([' ', ':']).next().unwrap_or("")
}

/// True when an observed `<select>` `AXValue` matches `want` either exactly (case-insensitively)
/// or as a full leading token of `want` followed by a separator (e.g. option `"RWC-184"` when the
/// caller passed `"RWC-184: Overlay inspector..."`).
#[must_use]
fn web_select_matches_want(obs: &str, want: &str) -> bool {
    let obs_t = obs.trim();
    let want_t = want.trim();
    if obs_t.is_empty() || want_t.is_empty() {
        return false;
    }
    if obs_t.eq_ignore_ascii_case(want_t) {
        return true;
    }
    if obs_t.len() < 2 || want_t.len() <= obs_t.len() || !want_t.is_char_boundary(obs_t.len()) {
        return false;
    }
    let (head, tail) = want_t.split_at(obs_t.len());
    head.eq_ignore_ascii_case(obs_t)
        && tail.chars().next().is_some_and(|ch| matches!(ch, ':' | ' ' | '–' | '—' | '(' | '/'))
}

/// Non-raising background `<select>` selection inside an `AXWebArea`: focuses via `AXFocused = true`
/// inside `BackgroundFocusScope` and posts non-space type-ahead prefix keystrokes via `CGEventPostToPid`.
/// Never expands the dropdown or sends space (which can pop open a focus-stealing layer-101 NSMenu).
fn select_web_popup_background(
    control: &CfRef,
    element_id: u32,
    want: &str,
    raw_value: &str,
    before_val: Option<&str>,
    pid: u32,
    window_id: u64,
) -> ActionEffect {
    let el = control.as_ptr();
    let prefix = web_select_typeahead_prefix(want);
    if prefix.is_empty() || want.chars().any(char::is_control) {
        return ActionEffect::refused(RefusalCode::InvalidAction, "web dropdown option must start with printable non-space text");
    }
    if copy_ax_bool_or_int(el, "AXExpanded") == Some(true) {
        return ActionEffect::refused(RefusalCode::BackgroundUnavailable, "Close the existing menu before selecting.");
    }
    if !super::keyboard::background_key_focus_available() {
        return ActionEffect::refused(
            RefusalCode::BackgroundUnavailable,
            "this macOS build cannot preserve user keyboard focus for background web dropdown selection",
        );
    }
    let previous = RECENT_WEB_SELECTIONS.lock().ok().and_then(|mut recent| {
        recent.retain(|(_, at)| at.elapsed() < WEB_SELECT_TYPEAHEAD_RESET);
        recent.iter().find(|(other, _)| super::verify::same_element(control, other)).map(|(_, at)| *at)
    });
    if let Some(at) = previous {
        while at.elapsed() < WEB_SELECT_TYPEAHEAD_RESET {
            if let Err(effect) = check_fence() {
                return effect;
            }
            thread::sleep(WEB_SELECT_TYPEAHEAD_RESET.saturating_sub(at.elapsed()).min(Duration::from_millis(25)));
        }
        if copy_ax_string(el, "AXValue").as_deref() != before_val || copy_ax_bool_or_int(el, "AXExpanded") != Some(false) {
            return ActionEffect::refused(RefusalCode::StaleSnapshot, "Dropdown changed while waiting for type-ahead. Read it again.");
        }
    }
    let _scope = match super::focus::BackgroundFocusScope::enter(pid, window_id, true) {
        Ok(scope) => scope,
        Err(eff) => return eff,
    };
    let _z_guard = _scope.start_popup_z_order_guard();
    for attempt in 0..4 {
        if let Err(eff) = check_fence() {
            return eff;
        }
        if attempt > 0 {
            thread::sleep(Duration::from_millis(25));
            if let Err(eff) = check_fence() {
                return eff;
            }
        }
        if copy_ax_bool_or_int(el, "AXFocused") != Some(true) {
            let _ = try_focus_element_background(el);
        }
        if ax_element_pid_checked(el) == Err(K_AX_ERROR_INVALID_UI_ELEMENT) {
            return ActionEffect::refused(RefusalCode::StaleElement, format!("element [{element_id}] became invalid"));
        }
        if copy_ax_bool_or_int(el, "AXExpanded") == Some(true) {
            cancel_open_popup(None, el);
            return ActionEffect::refused(RefusalCode::BackgroundUnavailable, "web dropdown expanded unexpectedly; cancelled");
        }
        if let Err(eff) = check_fence() {
            return eff;
        }
        if copy_ax_bool_or_int(el, "AXFocused") == Some(true) {
            break;
        }
    }
    if copy_ax_bool_or_int(el, "AXFocused") != Some(true) {
        return ActionEffect::refused(
            RefusalCode::BackgroundUnavailable,
            format!("could not focus web dropdown [{element_id}] in background mode"),
        );
    }
    thread::sleep(Duration::from_millis(25));

    for (idx, ch) in prefix.chars().enumerate() {
        if idx > 0 {
            thread::sleep(Duration::from_millis(5));
        }
        if let Err(eff) = super::keyboard::post_text_char(pid, window_id, DeliveryMode::Background, ch) {
            return eff;
        }
    }
    if let Ok(mut recent) = RECENT_WEB_SELECTIONS.lock() {
        recent.push((control.clone(), Instant::now()));
    }

    let mut last_observed = None;
    let deadline = Instant::now() + Duration::from_millis(250);
    loop {
        if copy_ax_bool_or_int(el, "AXExpanded") == Some(true) {
            cancel_open_popup(None, el);
            return ActionEffect::refused(
                RefusalCode::BackgroundUnavailable,
                "web dropdown expanded during background selection; cancelled to preserve user focus",
            );
        }
        if let Some(obs) = copy_ax_string(el, "AXValue") {
            if web_select_matches_want(&obs, want) && copy_ax_bool_or_int(el, "AXExpanded") != Some(true) {
                return ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
                    element_id,
                    observed_value: obs,
                    expected_value: Some(raw_value.to_string()),
                });
            }
            last_observed = Some(obs);
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() || check_fence().is_err() {
            break;
        }
        thread::sleep(rem.min(Duration::from_millis(10)));
    }
    if copy_ax_bool_or_int(el, "AXExpanded") == Some(true) {
        cancel_open_popup(None, el);
    }
    if ax_element_pid_checked(el) == Err(K_AX_ERROR_INVALID_UI_ELEMENT) {
        return ActionEffect::refused(RefusalCode::StaleElement, format!("element [{element_id}] became invalid"));
    }
    if last_observed.as_deref() != before_val
        && let Some(obs) = last_observed
    {
        return ActionEffect::partial(
            1,
            format!(
                "web dropdown [{element_id}] changed to {:?} instead of {:?}; inspect before retrying",
                plain_label(&obs, 64),
                plain_label(want, 64)
            ),
        )
        .unwrap_or_else(|_| ActionEffect::unverifiable("web dropdown changed to a different option"));
    }
    ActionEffect::refused(
        RefusalCode::InvalidAction,
        format!(
            "option \"{}\" could not be selected on web dropdown [{element_id}] (current: {:?})",
            plain_label(want, 64),
            last_observed.as_deref().unwrap_or("")
        ),
    )
}

/// Idempotent stateful expand/collapse transition using live `AXExpanded` read-back.
pub(super) fn perform_set_expanded(
    control: &CfRef,
    element_id: u32,
    desired: bool,
    role: &str,
    target: &MouseTarget,
    last_self_input: &Mutex<Option<Instant>>,
) -> ActionEffect {
    let el = control.as_ptr();
    let expected = if desired { "expanded" } else { "collapsed" };
    let Some(before) = copy_ax_bool_or_int(el, "AXExpanded") else {
        let code = if ax_element_pid_checked(el) == Err(K_AX_ERROR_INVALID_UI_ELEMENT) {
            RefusalCode::StaleElement
        } else { RefusalCode::BackgroundUnavailable };
        return ActionEffect::refused(code, format!("element [{element_id}] exposes no live AXExpanded state"));
    };
    if before == desired {
        return ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
            element_id,
            observed_value: expected.to_string(),
            expected_value: Some(expected.to_string()),
        });
    }
    if desired && role == "AXPopUpButton" && matches!(web_area(el), Ok(Some(_))) {
        if target.mode == DeliveryMode::Foreground {
            // AXPress can leave Electron's document blurred after the native menu closes.
            // A real click also runs focus handlers that may replace the original select.
            let Some(pt) = read_element_bounds(el).and_then(|b| target.win_bounds.contained_point(b.center())) else {
                return ActionEffect::refused(RefusalCode::CoveredTarget, "Cannot locate the web dropdown in the target window.");
            };
            if let Err(eff) = post_single_focus_click(
                target.pid, target.window_id, target.win_bounds, pt, target.mode, last_self_input, Some(control),
            ) {
                return eff;
            }
            return expanded_readback(el, element_id, desired, K_AX_ERROR_SUCCESS);
        }
        return ActionEffect::refused(
            RefusalCode::BackgroundUnavailable,
            "Expanding a web dropdown opens a modal popup that can divert typing. Use select(ref, value) or foreground().",
        );
    }
    let mut rc = K_AX_ERROR_ATTRIBUTE_UNSUPPORTED;
    if is_attr_settable(el, "AXExpanded")
        && let Some(attr) = cf_string("AXExpanded")
    {
        if let Err(eff) = check_fence() {
            return eff;
        }
        set_ax_timeout_secs(el, DISPATCH_MUTATE_TIMEOUT_SECS);
        // SAFETY: `el`, `attr`, and the CFBoolean constant are valid live CF objects.
        rc = unsafe {
            let val = if desired { kCFBooleanTrue } else { kCFBooleanFalse };
            AXUIElementSetAttributeValue(el, attr.as_ptr(), val)
        };
        set_ax_timeout_secs(el, DISPATCH_READ_TIMEOUT_SECS);
    }
    if action_definitely_unrun(rc) {
        let Some(act) = cf_string("AXPress") else {
            return ActionEffect::refused(RefusalCode::InvalidAction, "failed to allocate AXPress action name");
        };
        if let Err(eff) = check_fence() {
            return eff;
        }
        set_ax_timeout_secs(el, DISPATCH_MUTATE_TIMEOUT_SECS);
        // SAFETY: `el` and `act` are valid live CF objects.
        rc = unsafe { AXUIElementPerformAction(el, act.as_ptr()) };
        set_ax_timeout_secs(el, DISPATCH_READ_TIMEOUT_SECS);
        if action_definitely_unrun(rc) {
            return ActionEffect::refused(
                RefusalCode::BackgroundUnavailable,
                format!("AXExpanded set and AXPress both failed (AXError {rc})"),
            );
        }
    }
    expanded_readback(el, element_id, desired, rc)
}

fn expanded_readback(el: AXUIElementRef, element_id: u32, desired: bool, rc: i32) -> ActionEffect {
    let expected = if desired { "expanded" } else { "collapsed" };
    match poll_expanded_state_change(el, desired, 120) {
        Some(after) if after == desired => ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
            element_id,
            observed_value: expected.to_string(),
            expected_value: Some(expected.to_string()),
        }),
        Some(_) if rc != K_AX_ERROR_SUCCESS => {
            ActionEffect::unverifiable("expand/collapse returned an error; state transition unverifiable")
        }
        Some(_) => {
            ActionEffect::suspected_noop(format!("expand/collapse dispatched but element did not become {expected}"))
        }
        None => ActionEffect::unverifiable("expand/collapse dispatched but AXExpanded could not be read back"),
    }
}

fn read_option_label(el: AXUIElementRef) -> Option<String> {
    for attr in ["AXTitle", "AXValue", "AXDescription"] {
        if let Some(val) = copy_ax_string(el, attr) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn menu_items(menu: AXUIElementRef, pid: u32) -> Vec<(CfRef, String)> {
    copy_ax_element_array_paged(menu, "AXChildren", 65).into_iter()
        .filter(|item| ax_element_pid(item.as_ptr()) == Some(pid))
        .filter_map(|item| read_option_label(item.as_ptr()).map(|label| (item, label))).collect()
}

fn collect_popup_option_items(el: AXUIElementRef, pid: u32) -> (Option<CfRef>, Vec<(CfRef, String)>) {
    let mut menu_container: Option<CfRef> = None;
    let mut direct_items: Vec<(CfRef, String)> = Vec::new();
    for child in copy_ax_element_array_paged(el, "AXChildren", 65) {
        if ax_element_pid(child.as_ptr()) != Some(pid) {
            continue;
        }
        let role = copy_ax_string(child.as_ptr(), "AXRole").unwrap_or_default();
        if matches!(role.as_str(), "AXMenu" | "AXList" | "AXTable") {
            let items = menu_items(child.as_ptr(), pid);
            if !items.is_empty() {
                return (Some(child), items);
            }
            menu_container.get_or_insert(child);
        } else if role == "AXScrollArea" {
            for sub in copy_ax_element_array_paged(child.as_ptr(), "AXChildren", 8) {
                if ax_element_pid(sub.as_ptr()) != Some(pid) {
                    continue;
                }
                let sub_role = copy_ax_string(sub.as_ptr(), "AXRole").unwrap_or_default();
                if matches!(sub_role.as_str(), "AXList" | "AXTable" | "AXMenu") {
                    let items = menu_items(sub.as_ptr(), pid);
                    if !items.is_empty() {
                        return (Some(sub), items);
                    }
                }
            }
        } else if matches!(role.as_str(), "AXMenuItem" | "AXStaticText" | "AXRow")
            && let Some(label) = read_option_label(child.as_ptr())
        {
            direct_items.push((child, label));
        }
    }
    (menu_container, direct_items)
}

fn cancel_open_popup(menu_el: Option<&CfRef>, control_el: AXUIElementRef) {
    let Some(cancel) = cf_string("AXCancel") else {
        return;
    };
    if let Some(menu) = menu_el {
        set_ax_timeout_secs(menu.as_ptr(), DISPATCH_READ_TIMEOUT_SECS);
        // SAFETY: `menu` and `cancel` are live CF objects.
        let rc = unsafe { AXUIElementPerformAction(menu.as_ptr(), cancel.as_ptr()) };
        if !action_definitely_unrun(rc) {
            poll_expanded_state_change(control_el, false, 450);
            return;
        }
    }
    set_ax_timeout_secs(control_el, DISPATCH_READ_TIMEOUT_SECS);
    // SAFETY: `control_el` and `cancel` are live CF objects.
    unsafe {
        let _ = AXUIElementPerformAction(control_el, cancel.as_ptr());
    }
}

pub(super) fn perform_select_option(
    control: &CfRef,
    element_id: u32,
    value: &str,
    target: &MouseTarget,
    last_self_input: &Mutex<Option<Instant>>,
    expected: Option<u64>,
) -> ActionEffect {
    let el = control.as_ptr();
    let MouseTarget { mode, pid, window_id, .. } = *target;
    let role = match check_live_element(el, mode) {
        Ok(role) => role,
        Err(eff) => return eff,
    };
    let want = value.trim();
    let read_value = || copy_ax_string(el, "AXValue").or_else(|| {
        if role == "AXPopUpButton" { None } else { copy_ax_string(el, "AXTitle") }
    });
    let before_val = read_value();
    if expected.is_some_and(|stamp| before_val.as_deref().map(super::ax::text_stamp) != Some(stamp)) {
        return ActionEffect::refused(RefusalCode::StaleSnapshot, "Selection changed since the read. Inspect it before replacing it.");
    }
    if let Some(current) = &before_val && !want.is_empty() && current.trim().eq_ignore_ascii_case(want)
        && copy_ax_bool_or_int(el, "AXExpanded") != Some(true)
    {
        return ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
            element_id, observed_value: current.clone(), expected_value: Some(value.to_string()),
        });
    }
    if mode == DeliveryMode::Background && role == "AXPopUpButton" {
        match web_area(el) {
            Ok(Some(_)) => return select_web_popup_background(control, element_id, want, value, before_val.as_deref(), pid, window_id),
            Ok(None) => {}
            Err(()) => {
                let code = if ax_element_pid_checked(el) == Err(K_AX_ERROR_INVALID_UI_ELEMENT) {
                    RefusalCode::StaleElement
                } else {
                    RefusalCode::StaleSnapshot
                };
                return ActionEffect::refused(code, "Cannot identify the dropdown host. Read it again.");
            }
        }
    }
    let host = match web_popup_host(el, &role) {
        Ok(host) => host,
        Err(effect) => return effect,
    };
    if !want.is_empty() && host.is_none() && is_attr_settable(el, "AXValue") {
        return perform_ax_set_value(el, element_id, value, mode, expected);
    }

    let scope = match background_scope(mode, pid, window_id, false) {
        Ok(scope) => scope,
        Err(eff) => return eff,
    };
    let _popup_z_guard = scope.as_ref().and_then(super::focus::BackgroundFocusScope::start_popup_z_order_guard);

    let (mut menu_el, mut items) = collect_popup_option_items(el, pid);
    let mut opener_thread: Option<thread::JoinHandle<bool>> = None;
    if let Some(parent) = &host {
        let menus = || copy_ax_element_array_paged(parent.as_ptr(), "AXChildren", 8).into_iter().filter(|node| {
            ax_element_pid(node.as_ptr()) == Some(pid) && copy_ax_string(node.as_ptr(), "AXRole").as_deref() == Some("AXMenu")
        });
        if menus().next().is_some() || copy_ax_bool_or_int(el, "AXExpanded") != Some(false) {
            return ActionEffect::refused(RefusalCode::BackgroundUnavailable, "Close the existing menu before selecting.");
        }
        if items.len() != 1 || copy_ax_bool_or_int(items[0].0.as_ptr(), "AXSelected") != Some(true)
            || copy_ax_string(items[0].0.as_ptr(), "AXRole").as_deref() != Some("AXMenuItem")
        {
            return ActionEffect::refused(RefusalCode::BackgroundUnavailable, "Cannot identify the selected option.");
        }
        let expanded = perform_set_expanded(control, element_id, true, &role, target, last_self_input);
        if !expanded.is_confirmed() {
            return expanded;
        }
        let mut opened = menus();
        menu_el = opened.next();
        items = menu_el.as_ref().map(|menu| menu_items(menu.as_ptr(), pid)).unwrap_or_default();
        let labels = collect_popup_option_items(el, pid).1;
        if opened.next().is_some() || !labels.iter().map(|item| &item.1).eq(items.iter().map(|item| &item.1)) {
            cancel_open_popup(menu_el.as_ref(), el);
            return ActionEffect::refused(RefusalCode::StaleSnapshot, "Popup choices do not match the control. Read it again.");
        }
    } else if items.is_empty() {
        // AppKit NSPopUpButton enters modal NSMenu tracking synchronously inside AXShowMenu/AXPress.
        // Dispatch AXShowMenu on a short-lived worker thread while `_popup_z_guard` keeps the user's
        // frontmost window on top within ~1ms, and press the target AXMenuItem as soon as the menu opens.
        if let Err(eff) = check_fence() {
            return eff;
        }
        if let Some(el_owned) = CfRef::retain_borrowed(el) {
            opener_thread = thread::Builder::new()
                .name("computah-popup-open".to_string())
                .spawn(move || {
                    for action_name in ["AXShowMenu", "AXPress"] {
                        let Some(cf_act) = cf_string(action_name) else {
                            continue;
                        };
                        set_ax_timeout_secs(el_owned.as_ptr(), 0.35);
                        // SAFETY: `el_owned` and `cf_act` are valid owned live CF objects.
                        let rc = unsafe { AXUIElementPerformAction(el_owned.as_ptr(), cf_act.as_ptr()) };
                        set_ax_timeout_secs(el_owned.as_ptr(), DISPATCH_READ_TIMEOUT_SECS);
                        if !action_definitely_unrun(rc) {
                            return true;
                        }
                    }
                    false
                })
                .ok();
        }
        let deadline = Instant::now() + Duration::from_millis(750);
        loop {
            if let Err(eff) = check_fence() {
                cancel_open_popup(menu_el.as_ref(), el);
                return eff;
            }
            let (found_menu, found_items) = collect_popup_option_items(el, pid);
            if found_menu.is_some() {
                menu_el = found_menu;
            }
            if !found_items.is_empty() {
                items = found_items;
                break;
            }
            if opener_thread.as_ref().is_some_and(thread::JoinHandle::is_finished)
                && let Some(h) = opener_thread.take()
                && !h.join().unwrap_or(false)
            {
                return ActionEffect::refused(
                    RefusalCode::BackgroundUnavailable,
                    format!("element [{element_id}] supports neither AXValue assignment nor popup menu actions"),
                );
            }
            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(3));
        }
    }

    if items.is_empty() || items.len() > 64 {
        cancel_open_popup(menu_el.as_ref(), el);
        return ActionEffect::refused(RefusalCode::BackgroundUnavailable, "Could not verify the full menu (1–64 choices).");
    }

    let exact = items.iter().any(|(_, label)| label == want);
    let mut matches = items.iter().filter(|(_, label)| if exact { label == want } else { label.eq_ignore_ascii_case(want) });
    let Some((chosen_el, chosen_label)) = matches.next() else {
        cancel_open_popup(menu_el.as_ref(), el);
        let available: Vec<String> = items.iter().take(20).map(|(_, l)| plain_label(l, 48)).collect();
        return ActionEffect::refused(
            RefusalCode::InvalidAction,
            format!(
                "option \"{}\" not found on element [{element_id}]; available: {}",
                plain_label(want, 64),
                available.join(", ")
            ),
        );
    };
    if matches.next().is_some() {
        cancel_open_popup(menu_el.as_ref(), el);
        return ActionEffect::refused(RefusalCode::InvalidAction, "Multiple options match that label. Inspect the menu before choosing.");
    }
    if copy_ax_bool_or_int(chosen_el.as_ptr(), "AXEnabled") == Some(false)
        || read_option_label(chosen_el.as_ptr()).as_ref() != Some(chosen_label)
        || (host.is_some() && (copy_ax_string(el, "AXValue") != before_val
            || copy_ax_string(chosen_el.as_ptr(), "AXRole").as_deref() != Some("AXMenuItem")))
    {
        cancel_open_popup(menu_el.as_ref(), el);
        return ActionEffect::refused(RefusalCode::StaleSnapshot, "Option disabled or selection changed. Read again.");
    }
    if let Err(eff) = check_live_element(chosen_el.as_ptr(), mode).and_then(|_| check_fence()) {
        cancel_open_popup(menu_el.as_ref(), el);
        if eff.refusal_code() == Some(RefusalCode::StaleElement) {
            return ActionEffect::refused(RefusalCode::StaleSnapshot, "Option changed. Read the control again.");
        }
        return eff;
    }

    let mut press_rc = K_AX_ERROR_ACTION_UNSUPPORTED;
    for act_name in ["AXPress", "AXPick"] {
        let Some(cf_act) = cf_string(act_name) else {
            continue;
        };
        set_ax_timeout_secs(chosen_el.as_ptr(), DISPATCH_MUTATE_TIMEOUT_SECS);
        // SAFETY: `chosen_el` and `cf_act` are live CF objects.
        press_rc = unsafe { AXUIElementPerformAction(chosen_el.as_ptr(), cf_act.as_ptr()) };
        set_ax_timeout_secs(chosen_el.as_ptr(), DISPATCH_READ_TIMEOUT_SECS);
        if !action_definitely_unrun(press_rc) {
            break;
        }
    }
    if press_rc != K_AX_ERROR_SUCCESS && press_rc != K_AX_ERROR_CANNOT_COMPLETE {
        cancel_open_popup(menu_el.as_ref(), el);
        if !action_definitely_unrun(press_rc) {
            return ActionEffect::unverifiable(format!("Selection returned AXError {press_rc}. Check the value before continuing."));
        }
        return ActionEffect::refused(
            RefusalCode::BackgroundUnavailable,
            format!("selecting option \"{}\" failed with AXError {press_rc}", plain_label(chosen_label, 48)),
        );
    }

    let readback_deadline = Instant::now() + Duration::from_millis(400);
    let mut last_observed: Option<String> = None;
    loop {
        if let Some(observed) = read_value() {
            if observed.trim() == chosen_label {
                if let Some(h) = opener_thread.take() {
                    drop(h.join());
                }
                // Wait briefly for the transient NSMenu AX children to finish tearing down while
                // the background focus / Z-order guards remain active so immediate post-action
                // readback does not index stale AXMenuItem nodes.
                let close_deadline = Instant::now() + Duration::from_millis(300);
                let still_open = || match &host {
                    Some(_) => copy_ax_bool_or_int(el, "AXExpanded") != Some(false),
                    None => !collect_popup_option_items(el, pid).1.is_empty(),
                };
                while still_open() && check_fence().is_ok() {
                    let rem = close_deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        break;
                    }
                    thread::sleep(rem.min(Duration::from_millis(10)));
                }
                if host.is_some() && still_open() {
                    return ActionEffect::unverifiable("Selection dispatched, but menu dismissal could not be verified.");
                }
                last_observed = read_value();
                break;
            }
            last_observed = Some(observed);
        }
        if Instant::now() >= readback_deadline {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    if let Some(h) = opener_thread.take() {
        drop(h.join());
    }

    if let Some(observed) = last_observed {
        if observed.trim() != chosen_label {
            return ActionEffect::suspected_noop(format!(
                "requested option {:?} but the control shows {:?}; inspect it before retrying",
                plain_label(chosen_label, 48), plain_label(&observed, 48)
            ));
        }
        return ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
            element_id,
            observed_value: observed,
            expected_value: Some(value.to_string()),
        });
    }
    ActionEffect::unverifiable(format!(
        "selected option \"{}\" on element [{element_id}]; read-back unavailable",
        plain_label(chosen_label, 48)
    ))
}

/// Compute the UTF-16 `(location, length)` `CFRange` for `text` (optionally disambiguated by
/// `prefix` and `suffix`) inside `value`. `Before`/`After` collapse the range to a caret right
/// before or after `text`.
#[must_use]
pub(super) fn compute_utf16_selection_range(
    value: &str,
    text: &str,
    prefix: &str,
    suffix: &str,
    mode: TextSelectionMode,
) -> Option<(usize, usize)> {
    if text.is_empty() {
        return None;
    }
    let needle = format!("{prefix}{text}{suffix}");
    let byte_idx = value.find(&needle)?;
    let start_byte = byte_idx + prefix.len();
    let loc_utf16 = value[..start_byte].encode_utf16().count();
    let len_utf16 = text.encode_utf16().count();
    Some(match mode {
        TextSelectionMode::Select => (loc_utf16, len_utf16),
        TextSelectionMode::Before => (loc_utf16, 0),
        TextSelectionMode::After => (loc_utf16 + len_utf16, 0),
    })
}

/// Select a substring or place the caret before/after a substring inside a non-secure native text
/// element via `AXSelectedTextRange`, with live read-back verification.
pub(super) fn perform_select_text(
    el: AXUIElementRef,
    element_id: u32,
    text: &str,
    prefix: Option<&str>,
    suffix: Option<&str>,
    selection_mode: TextSelectionMode,
    delivery_mode: DeliveryMode,
) -> ActionEffect {
    if let Err(eff) = check_live_element(el, delivery_mode) {
        return eff;
    }
    let Some(value) = copy_ax_string(el, "AXValue") else {
        if ax_element_pid_checked(el) == Err(K_AX_ERROR_INVALID_UI_ELEMENT) {
            return ActionEffect::refused(
                RefusalCode::StaleElement,
                format!(
                    "element [{element_id}] became invalid before select_text read (kAXErrorInvalidUIElement / AXError {K_AX_ERROR_INVALID_UI_ELEMENT})"
                ),
            );
        }
        return ActionEffect::refused(
            RefusalCode::InvalidAction,
            format!("element [{element_id}] exposes no readable AXValue for select_text"),
        );
    };
    let Some((loc, len)) =
        compute_utf16_selection_range(&value, text, prefix.unwrap_or(""), suffix.unwrap_or(""), selection_mode)
    else {
        return ActionEffect::refused(
            RefusalCode::InvalidAction,
            format!("text \"{}\" not found in element [{element_id}]", plain_label(text, 48)),
        );
    };
    let (Ok(location), Ok(length)) = (isize::try_from(loc), isize::try_from(len)) else {
        return ActionEffect::refused(RefusalCode::InvalidAction, "selection range overflows CFRange");
    };
    let Some(range_val) = ax_create_range(CFRange { location, length }) else {
        return ActionEffect::refused(RefusalCode::InvalidAction, "failed to allocate AXValue CFRange");
    };
    let Some(attr) = cf_string("AXSelectedTextRange") else {
        return ActionEffect::refused(RefusalCode::InvalidAction, "failed to allocate AXSelectedTextRange");
    };
    if let Err(eff) = check_fence() {
        return eff;
    }
    set_ax_timeout_secs(el, DISPATCH_MUTATE_TIMEOUT_SECS);
    // SAFETY: `el`, `attr`, and `range_val` are live owned/borrowed CF objects.
    let rc = unsafe { AXUIElementSetAttributeValue(el, attr.as_ptr(), range_val.as_ptr()) };
    set_ax_timeout_secs(el, DISPATCH_READ_TIMEOUT_SECS);
    if rc == K_AX_ERROR_INVALID_UI_ELEMENT {
        return ActionEffect::refused(
            RefusalCode::StaleElement,
            format!(
                "element [{element_id}] became invalid during AXSelectedTextRange (kAXErrorInvalidUIElement / AXError {rc})"
            ),
        );
    }
    if action_definitely_unrun(rc) {
        return ActionEffect::refused(
            RefusalCode::InvalidAction,
            format!("element [{element_id}] rejected AXSelectedTextRange (AXError {rc})"),
        );
    }
    // Live read-back of `AXSelectedTextRange` with bounded settle (<= 250 ms) for async web/Electron
    // contenteditable fields whose selection updates on the next renderer tick.
    let settle_deadline = Instant::now() + Duration::from_millis(250);
    let mut last_observed: Option<CFRange> = None;
    loop {
        let mut raw = ptr::null();
        // SAFETY: Reads back `AXSelectedTextRange` on live `el`.
        let read_rc = unsafe { AXUIElementCopyAttributeValue(el, attr.as_ptr(), &raw mut raw) };
        if read_rc == K_AX_ERROR_SUCCESS
            && let Some(cf) = CfRef::from_owned(raw)
            && let Some(observed) = ax_value_range(cf.as_ptr())
        {
            if observed.location == location && observed.length == length {
                return ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
                    element_id,
                    observed_value: format!("range {location}..{}", location + length),
                    expected_value: Some(format!("range {location}..{}", location + length)),
                });
            }
            last_observed = Some(observed);
        } else if last_observed.is_none() {
            break;
        }
        if Instant::now() >= settle_deadline || check_fence().is_err() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    if let Some(observed) = last_observed {
        // Chromium/Electron contenteditable fields can land the selection while reporting a stale
        // collapsed range on `AXSelectedTextRange`; return unverifiable when `SetAttribute` returned
        // success so follow-up `type` steps in a batch are not falsely aborted.
        if rc == K_AX_ERROR_SUCCESS && matches!(web_area(el), Ok(Some(_))) {
            return ActionEffect::unverifiable(format!(
                "AXSelectedTextRange set to {location}..{} (web control reported {}..{})",
                location + length,
                observed.location,
                observed.location + observed.length,
            ));
        }
        return ActionEffect::suspected_noop(format!(
            "AXSelectedTextRange read back {}..{} instead of {location}..{}",
            observed.location,
            observed.location + observed.length,
            location + length
        ));
    }
    ActionEffect::unverifiable(format!(
        "AXSelectedTextRange set to {location}..{} on element [{element_id}]; read-back unavailable",
        location + length
    ))
}

#[cfg(test)]
mod tests {
    use crate::protocol::TextSelectionMode;

    use super::{
        compute_utf16_selection_range, is_background_popup_trigger_role, is_semantic_press_role,
        web_select_matches_want, web_select_typeahead_prefix,
    };

    #[test]
    fn web_select_prefix_and_token_match_accepts_suffixed_labels_and_rejects_mismatches() {
        assert_eq!(web_select_typeahead_prefix("RWC-184: Overlay inspector"), "RWC-184");
        assert_eq!(web_select_typeahead_prefix("Duplicate"), "Duplicate");
        assert!(web_select_matches_want("Duplicate", "duplicate"));
        assert!(web_select_matches_want("RWC-184", "RWC-184: Overlay inspector opens without an active panel"));
        assert!(web_select_matches_want("Navy", "Navy (Default)"));
        assert!(!web_select_matches_want("Release", "Research"));
        assert!(!web_select_matches_want("R", "RWC-184"));
        assert!(!web_select_matches_want("RWC", "RWC-184"));
    }

    #[test]
    fn utf16_selection_range_handles_prefix_suffix_modes_and_emoji() {
        let s = "Hello 👋 world, hello world!";
        // "Hello 👋 " = 6 ASCII + 2 UTF-16 (surrogate pair) + 1 space = 9 UTF-16 units.
        assert_eq!(compute_utf16_selection_range(s, "world", "👋 ", ",", TextSelectionMode::Select), Some((9, 5)));
        assert_eq!(compute_utf16_selection_range(s, "world", "👋 ", ",", TextSelectionMode::Before), Some((9, 0)));
        assert_eq!(compute_utf16_selection_range(s, "world", "👋 ", ",", TextSelectionMode::After), Some((14, 0)));
        assert_eq!(compute_utf16_selection_range(s, "world", "hello ", "!", TextSelectionMode::Select), Some((22, 5)));
        assert_eq!(compute_utf16_selection_range(s, "missing", "", "", TextSelectionMode::Select), None);
    }

    #[test]
    fn semantic_press_is_restricted_to_pressable_controls() {
        for role in ["AXButton", "AXCheckBox", "AXRadioButton", "AXMenuItem"] {
            assert!(is_semantic_press_role(role), "{role}");
        }
        for role in ["AXTextField", "AXTextArea", "AXRow", "AXCell", "AXGroup", "AXStaticText"] {
            assert!(!is_semantic_press_role(role), "{role}");
        }
        for role in ["AXPopUpButton", "AXMenuButton"] {
            assert!(!is_semantic_press_role(role) && is_background_popup_trigger_role(role), "{role}");
        }
        assert!(!is_background_popup_trigger_role("AXButton"));
    }
}
