use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::WindowsAndMessaging::{
    CHILDID_SELF, CreateWindowExW, DefWindowProcW, DispatchMessageW, EVENT_OBJECT_HIDE, EVENT_OBJECT_SHOW, GWL_STYLE,
    GetMessageW, GetWindowLongW, HWND_MESSAGE, IsIconic, IsWindowVisible, MSG, OBJID_CLIENT, OBJID_WINDOW, RegisterClassW,
    SMTO_ABORTIFHUNG, SMTO_BLOCK, SendMessageTimeoutW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_GETOBJECT, WNDCLASSW, WS_CAPTION,
    WS_POPUP,
};
use windows::core::{Interface, PCWSTR, w};

use crate::driver::DriverError;
use crate::lease::WINDOW_MOVED_TOLERANCE_PT;
use crate::platform::planner::WINDOWS_UIA_CACHE_SPEC;
use crate::protocol::{DeliveryMode, ObserveSurface, RootKind, WindowInfo};
use crate::receipt::RefusalCode;
use crate::tree::AxTree;

use super::contract::{CycleGuard, WindowElementIdTable};
use super::logic::{
    CHROMIUM_WARMUP_BACKOFF_MS, CHROMIUM_WARMUP_BUDGET_MS, chromium_needs_warmup, has_populated_document,
    mark_nodes_disabled_when_window_disabled, select_fallback_observe_window, select_observe_window,
};
use super::runtime_id;
use super::uia::{
    CachedWinElement, TreeWalk, WindowRoot, belongs_to_window, cached_children,
    element_from_handle_build_cache_resilient, is_disconnected_error, reset_uia, uia_with_cache, verify_window_root,
};
use super::window::{self, owns_popup, pid_matches, uwp_core_window_pid, verified_hwnd};

fn unproven(message: impl Into<String>) -> DriverError {
    DriverError::refused(RefusalCode::SurfaceIdentityUnproven, message)
}

struct Search<'a> {
    surface: ObserveSurface,
    pid: u32,
    core_pid: Option<u32>,
    focused_id: Option<&'a [i32]>,
    deadline: Instant,
    remaining: usize,
    cycle: CycleGuard,
}

impl Search<'_> {
    fn matches(&self, el: &IUIAutomationElement, is_popup_root: bool, captionless: bool) -> bool {
        // SAFETY: All queried properties/patterns are included in the request.
        unsafe {
            if !el.CachedProcessId().ok().is_some_and(|id| pid_matches(id as u32, self.pid, self.core_pid))
                || !el.CachedIsOffscreen().is_ok_and(|offscreen| !offscreen.as_bool())
            {
                return false;
            }
            let role = el.CachedControlType().unwrap_or_default();
            match self.surface {
                ObserveSurface::Window => false,
                ObserveSurface::Focused => {
                    el.CachedHasKeyboardFocus().is_ok_and(|v| v.as_bool())
                        && runtime_id::cached(el).as_deref() == self.focused_id
                }
                ObserveSurface::Menubar => role == UIA_MenuBarControlTypeId,
                ObserveSurface::Menu => role == UIA_MenuControlTypeId,
                ObserveSurface::Sheet | ObserveSurface::Popover | ObserveSurface::Alert => {
                    let aria = el.CachedAriaRole().map(|v| v.to_string()).unwrap_or_default();
                    let alert = aria.split_ascii_whitespace().any(|r| matches!(r, "alert" | "alertdialog"))
                        || el
                            .GetCachedPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId)
                            .ok()
                            .and_then(|p| p.CachedRole().ok())
                            == Some(ROLE_SYSTEM_ALERT);
                    if self.surface == ObserveSurface::Alert {
                        return alert;
                    }
                    if alert {
                        return false;
                    }
                    let dialog = aria.split_ascii_whitespace().any(|r| r == "dialog")
                        || el
                            .cast::<IUIAutomationElement9>()
                            .ok()
                            .and_then(|e| e.CachedIsDialog().ok())
                            .is_some_and(|b| b.as_bool())
                        || (role == UIA_WindowControlTypeId
                            && el
                                .GetCachedPatternAs::<IUIAutomationWindowPattern>(UIA_WindowPatternId)
                                .ok()
                                .and_then(|p| p.CachedIsModal().ok())
                                .is_some_and(|b| b.as_bool()));
                    match self.surface {
                        ObserveSurface::Sheet => dialog,
                        ObserveSurface::Popover => {
                            !dialog
                                && (role == UIA_ToolTipControlTypeId
                                    || aria.split_ascii_whitespace().any(|r| r == "popover")
                                    || (role == UIA_WindowControlTypeId && is_popup_root && captionless))
                        }
                        _ => false,
                    }
                }
            }
        }
    }

    fn find(
        &mut self,
        cache: &IUIAutomationCacheRequest,
        root: IUIAutomationElement,
        popup: bool,
        captionless: bool,
    ) -> Result<Option<(IUIAutomationElement, Vec<i32>)>, DriverError> {
        let mut level = vec![(root, Vec::new())];
        let mut found = None;
        while !level.is_empty() {
            let mut expand = Vec::new();
            for (el, path) in level {
                if self.remaining == 0 || Instant::now() >= self.deadline {
                    return Err(unproven("UIA surface search reached its budget before identity was proven"));
                }
                self.remaining -= 1;
                if !self.cycle.enter(runtime_id::cached(&el).as_deref()) {
                    continue;
                }
                // The leased top-level window is not itself a transient surface.
                let eligible = !path.is_empty() || popup || self.surface == ObserveSurface::Focused;
                if eligible && self.matches(&el, popup && path.is_empty(), captionless) {
                    if self.surface == ObserveSurface::Focused {
                        return Ok(Some((el, path)));
                    }
                    if found.is_some() {
                        return Err(unproven("more than one UIA subtree matches the requested surface"));
                    }
                    found = Some((el, path));
                } else {
                    // SAFETY: The process ID was included in the cache request.
                    if unsafe { el.CachedProcessId() }
                        .ok()
                        .and_then(|id| u32::try_from(id).ok())
                        .is_some_and(|p| pid_matches(p, self.pid, self.core_pid))
                    {
                        expand.push((el, path));
                    }
                }
            }
            // The menubar belongs to the shallowest matching level. A document's nested menu
            // bars are not peers of the window's top-level bar.
            if self.surface == ObserveSurface::Menubar && found.is_some() {
                break;
            }
            level = Vec::new();
            for (el, path) in expand {
                if Instant::now() >= self.deadline || self.remaining == 0 {
                    return Err(unproven("UIA surface search exceeded its subtree budget"));
                }
                let children = cached_children(&el, cache, path.is_empty())
                    .map_err(|_| unproven("could not read the UIA child cache"))?;
                let Some((children, count)) = children else { continue };
                if count > 0
                    && (path.len() >= WINDOWS_UIA_CACHE_SPEC.max_depth
                        || count as usize > self.remaining.saturating_sub(level.len()))
                {
                    return Err(unproven("UIA surface search exceeded its subtree budget"));
                }
                for i in 0..count {
                    if Instant::now() >= self.deadline {
                        return Err(unproven("UIA surface search reached its deadline"));
                    }
                    // SAFETY: Index is within the cached array length.
                    let child =
                        unsafe { children.GetElement(i) }.map_err(|_| unproven("UIA surface child disappeared"))?;
                    let mut child_path = path.clone();
                    child_path.push(i);
                    level.push((child, child_path));
                }
            }
        }
        Ok(found)
    }
}

static THUMBNAIL_SIGNAL: OnceLock<Option<usize>> = OnceLock::new();

unsafe extern "system" fn thumbnail_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: Default handling for our own message-only window.
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

/// A message-only window of the taskbar thumbnail class, on a thread that pumps it for the process lifetime.
fn thumbnail_signal() -> Option<HWND> {
    let raw = THUMBNAIL_SIGNAL.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("chromium-thumbnail-signal".into())
            .spawn(move || {
                let name = w!("TaskListThumbnailWnd");
                // SAFETY: Registers a process-local class and creates a message-only window owned by this thread.
                let hwnd = unsafe {
                    let module = super::GetModuleHandleW(PCWSTR::null());
                    let class = WNDCLASSW { lpfnWndProc: Some(thumbnail_proc), hInstance: module, lpszClassName: name, ..Default::default() };
                    RegisterClassW(&class);
                    CreateWindowExW(
                        WINDOW_EX_STYLE::default(),
                        name,
                        PCWSTR::null(),
                        WINDOW_STYLE::default(),
                        0,
                        0,
                        0,
                        0,
                        Some(HWND_MESSAGE),
                        None,
                        Some(module),
                        None,
                    )
                    .ok()
                };
                if tx.send(hwnd.map(|h| h.0 as usize)).is_err() {
                    return;
                }
                let mut msg = MSG::default();
                // SAFETY: Standard message pump for this thread's own window.
                while hwnd.is_some() && unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
                    // SAFETY: Dispatches a message retrieved by GetMessageW on this thread.
                    unsafe { DispatchMessageW(&msg) };
                }
            })
            .ok()?;
        rx.recv_timeout(Duration::from_secs(2)).ok().flatten()
    });
    raw.map(|h| HWND(h as *mut _))
}

/// Chromium's Windows occlusion tracker hides a fully covered window's renderer, which then builds no
/// web accessibility tree. It counts every window as visible while the taskbar's thumbnail view
/// (`TaskListThumbnailWnd`) is shown, so a message-only window of that class announces a show. Nothing
/// changes on screen, in z-order or in focus; `hide_occluded_chromium_windows` ends it.
pub(super) fn show_occluded_chromium_windows() {
    if let Some(hwnd) = thumbnail_signal() {
        // SAFETY: Raises a WinEvent for our own live window.
        unsafe { NotifyWinEvent(EVENT_OBJECT_SHOW, hwnd, OBJID_WINDOW.0, CHILDID_SELF as i32) };
    }
}

pub(super) fn hide_occluded_chromium_windows() {
    if let Some(hwnd) = THUMBNAIL_SIGNAL.get().copied().flatten().map(|h| HWND(h as *mut _)) {
        // SAFETY: Raises a WinEvent for our own live window.
        unsafe { NotifyWinEvent(EVENT_OBJECT_HIDE, hwnd, OBJID_WINDOW.0, CHILDID_SELF as i32) };
    }
}

/// Trigger Chromium / Edge / Electron / WebView2 lazy renderer UIA initialization via bounded
/// `WM_GETOBJECT(OBJID_CLIENT)`, `LegacyIAccessiblePattern`, and a `ControlType == Document` probe.
fn wake_chromium_accessibility(uia: &IUIAutomation, hwnd: HWND, pid: u32, root: &IUIAutomationElement) {
    const WAKE_TIMEOUT_MS: u32 = 200;
    let probe_hwnd = |target: HWND| {
        if !window::owned_by(target, pid) {
            return;
        }
        let mut response: usize = 0;
        // SAFETY: Bounded read-only accessibility wake probe on the verified same-PID HWND.
        let _ok = unsafe {
            SendMessageTimeoutW(
                target,
                WM_GETOBJECT,
                WPARAM(0),
                LPARAM(OBJID_CLIENT.0 as isize),
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                WAKE_TIMEOUT_MS,
                Some(&mut response),
            )
        };
    };
    probe_hwnd(hwnd);
    let render_child = window::find_chromium_render_child(hwnd, pid);
    if let Some(child) = render_child {
        probe_hwnd(child);
    }

    // SAFETY: Read-only UIA queries on the verified same-PID window root / renderer child to wake
    // Chromium's AXPlatformNodeWin provider.
    unsafe {
        if let Ok(legacy) = root.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId)
        {
            let _role = legacy.CurrentRole();
        }
        if let Some(child) = render_child
            && let Ok(child_el) = uia.ElementFromHandle(child)
        {
            let _name = child_el.CurrentName();
            if let Ok(legacy) =
                child_el.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId)
            {
                let _role = legacy.CurrentRole();
            }
        }
        if let Ok(doc_cond) = uia.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_DocumentControlTypeId.0))
            && let Ok(doc_el) = root.FindFirst(TreeScope_Subtree, &doc_cond)
        {
            let _name = doc_el.CurrentName();
            if let Ok(legacy) =
                doc_el.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId)
            {
                let _role = legacy.CurrentRole();
            }
        }
    }
}

#[allow(clippy::too_many_arguments, reason = "explicit ID-table callbacks keep lock scope narrow during UIA walk")]
pub(super) fn observe(
    pid: u32,
    requested: Option<u64>,
    explicit_window: bool,
    surface: ObserveSurface,
    whole: bool,
    windows: Vec<WindowInfo>,
    take_id_table: impl FnOnce((u32, u64)) -> WindowElementIdTable,
    retained_ids_for: impl FnOnce((u32, u64)) -> HashSet<u32>,
    put_id_table: impl FnOnce((u32, u64), WindowElementIdTable),
) -> Result<(AxTree, HashMap<u32, CachedWinElement>), DriverError> {
    super::desktop::require_unlocked()?;
    let candidates: Vec<_> =
        windows.iter().enumerate().filter_map(|(z, w)| window::window_candidate(w, pid, z)).collect();
    let initial_base_id = select_observe_window(&candidates, requested, explicit_window, surface)
        .or_else(|| (!explicit_window).then(|| windows.iter().find(|w| w.selectable).map(|w| w.window_id)).flatten())
        .ok_or_else(|| unproven("no visible, same-PID HWND for the requested surface"))?;
    let (mut uia, mut cache) = uia_with_cache()?;
    let deadline = Instant::now() + Duration::from_millis(if whole { 3000 } else { 1500 });

    let mut acquire_base = |wid: u64| -> Result<(&WindowInfo, HWND, IUIAutomationElement), DriverError> {
        let win = windows
            .iter()
            .find(|w| w.window_id == wid)
            .ok_or_else(|| unproven("no visible, same-PID HWND for the requested surface"))?;
        let hwnd = verified_hwnd(win.window_id, pid)?;
        let root = element_from_handle_build_cache_resilient(&mut uia, &mut cache, hwnd)
            .map_err(|_| unproven("could not read the same-PID UIA HWND subtree"))?;
        if !verify_window_root(&uia, &root, hwnd, pid) {
            return Err(unproven("UIA window root does not match the native HWND"));
        }
        Ok((win, hwnd, root))
    };

    // If an implicitly chosen HWND (e.g. a modal dialog closing mid-observe) invalidates during
    // `ElementFromHandle`, retry once against the remaining visible windows via `select_default_window`.
    let (base, base_hwnd, base_root) = match acquire_base(initial_base_id) {
        Ok(acquired) => acquired,
        Err(first_err) => match select_fallback_observe_window(&candidates, initial_base_id, explicit_window, surface) {
            Some(fallback_id) => acquire_base(fallback_id)?,
            None => return Err(first_err),
        },
    };
    let focused = if surface == ObserveSurface::Focused {
        // SAFETY: Read-only UIA focus query, transparently reconnecting once if COM disconnected.
        let el = match unsafe { uia.GetFocusedElement() } {
            Ok(el) => el,
            Err(err) if is_disconnected_error(&err) => {
                uia = reset_uia()?;
                cache = super::uia::build_cache_request(&uia)
                    .map_err(|e| unproven(format!("could not rebuild UIA cache after reconnect: {e}")))?;
                // SAFETY: Retries once with the freshly created COM UIA instance.
                unsafe { uia.GetFocusedElement() }.map_err(|_| unproven("UIA focus is unavailable"))?
            }
            Err(_) => return Err(unproven("UIA focus is unavailable")),
        };
        let id = runtime_id::live(&el).ok_or_else(|| unproven("focused element has no stable UIA runtime identity"))?;
        Some((el, id))
    } else {
        None
    };
    let base_core_pid = uwp_core_window_pid(base_hwnd);
    let mut search = Search {
        surface,
        pid,
        core_pid: base_core_pid,
        deadline,
        remaining: WINDOWS_UIA_CACHE_SPEC.max_nodes,
        focused_id: focused.as_ref().map(|(_, id)| id.as_slice()),
        cycle: CycleGuard::default(),
    };
    let mut base_root = Some(base_root);
    let mut found = None;
    for win in std::iter::once(base).chain(windows.iter().filter(|w| w.window_id != base.window_id)) {
        let popup = win.window_id != base.window_id;
        if popup && matches!(surface, ObserveSurface::Window | ObserveSurface::Menubar) {
            break;
        }
        if Instant::now() >= deadline {
            return Err(unproven("UIA observation reached its deadline"));
        }
        let Ok(hwnd) = verified_hwnd(win.window_id, pid) else { continue };
        if popup && !owns_popup(base_hwnd, hwnd, pid) {
            continue;
        }
        if focused.as_ref().is_some_and(|(el, _)| !belongs_to_window(&uia, el, hwnd, pid)) {
            continue;
        }
        let root = if !popup
            && let Some(preloaded) = base_root.take()
        {
            preloaded
        } else {
            let root = match element_from_handle_build_cache_resilient(&mut uia, &mut cache, hwnd) {
                Ok(root) => root,
                Err(_) if popup => continue,
                Err(_) => return Err(unproven("could not read the same-PID UIA HWND subtree")),
            };
            if !verify_window_root(&uia, &root, hwnd, pid) {
                if popup {
                    continue;
                }
                return Err(unproven("UIA window root does not match the native HWND"));
            }
            root
        };
        let node = if surface == ObserveSurface::Window {
            Some((root, Vec::new()))
        } else {
            // SAFETY: Queries style for the verified HWND.
            let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
            search.find(&cache, root, popup, (style & WS_POPUP.0) != 0 && (style & WS_CAPTION.0) == 0)?
        };
        if let Some((el, path)) = node {
            let identity_ok = if path.is_empty() {
                verify_window_root(&uia, &el, hwnd, pid)
            } else {
                belongs_to_window(&uia, &el, hwnd, pid)
                    || WindowRoot::new(&uia, hwnd, pid)
                        .and_then(|root| root.check(&el, None, DeliveryMode::Foreground))
                        .is_ok()
            };
            if found.is_some() || !identity_ok {
                return Err(unproven("UIA surface HWND is ambiguous or outside the leased window"));
            }
            found = Some((win, hwnd, el, path));
            if surface == ObserveSurface::Focused {
                break;
            }
        }
    }

    let (win, hwnd, el, mut path) =
        found.ok_or_else(|| unproven(format!("could not prove HWND/PID identity for {surface:?}")))?;
    let root_children_cached = path.is_empty();
    if !root_children_cached {
        WindowRoot::new(&uia, hwnd, pid).and_then(|root| root.check(&el, None, DeliveryMode::Foreground)).map_err(
            |effect| {
                DriverError::refused(
                    effect.refusal_code().unwrap_or(RefusalCode::SurfaceIdentityUnproven),
                    "the requested UIA subtree has a protected or unverified ancestor",
                )
            },
        )?;
    }
    let table_key = (pid, win.window_id);
    let mut id_table = take_id_table(table_key);
    let is_first_walk = id_table.is_empty();
    let core_pid = uwp_core_window_pid(hwnd);
    let run_walk = |el: &IUIAutomationElement,
                    cache: &IUIAutomationCacheRequest,
                    id_table: &mut WindowElementIdTable,
                    path: &mut Vec<i32>,
                    cached_root: bool,
                    dl: Instant| {
        let mut walk = TreeWalk::new(cache, id_table, pid, core_pid, dl);
        walk.visit(el, None, 0, path, cached_root)?;
        let stalled = !walk.complete && Instant::now() >= dl; // cut short by a busy app, not a size cap
        Some((walk.nodes, walk.metas, walk.used_ids, walk.complete, stalled))
    };
    let is_chromium = window::is_chromium_or_webview_window(hwnd, pid);
    if is_chromium {
        show_occluded_chromium_windows();
    }
    let Some((mut nodes, mut metas, mut used_ids, mut complete, mut stalled)) =
        run_walk(&el, &cache, &mut id_table, &mut path, root_children_cached, deadline)
    else {
        put_id_table(table_key, id_table);
        return Err(unproven("UIA root could not be pinned to the selected window"));
    };
    // Chromium / Edge / Electron / WebView2 lazily build their renderer UIA Document tree on the
    // first accessibility client probe. When a Chromium window exposes only chrome/titlebar nodes
    // without a populated web `document`, trigger an explicit UIA + WM_GETOBJECT(OBJID_CLIENT) wake
    // and poll within a strict wall-clock budget so multi-Electron desktops expose full web trees.
    if chromium_needs_warmup(is_first_walk, surface, root_children_cached, is_chromium, &nodes) {
        let warmup_deadline = Instant::now() + Duration::from_millis(CHROMIUM_WARMUP_BUDGET_MS);
        wake_chromium_accessibility(&uia, hwnd, pid, &el);
        for (attempt, &pause_ms) in CHROMIUM_WARMUP_BACKOFF_MS.iter().enumerate() {
            let remaining = warmup_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || super::desktop::screen_locked() || !window::owned_by(hwnd, pid) {
                break;
            }
            std::thread::sleep(Duration::from_millis(pause_ms).min(remaining));
            if super::desktop::screen_locked() || !window::owned_by(hwnd, pid) {
                break;
            }
            let retry_deadline = Instant::now() + Duration::from_secs(2);
            if let Ok(fresh_root) = element_from_handle_build_cache_resilient(&mut uia, &mut cache, hwnd)
                && verify_window_root(&uia, &fresh_root, hwnd, pid)
                && let Some(walk) = run_walk(&fresh_root, &cache, &mut id_table, &mut Vec::new(), true, retry_deadline)
            {
                let has_dom = has_populated_document(&walk.0);
                if has_dom || walk.0.len() > nodes.len() {
                    (nodes, metas, used_ids, complete, stalled) = walk;
                }
                if has_dom {
                    break;
                }
                // Re-poke once mid-warmup in case the renderer child HWND appeared after launch.
                if attempt == 1 && Instant::now() < warmup_deadline {
                    wake_chromium_accessibility(&uia, hwnd, pid, &fresh_root);
                }
            }
        }
    }
    // A busy app cuts the walk short, silently dropping whole subtrees: walk again until it completes or 3 s pass.
    let settle = Instant::now() + Duration::from_secs(3);
    while stalled && root_children_cached && Instant::now() < settle {
        std::thread::sleep(Duration::from_millis(50));
        let walk_deadline = (Instant::now() + Duration::from_millis(1500)).min(settle);
        if let Ok(root) = element_from_handle_build_cache_resilient(&mut uia, &mut cache, hwnd)
            && verify_window_root(&uia, &root, hwnd, pid)
            && let Some(walk) = run_walk(&root, &cache, &mut id_table, &mut Vec::new(), true, walk_deadline)
            && (walk.3 || walk.0.len() >= nodes.len())
        {
            (nodes, metas, used_ids, complete, stalled) = walk;
        }
    }
    let retained = retained_ids_for(table_key);
    id_table.prune_after_walk(&used_ids, &retained, surface == ObserveSurface::Window && complete);
    put_id_table(table_key, id_table);

    let live_bounds = window::bounds(hwnd);
    if !window::owned_by(hwnd, pid) || (hwnd != base_hwnd && !owns_popup(base_hwnd, hwnd, pid)) {
        return Err(unproven("surface HWND ownership changed during observation"));
    }
    if surface != ObserveSurface::Window
        // SAFETY: Read-only checks for vanished, hidden, or minimized transient roots.
        && unsafe {
            !IsWindowVisible(hwnd).as_bool()
                || IsIconic(hwnd).as_bool()
                || !el.CurrentIsOffscreen().is_ok_and(|v| !v.as_bool())
        }
    {
        return Err(unproven("UIA surface is no longer onscreen"));
    }
    if let Some((_, id)) = focused {
        // SAFETY: Rechecks the UIA element that currently owns keyboard focus.
        let now = unsafe { uia.GetFocusedElement() }.ok().and_then(|el| runtime_id::live(&el));
        if now != Some(id) {
            return Err(unproven("focused element changed during observation"));
        }
    }
    if live_bounds.is_none_or(|b| b.moved_beyond(&win.bounds, WINDOW_MOVED_TOLERANCE_PT)) {
        return Err(DriverError::refused(RefusalCode::WindowMoved, "HWND bounds changed during UIA observation"));
    }

    super::desktop::require_unlocked()?;
    mark_nodes_disabled_when_window_disabled(&mut nodes, window::is_enabled(hwnd));
    let title = if surface == ObserveSurface::Window || nodes[0].label.is_empty() {
        win.title.clone()
    } else {
        nodes[0].label.clone()
    };
    Ok((
        AxTree {
            root_kind: if matches!(surface, ObserveSurface::Menu | ObserveSurface::Menubar) {
                RootKind::Menu
            } else {
                RootKind::Window
            },
            window_id: win.window_id,
            title,
            bounds: win.bounds,
            focused_id: nodes.iter().find(|n| n.flags.focused).map(|n| n.id),
            nodes,
            traversal_complete: complete,
            incomplete_reason: (!complete).then(|| "Windows UIA walk was incomplete".to_string()),
        },
        metas,
    ))
}
