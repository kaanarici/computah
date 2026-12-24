//! System Settings panes. macOS runs each pane in its own process and draws it inside System Settings' window. The
//! controls claim System Settings' pid, but their `AXWindow` id is the pane process's hidden window, which names the pane.
use super::ax::{copy_ax_string, element_window_id, set_ax_timeout_secs};
use super::ax_filters::{copy_ax_element_array_paged, copy_ax_parent};
use super::cf_helpers::{pid_code_identity, process_path};
use super::ffi::CfRef;
use crate::driver::ActionContext;
use crate::policy::{blocked_app_reason, blocked_settings_pane, normalize_key_chord};
use crate::protocol::ActionKind;
use crate::receipt::{ActionEffect, RefusalCode};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const APP: &str = "com.apple.systempreferences";
const PANES: [&str; 2] = ["/System/Library/ExtensionKit/Extensions/", "/System/Applications/System Settings.app/Contents/PlugIns/"];
const MAX_PANE_SEARCH: usize = 160;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Owner {
    Host,
    Pane(String),
    Other(String),
    Unknown,
}

impl Owner {
    fn blocked(&self) -> Option<&'static str> {
        match self {
            Self::Pane(id) | Self::Other(id) => blocked_settings_pane(id).or_else(|| blocked_app_reason(id)),
            Self::Host | Self::Unknown => None,
        }
    }
}

fn is_settings(pid: u32) -> bool {
    pid_code_identity(pid).is_some_and(|id| id.signing_id.eq_ignore_ascii_case(APP))
}

fn window_owner(pid: u32, window_id: u64) -> Owner {
    let Some(owner) = super::capture::window_owner_pid(window_id) else { return Owner::Unknown };
    if owner == pid {
        return Owner::Host;
    }
    let Some(id) = pid_code_identity(owner).map(|id| id.signing_id).filter(|id| !id.is_empty()) else {
        return Owner::Unknown;
    };
    if process_path(owner).is_some_and(|path| PANES.iter().any(|dir| path.starts_with(dir))) { Owner::Pane(id) } else { Owner::Other(id) }
}

fn owner_of(pid: u32, el: &CfRef) -> Owner {
    set_ax_timeout_secs(el.as_ptr(), 0.25);
    element_window_id(el.as_ptr()).map_or(Owner::Unknown, |wid| window_owner(pid, wid))
}

/// The pane System Settings is showing now, whichever of its windows the lease is on.
fn shown_pane(pid: u32) -> Owner {
    let deadline = Instant::now() + Duration::from_millis(600);
    let mut queue: VecDeque<CfRef> = super::ax::app_windows(pid).into();
    let mut seen = Vec::<(u64, Owner)>::new();
    let mut left = MAX_PANE_SEARCH;
    while let Some(el) = queue.pop_front() {
        if left == 0 || Instant::now() >= deadline {
            return Owner::Unknown;
        }
        left -= 1;
        set_ax_timeout_secs(el.as_ptr(), 0.25);
        if let Some(wid) = element_window_id(el.as_ptr()) {
            let owner = seen.iter().find(|(id, _)| *id == wid).map(|(_, owner)| owner.clone()).unwrap_or_else(|| {
                let owner = window_owner(pid, wid);
                seen.push((wid, owner.clone()));
                owner
            });
            if matches!(owner, Owner::Pane(_)) {
                return owner;
            }
        }
        // The sidebar's rows and the toolbar never hold a pane.
        if !matches!(copy_ax_string(el.as_ptr(), "AXRole").as_deref(), Some("AXOutline" | "AXToolbar" | "AXScrollBar")) {
            queue.extend(copy_ax_element_array_paged(el.as_ptr(), "AXChildren", 32));
        }
    }
    Owner::Unknown
}

/// Whether `el` is part of System Settings' own navigation: its sidebar, search field, toolbar or window buttons.
fn is_navigation(pid: u32, el: &CfRef) -> bool {
    if owner_of(pid, el) != Owner::Host {
        return false;
    }
    let deadline = Instant::now() + Duration::from_millis(300);
    let mut cur = el.clone();
    for _ in 0..8 {
        let role = copy_ax_string(cur.as_ptr(), "AXRole");
        let subrole = copy_ax_string(cur.as_ptr(), "AXSubrole");
        if matches!(role.as_deref(), Some("AXOutline" | "AXToolbar"))
            || matches!(subrole.as_deref(), Some("AXSearchField" | "AXCloseButton" | "AXMinimizeButton" | "AXZoomButton"))
        {
            return true;
        }
        match copy_ax_parent(cur.as_ptr(), deadline) {
            Ok(Some(parent)) => cur = parent,
            _ => return false,
        }
    }
    false
}

/// Keys that work in the sidebar or its search without moving the caret out. After a Tab the next key could land in the
/// pane before its focus shows here.
fn stays_in_navigation(chord: &str) -> bool {
    matches!(normalize_key_chord(chord).as_deref(), Ok("up" | "down" | "return" | "escape" | "backspace" | "cmd+a"))
}

/// Whether `window_id` is the hidden window of the pane drawn in `host_id`, and agents may use that pane.
pub(super) fn is_usable_pane_window(pid: u32, host_id: u64, window_id: u64) -> bool {
    window_id != host_id
        && is_settings(pid)
        && super::capture::window_owner_pid(host_id) == Some(pid)
        && matches!(window_owner(pid, window_id), ref owner @ Owner::Pane(_) if owner.blocked().is_none())
}

/// Refuse anything that could change a blocked pane. Reading, scrolling and leaving it stay possible.
pub(super) fn check(ctx: &ActionContext<'_>, targets: [Option<&CfRef>; 2]) -> Result<(), ActionEffect> {
    let pid = ctx.lease.app.pid;
    if !is_settings(pid) || matches!(ctx.kind, ActionKind::Scroll { .. } | ActionKind::Hover { .. } | ActionKind::WindowOp { .. }) {
        return Ok(());
    }
    let refuse = |code, text: String| Err(ActionEffect::refused(code, text));
    // One batch could open a pane and change it before the next check.
    if matches!(ctx.kind, ActionKind::Input { .. }) {
        return refuse(RefusalCode::InvalidAction, "Send System Settings one action at a time, not a batch.".into());
    }
    let off_limits = |reason: &str| {
        refuse(
            RefusalCode::BlockedApp,
            format!("its open pane controls {reason}, which only the user may change. Click another item in the sidebar to leave it"),
        )
    };
    let typing = matches!(ctx.kind, ActionKind::TypeText { .. } | ActionKind::PressKey { .. } | ActionKind::Paste { .. });
    let focus = if typing && targets[0].is_none() { super::verify::keyboard_focus(pid, ctx.delivery_mode) } else { None };
    let [first, second] = targets;
    let recipient = first.or(focus.as_ref());
    if let Some(reason) = [recipient, second].into_iter().flatten().find_map(|el| owner_of(pid, el).blocked()) {
        return off_limits(reason);
    }
    let shown = shown_pane(pid);
    if let Some(reason) = shown.blocked() {
        let can_leave = match ctx.kind {
            // Tab moves the caret into the pane, where the rest of the text would land.
            ActionKind::TypeText { text, .. } => !text.chars().any(char::is_control),
            ActionKind::PressKey { chord, .. } => stays_in_navigation(chord),
            ActionKind::Click { .. } | ActionKind::SetValue { .. } | ActionKind::SecondaryAction { .. } => true,
            _ => typing,
        };
        return if can_leave && recipient.is_some_and(|el| is_navigation(pid, el)) { Ok(()) } else { off_limits(reason) };
    }
    if shown == Owner::Unknown && recipient.is_none() {
        return refuse(RefusalCode::StaleSnapshot, "System Settings has not finished opening this pane. Read it again.".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::stays_in_navigation;

    #[test]
    fn only_keys_that_stay_in_the_sidebar_work_beside_a_blocked_pane() {
        for chord in ["Down", "ArrowUp", "Return", "Enter", "Escape", "Backspace", "Meta+a"] {
            assert!(stays_in_navigation(chord), "{chord}");
        }
        for chord in ["Tab", "Shift+Tab", "Space", " ", "Ctrl+F7", "Meta+Return", "x", "nonsense"] {
            assert!(!stays_in_navigation(chord), "{chord}");
        }
    }
}
