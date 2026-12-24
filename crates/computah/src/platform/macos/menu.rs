//! Read the retained menu in place. AppKit exposes submenus even while the bar is closed.
use std::time::{Duration, Instant};

use super::ax_filters::{
    apply_deadline_timeout, ax_element_pid, copy_ax_bool_or_int, copy_ax_element_array_paged_from, copy_ax_raw,
    copy_ax_string,
};
use super::ax_security::{check_live_element, classify_menubar_item};
use super::cf_helpers::cf_string_to_rust;
use super::ffi::CfRef;
use crate::driver::ActionContext;
use crate::platform::menu::{invalid, resolve};
use crate::protocol::ObserveSurface;
use crate::receipt::{ActionEffect, RefusalCode};

pub(super) fn invoke(ctx: &ActionContext<'_>, root: &CfRef, path: &[String]) -> Result<ActionEffect, ActionEffect> {
    let pid = ctx.lease.app.pid;
    let mode = ctx.delivery_mode;
    let bar = ctx.snapshot.surface == ObserveSurface::Menubar;
    let deadline = Instant::now() + Duration::from_secs(3);
    let stale = || ActionEffect::refused(RefusalCode::StaleElement, "Could not verify the complete AX menu level");
    let role = |el: &CfRef| {
        if !apply_deadline_timeout(el.as_ptr(), deadline) || ax_element_pid(el.as_ptr()) != Some(pid) {
            return Err(stale());
        }
        copy_ax_string(el.as_ptr(), "AXRole").ok_or_else(stale)
    };
    let title = |el: &CfRef| -> Result<String, ActionEffect> {
        match copy_ax_raw(el.as_ptr(), "AXTitle").map_err(|_| stale())? {
            Some(value) => cf_string_to_rust(value.as_ptr()).ok_or_else(stale),
            None => Ok(String::new()),
        }
    };
    if role(root)? != if bar { "AXMenuBar" } else { "AXMenu" } {
        return Err(stale());
    }
    let children = |parent: &CfRef, level| {
        ctx.fence.check()?;
        let top = bar && level == 0;
        let submenu;
        let menu = if level == 0 {
            parent
        } else {
            let Some((mut kids, 1)) = copy_ax_element_array_paged_from(parent.as_ptr(), "AXChildren", 0, 2) else {
                return Ok(Vec::new());
            };
            submenu = kids.pop().ok_or_else(stale)?;
            if role(&submenu)? != "AXMenu" {
                return Err(stale());
            }
            &submenu
        };
        let (kids, count) = copy_ax_element_array_paged_from(menu.as_ptr(), "AXChildren", 0, 513).ok_or_else(stale)?;
        if count > 512 || kids.len() != count {
            return Err(stale());
        }
        let mut items = Vec::new();
        for item in kids.into_iter().skip(usize::from(top)) {
            let kind = role(&item)?;
            if top && classify_menubar_item(item.as_ptr(), deadline).1 {
                continue;
            }
            if kind != if top { "AXMenuBarItem" } else { "AXMenuItem" } {
                continue;
            }
            let label = title(&item)?;
            if !label.trim().is_empty() {
                items.push((label, item));
            }
        }
        Ok(items)
    };
    let verify = |el: &CfRef, label: &str, leaf: bool| {
        let kind = check_live_element(el.as_ptr(), mode)?;
        if !matches!(kind.as_str(), "AXMenuBarItem" | "AXMenuItem") || title(el)? != label {
            return Err(stale());
        }
        if copy_ax_bool_or_int(el.as_ptr(), "AXEnabled") != Some(true) {
            return Err(invalid(format!("Menu item {label:?} is disabled or unreadable")));
        }
        if leaf {
            if kind != "AXMenuItem"
                || copy_ax_element_array_paged_from(el.as_ptr(), "AXChildren", 0, 1).is_some_and(|(_, n)| n != 0)
            {
                return Err(invalid("The path ends at a submenu. Specify its command."));
            }
        }
        Ok(())
    };
    let (label, item) = resolve(root.clone(), path, mode, children, verify)?;
    if bar
        && ctx.snapshot.window_id != 0
        && super::ax::ax_focused_window_id(pid).is_some_and(|id| id != ctx.snapshot.window_id)
    {
        return Err(ActionEffect::refused(RefusalCode::CoveredTarget, "Another window owns the app menu"));
    }
    let _scope = super::input::background_scope(mode, pid, ctx.snapshot.window_id, false)?;
    verify(&item, &label, true)?;
    ctx.fence.check()?;
    super::ax_actions::perform_menu_press(item.as_ptr(), "menu command")
        .ok_or_else(|| invalid("Menu command does not support AXPress"))
}
