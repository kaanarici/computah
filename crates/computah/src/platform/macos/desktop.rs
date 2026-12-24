//! Shell AX trees are independent of the focused app and often have no AXWindow.
#![allow(unsafe_code, reason = "macOS Accessibility FFI")]

use super::ax_filters::{
    apply_deadline_timeout, ax_element_pid, copy_ax_bool_or_int, copy_ax_element_array_paged as children,
    copy_ax_string as string, copy_ax_ui_element, is_sharing_indicator, read_element_bounds,
};
use super::cf_helpers::{
    cf_string, frontmost_application_pid, process_path, process_start_time, query_session_security,
};
use super::ffi::{AXUIElementCreateApplication, AXUIElementPerformAction, CFHash, CfRef};
use super::{ax_actions::advertises, ax_security::check_live_element, capture};
use crate::desktop::{Desktop, Item, extent, sensitive, stale};
use crate::{AppInfo, DeliveryMode, DriverError, RevocationFence};
use std::time::{Duration, Instant};

fn walk(app: &AppInfo, root: CfRef, kind: &str, deadline: Instant, out: &mut Vec<(Item, CfRef)>) {
    let mut stack = vec![(root, 0)];
    let start = out.len();
    let mut safe = true;
    let mut budget = 256;
    while let Some((node, depth)) = stack.pop() {
        let el = node.as_ptr();
        if budget == 0 || out.len() >= 768 || !apply_deadline_timeout(el, deadline) {
            safe = false;
            break;
        }
        budget -= 1;
        if ax_element_pid(el) != Some(app.pid) || is_sharing_indicator(el, Some(deadline)) {
            continue;
        }
        let Some(role) = string(el, "AXRole") else { continue };
        let sub = string(el, "AXSubrole").unwrap_or_default();
        if crate::policy::is_password_node(&role, false)
            || crate::policy::is_password_node(&sub, false)
            || crate::policy::is_text_input_role(&role)
        {
            safe = false;
            continue;
        }
        if kind == "desktop" && role == "AXGroup" && depth == 0 && string(el, "AXDescription").is_none() {
            safe = false;
        }
        let label = ["AXTitle", "AXDescription", "AXValue", "AXHelp"]
            .into_iter()
            .find_map(|attr| string(el, attr).filter(|s| !s.trim().is_empty()))
            .unwrap_or_default();
        if sensitive(&label)
            || kind != "notification" && matches!(sub.as_str(), "AXSystemDialog" | "AXDialog" | "AXStandardAlert")
        {
            safe = false;
        }
        if !label.is_empty() {
            let close = if kind == "notification" && sub == "AXNotificationCenterBanner" {
                super::ax_filters::read_secondary_actions(el, &role)
                    .into_iter()
                    .find(|a| a == "AXClose" || a.starts_with("Name:Close\n"))
            } else {
                None
            };
            let candidate = match (kind, role.as_str()) {
                ("dock", "AXDockItem")
                    if sub == "AXApplicationDockItem" && crate::policy::blocked_app_reason(&label).is_none() =>
                {
                    Some("AXPress")
                }
                ("desktop", "AXImage" | "AXButton" | "AXIcon") => Some("AXOpen"),
                ("extra", "AXMenuBarItem") => Some("AXPress"),
                ("notification", "AXGroup") => close.as_deref(),
                _ => None,
            };
            let action =
                candidate.filter(|a| safe && advertises(el, a) && copy_ax_bool_or_int(el, "AXEnabled") != Some(false));
            // SAFETY: node retains a live AXUIElementRef through this query.
            let hash = unsafe { CFHash(el) };
            let id = string(el, "AXIdentifier").unwrap_or_default();
            let id = std::hash::BuildHasher::hash_one(
                &std::hash::BuildHasherDefault::<std::hash::DefaultHasher>::default(),
                id,
            );
            out.push((
                Item {
                    pid: app.pid,
                    owner: app.app_id.clone(),
                    kind: kind.into(),
                    role: role.clone(),
                    label: crate::policy::plain_label(&label, 512),
                    bounds: read_element_bounds(el),
                    action: action.map(String::from),
                    anchor: format!("{:?}:{hash}:{sub}:{id}", process_start_time(app.pid)),
                },
                node.clone(),
            ));
        }
        if depth < 10 && role != "AXMenuBarItem" {
            stack.extend(children(el, "AXChildren", 128).into_iter().rev().map(|n| (n, depth + 1)));
        }
    }
    if !safe {
        for (item, _) in &mut out[start..] {
            item.action = None;
        }
    }
}

fn collect(app: &AppInfo, deadline: Instant, out: &mut Vec<(Item, CfRef)>) {
    let blocked = crate::policy::blocked_app_info_reason(app);
    if blocked.is_some_and(|why| !why.contains("prompt")) {
        return;
    }
    // SAFETY: a live workspace pid is used, and ownership of the created AX object is retained.
    let Some(root) = CfRef::from_owned(unsafe { AXUIElementCreateApplication(app.pid as i32) }) else { return };
    let el = root.as_ptr();
    if !apply_deadline_timeout(el, deadline) {
        return;
    }
    if blocked.is_none() {
        if let Some(bar) = copy_ax_ui_element(el, "AXExtrasMenuBar") {
            walk(app, bar, "extra", deadline, out);
        }
        if app.app_id == "com.apple.dock" {
            walk(app, root, "dock", deadline, out);
            return;
        }
        if app.app_id == "com.apple.finder" {
            for child in children(el, "AXChildren", 48) {
                if matches!(string(child.as_ptr(), "AXRole").as_deref(), Some("AXScrollArea" | "AXGroup" | "AXList")) {
                    walk(app, child, "desktop", deadline, out);
                }
            }
        }
    }
    for win in children(el, "AXWindows", 24) {
        if !apply_deadline_timeout(win.as_ptr(), deadline) {
            break;
        }
        let sub = string(win.as_ptr(), "AXSubrole").unwrap_or_default();
        let kind = if app.app_id.eq_ignore_ascii_case("com.apple.notificationcenterui") && blocked.is_none() {
            if sub == "AXUnknown" { "widget" } else { "notification" }
        } else if blocked.is_some()
            || matches!(app.name.as_str(), "UserNotificationCenter" | "CoreServicesUIAgent" | "SecurityAgent")
            || matches!(sub.as_str(), "AXSystemDialog" | "AXDialog" | "AXStandardAlert" | "AXAlert")
            || copy_ax_bool_or_int(win.as_ptr(), "AXModal") == Some(true)
        {
            "dialog"
        } else {
            continue;
        };
        walk(app, win, kind, deadline, out);
    }
}

fn panels(apps: &[AppInfo], item: &Item) -> Vec<(u32, String)> {
    let mut panels = Vec::new();
    for app in apps.iter().filter(|a| {
        a.pid == item.pid || (item.owner == "com.apple.controlcenter" && a.app_id == "com.apple.notificationcenterui")
    }) {
        // Notification Center reuses its existing banner window when the clock opens the full list.
        if app.app_id == "com.apple.notificationcenterui" {
            let mut nodes = Vec::new();
            collect(app, Instant::now() + Duration::from_millis(300), &mut nodes);
            if nodes.iter().any(|(n, el)| {
                n.kind == "notification"
                    && n.role == "AXButton"
                    && string(el.as_ptr(), "AXIdentifier").as_deref() == Some("widget-editor-button")
            }) {
                panels.push((app.pid, "notification list".into()));
            }
        }
        // SAFETY: an owned application reference for a workspace PID.
        if let Some(root) = CfRef::from_owned(unsafe { AXUIElementCreateApplication(app.pid as i32) }) {
            for win in children(root.as_ptr(), "AXWindows", 32) {
                if let Some(title) = string(win.as_ptr(), "AXTitle").filter(|t| !t.is_empty()) {
                    panels.push((app.pid, title));
                }
            }
        }
    }
    panels.sort();
    panels
}

fn press(apps: &[AppInfo], item: &Item, node: &CfRef, fence: &RevocationFence) -> Result<Option<String>, DriverError> {
    let el = node.as_ptr();
    let action = cf_string(item.action.as_deref().ok_or_else(stale)?).ok_or_else(stale)?;
    let front = frontmost_application_pid();
    let before = panels(apps, item);
    let files = || {
        capture::list_windows(None).map(|v| {
            v.into_iter().filter(|w| w.on_screen && w.title == item.label).map(|w| w.window_id).collect::<Vec<_>>()
        })
    };
    let open = if item.kind == "desktop" { files()? } else { Vec::new() };
    let selected = copy_ax_bool_or_int(el, "AXSelected");
    if check_live_element(el, DeliveryMode::Background).map_err(|_| stale())? != item.role
        || query_session_security() != (false, false)
        || fence.is_revoked()
    {
        return Err(stale());
    }
    // SAFETY: both objects retained, action selected from fresh native capabilities, never supplied by the caller.
    let rc = unsafe { AXUIElementPerformAction(el, action.as_ptr()) };
    // Finder sometimes returns AXErrorAttributeUnsupported despite opening the document. Never retry the post.
    if rc != 0 && !(item.kind == "desktop" && rc == super::ffi::K_AX_ERROR_ATTRIBUTE_UNSUPPORTED) {
        return Err(DriverError::new(format!("Desktop action returned {rc}; delivery unknown, read again")));
    }
    for _ in 0..12 {
        std::thread::sleep(Duration::from_millis(75));
        let now = frontmost_application_pid();
        if item.kind == "dock"
            && now != front
            && now.and_then(process_path).is_some_and(|p| p.contains(&format!("/{}.app/", item.label)))
        {
            return Ok(Some("Dock target became frontmost".into()));
        }
        if item.kind == "desktop" && files()?.iter().any(|id| !open.contains(id)) {
            return Ok(Some("A window opened for the desktop item".into()));
        }
        if item.kind == "extra" && panels(apps, item) != before {
            return Ok(Some("Menu panel changed".into()));
        }
        if item.kind == "extra" && selected == Some(false) && copy_ax_bool_or_int(el, "AXSelected") == Some(true) {
            return Ok(Some("Item became selected".into()));
        }
        if item.kind == "notification"
            && super::ax_filters::copy_ax_raw(el, "AXRole").err() == Some(super::ffi::K_AX_ERROR_INVALID_UI_ELEMENT)
        {
            return Ok(Some("Notification control disappeared".into()));
        }
    }
    Ok(None)
}

pub(super) fn observe(
    apps: &[AppInfo],
    screenshot: bool,
    target: Option<(&Item, &RevocationFence)>,
) -> Result<Desktop, DriverError> {
    let displays = capture::list_displays()?;
    let area = extent(&displays)?;
    let mut nodes = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(4);
    for app in apps.iter().filter(|a| target.is_none_or(|(item, _)| a.pid == item.pid)) {
        collect(app, deadline, &mut nodes);
    }
    if let Some((item, fence)) = target {
        let mut hits = nodes.iter().filter(|(n, _)| n == item);
        let (current, node) = hits.next().ok_or_else(stale)?;
        if hits.next().is_some() || !current.actionable() {
            return Err(stale());
        }
        return Ok(Desktop { evidence: press(apps, current, node, fence)?, ..Default::default() });
    }
    let screenshot = screenshot.then(|| capture::capture_desktop(area)).transpose()?;
    Ok(Desktop { displays, items: nodes.into_iter().map(|(i, _)| i).collect(), screenshot, evidence: None })
}
