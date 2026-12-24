//! macOS foreground z-order/frontmost verification, background keyboard focus verification,
//! and readback-verified AX window operations. Every AX mutation (activation,
//! raise, focus, window op) passes the in-flight revocation fence immediately before it is issued.

#![allow(unsafe_code, reason = "isolated macOS Accessibility & WindowServer verification FFI")]

use std::ffi::c_void;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use std::{ptr, thread};

use crate::platform::foreground_lease::{ForegroundNow, foreground_held};
use crate::platform::planner::{WindowOverlayRecord, is_same_pid_foreground_target};
use crate::protocol::{DeliveryMode, Rect, WindowOperation};
use crate::receipt::{ActionEffect, ReadbackEvidence, RefusalCode};

use super::ax::{
    APP_MESSAGING_TIMEOUT_SECS, attached_sheet_window_ids, check_live_element, copy_ax_bool_or_int, copy_ax_element,
    copy_ax_string, element_window_id, find_ax_window, read_element_bounds,
};
use super::ax_actions::try_select_via_parent_selected_children;
use super::ax_filters::copy_ax_parent;
use super::capture::{
    SystemBackdropKind, find_nonnegative_layer_window_by_id, foreground_window_hits, query_above_window_records,
};
use super::cf_helpers::{
    ax_create_point, ax_create_size, ax_window_id, bundle_identifier_for_path, bundle_root_from_exec, cf_string,
    frontmost_application_pid, optional_spis, process_path, query_session_security,
};
use super::fence::check_fence;
use super::ffi::{
    AXUIElementCopyElementAtPosition, AXUIElementCreateApplication, AXUIElementCreateSystemWide, AXUIElementGetPid,
    AXUIElementPerformAction, AXUIElementSetAttributeValue, AXUIElementSetMessagingTimeout, CFEqual, CGPoint, CGSize,
    CfRef, GetProcessForPID, K_AX_ERROR_INVALID_UI_ELEMENT, K_AX_ERROR_SUCCESS, ProcessSerialNumber, kCFBooleanFalse,
    kCFBooleanTrue,
};
use super::input::post_single_focus_click;
use super::objc_rt::{AutoreleasePool, ensure_appkit_loaded, objc_class, objc_msgSend, objc_sel};

/// `NSApplicationActivateAllWindows | NSApplicationActivateIgnoringOtherApps`.
const NS_APP_ACTIVATE_ALL_AND_IGNORING_OTHERS: usize = (1 << 0) | (1 << 1);
const MAX_FOCUS_DESCENDANT_HOPS: usize = 24;

/// Request activation via AppKit `NSRunningApplication.activateWithOptions:` so non-native
/// cross-platform apps (and apps with no windows, such as Finder on the desktop) reliably become
/// frontmost even when `AXFrontmost` is ignored.
pub(super) fn activate_running_application(pid: i32, options: usize) -> bool {
    let _pool = AutoreleasePool::new();
    if !ensure_appkit_loaded() {
        return false;
    }
    // SAFETY: Invokes documented AppKit `+[NSRunningApplication runningApplicationWithProcessIdentifier:]`
    // and `-[NSRunningApplication activateWithOptions:]` inside an active autorelease pool.
    unsafe {
        let Some(cls) = objc_class("NSRunningApplication") else {
            return false;
        };
        let Some(sel_by_pid) = objc_sel("runningApplicationWithProcessIdentifier:") else {
            return false;
        };
        let Some(sel_activate) = objc_sel("activateWithOptions:") else {
            return false;
        };
        let get_app: extern "C" fn(*mut c_void, *mut c_void, i32) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        let app = get_app(cls, sel_by_pid, pid);
        if app.is_null() {
            return false;
        }
        let activate: extern "C" fn(*mut c_void, *mut c_void, usize) -> u8 =
            std::mem::transmute(objc_msgSend as *const c_void);
        activate(app, sel_activate, options) != 0
    }
}

/// The quickest way to bring an app forward: a few milliseconds from any thread.
pub(super) fn activate_via_set_front_process(pid: i32) {
    let Some(set_front) = optional_spis().set_front_process_with_options else {
        return;
    };
    let mut psn = ProcessSerialNumber::default();
    // SAFETY: `GetProcessForPID` populates `psn`; `SetFrontProcessWithOptions` activates it.
    unsafe {
        if GetProcessForPID(pid, &mut psn) == 0 && (psn.high_long_of_psn != 0 || psn.low_long_of_psn != 0) {
            let _ = set_front(&psn, 0);
        }
    }
}

fn activate_app_and_raise_window_inner(pid: u32, window_id: Option<u64>, fenced: bool) -> Result<(), ActionEffect> {
    if fenced {
        check_fence()?;
    }
    let Ok(pid_i32) = i32::try_from(pid) else {
        return Ok(());
    };
    activate_via_set_front_process(pid_i32);
    // SAFETY: Creates owned AX application handle and requests frontmost + window raise.
    if let Some(app_el) = CfRef::from_owned(unsafe { AXUIElementCreateApplication(pid_i32) }) {
        // SAFETY: `app_el` is a live AXUIElementRef.
        unsafe {
            let _ = AXUIElementSetMessagingTimeout(app_el.as_ptr(), APP_MESSAGING_TIMEOUT_SECS);
        }
        if let Some(attr) = cf_string("AXFrontmost") {
            if fenced {
                check_fence()?;
            }
            // SAFETY: `app_el`, `attr`, and `kCFBooleanTrue` are live CF objects.
            unsafe {
                let _ = AXUIElementSetAttributeValue(app_el.as_ptr(), attr.as_ptr(), kCFBooleanTrue);
            }
        }
    }
    if let Some(wid) = window_id
        && let Some(win_el) = find_ax_window(pid, wid)
        && let Some(raise) = cf_string("AXRaise")
    {
        if fenced {
            check_fence()?;
        }
        // SAFETY: `win_el` and `raise` are live CF objects.
        unsafe {
            let _ = AXUIElementPerformAction(win_el.as_ptr(), raise.as_ptr());
        }
    }
    // Off the main thread, `activateWithOptions:` blocks for a second. Use it only when the calls above did not work.
    let deadline = Instant::now() + Duration::from_millis(100);
    while frontmost_application_pid() != Some(pid) {
        if fenced {
            check_fence()?;
        }
        if Instant::now() >= deadline {
            activate_running_application(pid_i32, NS_APP_ACTIVATE_ALL_AND_IGNORING_OTHERS);
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

fn activate_app_and_raise_window(pid: u32, window_id: u64) -> Result<(), ActionEffect> {
    activate_app_and_raise_window_inner(pid, Some(window_id), true)
}

/// Final fallback when macOS 14+ Cooperative Activation ignores `NSRunningApplication` /
/// `SetFrontProcessWithOptions` from an `LSUIElement` helper: activate the already-running bundle
/// through LaunchServices (`/usr/bin/open -b <bundle_id>` or `<bundle_path>`) with a bounded wait.
fn activate_via_launch_services(pid: u32) {
    let Some(exec_path) = process_path(pid) else {
        return;
    };
    let Some(bundle_path) = bundle_root_from_exec(&exec_path) else {
        return;
    };
    let mut cmd = Command::new("/usr/bin/open");
    if let Some(bundle_id) = bundle_identifier_for_path(&bundle_path) {
        cmd.args(["-b", &bundle_id]);
    } else {
        cmd.arg(&bundle_path);
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    let Ok(mut child) = cmd.spawn() else {
        return;
    };
    let deadline = Instant::now() + Duration::from_millis(800);
    loop {
        if let Ok(Some(_)) = child.try_wait() {
            break;
        }
        if Instant::now() >= deadline {
            drop(child.kill());
            drop(child.wait());
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
}

/// Activate the leased app/window immediately upon entering foreground mode and wait briefly for
/// WindowServer to report it frontmost so subsequent foreground clicks/keys succeed without stall.
/// Checks `is_live` before activating and before every retry so a concurrent Stop or `end_foreground`
/// can never be overtaken by a late activation or window raise. False unless the app holds the front.
pub(super) fn activate_foreground_app(pid: u32, window_id: Option<u64>, is_live: &dyn Fn() -> bool) -> bool {
    if !is_live() {
        return true;
    }
    drop(activate_app_and_raise_window_inner(pid, window_id, false));
    for attempt in 0..24 {
        if !is_live() || frontmost_application_pid() == Some(pid) {
            break;
        }
        if attempt == 5 || attempt == 10 {
            match i32::try_from(pid) {
                Ok(pid_i32) if attempt == 5 => activate_via_set_front_process(pid_i32),
                _ => activate_via_launch_services(pid),
            }
            if !is_live() {
                break;
            }
            drop(activate_app_and_raise_window_inner(pid, window_id, false));
        }
        thread::sleep(Duration::from_millis(20));
    }
    !is_live()
        || foreground_held(14, Duration::from_millis(4), || match frontmost_application_pid() {
            Some(front) if front == pid && is_live() => ForegroundNow::Target,
            None if is_live() => ForegroundNow::Nobody,
            _ => ForegroundNow::Other,
        }) == Some(true)
}

/// Before EVERY foreground mouse/scroll/drag event: activate target app/window, verify frontmost
/// PID equals leased PID, and verify the topmost window at `(x, y)` in z-order IS the leased
/// window or a verified same-PID overlay/sheet stacked above it (never another app or unrelated
/// sibling window).
pub(super) fn ensure_foreground_mouse_target(pid: u32, window_id: u64, pt: (f64, f64)) -> Result<(), ActionEffect> {
    check_mouse_target(pid, window_id, pt, true)
}

// During a held sequence, losing the target aborts immediately. Never raise a moved window under a drag.
pub(super) fn check_mouse_target(pid: u32, window_id: u64, pt: (f64, f64), activate: bool) -> Result<(), ActionEffect> {
    let target_hit = |top: Option<(u32, u64)>| -> bool {
        let Some((top_pid, top_wid)) = top else {
            return false;
        };
        if top_pid != pid {
            return false;
        }
        if top_wid == window_id {
            return true;
        }
        let above = u32::try_from(window_id).ok().map(query_above_window_records).unwrap_or_default();
        let sheets = attached_sheet_window_ids(pid, window_id);
        is_same_pid_foreground_target(pid, window_id, top, &above, &sheets)
    };
    let current_hit = || {
        let (top, below_backdrop, backdrop_kind) = foreground_window_hits(pt.0, pt.1);
        // WindowServer can place display-sized click-through system backdrops (Dock,
        // NotificationCenter, ControlCenter, WindowManager) above uncovered apps. Skip them only
        // when the window immediately underneath is our target and global AX hit-testing confirms
        // no real foreground UI (such as a visible notification banner) covers `pt`.
        if let Some((backdrop_pid, _)) = top
            && let Some(below) = below_backdrop
            && let Some(kind) = backdrop_kind
            && target_hit(Some(below))
            && should_skip_system_backdrop(pid, backdrop_pid, kind, system_ax_hit_pid(pt))
        {
            Some(below)
        } else {
            top
        }
    };
    let is_clear = || frontmost_application_pid() == Some(pid) && target_hit(current_hit());
    if activate && !is_clear() {
        activate_app_and_raise_window(pid, window_id)?;
        for attempt in 0..16 {
            if is_clear() {
                break;
            }
            if attempt == 5 && frontmost_application_pid() != Some(pid) {
                check_fence()?;
                activate_via_launch_services(pid);
                activate_app_and_raise_window(pid, window_id)?;
            }
            thread::sleep(Duration::from_millis(15));
        }
    }
    let front_pid = frontmost_application_pid();
    if front_pid != Some(pid) {
        return Err(ActionEffect::refused(
            RefusalCode::CoveredTarget,
            format!("leased app pid {pid} is not frontmost (frontmost={front_pid:?}); refusing foreground mouse input"),
        ));
    }
    let top = current_hit();
    if !target_hit(top) {
        return Err(ActionEffect::refused(
            RefusalCode::CoveredTarget,
            format!(
                "point ({:.1}, {:.1}) is covered by window {top:?} instead of leased ({pid}, {window_id})",
                pt.0, pt.1
            ),
        ));
    }
    Ok(())
}

fn should_skip_system_backdrop(
    target_pid: u32,
    backdrop_pid: u32,
    kind: SystemBackdropKind,
    ax_hit_pid: Option<u32>,
) -> bool {
    match kind {
        SystemBackdropKind::Dock => !matches!(ax_hit_pid, Some(hit_pid) if hit_pid != target_pid && hit_pid != backdrop_pid),
        SystemBackdropKind::TransparentOverlay => !matches!(ax_hit_pid, Some(hit_pid) if hit_pid != target_pid),
    }
}

fn system_ax_hit_pid(pt: (f64, f64)) -> Option<u32> {
    // SAFETY: Create an owned system-wide AX object; the out pointer takes one owned AX object on success.
    let hit = unsafe {
        let system = CfRef::from_owned(AXUIElementCreateSystemWide())?;
        let mut raw = ptr::null();
        if AXUIElementSetMessagingTimeout(system.as_ptr(), APP_MESSAGING_TIMEOUT_SECS) != K_AX_ERROR_SUCCESS
            || AXUIElementCopyElementAtPosition(system.as_ptr(), pt.0 as f32, pt.1 as f32, &mut raw)
                != K_AX_ERROR_SUCCESS
        {
            return None;
        }
        CfRef::from_owned(raw)?
    };
    let mut pid = 0;
    // SAFETY: The hit is an owned AX element and the out pointer is a writable process ID.
    if unsafe { AXUIElementGetPid(hit.as_ptr(), &mut pid) } != K_AX_ERROR_SUCCESS {
        return None;
    }
    u32::try_from(pid).ok()
}

/// Before EVERY foreground keyboard event: activate the leased app/window, then verify frontmost
/// PID, and either verify the focused element (when present or explicitly targeted) or verify that
/// the leased window is the app's focused/main window for window-level shortcuts when no
/// `AXFocusedUIElement` is exposed (e.g. virtualized grids, canvases, Electron window chords).
pub(super) fn ensure_foreground_keyboard_target(
    pid: u32,
    window_id: u64,
    target_el: Option<&CfRef>,
    click_focus: Option<(Rect, &Mutex<Option<Instant>>)>,
) -> Result<(), ActionEffect> {
    if frontmost_application_pid() != Some(pid) {
        activate_app_and_raise_window(pid, window_id)?;
        for attempt in 0..18 {
            if frontmost_application_pid() == Some(pid) {
                break;
            }
            if attempt == 6 {
                check_fence()?;
                activate_via_launch_services(pid);
                activate_app_and_raise_window(pid, window_id)?;
            }
            thread::sleep(Duration::from_millis(15));
        }
    }
    let front_pid = frontmost_application_pid();
    if front_pid != Some(pid) {
        return Err(ActionEffect::refused(
            RefusalCode::CoveredTarget,
            format!(
                "leased app pid {pid} is not frontmost (frontmost={front_pid:?}); refusing foreground keyboard input"
            ),
        ));
    }
    if let Some(expected) = target_el {
        focus_element(expected)?;
        let mut focused = system_focused_element().or_else(|| app_focused_element(pid));
        if !focused.as_ref().is_some_and(|f| element_matches_or_descends_from(f, expected)) {
            thread::sleep(Duration::from_millis(15));
            focused = system_focused_element().or_else(|| app_focused_element(pid));
        }
        // Non-Cocoa / virtualized toolkits (e.g. formula bars or spreadsheet grid cells)
        // often ignore `AXFocused = true` or keep `AXFocusedUIElement` on the parent `AXTable`.
        // Click the verified non-secure target center once to move real toolkit focus/cell selection.
        if !focused.as_ref().is_some_and(|f| element_matches_or_descends_from(f, expected))
            && let Some((win_bounds, last_self_input)) = click_focus
        {
            check_live_element(expected.as_ptr(), DeliveryMode::Foreground)?;
            if let Some(pt) =
                read_element_bounds(expected.as_ptr()).and_then(|r| win_bounds.contained_point(r.center()))
            {
                let click_res =
                    post_single_focus_click(pid, window_id, win_bounds, pt, DeliveryMode::Foreground, last_self_input, None);
                if resolve_focus_click_result(click_res, || {
                    focused.as_ref().is_some_and(|f| focused_matches_target(f, expected))
                })? {
                    thread::sleep(Duration::from_millis(25));
                    focused = system_focused_element().or_else(|| app_focused_element(pid));
                }
            }
        }
        let focused = focused.ok_or_else(|| {
            ActionEffect::refused(
                RefusalCode::CoveredTarget,
                "could not verify AXFocusedUIElement for targeted foreground keyboard input",
            )
        })?;
        return verify_focused_element(pid, window_id, &focused, Some(expected), DeliveryMode::Foreground);
    }
    verify_untargeted_focused_element(pid, window_id, DeliveryMode::Foreground)
}

/// Before background typing/keys (`CGEventPostToPid`), after activation: focus `target_el` inside
/// the target app if needed, then verify the app's `AXFocusedUIElement` (PID, window, descendant
/// or virtual container identity, fail-closed secure classification), or verify window-level focus
/// when `target_el` is `None` and the app exposes no `AXFocusedUIElement`.
pub(super) fn ensure_background_keyboard_target(
    pid: u32,
    window_id: u64,
    target_el: Option<&CfRef>,
    click_focus: Option<(Rect, &Mutex<Option<Instant>>)>,
) -> Result<(), ActionEffect> {
    let mut focused = app_focused_element(pid);
    if let Some(expected) = target_el {
        if !focused.as_ref().is_some_and(|f| element_matches_or_descends_from(f, expected)) {
            focus_element(expected)?;
            thread::sleep(Duration::from_millis(15));
            focused = app_focused_element(pid);
        }
        if !focused.as_ref().is_some_and(|f| element_matches_or_descends_from(f, expected))
            && let Some((win_bounds, last_self_input)) = click_focus
        {
            check_live_element(expected.as_ptr(), DeliveryMode::Background)?;
            let selected = try_select_via_parent_selected_children(
                expected.as_ptr(), Some(&["AXTable", "AXOutline", "AXList"]), 1,
            )?;
            if selected {
                thread::sleep(Duration::from_millis(15));
                focused = app_focused_element(pid);
            }
            // With nothing focused, as after LibreOffice's Welcome window closes, only a click gives the window its keyboard back.
            let retry = selected && focused.as_ref().is_none_or(|f| {
                element_window_id(f.as_ptr()) == Some(window_id) && !focused_matches_target(f, expected)
            });
            if (!selected || retry)
                && let Some(pt) = read_element_bounds(expected.as_ptr()).and_then(|r| win_bounds.contained_point(r.center()))
            {
                let click_res = post_single_focus_click(
                    pid, window_id, win_bounds, pt, DeliveryMode::Background, last_self_input, selected.then_some(expected),
                );
                if resolve_focus_click_result(click_res, || {
                    focused.as_ref().is_some_and(|f| focused_matches_target(f, expected))
                })? {
                    let deadline = Instant::now() + Duration::from_millis(300);
                    loop {
                        thread::sleep(Duration::from_millis(25));
                        focused = app_focused_element(pid);
                        if focused.is_some() || Instant::now() >= deadline {
                            break;
                        }
                    }
                }
            }
        }
        let focused_el = focused.ok_or_else(|| {
            ActionEffect::refused(
                RefusalCode::BackgroundUnavailable,
                "no AXFocusedUIElement exists in target app for targeted background keyboard delivery",
            )
        })?;
        return verify_focused_element(pid, window_id, &focused_el, Some(expected), DeliveryMode::Background);
    }
    verify_untargeted_focused_element(pid, window_id, DeliveryMode::Background)
}

/// Verify untargeted (window-level) keyboard focus, retrying up to 2 times after a 25 ms settle
/// when `app_focused_element` returns a transient inline editor destroyed mid-transition (e.g.
/// `kAXErrorInvalidUIElement / -25202` right after `Tab` or `Enter` in a spreadsheet/table).
/// Policy/password/covered refusals are never retried.
fn verify_untargeted_focused_element(pid: u32, window_id: u64, mode: DeliveryMode) -> Result<(), ActionEffect> {
    for attempt in 0..3 {
        if attempt > 0 {
            thread::sleep(Duration::from_millis(25));
            check_fence()?;
        }
        let res = if let Some(focused_el) = keyboard_focus(pid, mode) {
            verify_focused_element(pid, window_id, &focused_el, None, mode)
        } else {
            verify_window_level_keyboard_focus(pid, window_id, None)
        };
        match res {
            Ok(()) => return Ok(()),
            Err(eff)
                if attempt < 2
                    && (eff.refusal_code() == Some(RefusalCode::StaleElement)
                        || (mode == DeliveryMode::Foreground
                            && eff.refusal_code() == Some(RefusalCode::CoveredTarget)
                            && super::ax::ax_focused_window_id(pid) == Some(window_id))) => {}
            Err(eff) => return Err(eff),
        }
    }
    verify_window_level_keyboard_focus(pid, window_id, None)
}

/// Read-only recheck between keyboard chunks: never activates or focuses anything, only proves
/// the keyboard recipient is still the leased PID/window/(optional element) and still non-secure.
/// Retries once after a brief settle when an app transiently replaces its inline editor AX object
/// (`StaleElement` or momentary `None` focus) mid-typing (e.g. Tab between spreadsheet cells).
pub(super) fn recheck_keyboard_recipient(
    pid: u32,
    window_id: u64,
    background: bool,
    target_el: Option<&CfRef>,
) -> Result<(), ActionEffect> {
    let mode = if background { DeliveryMode::Background } else { DeliveryMode::Foreground };
    for attempt in 0..3 {
        if attempt > 0 {
            thread::sleep(Duration::from_millis(25));
        }
        check_fence()?;
        if !background && frontmost_application_pid() != Some(pid) {
            return Err(ActionEffect::refused(
                RefusalCode::CoveredTarget,
                format!("leased app pid {pid} lost frontmost status mid-typing"),
            ));
        }
        if let Some(focused) = keyboard_focus(pid, mode) {
            match verify_focused_element(pid, window_id, &focused, target_el, mode) {
                Err(eff) if attempt == 0 && eff.refusal_code() == Some(RefusalCode::StaleElement) => continue,
                other => return other,
            }
        }
        if target_el.is_none() {
            return verify_window_level_keyboard_focus(pid, window_id, None);
        }
    }
    Err(ActionEffect::refused(RefusalCode::CoveredTarget, "keyboard recipient could not be re-verified mid-typing"))
}

pub(super) fn keyboard_focus(pid: u32, mode: DeliveryMode) -> Option<CfRef> {
    if mode == DeliveryMode::Background { app_focused_element(pid) }
    else { system_focused_element().or_else(|| app_focused_element(pid)) }
}

fn app_focused_element(pid: u32) -> Option<CfRef> {
    let pid_i32 = i32::try_from(pid).ok()?;
    // SAFETY: Creates owned AX application handle for `pid`.
    let app_el = CfRef::from_owned(unsafe { AXUIElementCreateApplication(pid_i32) })?;
    // SAFETY: `app_el` is a live AXUIElementRef.
    unsafe {
        let _ = AXUIElementSetMessagingTimeout(app_el.as_ptr(), APP_MESSAGING_TIMEOUT_SECS);
    }
    copy_ax_element(app_el.as_ptr(), "AXFocusedUIElement")
}

/// The leased window itself, its settings pane, an attached sheet, or a menu or panel floating above it.
fn window_or_attachment(pid: u32, leased_window_id: u64, candidate_wid: u64, above: &[WindowOverlayRecord]) -> bool {
    candidate_wid == leased_window_id
        || super::settings::is_usable_pane_window(pid, leased_window_id, candidate_wid)
        || is_same_pid_foreground_target(
            pid, leased_window_id, Some((pid, candidate_wid)), above, &attached_sheet_window_ids(pid, leased_window_id),
        )
}

fn windows_above(window_id: u64) -> Vec<WindowOverlayRecord> {
    u32::try_from(window_id).ok().map(query_above_window_records).unwrap_or_default()
}

fn window_matches_or_overlays(pid: u32, leased_window_id: u64, candidate_wid: u64) -> bool {
    let above = windows_above(leased_window_id);
    // Also allow same-PID auxiliary/popup/dialog windows stacked directly above and overlapping
    // the leased window (e.g., LibreOffice Name Box/Find dialogs or GTK3 popups at layer 0),
    // while keeping non-overlapping sibling document windows strictly isolated.
    window_or_attachment(pid, leased_window_id, candidate_wid, &above)
        || find_nonnegative_layer_window_by_id(pid, leased_window_id).ok().flatten().is_some_and(|leased_win| {
            above
                .iter()
                .any(|w| u64::from(w.window_id) == candidate_wid && w.owner_pid == pid && w.layer >= 0 && w.bounds.intersects(&leased_win.bounds))
        })
}

/// Verify window-level keyboard ownership when an app exposes no `AXFocusedUIElement` (or an
/// element omits `AXWindow`): secure input must be off and `AXFocusedWindow`/`AXMainWindow` (when
/// exposed) must match the leased window or an attached sheet/overlay.
fn verify_window_level_keyboard_focus(pid: u32, window_id: u64, target: Option<&CfRef>) -> Result<(), ActionEffect> {
    if query_session_security().1 {
        return Err(ActionEffect::refused(
            RefusalCode::SecureInput,
            "OS Secure Event Input is active; keyboard input refused",
        ));
    }
    let Ok(pid_i32) = i32::try_from(pid) else {
        return Err(ActionEffect::refused(RefusalCode::InvalidAction, "invalid pid"));
    };
    // SAFETY: Creates owned AX application handle for `pid`.
    let Some(app_el) = CfRef::from_owned(unsafe { AXUIElementCreateApplication(pid_i32) }) else {
        return Err(ActionEffect::refused(RefusalCode::CoveredTarget, "failed to open AX app handle"));
    };
    // SAFETY: `app_el` is a live AXUIElementRef.
    unsafe {
        let _ = AXUIElementSetMessagingTimeout(app_el.as_ptr(), APP_MESSAGING_TIMEOUT_SECS);
    }
    for attr in ["AXFocusedWindow", "AXMainWindow"] {
        if let Some(win) = copy_ax_element(app_el.as_ptr(), attr)
            && let Some(id) = ax_window_id(win.as_ptr())
        {
            if let Some(expected) = target {
                return verify_target_window(pid, window_id, id, expected);
            }
            if window_matches_or_overlays(pid, window_id, id) {
                return refuse_window_in_front(pid, window_id, id);
            }
            return Err(ActionEffect::refused(
                RefusalCode::CoveredTarget,
                format!("{attr} is {id}, not leased window {window_id}"),
            ));
        }
    }
    if matches!(find_nonnegative_layer_window_by_id(pid, window_id), Ok(Some(_))) {
        return Ok(());
    }
    Err(ActionEffect::refused(
        RefusalCode::CoveredTarget,
        format!("could not verify leased window {window_id} for window-level keyboard delivery"),
    ))
}

/// Keys with no target element go to whatever holds the keyboard, so another titled window of the app in front of the
/// leased one must not take them. LibreOffice can keep naming its document as `focused` while its Welcome window, opened
/// later in front of it, has the keyboard: with no focused element to prove otherwise, trust the window `listWindows`
/// marks as focused. Untitled popups (autocomplete, name lists) never block typing.
fn refuse_window_in_front(pid: u32, window_id: u64, focused: u64) -> Result<(), ActionEffect> {
    let proven = if focused == window_id {
        app_focused_element(pid).is_some()
    } else {
        window_or_attachment(pid, window_id, focused, &windows_above(window_id))
    };
    if proven {
        return Ok(());
    }
    let windows = super::capture::list_windows(Some(pid)).unwrap_or_default();
    let front = if focused == window_id { super::capture::preferred_focused_window(&windows, Some(window_id)) } else { Some(focused) };
    match windows.iter().find(|w| Some(w.window_id) == front && w.window_id != window_id && !w.title.trim().is_empty()) {
        Some(w) => Err(ActionEffect::refused(
            RefusalCode::CoveredTarget,
            format!(
                "same-app window {id} (\"{}\") is in front of window {window_id} and would get the keys; call \
                 read({{ windowId: {id} }}) to inspect or dismiss it",
                w.title, id = w.window_id
            ),
        )),
        None => Ok(()),
    }
}

pub(super) fn is_panel_child(element: &CfRef, pid: u32, host_id: u64, proxy: u64, owner: Option<u32>) -> bool {
    proxy != host_id && super::capture::panel_service_pid(pid, host_id, proxy)
        .is_some_and(|service| owner == Some(pid) || (owner == Some(service)
            && super::cf_helpers::responsible_pid_for(service) == Some(pid)))
        && find_ax_window(pid, host_id).is_some_and(|host| element_matches_or_descends_from(element, &host))
}

fn verify_target_window(pid: u32, leased: u64, focused: u64, expected: &CfRef) -> Result<(), ActionEffect> {
    let target = element_window_id(expected.as_ptr()).unwrap_or(leased);
    if focused == target && window_matches_or_overlays(pid, leased, target) {
        return Ok(());
    }
    Err(ActionEffect::refused(
        RefusalCode::CoveredTarget, format!("Window {focused} has keyboard focus. Target window {target}, leased window {leased}."),
    ))
}

fn verify_focused_element(
    pid: u32,
    window_id: u64,
    focused: &CfRef,
    target_el: Option<&CfRef>,
    mode: DeliveryMode,
) -> Result<(), ActionEffect> {
    let mut focused_pid_raw: i32 = 0;
    // SAFETY: `focused` is a live AXUIElementRef.
    let rc = unsafe { AXUIElementGetPid(focused.as_ptr(), &mut focused_pid_raw) };
    let focused_pid = (rc == K_AX_ERROR_SUCCESS).then(|| u32::try_from(focused_pid_raw).ok()).flatten();
    let mut focused_window = element_window_id(focused.as_ptr());
    // An AppKit sheet can report its document as AXWindow even when the sheet
    // itself owns keyboard focus. Require the exact sheet root and AX ancestry.
    if focused_pid == Some(pid) && focused_window != Some(window_id)
        && let Some(sheet) = find_ax_window(pid, window_id)
        && ax_window_id(sheet.as_ptr()) == Some(window_id)
        && copy_ax_string(sheet.as_ptr(), "AXRole").as_deref() == Some("AXSheet")
        && copy_ax_bool_or_int(sheet.as_ptr(), "AXFocused") == Some(true)
        && element_matches_or_descends_from(focused, &sheet)
    {
        focused_window = Some(window_id);
    }
    let is_remote_panel = mode == DeliveryMode::Foreground
        && focused_window.is_some_and(|proxy| is_panel_child(focused, pid, window_id, proxy, focused_pid));

    if focused_pid != Some(pid) && !is_remote_panel {
        return Err(ActionEffect::refused(
            RefusalCode::CoveredTarget,
            format!("AXFocusedUIElement belongs to pid {focused_pid_raw}, not leased pid {pid}"),
        ));
    }
    if !is_remote_panel {
        match (focused_window, target_el) {
            (Some(fwid), Some(expected)) => verify_target_window(pid, window_id, fwid, expected)?,
            (Some(fwid), None) if window_matches_or_overlays(pid, window_id, fwid) => refuse_window_in_front(pid, window_id, fwid)?,
            (Some(fwid), None) => {
                // Non-Cocoa toolkits (e.g. GTK3/Quartz) often leave `AXFocusedUIElement` pointing
                // at the bare parent `AXWindow` even after opening and focusing a child dialog whose
                // `AXFocusedWindow` already equals `window_id`. Allow window-level keystrokes ONLY
                // when `AXFocusedWindow == window_id` and the lagging `AXFocusedUIElement` is a
                // bare `AXWindow` (never a real input control or password field in another window).
                let bare_parent_lag = copy_ax_string(focused.as_ptr(), "AXRole").as_deref() == Some("AXWindow")
                    && verify_window_level_keyboard_focus(pid, window_id, None).is_ok();
                if !bare_parent_lag {
                    return Err(ActionEffect::refused(
                        RefusalCode::CoveredTarget,
                        format!("AXFocusedUIElement belongs to window {fwid}, not leased window {window_id}"),
                    ));
                }
            }
            (None, _) => verify_window_level_keyboard_focus(pid, window_id, target_el)?,
        }
    }
    if let Some(expected) = target_el {
        if !focused_matches_target(focused, expected) {
            return Err(ActionEffect::refused(
                RefusalCode::CoveredTarget,
                "AXFocusedUIElement does not match the requested target element or its descendants",
            ));
        }
        check_live_element(expected.as_ptr(), mode)?;
    }
    check_live_element(focused.as_ptr(), mode).map(|_| ())
}

/// Returns true only when a focus-click failure is a soft capability refusal that may fall back to
/// an already-verified virtual focus container (e.g. `AXTable`). Every hard security, fence, or
/// target-integrity refusal (as well as any interrupted click) must propagate immediately without
/// checking `focused_matches_target`.
#[must_use]
fn focus_click_error_allows_virtual_fallback(eff: &ActionEffect) -> bool {
    matches!(eff.refusal_code(), Some(RefusalCode::BackgroundUnavailable))
}

/// Propagate every hard/security/fence error from `post_single_focus_click` immediately without
/// consulting `focused_matches_virtual`; return `Ok(true)` when the click succeeded and `Ok(false)`
/// only when a soft fallback refusal is tolerated because `focused_matches_virtual()` holds.
fn resolve_focus_click_result(
    click_res: Result<(), ActionEffect>,
    focused_matches_virtual: impl FnOnce() -> bool,
) -> Result<bool, ActionEffect> {
    match click_res {
        Ok(()) => Ok(true),
        Err(eff) if focus_click_error_allows_virtual_fallback(&eff) && focused_matches_virtual() => Ok(false),
        Err(eff) => Err(eff),
    }
}

/// Container roles that retain `AXFocusedUIElement` on macOS while managing virtual child selection
/// internally (e.g. spreadsheet `AXTable` -> child `AXTextField`, AppKit `AXOutline` / `AXList`,
/// ARIA `AXGrid`). Deliberately excludes `AXWebArea`, `AXWindow`, and `AXApplication` so
/// an unfocused web document (`document.body` -> `AXWebArea`) or window never satisfies
/// `focused_matches_target` for descendants (targeting the `AXWebArea` itself still matches via
/// direct `CFEqual`).
#[must_use]
pub(crate) fn is_virtual_focus_container_role(role: &str) -> bool {
    matches!(role, "AXTable" | "AXOutline" | "AXGrid" | "AXList" | "AXCell" | "AXRow")
}

/// True when `focused` matches `expected`, descends from `expected` (e.g. `AXComboBox` -> inner
/// `AXTextField`), OR is a virtualized focus container (`AXTable`, `AXOutline`, `AXGrid`, etc.)
/// that contains `expected`.
fn focused_matches_target(focused: &CfRef, expected: &CfRef) -> bool {
    if element_matches_or_descends_from(focused, expected) {
        return true;
    }
    let Some(role) = copy_ax_string(focused.as_ptr(), "AXRole") else {
        return false;
    };
    is_virtual_focus_container_role(&role) && element_matches_or_descends_from(expected, focused)
}

/// True when `expected` is a virtual table/grid cell (either focus stays on a parent `AXTable` /
/// `AXOutline` / `AXGrid`, or `expected` itself is a cell child of one). Used by `set_value`
/// keyboard fallback to avoid sending `Cmd+A` (which selects an entire grid instead of cell text)
/// and to commit with Return.
pub(super) fn focused_is_virtual_table_container(pid: u32, mode: DeliveryMode, expected: &CfRef) -> bool {
    if element_inside_virtual_table(expected) {
        return true;
    }
    let Some(focused) = keyboard_focus(pid, mode) else {
        return false;
    };
    if element_matches_or_descends_from(&focused, expected) {
        return false;
    }
    copy_ax_string(focused.as_ptr(), "AXRole")
        .is_some_and(|role| matches!(role.as_str(), "AXTable" | "AXOutline" | "AXGrid"))
        && element_matches_or_descends_from(expected, &focused)
}

pub(super) fn element_inside_virtual_table(expected: &CfRef) -> bool {
    if copy_ax_string(expected.as_ptr(), "AXRole").as_deref() == Some("AXTextArea") {
        return false;
    }
    let deadline = Instant::now() + Duration::from_millis(50);
    let mut cur = expected.clone();
    for _ in 0..2 {
        match copy_ax_parent(cur.as_ptr(), deadline) {
            Ok(Some(parent)) => {
                if copy_ax_string(parent.as_ptr(), "AXRole")
                    .is_some_and(|role| matches!(role.as_str(), "AXTable" | "AXOutline" | "AXGrid"))
                {
                    return true;
                }
                cur = parent;
            }
            _ => break,
        }
    }
    false
}

pub(super) fn same_element(a: &CfRef, b: &CfRef) -> bool {
    // SAFETY: Both are live AXUIElementRefs.
    unsafe { CFEqual(a.as_ptr(), b.as_ptr()) != 0 }
}

/// Returns true when `focused` equals `expected` OR is a descendant of `expected` within
/// `MAX_FOCUS_DESCENDANT_HOPS` `AXParent` steps (handles `AXComboBox` -> inner `AXTextField`,
/// `AXSearchField`, `AXWebArea` child focus, etc.).
pub(super) fn element_matches_or_descends_from(focused: &CfRef, expected: &CfRef) -> bool {
    if same_element(focused, expected) {
        return true;
    }
    super::ax_filters::set_ax_timeout_secs(focused.as_ptr(), 0.35);
    if super::ax_filters::copy_ax_element(focused.as_ptr(), "AXWindow")
        .is_some_and(|win| same_element(&win, expected))
    {
        return true;
    }
    let deadline = Instant::now() + Duration::from_millis(500);
    let mut cur = focused.clone();
    for _ in 0..MAX_FOCUS_DESCENDANT_HOPS {
        match copy_ax_parent(cur.as_ptr(), deadline) {
            Ok(Some(parent)) => {
                if same_element(&parent, expected) {
                    return true;
                }
                cur = parent;
            }
            _ => break,
        }
    }
    false
}

fn focus_element(el: &CfRef) -> Result<(), ActionEffect> {
    if let Some(attr) = cf_string("AXFocused") {
        check_fence()?;
        // SAFETY: Focuses `el` inside its own app without activating the app system-wide.
        let rc = unsafe { AXUIElementSetAttributeValue(el.as_ptr(), attr.as_ptr(), kCFBooleanTrue) };
        if rc == K_AX_ERROR_INVALID_UI_ELEMENT {
            return Err(ActionEffect::refused(
                RefusalCode::StaleElement,
                "target element became invalid before AXFocused assignment (kAXErrorInvalidUIElement / AXError -25202)",
            ));
        }
    }
    Ok(())
}

fn system_focused_element() -> Option<CfRef> {
    // SAFETY: System-wide AX element handle owned (+1).
    let sys = CfRef::from_owned(unsafe { AXUIElementCreateSystemWide() })?;
    copy_ax_element(sys.as_ptr(), "AXFocusedUIElement")
}

fn wait_window_state(window_id: u64, state: &str, observed: impl Fn() -> bool) -> ActionEffect {
    let deadline = Instant::now() + Duration::from_millis(1600);
    loop {
        if observed() {
            return ActionEffect::confirmed_one(ReadbackEvidence::WindowStateChanged {
                window_id, state: state.into(),
            });
        }
        if Instant::now() >= deadline {
            return ActionEffect::unverifiable(format!("could not verify {state}; check for a pending dialog"));
        }
        thread::sleep(Duration::from_millis(35));
    }
}

fn request_quit(pid: i32, window_id: u64) -> ActionEffect {
    let _pool = AutoreleasePool::new();
    let unavailable = || ActionEffect::refused(RefusalCode::BackgroundUnavailable, "normal app termination unavailable");
    if !ensure_appkit_loaded() {
        return unavailable();
    }
    // SAFETY: Typed NSRunningApplication class and instance selectors in a live autorelease pool.
    unsafe {
        let (Some(cls), Some(lookup), Some(terminate)) = (
            objc_class("NSRunningApplication"), objc_sel("runningApplicationWithProcessIdentifier:"), objc_sel("terminate"),
        ) else { return unavailable() };
        let get: extern "C" fn(*mut c_void, *mut c_void, i32) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        let quit: extern "C" fn(*mut c_void, *mut c_void) -> u8 =
            std::mem::transmute(objc_msgSend as *const c_void);
        let app = get(cls, lookup, pid);
        if app.is_null() { return unavailable() }
        if let Err(eff) = check_fence() { return eff }
        // Only request a normal quit. The app owns document saving and cancellation.
        if quit(app, terminate) == 0 { return unavailable() }
    }
    wait_window_state(window_id, "quit", || {
        // SAFETY: Signal zero only probes existence. Permission errors do not prove exit.
        unsafe { libc::kill(pid, 0) == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) }
    })
}

/// Perform a macOS AX window operation with strict real before/after state transition verification.
pub(super) fn perform_window_op(pid: u32, window_id: u64, op: &WindowOperation) -> ActionEffect {
    let Ok(pid_i32) = i32::try_from(pid) else {
        return ActionEffect::refused(RefusalCode::InvalidAction, "invalid pid");
    };
    // SAFETY: Creates owned AX application handle for `pid`.
    let Some(app_el) = CfRef::from_owned(unsafe { AXUIElementCreateApplication(pid_i32) }) else {
        return ActionEffect::refused(RefusalCode::InvalidAction, "failed to create AX app handle");
    };
    // SAFETY: `app_el` is a live AXUIElementRef.
    unsafe {
        let _ = AXUIElementSetMessagingTimeout(app_el.as_ptr(), APP_MESSAGING_TIMEOUT_SECS);
    }

    match op {
        WindowOperation::Hide => toggle_bool_attr(app_el.as_ptr(), "AXHidden", true, window_id, "hidden"),
        WindowOperation::Show => toggle_bool_attr(app_el.as_ptr(), "AXHidden", false, window_id, "shown"),
        WindowOperation::Minimize => {
            let Some(win_el) = find_ax_window(pid, window_id) else {
                return ActionEffect::refused(RefusalCode::WindowMoved, format!("window {window_id} not found"));
            };
            toggle_bool_attr(win_el.as_ptr(), "AXMinimized", true, window_id, "minimized")
        }
        WindowOperation::Restore => {
            let Some(win_el) = find_ax_window(pid, window_id) else {
                return ActionEffect::refused(RefusalCode::WindowMoved, format!("window {window_id} not found"));
            };
            toggle_bool_attr(win_el.as_ptr(), "AXMinimized", false, window_id, "restored")
        }
        WindowOperation::Quit => request_quit(pid_i32, window_id),
        WindowOperation::Raise | WindowOperation::Maximize | WindowOperation::Close => {
            let Some(win) = find_ax_window(pid, window_id) else {
                return ActionEffect::refused(RefusalCode::WindowMoved, format!("window {window_id} not found"));
            };
            let before = read_element_bounds(win.as_ptr());
            let (button, action) = match op {
                WindowOperation::Close => (Some("AXCloseButton"), "AXPress"),
                WindowOperation::Maximize => (Some("AXZoomButton"), "AXZoomWindow"),
                _ => (None, "AXRaise"),
            };
            let target = match button {
                Some(name) => copy_ax_element(win.as_ptr(), name),
                None => Some(win.clone()),
            };
            let action = if matches!(op, WindowOperation::Maximize)
                && target.as_ref().and_then(|t| copy_ax_string(t.as_ptr(), "AXSubrole")).as_deref() == Some("AXZoomButton")
            {
                "AXPress"
            } else { action };
            let (Some(target), Some(act)) = (target, cf_string(action)) else {
                return ActionEffect::refused(RefusalCode::BackgroundUnavailable, "window control unavailable");
            };
            if let Err(eff) = check_fence() { return eff }
            // SAFETY: Both the verified AX object and the action name are live CF objects.
            let rc = unsafe { AXUIElementPerformAction(target.as_ptr(), act.as_ptr()) };
            // AppKit can return an AX error after performing AXZoomWindow. Never press
            // again (it toggles zoom), and require a size change even on AX success.
            if rc != K_AX_ERROR_SUCCESS && !matches!(op, WindowOperation::Maximize) {
                return ActionEffect::refused(RefusalCode::BackgroundUnavailable, format!("{action} failed with AXError {rc}"));
            }
            match op {
                WindowOperation::Close => wait_window_state(window_id, "closed", || {
                    matches!(find_nonnegative_layer_window_by_id(pid, window_id), Ok(None)) && find_ax_window(pid, window_id).is_none()
                }),
                WindowOperation::Maximize => wait_window_state(window_id, "zoomed", || {
                    copy_ax_bool_or_int(win.as_ptr(), "AXFullScreen") != Some(true)
                        && before.zip(read_element_bounds(win.as_ptr())).is_some_and(|(a, b)| {
                        (a.width - b.width).abs() > 1.0 || (a.height - b.height).abs() > 1.0
                    })
                }),
                _ => wait_window_state(window_id, "raised", || {
                    super::capture::list_windows(Some(pid)).is_ok_and(|wins| {
                        wins.iter().find(|w| w.on_screen && w.layer == 0).is_some_and(|w| w.window_id == window_id)
                    })
                }),
            }
        }
        WindowOperation::SetFrame { bounds } => set_window_frame(pid, window_id, *bounds),
    }
}

fn toggle_bool_attr(
    el: *const std::ffi::c_void,
    attr_name: &str,
    target_val: bool,
    window_id: u64,
    state_label: &str,
) -> ActionEffect {
    let Some(attr) = cf_string(attr_name) else {
        return ActionEffect::refused(RefusalCode::InvalidAction, "failed to allocate CFString");
    };
    let cf_val = if target_val {
        // SAFETY: Process-lifetime CFBoolean constant.
        unsafe { kCFBooleanTrue }
    } else {
        // SAFETY: Process-lifetime CFBoolean constant.
        unsafe { kCFBooleanFalse }
    };
    if let Err(eff) = check_fence() {
        return eff;
    }
    // SAFETY: `el`, `attr`, and `cf_val` are valid live CF objects.
    let rc = unsafe { AXUIElementSetAttributeValue(el, attr.as_ptr(), cf_val) };
    if rc != K_AX_ERROR_SUCCESS {
        return ActionEffect::refused(
            RefusalCode::BackgroundUnavailable,
            format!("setting {attr_name}={target_val} failed with AXError {rc}"),
        );
    }
    wait_window_state(window_id, state_label, || copy_ax_bool_or_int(el, attr_name) == Some(target_val))
}

fn set_window_frame(pid: u32, window_id: u64, target: Rect) -> ActionEffect {
    if !target.x.is_finite()
        || !target.y.is_finite()
        || !target.width.is_finite()
        || !target.height.is_finite()
        || target.width < 32.0
        || target.height < 32.0
    {
        return ActionEffect::refused(RefusalCode::InvalidCoordinate, "invalid target window bounds");
    }
    let Some(win_el) = find_ax_window(pid, window_id) else {
        return ActionEffect::refused(RefusalCode::WindowMoved, format!("window {window_id} not found"));
    };
    let before = read_element_bounds(win_el.as_ptr());
    let (Some(pos_attr), Some(sz_attr), Some(pos_val), Some(sz_val)) = (
        cf_string("AXPosition"),
        cf_string("AXSize"),
        ax_create_point(CGPoint { x: target.x, y: target.y }),
        ax_create_size(CGSize { width: target.width, height: target.height }),
    ) else {
        return ActionEffect::refused(RefusalCode::InvalidAction, "failed to allocate AXPosition/AXSize values");
    };
    if let Err(eff) = check_fence() {
        return eff;
    }
    // Cross-monitor macOS AX move/resize: shrink before moving when target is smaller so the
    // destination monitor doesn't clamp the origin, then set position, then apply final size,
    // and re-apply position once if resizing shifted the origin on the destination display.
    let shrink_first = before.is_some_and(|b| target.width < b.width || target.height < b.height);
    if shrink_first {
        // SAFETY: All AX handles and values are live CF objects.
        let _ = unsafe { AXUIElementSetAttributeValue(win_el.as_ptr(), sz_attr.as_ptr(), sz_val.as_ptr()) };
        if let Err(eff) = check_fence() {
            return eff;
        }
    }
    // SAFETY: All AX handles and values are live CF objects.
    let rc_pos = unsafe { AXUIElementSetAttributeValue(win_el.as_ptr(), pos_attr.as_ptr(), pos_val.as_ptr()) };
    if let Err(eff) = check_fence() {
        return eff;
    }
    // SAFETY: All AX handles and values are live CF objects.
    let rc_sz = unsafe { AXUIElementSetAttributeValue(win_el.as_ptr(), sz_attr.as_ptr(), sz_val.as_ptr()) };
    if rc_pos != K_AX_ERROR_SUCCESS && rc_sz != K_AX_ERROR_SUCCESS {
        return ActionEffect::refused(
            RefusalCode::BackgroundUnavailable,
            format!("SetFrame failed (pos={rc_pos}, size={rc_sz})"),
        );
    }
    let mid = read_element_bounds(win_el.as_ptr());
    if mid.is_some_and(|m| (m.x - target.x).abs() > 2.0 || (m.y - target.y).abs() > 2.0) {
        if let Err(eff) = check_fence() {
            return eff;
        }
        // SAFETY: Second position pass after destination-display resize settles multi-monitor clamping.
        let _ = unsafe { AXUIElementSetAttributeValue(win_el.as_ptr(), pos_attr.as_ptr(), pos_val.as_ptr()) };
    }
    let after = read_element_bounds(win_el.as_ptr());
    if let Some(ax_after) = after {
        // macOS WindowServer commits AXPosition/AXSize asynchronously (~15-40 ms); wait briefly
        // until CGWindowList reflects the updated frame so immediate `windows()` / `screenshot()`
        // calls never observe stale pre-move coordinates.
        let settle_deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
        while std::time::Instant::now() < settle_deadline {
            if check_fence().is_err() {
                break;
            }
            if let Ok(Some(cg)) = super::capture::find_window_by_id(pid, window_id)
                && !cg.bounds.moved_beyond(&ax_after, 2.0)
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    match (before, after) {
        (Some(b), Some(a)) if !a.moved_beyond(&target, 2.0) && b.moved_beyond(&a, 0.5) => {
            ActionEffect::confirmed_one(ReadbackEvidence::WindowStateChanged {
                window_id,
                state: format!("frame_updated ({:.0}, {:.0}, {:.0}x{:.0})", a.x, a.y, a.width, a.height),
            })
        }
        (Some(b), Some(a)) if !b.moved_beyond(&a, 0.5) => ActionEffect::suspected_noop(format!(
            "window bounds remained ({:.0}, {:.0}, {:.0}x{:.0}) after SetFrame",
            a.x, a.y, a.width, a.height
        )),
        (_, Some(a)) => ActionEffect::unverifiable(format!(
            "window bounds changed to ({:.0}, {:.0}, {:.0}x{:.0}) (requested {:.0}, {:.0}, {:.0}x{:.0})",
            a.x, a.y, a.width, a.height, target.x, target.y, target.width, target.height
        )),
        _ => ActionEffect::unverifiable("SetFrame dispatched but window bounds read-back was unavailable"),
    }
}

/// True when `observed` is a standard app-reformatted form of `expected` (whitespace, leading
/// spreadsheet text-prefix apostrophe `'11:00` → `11:00`, numeric/currency, or clock time).
#[must_use]
pub(super) fn values_format_equivalent(expected: &str, observed: &str) -> bool {
    let (raw_exp, obs) = (expected.trim(), observed.trim());
    if raw_exp.is_empty() || obs.is_empty() {
        return raw_exp == obs;
    }
    let exp = if !obs.starts_with('\'')
        && let Some(stripped) = raw_exp.strip_prefix('\'')
        && !stripped.is_empty()
    {
        stripped
    } else {
        raw_exp
    };
    if exp == obs || exp.split_whitespace().eq(obs.split_whitespace()) {
        return true;
    }
    if let (Some(a), Some(b)) = (parse_formatted_number(exp), parse_formatted_number(obs)) {
        return (a - b).abs() <= 1e-6 * a.abs().max(b.abs()).max(1.0);
    }
    parse_time_seconds(exp).zip(parse_time_seconds(obs)).is_some_and(|(a, b)| a == b)
}

fn parse_formatted_number(raw: &str) -> Option<f64> {
    let is_cur = |c: char| matches!(c, '$' | '€' | '£' | '¥' | '₹' | '₩');
    let (mut s, mut neg) = raw.trim().strip_prefix('(').and_then(|v| v.strip_suffix(')')).map_or((raw.trim(), false), |v| (v.trim(), true));
    s = s.trim_end_matches(|c: char| c == '%' || is_cur(c) || c.is_whitespace());
    let mut seen_sign = false;
    loop {
        s = s.trim_start();
        if let Some(r) = s.strip_prefix(['-', '−']) {
            if seen_sign { return None; }
            seen_sign = true; neg = !neg; s = r;
        } else if let Some(r) = s.strip_prefix('+') {
            if seen_sign { return None; }
            seen_sign = true; s = r;
        } else if let Some(r) = s.strip_prefix(is_cur) {
            s = r;
        } else { break; }
    }
    let mut cleaned = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '0'..='9' | '.' => cleaned.push(ch),
            ',' | ' ' | '\u{00A0}' | '\u{202F}' => {}
            _ => return None,
        }
    }
    let val: f64 = cleaned.parse().ok()?;
    val.is_finite().then_some(if neg { -val } else { val })
}

fn parse_time_seconds(raw: &str) -> Option<u32> {
    let lower = raw.trim().to_ascii_lowercase();
    let (body, pm) = lower.strip_suffix("am").or_else(|| lower.strip_suffix("a.m.")).map(|r| (r.trim_end(), Some(false)))
        .or_else(|| lower.strip_suffix("pm").or_else(|| lower.strip_suffix("p.m.")).map(|r| (r.trim_end(), Some(true))))
        .unwrap_or((lower.as_str(), None));
    let parts: Vec<&str> = body.split(':').collect();
    if !(2..=3).contains(&parts.len()) || !parts.iter().all(|p| !p.is_empty() && p.len() <= 2 && p.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let (mut h, m, sec): (u32, u32, u32) = (parts[0].parse().ok()?, parts[1].parse().ok()?, parts.get(2).map_or(Ok(0), |s| s.parse()).ok()?);
    if m >= 60 || sec >= 60 { return None; }
    match pm {
        Some(is_pm) if (1..=12).contains(&h) => h = (h % 12) + if is_pm { 12 } else { 0 },
        None if h < 24 => {}
        _ => return None,
    }
    Some(h * 3600 + m * 60 + sec)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use crate::receipt::{ActionEffect, RefusalCode};

    use super::super::capture::SystemBackdropKind;
    use super::{
        is_virtual_focus_container_role, resolve_focus_click_result, should_skip_system_backdrop,
        values_format_equivalent,
    };

    #[test]
    fn format_equivalence_matches_reformatted_numbers_times_and_rejects_mismatches() {
        assert!(values_format_equivalent("1248.6", "1,248.60"));
        assert!(values_format_equivalent("1248.6", "$1,248.60"));
        assert!(values_format_equivalent("-42.5", "($42.50)"));
        assert!(values_format_equivalent("50%", "50.00%"));
        assert!(values_format_equivalent("11:00", "11:00:00 AM"));
        assert!(values_format_equivalent("14:30", "2:30:00 PM"));
        assert!(values_format_equivalent("00:15", "12:15 AM"));
        assert!(values_format_equivalent("12:00", "12:00:00 PM"));
        assert!(values_format_equivalent("'11:00", "11:00"));
        assert!(values_format_equivalent("'11:00", "11:00:00 AM"));
        assert!(values_format_equivalent("'00123", "00123"));
        assert!(!values_format_equivalent("11:00", "'11:00"));
        assert!(!values_format_equivalent("'11:00", "12:00"));
        assert!(values_format_equivalent("  foo   bar ", "foo bar"));
        assert!(!values_format_equivalent("1248.6", "1,248.70"));
        assert!(!values_format_equivalent("11:00", "11:00:00 PM"));
        assert!(!values_format_equivalent("11:00", "11:05:00 AM"));
        assert!(!values_format_equivalent("hello", "hel"));
    }

    #[test]
    fn system_backdrop_skip_allows_click_through_but_blocks_visible_notification_banners() {
        let app_pid = 1000;
        let dock_pid = 200;
        let nc_pid = 435;
        let other_pid = 999;

        // Full-display NotificationCenter backdrop over Chrome: global AX hits Chrome -> skip.
        assert!(should_skip_system_backdrop(app_pid, nc_pid, SystemBackdropKind::TransparentOverlay, Some(app_pid)));
        assert!(should_skip_system_backdrop(app_pid, nc_pid, SystemBackdropKind::TransparentOverlay, None));
        // Point lands on an actual NotificationCenter toast banner: global AX hits NotificationCenter -> refuse!
        assert!(!should_skip_system_backdrop(app_pid, nc_pid, SystemBackdropKind::TransparentOverlay, Some(nc_pid)));
        // Point covered by another app -> refuse!
        assert!(!should_skip_system_backdrop(app_pid, nc_pid, SystemBackdropKind::TransparentOverlay, Some(other_pid)));

        // Full-display Dock backdrop behaves identically to before.
        assert!(should_skip_system_backdrop(app_pid, dock_pid, SystemBackdropKind::Dock, Some(app_pid)));
        assert!(should_skip_system_backdrop(app_pid, dock_pid, SystemBackdropKind::Dock, Some(dock_pid)));
        assert!(!should_skip_system_backdrop(app_pid, dock_pid, SystemBackdropKind::Dock, Some(other_pid)));
    }

    #[test]
    fn virtual_focus_container_roles_allow_grids_and_exclude_web_areas_and_windows() {
        for role in ["AXTable", "AXOutline", "AXGrid", "AXList", "AXCell", "AXRow"] {
            assert!(is_virtual_focus_container_role(role), "{role} should be accepted as a virtual focus container");
        }
        for role in ["AXWebArea", "AXWindow", "AXApplication", "AXTextField", "AXTextArea", "AXGroup", "AXButton", ""] {
            assert!(
                !is_virtual_focus_container_role(role),
                "{role} must not match unrelated descendants as a virtual focus container"
            );
        }
    }

    #[test]
    fn hard_focus_click_refusals_are_never_swallowed_even_with_virtual_container() {
        let hard_codes = [
            RefusalCode::LeaseRevoked,
            RefusalCode::PasswordField,
            RefusalCode::SensitiveField,
            RefusalCode::SecureInput,
            RefusalCode::CoveredTarget,
            RefusalCode::TitleBarClick,
            RefusalCode::WindowMoved,
            RefusalCode::AppIdentityChanged,
            RefusalCode::ScreenLocked,
            RefusalCode::UserActive,
            RefusalCode::BlockedApp,
            RefusalCode::PermissionDenied,
            RefusalCode::SurfaceIdentityUnproven,
        ];
        for code in hard_codes {
            let checked_virtual = Cell::new(false);
            let res = resolve_focus_click_result(Err(ActionEffect::refused(code, "hard refusal")), || {
                checked_virtual.set(true);
                true
            });
            assert_eq!(res.err().and_then(|e| e.refusal_code()), Some(code), "{code:?} must propagate");
            assert!(
                !checked_virtual.get(),
                "hard refusal {code:?} must propagate immediately without checking focused_matches_target"
            );
        }

        // An interrupted click (non-refusal Unverifiable) must also never be swallowed.
        let checked_virtual = Cell::new(false);
        let res = resolve_focus_click_result(Err(ActionEffect::unverifiable("click interrupted")), || {
            checked_virtual.set(true);
            true
        });
        assert!(matches!(res, Err(ActionEffect::Unverifiable { .. })));
        assert!(!checked_virtual.get());

        // Soft capability refusal may fall back only when focused actually matches a virtual container.
        assert_eq!(
            resolve_focus_click_result(
                Err(ActionEffect::refused(RefusalCode::BackgroundUnavailable, "no bg click SPI")),
                || true,
            ),
            Ok(false)
        );
        assert_eq!(
            resolve_focus_click_result(
                Err(ActionEffect::refused(RefusalCode::BackgroundUnavailable, "no bg click SPI")),
                || false,
            )
            .err()
            .and_then(|e| e.refusal_code()),
            Some(RefusalCode::BackgroundUnavailable)
        );
        assert_eq!(resolve_focus_click_result(Ok(()), || false), Ok(true));
    }
}
