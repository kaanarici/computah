//! Target validation, security checks, and receipt helpers for `ComputerEngine`.

use std::time::Instant;

use crate::driver::DriverError;
use crate::lease::{LeaseManager, LeaseViolation, SnapshotRecord};
use crate::policy::{
    blocked_menu_item_reason_in_mode, is_password_node, is_sensitive_input_field, normalize_key_chord,
    refused_key_chord_in_mode,
};
use crate::protocol::{
    ActRequest, ActionKind, ActionTarget, AppInfo, DeliveryMode, ElementSummary, ObserveResponse, RootKind,
};
use crate::receipt::{ActionEffect, ActionReceipt, RefusalCode};

#[derive(Default)]
pub(super) struct ResolvedTargets<'a> {
    pub(super) element: Option<&'a ElementSummary>,
    pub(super) point: Option<(f64, f64)>,
    pub(super) secondary_element: Option<&'a ElementSummary>,
    pub(super) secondary_point: Option<(f64, f64)>,
}

pub(super) fn validate_action_targets<'a>(
    guard: &LeaseManager,
    snapshot: &'a SnapshotRecord,
    kind: &ActionKind,
    mode: DeliveryMode,
    has_top_left_traffic_lights: bool,
) -> Result<ResolvedTargets<'a>, LeaseViolation> {
    let mut out = ResolvedTargets::default();
    match kind {
        ActionKind::Click { target, click_count, modifiers, .. } => {
            if *click_count == 0 || *click_count > 3 {
                return Err(LeaseViolation::new(RefusalCode::InvalidAction, "click_count must be between 1 and 3"));
            }
            for m in modifiers {
                if let Err(err) = normalize_key_chord(&format!("{m}+a")) {
                    return Err(LeaseViolation::new(RefusalCode::InvalidAction, err));
                }
            }
            resolve_target(guard, snapshot, target, mode, has_top_left_traffic_lights, &mut out)?;
        }
        ActionKind::Hover { target } | ActionKind::Scroll { target, .. } => {
            resolve_target(guard, snapshot, target, mode, has_top_left_traffic_lights, &mut out)?;
        }
        ActionKind::SetValue { target, .. } => {
            let el = guard.validate_element(snapshot, target.element_id, &target.element_token)?;
            check_element_security(el, mode)?;
            out.element = Some(el);
        }
        ActionKind::SelectOption { target, .. } => {
            let el = guard.validate_element(snapshot, target.element_id, &target.element_token)?;
            check_element_security(el, mode)?;
            out.element = Some(el);
        }
        ActionKind::SecondaryAction { target, action_name } => {
            let el = guard.validate_element(snapshot, target.element_id, &target.element_token)?;
            check_element_security(el, mode)?;
            if !el.secondary_actions.iter().any(|advertised| advertised == action_name) {
                return Err(LeaseViolation::new(
                    RefusalCode::InvalidAction,
                    format!("secondary action \"{action_name}\" is not advertised on element [{}]", el.element_id),
                ));
            }
            out.element = Some(el);
        }
        ActionKind::SetChecked { target, .. } => {
            let el = guard.validate_element(snapshot, target.element_id, &target.element_token)?;
            check_element_security(el, mode)?;
            if !el.verbs.iter().any(|v| v == "check") {
                return Err(LeaseViolation::new(
                    RefusalCode::InvalidAction,
                    format!("element [{}] does not advertise check verb", el.element_id),
                ));
            }
            out.element = Some(el);
        }
        ActionKind::SetExpanded { target, expanded } => {
            let el = guard.validate_element(snapshot, target.element_id, &target.element_token)?;
            check_element_security(el, mode)?;
            let verb = if *expanded { "expand" } else { "collapse" };
            if !el.verbs.iter().any(|v| v == verb) {
                return Err(LeaseViolation::new(
                    RefusalCode::InvalidAction,
                    format!("element [{}] does not advertise {verb} verb", el.element_id),
                ));
            }
            out.element = Some(el);
        }
        ActionKind::SelectText { target, text, prefix, suffix, .. } => {
            if text.is_empty() {
                return Err(LeaseViolation::new(
                    RefusalCode::InvalidAction,
                    "select_text requires non-empty text",
                ));
            }
            let total_len = text.len()
                + prefix.as_deref().map_or(0, str::len)
                + suffix.as_deref().map_or(0, str::len);
            if total_len > 4096 {
                return Err(LeaseViolation::new(
                    RefusalCode::InvalidAction,
                    "select_text query exceeds 4096-byte limit",
                ));
            }
            let el = guard.validate_element(snapshot, target.element_id, &target.element_token)?;
            check_element_security(el, mode)?;
            out.element = Some(el);
        }
        ActionKind::TypeText { text, target, .. } => {
            if text.len() > 4096 {
                return Err(LeaseViolation::new(
                    RefusalCode::InvalidAction,
                    "type_text payload exceeds 4096-byte limit",
                ));
            }
            if let Some(t) = target {
                let el = guard.validate_element(snapshot, t.element_id, &t.element_token)?;
                check_element_security(el, mode)?;
                out.element = Some(el);
            }
        }
        ActionKind::Paste { text, target } => {
            let (format, data) = text.parts();
            if data.len() > 262_144 {
                return Err(LeaseViolation::new(RefusalCode::InvalidAction, "paste payload exceeds 262144-byte limit"));
            }
            if format.bytes(data).is_none() {
                return Err(LeaseViolation::new(RefusalCode::InvalidAction, "invalid clipboard data"));
            }
            if let Some(t) = target {
                let el = guard.validate_element(snapshot, t.element_id, &t.element_token)?;
                check_element_security(el, mode)?;
                out.element = Some(el);
            }
        }
        ActionKind::PressKey { chord, target } => {
            if let Some(reason) = refused_key_chord_in_mode(chord, mode) {
                return Err(LeaseViolation::new(RefusalCode::BlockedKeyChord, reason));
            }
            if let Some(t) = target {
                let el = guard.validate_element(snapshot, t.element_id, &t.element_token)?;
                check_element_security(el, mode)?;
                out.element = Some(el);
            }
        }
        ActionKind::Input { events } => {
            if mode != DeliveryMode::Foreground || snapshot.root_kind == RootKind::Menu {
                return Err(LeaseViolation::new(RefusalCode::BackgroundUnavailable, "input needs foreground() and a window snapshot"));
            }
            out.point = crate::input_batch::plan(snapshot, events)?.into_iter().find_map(|(_, event)| match event {
                crate::input_batch::Event::Move(p) => Some(p),
                _ => None,
            });
        }
        ActionKind::Drag { from, to } => {
            resolve_target(guard, snapshot, from, mode, has_top_left_traffic_lights, &mut out)?;
            let mut dest = ResolvedTargets::default();
            resolve_target(guard, snapshot, to, mode, has_top_left_traffic_lights, &mut dest)?;
            out.secondary_element = dest.element;
            out.secondary_point = dest.point;
        }
        ActionKind::InvokeMenu { target, path } => {
            use crate::protocol::ObserveSurface;
            let root = guard.validate_element(snapshot, target.element_id, &target.element_token)?;
            let valid_root = match snapshot.surface {
                ObserveSurface::Menubar => matches!(root.role.as_str(), "AXMenuBar" | "menu_bar" | "menu bar") && path.len() >= 2,
                ObserveSurface::Menu => matches!(root.role.as_str(), "AXMenu" | "menu" | "popup menu"),
                _ => false,
            };
            if snapshot.root_kind != RootKind::Menu || root.depth != 0 || !valid_root
                || !(1..=16).contains(&path.len()) || path.iter().any(|s| s.trim().is_empty() || s.len() > 1200)
            {
                return Err(LeaseViolation::new(RefusalCode::InvalidAction, "expected a menu root and a complete menu path"));
            }
            check_element_security(root, mode)?;
            out.element = Some(root);
        }
        ActionKind::WindowOp { .. } => {}
    }
    Ok(out)
}

fn resolve_target<'a>(
    guard: &LeaseManager,
    snapshot: &'a SnapshotRecord,
    target: &ActionTarget,
    mode: DeliveryMode,
    has_top_left_traffic_lights: bool,
    out: &mut ResolvedTargets<'a>,
) -> Result<(), LeaseViolation> {
    match target {
        ActionTarget::Element(el_target) => {
            let el = guard.validate_element(snapshot, el_target.element_id, &el_target.element_token)?;
            check_element_security(el, mode)?;
            // An off-window cached center is dropped; the driver then needs in-window live geometry.
            out.point = el.bounds.and_then(|b| snapshot.window_bounds.contained_point(b.center()));
            out.element = Some(el);
        }
        ActionTarget::Point { x, y } => {
            if snapshot.root_kind == RootKind::Menu {
                return Err(LeaseViolation::new(
                    RefusalCode::InvalidAction,
                    "coordinate targets are refused on menu snapshots; target a specific menu element instead",
                ));
            }
            let mapped = LeaseManager::map_screenshot_point(snapshot, *x, *y)?;
            // In background mode, block only the macOS traffic-light close/minimize/zoom region
            // (`x < 78 && y < 28`) so browser/Electron tabs and unified toolbars remain clickable
            // while background clicks never accidentally hit window chrome controls.
            if has_top_left_traffic_lights
                && mode == DeliveryMode::Background
                && mapped.0 - snapshot.window_bounds.x < 78.0
                && mapped.1 - snapshot.window_bounds.y < 28.0
                && snapshot.window_bounds.height > 80.0
            {
                return Err(LeaseViolation::new(
                    RefusalCode::TitleBarClick,
                    "coordinate targets the window traffic-light controls in background mode; click the AX close button ref, press Escape, or call foreground() first",
                ));
            }
            out.point = Some(mapped);
        }
    }
    Ok(())
}

fn check_element_security(el: &ElementSummary, mode: DeliveryMode) -> Result<(), LeaseViolation> {
    if is_password_node(&el.role, el.secure) {
        return Err(LeaseViolation::new(
            RefusalCode::PasswordField,
            format!("element [{}] is a password/secure field", el.element_id),
        ));
    }
    if el.sensitive || is_sensitive_input_field(&el.role, &el.label, el.flags.iter().any(|f| f == "settable")) {
        return Err(LeaseViolation::new(
            RefusalCode::SensitiveField,
            format!("element [{}] (\"{}\") is a sensitive payment/OTP field", el.element_id, el.label),
        ));
    }
    if let Some(reason) = blocked_menu_item_reason_in_mode(&el.role, &el.label, el.shortcut.as_deref(), mode) {
        return Err(LeaseViolation::new(
            RefusalCode::BlockedKeyChord,
            format!("element [{}] (\"{}\") refused: {reason}", el.element_id, el.label),
        ));
    }
    Ok(())
}

pub(super) fn strip_pid_suffix(app_id: &str) -> &str {
    match app_id.rsplit_once('#') {
        Some((base, pid)) if !base.is_empty() && !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()) => base,
        _ => app_id,
    }
}

fn normalize_app_words(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = true;
    for ch in raw.trim().chars() {
        if matches!(ch, '-' | '_') || ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.extend(ch.to_lowercase());
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

pub(super) fn resolve_app(apps: &[AppInfo], app_id: Option<&str>, pid: Option<u32>) -> Result<AppInfo, DriverError> {
    if let Some(pid) = pid
        && let Some(found) = apps.iter().find(|a| a.pid == pid)
    {
        return Ok(found.clone());
    }
    if let Some(query) = app_id {
        if let Some(found) = apps.iter().find(|a| a.app_id.eq_ignore_ascii_case(query)) {
            return Ok(found.clone());
        }
        let by_name: Vec<&AppInfo> = apps.iter().filter(|a| a.name.eq_ignore_ascii_case(query)).collect();
        if by_name.len() == 1 {
            return Ok(by_name[0].clone());
        }
        let by_base: Vec<&AppInfo> =
            apps.iter().filter(|a| strip_pid_suffix(&a.app_id).eq_ignore_ascii_case(query)).collect();
        if by_base.len() == 1 {
            return Ok(by_base[0].clone());
        }
        let want_words = normalize_app_words(query);
        if !want_words.is_empty() {
            let by_words: Vec<&AppInfo> = apps
                .iter()
                .filter(|a| {
                    normalize_app_words(&a.name) == want_words
                        || normalize_app_words(strip_pid_suffix(&a.app_id)) == want_words
                })
                .collect();
            if by_words.len() == 1 {
                return Ok(by_words[0].clone());
            }
        }
    }
    Err(DriverError::new(format!("target application not found (app_id={app_id:?}, pid={pid:?})")))
}

pub(super) fn violation_to_error(v: LeaseViolation) -> DriverError {
    DriverError::refused(v.code, v.reason)
}

pub(super) fn refuse(
    req: &ActRequest,
    generation: u64,
    delivery_mode: DeliveryMode,
    code: RefusalCode,
    reason: impl Into<String>,
    started: Instant,
    fresh_observe: Option<Box<ObserveResponse>>,
) -> ActionReceipt {
    ActionReceipt {
        snapshot_id: req.snapshot_id.clone(),
        lease_id: req.lease_id.clone(),
        generation,
        delivery_mode,
        effect: ActionEffect::refused(code, reason),
        non_replayable_id: None,
        summary: None,
        elapsed_ms: elapsed_ms(started),
        fresh_observe,
    }
}

pub(super) fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(app_id: &str, name: &str, pid: u32) -> AppInfo {
        AppInfo {
            app_id: app_id.into(),
            name: name.into(),
            pid,
            bundle_path: None,
            code_identity: None,
            active: false,
            hidden: false,
        }
    }

    #[test]
    fn resolve_app_disambiguates_pid_suffixed_windows_runtimes() {
        let apps = [
            app("electron.exe#5001", "Alpha Reader", 5001),
            app("electron.exe#5002", "Beta Notes", 5002),
            app("pythonw.exe#5003", "pythonw.exe", 5003),
            app("notepad.exe", "notepad", 6001),
        ];
        let pid = |q: &str| resolve_app(&apps, Some(q), None).ok().map(|a| a.pid);
        assert_eq!(pid("electron.exe#5002"), Some(5002));
        assert_eq!(pid("Alpha Reader"), Some(5001));
        assert_eq!(pid("pythonw.exe"), Some(5003));
        assert_eq!(pid("notepad.exe"), Some(6001));
        assert_eq!(pid("electron.exe"), None, "ambiguous across two running instances");
        assert_eq!(pid("Electron.exe#5001"), Some(5001));
    }
}
