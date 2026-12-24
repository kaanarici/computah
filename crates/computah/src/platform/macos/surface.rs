//! Surface-root resolution for macOS accessibility observation (`window | focused | menubar | menu | sheet | popover | alert`).

use std::collections::VecDeque;
use std::time::Instant;

use crate::driver::DriverError;
use crate::protocol::{ObserveSurface, Rect, RootKind};
use crate::receipt::RefusalCode;

use super::ax::element_window_id;
use super::ax_filters::{
    apply_deadline_timeout, ax_element_pid, copy_ax_bool_or_int, copy_ax_element_array_paged, copy_ax_string,
    copy_ax_ui_element, copy_ax_ui_element_checked, is_sharing_indicator,
};
use super::ax_security::classify_menubar_item;
use super::capture::{find_any_layer_window_by_id, find_nonnegative_layer_window_by_id};
use super::cf_helpers::ax_window_id;
use super::ffi::{AXUIElementRef, CfRef};

const MAX_SURFACE_SEARCH_NODES: usize = 256;
const MAX_CHILDREN_PER_NODE: usize = 64;

/// Resolve the application's `AXMenuBar` directly when no visible window exists on the current Space.
pub(super) fn resolve_windowless_menubar(
    pid: u32,
    app_el: AXUIElementRef,
    deadline: Instant,
) -> Result<SurfaceRoot, DriverError> {
    if !apply_deadline_timeout(app_el, deadline) {
        return Err(DriverError::new("observe deadline exceeded before reading AXMenuBar"));
    }
    let bar = copy_ax_ui_element(app_el, "AXMenuBar")
        .filter(|b| same_pid(b.as_ptr(), pid))
        .ok_or_else(|| DriverError::new("target application exposes no accessible AXMenuBar"))?;
    Ok(SurfaceRoot {
        element: bar,
        root_kind: RootKind::Menu,
        window_id: 0,
        title: "Menu Bar".to_string(),
        bounds: Rect::default(),
    })
}

/// Context describing the bound application and window for resolving an `ObserveSurface`.
pub(super) struct SurfaceContext<'a> {
    pub(super) pid: u32,
    pub(super) app_el: AXUIElementRef,
    pub(super) win_el: &'a CfRef,
    pub(super) window_id: u64,
    pub(super) explicit_window: bool,
    pub(super) win_title: &'a str,
    pub(super) win_bounds: Rect,
    pub(super) deadline: Instant,
    pub(super) check_open_menu: bool,
}

/// Resolved AX root element for an `ObserveSurface` walk.
pub(super) struct SurfaceRoot {
    pub(super) element: CfRef,
    pub(super) root_kind: RootKind,
    pub(super) window_id: u64,
    pub(super) title: String,
    pub(super) bounds: Rect,
}

fn same_pid(el: AXUIElementRef, expected_pid: u32) -> bool {
    ax_element_pid(el) == Some(expected_pid)
}

fn consume_budget(budget: &mut usize, el: AXUIElementRef, deadline: Instant) -> bool {
    if *budget == 0 || !apply_deadline_timeout(el, deadline) {
        return false;
    }
    *budget -= 1;
    true
}

fn paged_children(el: AXUIElementRef, budget: usize) -> Vec<CfRef> {
    let cap = budget.min(MAX_CHILDREN_PER_NODE);
    if cap == 0 {
        return Vec::new();
    }
    let visible = copy_ax_element_array_paged(el, "AXVisibleChildren", cap);
    if !visible.is_empty() { visible } else { copy_ax_element_array_paged(el, "AXChildren", cap) }
}

fn menu_has_visible_items(menu: AXUIElementRef, deadline: Instant) -> bool {
    if !apply_deadline_timeout(menu, deadline) {
        return false;
    }
    !copy_ax_element_array_paged(menu, "AXVisibleChildren", 1).is_empty()
}

/// Breadth-first (FIFO) bounded search with a single shared node budget and deadline.
fn find_child_with_role(
    parent: &CfRef,
    pid: u32,
    roles: &[&str],
    max_depth: usize,
    require_visible_menu: bool,
    budget: &mut usize,
    deadline: Instant,
) -> Option<CfRef> {
    let mut queue = VecDeque::new();
    queue.push_back((parent.clone(), 0usize));
    while let Some((el, depth)) = queue.pop_front() {
        if !consume_budget(budget, el.as_ptr(), deadline) {
            break;
        }
        if !same_pid(el.as_ptr(), pid) {
            continue;
        }
        if depth > 0 {
            if is_sharing_indicator(el.as_ptr(), Some(deadline)) {
                continue;
            }
            if !apply_deadline_timeout(el.as_ptr(), deadline) {
                break;
            }
            let role = copy_ax_string(el.as_ptr(), "AXRole");
            let dialog = roles.contains(&"AXDialog");
            // Browser chrome hosts JS dialogs as groups. Never search the page's own
            // accessibility subtree for a substitute native dialog.
            if dialog && matches!(role.as_deref(), None | Some("AXWebArea")) {
                continue;
            }
            if role.as_deref().is_some_and(|role| roles.contains(&role))
                || (dialog && role.as_deref() == Some("AXGroup")
                    && apply_deadline_timeout(el.as_ptr(), deadline)
                    && matches!(copy_ax_string(el.as_ptr(), "AXSubrole").as_deref(),
                        Some("AXDialog" | "AXApplicationDialog" | "AXApplicationAlertDialog")))
            {
                if !require_visible_menu || menu_has_visible_items(el.as_ptr(), deadline) {
                    return Some(el);
                }
                continue;
            }
        }
        if depth >= max_depth || *budget == 0 {
            continue;
        }
        for child in paged_children(el.as_ptr(), *budget) {
            queue.push_back((child, depth + 1));
        }
    }
    None
}

fn is_floating_panel_window(pid: u32, el: AXUIElementRef, deadline: Instant) -> bool {
    if !apply_deadline_timeout(el, deadline) || is_sharing_indicator(el, Some(deadline)) {
        return false;
    }
    let Some(wid) = ax_window_id(el) else {
        return false;
    };
    matches!(
        find_nonnegative_layer_window_by_id(pid, wid),
        Ok(Some(info)) if info.on_screen && info.layer > 0 && info.bounds.width >= 32.0 && info.bounds.height >= 32.0
    )
}

fn is_alert_or_dialog_window(pid: u32, el: AXUIElementRef, deadline: Instant) -> bool {
    if !apply_deadline_timeout(el, deadline) || is_sharing_indicator(el, Some(deadline)) {
        return false;
    }
    if !apply_deadline_timeout(el, deadline) {
        return false;
    }
    let role = copy_ax_string(el, "AXRole").unwrap_or_default();
    if matches!(role.as_str(), "AXSheet" | "AXDialog" | "AXAlert") {
        return true;
    }
    if !apply_deadline_timeout(el, deadline) {
        return false;
    }
    let subrole = copy_ax_string(el, "AXSubrole").unwrap_or_default();
    if matches!(
        subrole.as_str(),
        "AXDialog"
            | "AXSystemDialog"
            | "AXStandardAlert"
            | "AXAlert"
            | "AXFloatingWindow"
            | "AXSystemFloatingWindow"
    ) {
        return true;
    }
    role == "AXWindow" && is_floating_panel_window(pid, el, deadline)
}

fn resolve_element_window_id(ctx: &SurfaceContext<'_>, el: AXUIElementRef) -> Result<Option<u64>, DriverError> {
    if !same_pid(el, ctx.pid) {
        return Err(DriverError::refused(
            RefusalCode::SurfaceIdentityUnproven,
            "surface root does not belong to the leased application PID",
        ));
    }
    if !apply_deadline_timeout(el, ctx.deadline) {
        return Err(DriverError::refused(
            RefusalCode::SurfaceIdentityUnproven,
            "observe deadline exceeded while proving surface window identity",
        ));
    }
    if let Some(wid) = ax_window_id(el) {
        return Ok(Some(wid));
    }
    let ax_win = copy_ax_ui_element_checked(el, "AXWindow", ctx.deadline).map_err(|rc| {
        DriverError::refused(
            RefusalCode::SurfaceIdentityUnproven,
            format!("surface AXWindow attribute failed verification (AXError {rc})"),
        )
    })?;
    let Some(ax_win) = ax_win else {
        return Ok(None);
    };
    if !same_pid(ax_win.as_ptr(), ctx.pid) || !apply_deadline_timeout(ax_win.as_ptr(), ctx.deadline) {
        return Err(DriverError::refused(
            RefusalCode::SurfaceIdentityUnproven,
            "surface AXWindow failed PID or deadline verification",
        ));
    }
    let Some(wid) = ax_window_id(ax_win.as_ptr()) else {
        return Err(DriverError::refused(
            RefusalCode::SurfaceIdentityUnproven,
            "surface AXWindow exposes no verifiable CGWindowID",
        ));
    };
    Ok(Some(wid))
}

/// Strictly prove `(window_id, bounds)` for a resolved surface root without silently substituting
/// `ctx.window_id` when a distinct or conflicting window relation is present or unverifiable.
fn prove_window_target(
    ctx: &SurfaceContext<'_>,
    el: AXUIElementRef,
    fallback_anchor: Option<(u64, Rect)>,
) -> Result<(u64, Rect), DriverError> {
    if let Some(wid) = resolve_element_window_id(ctx, el)? {
        if wid == ctx.window_id {
            return Ok((ctx.window_id, ctx.win_bounds));
        }
        if ctx.explicit_window {
            return Err(DriverError::refused(
                RefusalCode::SurfaceIdentityUnproven,
                format!("surface belongs to window {wid}, not the explicitly requested window {}", ctx.window_id),
            ));
        }
        if let Some((anchor_wid, anchor_bounds)) = fallback_anchor
            && wid == anchor_wid
        {
            return Ok((anchor_wid, anchor_bounds));
        }
        if let Ok(Some(info)) = find_nonnegative_layer_window_by_id(ctx.pid, wid) {
            return Ok((wid, info.bounds));
        }
        return Err(DriverError::refused(
            RefusalCode::SurfaceIdentityUnproven,
            format!("surface window {wid} could not be verified in CGWindowList"),
        ));
    }
    fallback_anchor.ok_or_else(|| {
        DriverError::refused(RefusalCode::SurfaceIdentityUnproven, "surface root exposes no verifiable CGWindowID")
    })
}

/// Prove window identity for an open `AXMenu` surface, permitting macOS nonzero-layer popup menu
/// overlays (`NSCarbonMenuWindow`, same PID) anchored to a verified layer-0 window so downstream
/// `window_bounds` verification works cleanly while coordinate targets remain refused on menus.
fn prove_menu_window_target(
    ctx: &SurfaceContext<'_>,
    el: AXUIElementRef,
    fallback_anchor: Option<(u64, Rect)>,
) -> Result<(u64, Rect), DriverError> {
    if let Some(wid) = resolve_element_window_id(ctx, el)? {
        if wid == ctx.window_id {
            return Ok((ctx.window_id, ctx.win_bounds));
        }
        if let Some((anchor_wid, anchor_bounds)) = fallback_anchor
            && wid == anchor_wid
        {
            return Ok((anchor_wid, anchor_bounds));
        }
        if let Ok(Some(info)) = find_any_layer_window_by_id(ctx.pid, wid) {
            if info.layer != 0 {
                if ctx.explicit_window && fallback_anchor.is_none() {
                    return Err(DriverError::refused(
                        RefusalCode::SurfaceIdentityUnproven,
                        format!(
                            "app-level popup menu window {wid} has no verified anchor to explicitly requested window {}",
                            ctx.window_id
                        ),
                    ));
                }
                return Ok(fallback_anchor.unwrap_or((ctx.window_id, ctx.win_bounds)));
            }
            if ctx.explicit_window {
                return Err(DriverError::refused(
                    RefusalCode::SurfaceIdentityUnproven,
                    format!("menu belongs to window {wid}, not the explicitly requested window {}", ctx.window_id),
                ));
            }
            return Ok((wid, info.bounds));
        }
        return Err(DriverError::refused(
            RefusalCode::SurfaceIdentityUnproven,
            format!("menu window {wid} could not be verified in CGWindowList"),
        ));
    }
    fallback_anchor.ok_or_else(|| {
        DriverError::refused(RefusalCode::SurfaceIdentityUnproven, "menu surface exposes no verifiable CGWindowID")
    })
}

/// Bounded check on `AXMenuBar` children (skipping index 0 / Apple menu) for an open `AXMenu`.
fn resolve_open_menubar_menu(ctx: &SurfaceContext<'_>, budget: &mut usize) -> Option<SurfaceRoot> {
    if !consume_budget(budget, ctx.app_el, ctx.deadline) {
        return None;
    }
    let bar = copy_ax_ui_element(ctx.app_el, "AXMenuBar")?;
    if !same_pid(bar.as_ptr(), ctx.pid) || !consume_budget(budget, bar.as_ptr(), ctx.deadline) {
        return None;
    }
    for (idx, item) in copy_ax_element_array_paged(bar.as_ptr(), "AXChildren", (*budget).min(MAX_CHILDREN_PER_NODE))
        .into_iter()
        .enumerate()
    {
        if idx == 0 {
            continue;
        }
        if !consume_budget(budget, item.as_ptr(), ctx.deadline) {
            break;
        }
        if !same_pid(item.as_ptr(), ctx.pid) {
            continue;
        }
        let (checked_title, skip) = classify_menubar_item(item.as_ptr(), ctx.deadline);
        if skip {
            continue;
        }
        let title = checked_title.unwrap_or_default();
        if !apply_deadline_timeout(item.as_ptr(), ctx.deadline) {
            break;
        }
        let item_selected = copy_ax_bool_or_int(item.as_ptr(), "AXSelected") == Some(true);
        if !apply_deadline_timeout(item.as_ptr(), ctx.deadline) {
            break;
        }
        for sub in copy_ax_element_array_paged(item.as_ptr(), "AXChildren", 4) {
            if !consume_budget(budget, sub.as_ptr(), ctx.deadline) {
                break;
            }
            if same_pid(sub.as_ptr(), ctx.pid)
                && copy_ax_string(sub.as_ptr(), "AXRole").as_deref() == Some("AXMenu")
                && (item_selected || menu_has_visible_items(sub.as_ptr(), ctx.deadline))
            {
                return Some(SurfaceRoot {
                    element: sub,
                    root_kind: RootKind::Menu,
                    window_id: ctx.window_id,
                    title: if title.is_empty() { "Menu".to_string() } else { format!("{title} Menu") },
                    bounds: ctx.win_bounds,
                });
            }
        }
    }
    None
}

fn resolve_open_menu(ctx: &SurfaceContext<'_>, budget: &mut usize) -> Result<SurfaceRoot, DriverError> {
    let mut identity_err: Option<DriverError> = None;

    // 1. Context menus on macOS are typically direct children of the application element.
    // Require open-state evidence AND a proven same-PID backing/popup window; skip unproven candidates
    // instead of aborting later fallback branches.
    if consume_budget(budget, ctx.app_el, ctx.deadline) {
        for child in copy_ax_element_array_paged(ctx.app_el, "AXChildren", (*budget).min(MAX_CHILDREN_PER_NODE)) {
            if !consume_budget(budget, child.as_ptr(), ctx.deadline) {
                break;
            }
            if !same_pid(child.as_ptr(), ctx.pid) || is_sharing_indicator(child.as_ptr(), Some(ctx.deadline)) {
                continue;
            }
            if apply_deadline_timeout(child.as_ptr(), ctx.deadline)
                && copy_ax_string(child.as_ptr(), "AXRole").as_deref() == Some("AXMenu")
                && menu_has_visible_items(child.as_ptr(), ctx.deadline)
            {
                match prove_menu_window_target(ctx, child.as_ptr(), None) {
                    Ok((wid, bounds)) => {
                        return Ok(SurfaceRoot {
                            element: child,
                            root_kind: RootKind::Menu,
                            window_id: wid,
                            title: "Menu".to_string(),
                            bounds,
                        });
                    }
                    Err(err) => {
                        identity_err.get_or_insert(err);
                    }
                }
            }
        }
    }

    // 2. Open menu bar dropdown: skip index 0 (Apple menu) AND any item whose identity is Apple or unreadable.
    if let Some(menu) = resolve_open_menubar_menu(ctx, budget) {
        return Ok(menu);
    }

    // 3. Open popup/context menu inside the bound window (or app windows when no explicit window was pinned).
    if let Some(menu) = find_child_with_role(ctx.win_el, ctx.pid, &["AXMenu"], 3, true, budget, ctx.deadline) {
        match prove_menu_window_target(ctx, menu.as_ptr(), Some((ctx.window_id, ctx.win_bounds))) {
            Ok((wid, bounds)) => {
                return Ok(SurfaceRoot {
                    element: menu,
                    root_kind: RootKind::Menu,
                    window_id: wid,
                    title: "Menu".to_string(),
                    bounds,
                });
            }
            Err(err) => {
                identity_err.get_or_insert(err);
            }
        }
    }
    if !ctx.explicit_window && consume_budget(budget, ctx.app_el, ctx.deadline) {
        for win in copy_ax_element_array_paged(ctx.app_el, "AXWindows", (*budget).min(32)) {
            if !consume_budget(budget, win.as_ptr(), ctx.deadline) {
                break;
            }
            if !same_pid(win.as_ptr(), ctx.pid) || is_sharing_indicator(win.as_ptr(), Some(ctx.deadline)) {
                continue;
            }
            if let Some(menu) = find_child_with_role(&win, ctx.pid, &["AXMenu"], 3, true, budget, ctx.deadline) {
                let anchor = match prove_window_target(ctx, win.as_ptr(), None) {
                    Ok(anchor) => anchor,
                    Err(err) => {
                        identity_err.get_or_insert(err);
                        continue;
                    }
                };
                match prove_menu_window_target(ctx, menu.as_ptr(), Some(anchor)) {
                    Ok((wid, bounds)) => {
                        return Ok(SurfaceRoot {
                            element: menu,
                            root_kind: RootKind::Menu,
                            window_id: wid,
                            title: "Menu".to_string(),
                            bounds,
                        });
                    }
                    Err(err) => {
                        identity_err.get_or_insert(err);
                    }
                }
            }
        }
    }
    Err(identity_err.unwrap_or_else(|| DriverError::new("no open menu found in target application")))
}

/// Resolve the AX root for `surface` given the application handle and bound window.
pub(super) fn resolve_surface_root(
    ctx: &SurfaceContext<'_>,
    surface: ObserveSurface,
) -> Result<SurfaceRoot, DriverError> {
    let mut budget = MAX_SURFACE_SEARCH_NODES;
    match surface {
        ObserveSurface::Window => {
            if ctx.check_open_menu
                && let Some(menu) = resolve_open_menubar_menu(ctx, &mut budget)
            {
                return Ok(menu);
            }
            Ok(SurfaceRoot {
                element: ctx.win_el.clone(),
                root_kind: RootKind::Window,
                window_id: ctx.window_id,
                title: ctx.win_title.to_string(),
                bounds: ctx.win_bounds,
            })
        }
        ObserveSurface::Focused => {
            if !ctx.explicit_window
                && consume_budget(&mut budget, ctx.app_el, ctx.deadline)
                && let Some(focused_win) = copy_ax_ui_element(ctx.app_el, "AXFocusedWindow")
                && consume_budget(&mut budget, focused_win.as_ptr(), ctx.deadline)
                && same_pid(focused_win.as_ptr(), ctx.pid)
                && !is_sharing_indicator(focused_win.as_ptr(), Some(ctx.deadline))
                && let Ok((wid, bounds)) = prove_window_target(ctx, focused_win.as_ptr(), None)
            {
                let title = if apply_deadline_timeout(focused_win.as_ptr(), ctx.deadline) {
                    copy_ax_string(focused_win.as_ptr(), "AXTitle")
                } else {
                    None
                }
                .unwrap_or_else(|| ctx.win_title.to_string());
                return Ok(SurfaceRoot {
                    element: focused_win,
                    root_kind: RootKind::Window,
                    window_id: wid,
                    title,
                    bounds,
                });
            }
            if consume_budget(&mut budget, ctx.app_el, ctx.deadline)
                && let Some(focused_el) = copy_ax_ui_element(ctx.app_el, "AXFocusedUIElement")
                && consume_budget(&mut budget, focused_el.as_ptr(), ctx.deadline)
                && same_pid(focused_el.as_ptr(), ctx.pid)
                && !is_sharing_indicator(focused_el.as_ptr(), Some(ctx.deadline))
                && apply_deadline_timeout(focused_el.as_ptr(), ctx.deadline)
                && element_window_id(focused_el.as_ptr()) == Some(ctx.window_id)
            {
                return Ok(SurfaceRoot {
                    element: focused_el,
                    root_kind: RootKind::Window,
                    window_id: ctx.window_id,
                    title: ctx.win_title.to_string(),
                    bounds: ctx.win_bounds,
                });
            }
            Err(DriverError::refused(
                RefusalCode::SurfaceIdentityUnproven,
                "no focused window or element could be proven for the target application",
            ))
        }
        ObserveSurface::Menubar => {
            if !consume_budget(&mut budget, ctx.app_el, ctx.deadline) {
                return Err(DriverError::new("observe deadline exceeded before reading AXMenuBar"));
            }
            let bar = copy_ax_ui_element(ctx.app_el, "AXMenuBar")
                .filter(|b| same_pid(b.as_ptr(), ctx.pid))
                .ok_or_else(|| DriverError::new("target application exposes no accessible AXMenuBar"))?;
            Ok(SurfaceRoot {
                element: bar,
                root_kind: RootKind::Menu,
                window_id: ctx.window_id,
                title: "Menu Bar".to_string(),
                bounds: ctx.win_bounds,
            })
        }
        ObserveSurface::Menu => resolve_open_menu(ctx, &mut budget),
        ObserveSurface::Sheet => {
            if !consume_budget(&mut budget, ctx.win_el.as_ptr(), ctx.deadline) {
                return Err(DriverError::new("observe deadline exceeded before inspecting sheets"));
            }
            let attached_sheet = copy_ax_element_array_paged(ctx.win_el.as_ptr(), "AXSheets", 4)
                .into_iter()
                .find(|s| {
                    consume_budget(&mut budget, s.as_ptr(), ctx.deadline)
                        && same_pid(s.as_ptr(), ctx.pid)
                        && !is_sharing_indicator(s.as_ptr(), Some(ctx.deadline))
                })
                .or_else(|| {
                    find_child_with_role(ctx.win_el, ctx.pid, &["AXSheet"], 3, false, &mut budget, ctx.deadline)
                });
            // On macOS, Save/Open panels often appear as a separate top-level same-PID window whose
            // own root role is `AXSheet` (not inside the document window's `AXSheets` array).
            let standalone_sheet = if attached_sheet.is_none() && ctx.explicit_window {
                (copy_ax_string(ctx.win_el.as_ptr(), "AXRole").as_deref() == Some("AXSheet"))
                    .then(|| ctx.win_el.clone())
            } else if attached_sheet.is_none() {
                let mut candidates = Vec::new();
                if let Some(focused) = copy_ax_ui_element(ctx.app_el, "AXFocusedWindow") {
                    candidates.push(focused);
                }
                candidates.extend(copy_ax_element_array_paged(ctx.app_el, "AXWindows", 16));
                candidates.into_iter().find(|w| {
                    consume_budget(&mut budget, w.as_ptr(), ctx.deadline)
                        && same_pid(w.as_ptr(), ctx.pid)
                        && copy_ax_string(w.as_ptr(), "AXRole").as_deref() == Some("AXSheet")
                        && !is_sharing_indicator(w.as_ptr(), Some(ctx.deadline))
                })
            } else {
                None
            };
            let is_standalone = attached_sheet.is_none() && standalone_sheet.is_some();
            let sheet = attached_sheet
                .or(standalone_sheet)
                .ok_or_else(|| DriverError::new("no active sheet found on target window"))?;
            // The file panel may be hosted by an XPC service. Bind the Go to Folder
            // sheet to its own window only when reached through this exact open panel.
            let path_sheet = if copy_ax_string(sheet.as_ptr(), "AXIdentifier").as_deref() == Some("open-panel") {
                copy_ax_element_array_paged(sheet.as_ptr(), "AXChildren", 8).into_iter().find(|child| {
                    consume_budget(&mut budget, child.as_ptr(), ctx.deadline)
                        && same_pid(child.as_ptr(), ctx.pid)
                        && copy_ax_string(child.as_ptr(), "AXRole").as_deref() == Some("AXSheet")
                        && copy_ax_string(child.as_ptr(), "AXIdentifier").as_deref() == Some("GoToWindow")
                })
            } else {
                None
            };
            let is_standalone = is_standalone && path_sheet.is_none();
            let sheet = path_sheet.unwrap_or(sheet);
            let (wid, bounds) = if is_standalone {
                let Some(sheet_wid) = resolve_element_window_id(ctx, sheet.as_ptr())? else {
                    return Err(DriverError::refused(
                        RefusalCode::SurfaceIdentityUnproven,
                        "standalone AXSheet exposes no verifiable CGWindowID",
                    ));
                };
                let sheet_bounds = find_nonnegative_layer_window_by_id(ctx.pid, sheet_wid)
                    .ok()
                    .flatten()
                    .map(|info| info.bounds)
                    .unwrap_or(ctx.win_bounds);
                (sheet_wid, sheet_bounds)
            } else {
                // Even when an AXSheet is attached via `AXSheets`, macOS frequently assigns it its
                // own CGWindowID (e.g. Save panel attached to a document window); verify it in
                // CGWindowList rather than rejecting it for having a separate sheet CGWindowID.
                match resolve_element_window_id(ctx, sheet.as_ptr())? {
                    Some(sheet_wid) if sheet_wid != ctx.window_id => {
                        let sheet_bounds = find_nonnegative_layer_window_by_id(ctx.pid, sheet_wid)
                            .ok()
                            .flatten()
                            .map(|info| info.bounds)
                            .ok_or_else(|| {
                                DriverError::refused(
                                    RefusalCode::SurfaceIdentityUnproven,
                                    format!("sheet window {sheet_wid} could not be verified in CGWindowList"),
                                )
                            })?;
                        (sheet_wid, sheet_bounds)
                    }
                    _ => prove_window_target(ctx, sheet.as_ptr(), Some((ctx.window_id, ctx.win_bounds)))?,
                }
            };
            let title = if apply_deadline_timeout(sheet.as_ptr(), ctx.deadline) {
                copy_ax_string(sheet.as_ptr(), "AXTitle")
            } else {
                None
            }
            .unwrap_or_else(|| "Sheet".to_string());
            Ok(SurfaceRoot { element: sheet, root_kind: RootKind::Window, window_id: wid, title, bounds })
        }
        ObserveSurface::Popover => {
            if let Some(pop) =
                find_child_with_role(ctx.win_el, ctx.pid, &["AXPopover"], 4, false, &mut budget, ctx.deadline)
            {
                let (wid, bounds) = prove_window_target(ctx, pop.as_ptr(), Some((ctx.window_id, ctx.win_bounds)))?;
                let title = if apply_deadline_timeout(pop.as_ptr(), ctx.deadline) {
                    copy_ax_string(pop.as_ptr(), "AXTitle")
                } else {
                    None
                }
                .unwrap_or_else(|| "Popover".to_string());
                return Ok(SurfaceRoot { element: pop, root_kind: RootKind::Window, window_id: wid, title, bounds });
            }
            if !ctx.explicit_window && consume_budget(&mut budget, ctx.app_el, ctx.deadline) {
                let app_windows = copy_ax_element_array_paged(ctx.app_el, "AXWindows", budget.min(32));
                for win in &app_windows {
                    if !consume_budget(&mut budget, win.as_ptr(), ctx.deadline) {
                        break;
                    }
                    if !same_pid(win.as_ptr(), ctx.pid) || is_sharing_indicator(win.as_ptr(), Some(ctx.deadline)) {
                        continue;
                    }
                    if let Some(pop) =
                        find_child_with_role(win, ctx.pid, &["AXPopover"], 3, false, &mut budget, ctx.deadline)
                    {
                        let Ok(anchor) = prove_window_target(ctx, win.as_ptr(), None) else {
                            continue;
                        };
                        let Ok((wid, bounds)) = prove_window_target(ctx, pop.as_ptr(), Some(anchor)) else {
                            continue;
                        };
                        let title = if apply_deadline_timeout(pop.as_ptr(), ctx.deadline) {
                            copy_ax_string(pop.as_ptr(), "AXTitle")
                        } else {
                            None
                        }
                        .unwrap_or_else(|| "Popover".to_string());
                        return Ok(SurfaceRoot {
                            element: pop,
                            root_kind: RootKind::Window,
                            window_id: wid,
                            title,
                            bounds,
                        });
                    }
                }
                // Floating non-sharing NSPanel overlays (`layer > 0`) often act as app popovers/tool panels.
                for win in app_windows {
                    if !consume_budget(&mut budget, win.as_ptr(), ctx.deadline) {
                        break;
                    }
                    if same_pid(win.as_ptr(), ctx.pid)
                        && ax_window_id(win.as_ptr()) != Some(ctx.window_id)
                        && is_floating_panel_window(ctx.pid, win.as_ptr(), ctx.deadline)
                        && let Ok((wid, bounds)) = prove_window_target(ctx, win.as_ptr(), None)
                    {
                        let title = if apply_deadline_timeout(win.as_ptr(), ctx.deadline) {
                            copy_ax_string(win.as_ptr(), "AXTitle")
                        } else {
                            None
                        }
                        .filter(|t| !t.trim().is_empty())
                        .unwrap_or_else(|| "Popover".to_string());
                        return Ok(SurfaceRoot {
                            element: win,
                            root_kind: RootKind::Window,
                            window_id: wid,
                            title,
                            bounds,
                        });
                    }
                }
            }
            Err(DriverError::new("no active popover found in target application"))
        }
        ObserveSurface::Alert => {
            // A modal sheet can raise its host to a floating layer. Resolve the
            // attached sheet before classifying the host itself as an alert.
            if consume_budget(&mut budget, ctx.win_el.as_ptr(), ctx.deadline)
                && !copy_ax_element_array_paged(ctx.win_el.as_ptr(), "AXSheets", 1).is_empty()
            {
                return resolve_surface_root(ctx, ObserveSurface::Sheet);
            }
            if let Some(sheet) = find_child_with_role(
                ctx.win_el, ctx.pid, &["AXSheet", "AXDialog", "AXAlert"], 8, false, &mut budget, ctx.deadline,
            ) {
                // Chromium's child dialog has a distinct CG window, but no AXWindows entry.
                // AXParent can be missing. Besides the AXChildren path from the
                // selected window, prove a same-PID overlay stacked above it.
                let (wid, bounds) = if let Some(wid) = resolve_element_window_id(ctx, sheet.as_ptr())?
                    && wid != ctx.window_id
                    && let Ok(parent) = u32::try_from(ctx.window_id)
                    && let Some(info) = super::capture::query_above_window_records(parent).into_iter().find(|r| {
                        r.owner_pid == ctx.pid && u64::from(r.window_id) == wid && r.bounds.intersects(&ctx.win_bounds)
                    })
                {
                    (wid, info.bounds)
                } else {
                    prove_window_target(ctx, sheet.as_ptr(), Some((ctx.window_id, ctx.win_bounds)))?
                };
                let title = if apply_deadline_timeout(sheet.as_ptr(), ctx.deadline) {
                    copy_ax_string(sheet.as_ptr(), "AXTitle")
                } else {
                    None
                }
                .unwrap_or_else(|| "Alert".to_string());
                return Ok(SurfaceRoot { element: sheet, root_kind: RootKind::Window, window_id: wid, title, bounds });
            }
            // A background sheet can be the selected window without being listed
            // separately in the application's AXWindows.
            if (ctx.explicit_window || copy_ax_string(ctx.win_el.as_ptr(), "AXRole").as_deref() == Some("AXSheet"))
                && is_alert_or_dialog_window(ctx.pid, ctx.win_el.as_ptr(), ctx.deadline)
            {
                return Ok(SurfaceRoot {
                    element: ctx.win_el.clone(),
                    root_kind: RootKind::Window,
                    window_id: ctx.window_id,
                    title: ctx.win_title.to_string(),
                    bounds: ctx.win_bounds,
                });
            }
            if !ctx.explicit_window && consume_budget(&mut budget, ctx.app_el, ctx.deadline) {
                for win in copy_ax_element_array_paged(ctx.app_el, "AXWindows", budget.min(32)) {
                    if !consume_budget(&mut budget, win.as_ptr(), ctx.deadline) {
                        break;
                    }
                    if same_pid(win.as_ptr(), ctx.pid)
                        && is_alert_or_dialog_window(ctx.pid, win.as_ptr(), ctx.deadline)
                    {
                        let (wid, bounds) = prove_window_target(ctx, win.as_ptr(), None)?;
                        let title = if apply_deadline_timeout(win.as_ptr(), ctx.deadline) {
                            copy_ax_string(win.as_ptr(), "AXTitle")
                        } else {
                            None
                        }
                        .unwrap_or_else(|| "Alert".to_string());
                        return Ok(SurfaceRoot {
                            element: win,
                            root_kind: RootKind::Window,
                            window_id: wid,
                            title,
                            bounds,
                        });
                    }
                }
            }
            Err(DriverError::new("no active alert or modal dialog found in target application"))
        }
    }
}
