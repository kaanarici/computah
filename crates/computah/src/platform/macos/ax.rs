//! Fast batched macOS 15+ Accessibility perception engine.
//!
//! Techniques:
//! - Single-IPC batched reads via `AXUIElementCopyMultipleAttributeValues` (without pulling giant `AXValue` buffers!)
//! - Window AX activation (`AXEnhancedUserInterface` + `AXManualAccessibility`), reverted on `stop`
//! - Deduplicated `AXUIElementsForSearchPredicate` for web areas (`CFHash` + `CFEqual` visited set)
//! - `AXVisibleCharacterRange` + `AXStringForRange` for oversized text buffers
//! - Hard budgets: `0.1 s` app timeout, `10–150 ms` per-call adaptive clamp,
//!   `1.5 s` walk deadline (`3.0 s` whole), `1,500`-node cap, exact `_AXUIElementGetWindow` (no fallback substitution).

#![allow(unsafe_code, reason = "isolated macOS Accessibility framework FFI")]

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::ptr;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::driver::DriverError;
use crate::policy::{is_menu_role, is_password_node, is_sensitive_field_label, is_text_input_role, plain_label};
use crate::protocol::{DeliveryMode, MAX_READ_TEXT_CHARS, ObserveSurface, Rect, RootKind, WindowInfo};
use crate::receipt::{ActionEffect, RefusalCode};
use crate::tree::{AxFlags, AxNode, AxTree, MAX_LABEL_CHARS};

use super::surface::{SurfaceContext, resolve_surface_root};

use super::ax_filters::{
    CheckedState, apply_deadline_timeout, ax_element_pid_checked, batch_bool, batch_children, batch_i64, batch_i64_checked,
    batch_optional_label_checked, batch_ref, batch_string_checked, batch_subrole_checked, cf_array_to_ax_elements,
    choose_label, copy_ax_checked_state, copy_ax_element_array_paged, copy_ax_element_array_paged_from,
    copy_ax_ui_element, extract_batch_children,
    is_hidden_spinner, is_sharing_indicator, read_secondary_actions, should_read_secondary_actions,
};
pub(super) use super::ax_filters::{
    copy_ax_bool_or_int, copy_ax_checked_state as read_checked_state, copy_ax_element, copy_ax_f64, copy_ax_i64,
    copy_ax_string, copy_ax_value_text, is_attr_settable, read_element_bounds, set_ax_timeout_secs,
};
pub(super) use super::ax_security::{
    check_live_element, check_live_point_target, check_live_point_target_hit, rebind_stale_ax_element,
};
use super::ax_security::{is_blocked_menubar_labels, select_menu_shortcut};
use super::capture::{find_nonnegative_layer_window_by_id, is_untitled_helper, list_windows as list_cg_windows};
use super::cf_helpers::{
    ax_create_range, ax_value_point, ax_value_range, ax_value_size, ax_window_id, bundle_root_from_exec,
    cf_array_from_refs, cf_number_from_i32, cf_string, cf_string_to_rust, process_path, process_start_time,
    query_session_security,
};
use super::ffi::{
    AXUIElementCopyAttributeValue, AXUIElementCopyMultipleAttributeValues, AXUIElementCopyParameterizedAttributeValue,
    AXUIElementCreateApplication, AXUIElementRef, AXUIElementSetAttributeValue, AXUIElementSetMessagingTimeout,
    CFDictionaryCreate, CFEqual, CFHash, CFRange, CFTypeRef, CfRef, K_AX_ERROR_SUCCESS, kCFBooleanFalse,
    kCFBooleanTrue, kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks,
};

pub const APP_MESSAGING_TIMEOUT_SECS: f32 = 0.25;
pub const PER_CALL_MAX_TIMEOUT_SECS: f32 = 0.25;
pub const DEFAULT_WALK_DEADLINE_SECS: f64 = 1.5;
pub const WHOLE_WALK_DEADLINE_SECS: f64 = 3.0;
pub const MAX_WALK_NODES: usize = 1_500;
pub const MAX_WALK_DEPTH: usize = 48;
pub const LONG_TEXT_THRESHOLD: i64 = 4_096;
pub const MAX_WEB_PREDICATE_RESULTS: i32 = 2_500;
const MAX_PERSISTENT_IDS_PER_WINDOW: usize = 1_500;
const HARD_MAX_PERSISTENT_IDS_PER_WINDOW: usize = MAX_PERSISTENT_IDS_PER_WINDOW * 2;

struct IdTableEntry {
    element: CfRef,
    id: u32,
    last_seen: u64,
}

/// Persistent cross-read `(AXUIElementRef -> u32)` identity table per `(pid, window_id)` so
/// unchanged elements retain stable `[N]` IDs and element tokens across consecutive `read()` and
/// `screenshot()` walks (enabling compact ID-keyed tree diffs and surviving refs).
pub(super) struct WindowElementIdTable {
    next_id: u32,
    access_seq: u64,
    by_hash: HashMap<usize, Vec<IdTableEntry>>,
    total_entries: usize,
}

impl Default for WindowElementIdTable {
    fn default() -> Self {
        Self { next_id: 1, access_seq: 0, by_hash: HashMap::new(), total_entries: 0 }
    }
}

impl WindowElementIdTable {
    fn id_for(&mut self, el: &CfRef, used_in_walk: &mut HashSet<u32>) -> u32 {
        // SAFETY: `el` is a live `AXUIElementRef` supporting `CFHash` and `CFEqual`.
        let hash = unsafe { CFHash(el.as_ptr()) };
        if let Some(bucket) = self.by_hash.get_mut(&hash) {
            for entry in bucket.iter_mut() {
                // SAFETY: Both `entry.element` and `el` are live CF objects.
                if unsafe { CFEqual(entry.element.as_ptr(), el.as_ptr()) != 0 } && used_in_walk.insert(entry.id) {
                    self.access_seq = self.access_seq.saturating_add(1);
                    entry.last_seen = self.access_seq;
                    return entry.id;
                }
            }
        }
        let mut id = self.next_id;
        while id == 0 || !used_in_walk.insert(id) {
            id = id.wrapping_add(1).max(1);
        }
        self.next_id = id.wrapping_add(1).max(1);
        self.access_seq = self.access_seq.saturating_add(1);
        let last_seen = self.access_seq;
        self.by_hash.entry(hash).or_default().push(IdTableEntry { element: el.clone(), id, last_seen });
        self.total_entries = self.total_entries.saturating_add(1);
        id
    }

    fn prune_after_walk(&mut self, live_ids: &HashSet<u32>, retained_ids: &HashSet<u32>, complete_window_walk: bool) {
        if complete_window_walk && self.total_entries > MAX_PERSISTENT_IDS_PER_WINDOW {
            self.retain_active(live_ids, retained_ids);
        }
        if self.total_entries > HARD_MAX_PERSISTENT_IDS_PER_WINDOW {
            self.evict_lru_to_cap(HARD_MAX_PERSISTENT_IDS_PER_WINDOW, live_ids, retained_ids);
        }
    }

    fn retain_active(&mut self, live_ids: &HashSet<u32>, retained_ids: &HashSet<u32>) {
        let mut kept = 0usize;
        self.by_hash.retain(|_, bucket| {
            bucket.retain(|entry| live_ids.contains(&entry.id) || retained_ids.contains(&entry.id));
            kept += bucket.len();
            !bucket.is_empty()
        });
        self.total_entries = kept;
    }

    /// Evict least-recently-used (`last_seen` ascending) entries until `total_entries <= max_entries`,
    /// preserving `live_ids` from the walk that just finished and `retained_ids` still referenced
    /// by retained snapshots before evicting older unvisited entries.
    fn evict_lru_to_cap(&mut self, max_entries: usize, live_ids: &HashSet<u32>, retained_ids: &HashSet<u32>) {
        if self.total_entries <= max_entries {
            return;
        }
        let mut excess = self.total_entries - max_entries;
        let mut evict_ids = HashSet::with_capacity(excess);

        let mut unreferenced: Vec<(u64, u32)> = Vec::new();
        for bucket in self.by_hash.values() {
            for entry in bucket {
                if !live_ids.contains(&entry.id) && !retained_ids.contains(&entry.id) {
                    unreferenced.push((entry.last_seen, entry.id));
                }
            }
        }
        unreferenced.sort_unstable_by_key(|&(last_seen, id)| (last_seen, id));
        for &(_, id) in unreferenced.iter().take(excess) {
            evict_ids.insert(id);
        }
        excess = excess.saturating_sub(evict_ids.len());

        // Only if retained snapshots alone exceed the hard cap, evict oldest non-live retained entries.
        if excess > 0 {
            let mut old_retained: Vec<(u64, u32)> = Vec::new();
            for bucket in self.by_hash.values() {
                for entry in bucket {
                    if !live_ids.contains(&entry.id) && retained_ids.contains(&entry.id) {
                        old_retained.push((entry.last_seen, entry.id));
                    }
                }
            }
            old_retained.sort_unstable_by_key(|&(last_seen, id)| (last_seen, id));
            for &(_, id) in old_retained.iter().take(excess) {
                evict_ids.insert(id);
            }
        }

        if evict_ids.is_empty() {
            return;
        }
        let mut kept = 0usize;
        self.by_hash.retain(|_, bucket| {
            bucket.retain(|entry| !evict_ids.contains(&entry.id));
            kept += bucket.len();
            !bucket.is_empty()
        });
        self.total_entries = kept;
    }
}

/// Base non-geometry batched attributes (intentionally omitting `AXValue` so multi-megabyte text
/// buffers are never pulled over AX IPC before `AXNumberOfCharacters`/`AXVisibleCharacterRange`,
/// and omitting rare role-specific attributes like `AXVisibleChildren`/`AXVisibleRows`/`AXExpanded`/
/// `AXPlaceholderValue`/`AXNumberOfCharacters`/`AXElementBusy`/`AXLoaded` which are queried only on
/// the specific roles that use them).
pub const BASE_BATCH_ATTR_NAMES: &[&str] = &[
    "AXRole",        // 0
    "AXSubrole",     // 1
    "AXTitle",       // 2
    "AXDescription", // 3
    "AXEnabled",     // 4
    "AXFocused",     // 5
    "AXSelected",    // 6
    "AXChildren",    // 7
    "AXHelp",        // 8
];

/// Text-input metadata queried lazily only on text/value-bearing roles so buttons and layout
/// containers never pay `AXPlaceholderValue`/`AXNumberOfCharacters` evaluations.
const TEXT_META_BATCH_ATTR_NAMES: &[&str] = &[
    "AXPlaceholderValue",   // 0
    "AXNumberOfCharacters", // 1
];

/// Web/busy status attributes queried lazily only on `AXWebArea` and `AXBusyIndicator`.
const BUSY_STATUS_BATCH_ATTR_NAMES: &[&str] = &[
    "AXElementBusy", // 0
    "AXLoaded",      // 1
];

/// Menu-shortcut attributes appended to the batch for menu/menubar surfaces (or queried lazily
/// if a menu item appears inside a window walk).
const MENU_SHORTCUT_BATCH_ATTR_NAMES: &[&str] = &[
    "AXMenuItemCmdChar",       // +0
    "AXMenuItemCmdModifiers",  // +1
    "AXMenuItemCmdVirtualKey", // +2
    "AXMenuItemCmdGlyph",      // +3
];

/// Window reads retain button geometry and identity privately even in compact mode.
pub const GEOMETRY_BATCH_ATTR_NAMES: &[&str] = &[
    "AXPosition", // +0
    "AXSize",     // +1
    "AXIdentifier", // +2
];

#[derive(Clone)]
pub(super) struct RetainedElement {
    pub handle: CfRef,
    // One snapshot can contain several independent AX trees (window, overlays, menu).
    pub button_root: Option<CfRef>,
    pub button_key: Option<(String, Rect)>,
    pub editor: Option<CfRef>,
    pub text_stamp: Option<u64>,
    pub table_stamp: Option<u64>,
}

pub(super) fn text_stamp(value: &str) -> u64 {
    use std::hash::{BuildHasher, RandomState};
    static KEY: OnceLock<RandomState> = OnceLock::new();
    KEY.get_or_init(RandomState::new).hash_one(value)
}

pub(super) struct WalkOutcome {
    pub tree: AxTree,
    pub elements: HashMap<u32, RetainedElement>,
}

type ChromiumPidCache = Mutex<HashMap<(u32, u64, u64), bool>>;

/// Detect whether `pid` is a Chromium/Electron/CEF bundle that needs manual AX activation,
/// cached per `(pid, start_sec, start_usec)` so repeated `observe()` walks skip filesystem scans.
pub(super) fn is_chromium_or_electron_pid(pid: u32) -> bool {
    static CACHE: OnceLock<ChromiumPidCache> = OnceLock::new();
    let Some((start_sec, start_usec)) = process_start_time(pid) else {
        return false;
    };
    let key = (pid, start_sec, start_usec);
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(&hit) = guard.get(&key)
    {
        return hit;
    }

    let computed = is_chromium_or_electron_pid_uncached(pid);
    if let Ok(mut guard) = cache.lock() {
        if guard.len() > 512 {
            guard.clear();
        }
        guard.insert(key, computed);
    }
    computed
}

fn is_chromium_or_electron_pid_uncached(pid: u32) -> bool {
    let Some(exec) = process_path(pid) else {
        return false;
    };
    if exec.contains("Electron") || exec.contains("Chromium") || exec.contains("Chrome") {
        return true;
    }
    let Some(bundle) = bundle_root_from_exec(&exec) else {
        return false;
    };
    let fw = Path::new(&bundle).join("Contents").join("Frameworks");
    if fw.join("Electron Framework.framework").exists()
        || fw.join("Chromium Embedded Framework.framework").exists()
        || fw.join("Google Chrome Framework.framework").exists()
    {
        return true;
    }
    std::fs::read_dir(&fw).ok().is_some_and(|entries| {
        entries.flatten().any(|entry| {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            name.ends_with(".framework")
                && (name.contains("electron") || name.contains("chromium") || name.contains("chrome"))
        })
    })
}

/// Enable web accessibility attributes on `app_el` if not already set,
/// checking `is_live` before every mutation so a revoked/unleased observe never re-enables AX.
fn enable_web_ax_attrs(
    app_el: AXUIElementRef,
    deadline: Instant,
    is_live: &dyn Fn() -> bool,
    enabled_attrs: &[&str],
    on_enabled: &mut dyn FnMut(&'static str),
) {
    for attr in ["AXEnhancedUserInterface", "AXManualAccessibility"] {
        if !is_live() || !apply_deadline_timeout(app_el, deadline) {
            return;
        }
        // Electron can acknowledge AXManualAccessibility but keep reporting false while
        // it initializes. Repeated writes restart the renderer's activation timer.
        if enabled_attrs.contains(&attr) || copy_ax_bool_or_int(app_el, attr) != Some(false) {
            continue;
        }
        if !is_live() || !apply_deadline_timeout(app_el, deadline) {
            return;
        }
        if let Some(cf_attr) = cf_string(attr) {
            // AppKit can return kAXErrorNotImplemented after changing AXEnhancedUserInterface.
            // SAFETY: `app_el`, `cf_attr`, and `kCFBooleanTrue` are valid live CF objects.
            if unsafe { AXUIElementSetAttributeValue(app_el, cf_attr.as_ptr(), kCFBooleanTrue) } == K_AX_ERROR_SUCCESS
                || copy_ax_bool_or_int(app_el, attr) == Some(true)
            {
                on_enabled(attr);
            }
        }
    }
}

/// Revert only the attributes we enabled when all leases on `pid` stop.
pub(super) fn revert_web_ax(pid: u32, attrs: &[&'static str]) {
    let Ok(pid_i32) = i32::try_from(pid) else {
        return;
    };
    // SAFETY: Creates owned AX application handle for `pid`.
    let Some(app_el) = CfRef::from_owned(unsafe { AXUIElementCreateApplication(pid_i32) }) else {
        return;
    };
    for &attr in attrs {
        if let Some(cf_attr) = cf_string(attr) {
            // SAFETY: `app_el`, `cf_attr`, and `kCFBooleanFalse` are valid live CF objects.
            unsafe {
                let _ = AXUIElementSetAttributeValue(app_el.as_ptr(), cf_attr.as_ptr(), kCFBooleanFalse);
            }
        }
    }
}

/// Walk the accessibility tree for a specific `ObserveSurface` of `(pid, window_id)`.
#[allow(clippy::too_many_arguments)]
pub(super) fn walk_surface(
    pid: u32,
    requested_window_id: Option<u64>,
    explicit_window: bool,
    surface: ObserveSurface,
    whole: bool,
    max_chars: usize,
    query: Option<&str>,
    check_open_menu: bool,
    is_live: &dyn Fn() -> bool,
    mut take_id_table: impl FnMut((u32, u64)) -> Result<WindowElementIdTable, DriverError>,
    mut retained_ids_for_window: impl FnMut((u32, u64)) -> HashSet<u32>,
    mut put_id_table: impl FnMut((u32, u64), WindowElementIdTable) -> Result<(), DriverError>,
    enabled_attrs: &[&str],
    mut on_web_ax: impl FnMut(&'static str),
) -> Result<WalkOutcome, DriverError> {
    if !is_live() {
        return Err(DriverError::refused(RefusalCode::LeaseRevoked, "lease revoked before AX walk started"));
    }
    let Ok(pid_i32) = i32::try_from(pid) else {
        return Err(DriverError::new("invalid process ID"));
    };

    // SAFETY: AXUIElementCreateApplication returns an owned (+1) AXUIElementRef for `pid`.
    let app_el = CfRef::from_owned(unsafe { AXUIElementCreateApplication(pid_i32) })
        .ok_or_else(|| DriverError::new("failed to create AX application handle"))?;

    // SAFETY: `app_el` is a live AXUIElementRef; bounded timeout prevents unresponsive apps from stalling us.
    unsafe {
        let _ = AXUIElementSetMessagingTimeout(app_el.as_ptr(), APP_MESSAGING_TIMEOUT_SECS);
    }

    let deadline_secs = if whole { WHOLE_WALK_DEADLINE_SECS } else { DEFAULT_WALK_DEADLINE_SECS };
    let deadline = Instant::now() + Duration::from_secs_f64(deadline_secs);

    // Pick matching AXWindow strictly via `_AXUIElementGetWindow` under the shared deadline.
    // `ObserveSurface::Menubar` belongs to the application (`AXMenuBar`), so when no visible
    // window exists on the current macOS Space (e.g. closed windows or Fullscreen Space) we can
    // still observe the menu bar to open a new window via File -> New Window.
    // App menus belong to the key window even if a newer document covers it in the background.
    // Keep explicit targets pinned and leave ordinary window reads in stacking order.
    let menu_owner = (surface == ObserveSurface::Menubar && !explicit_window).then(|| {
        let focused = copy_ax_ui_element(app_el.as_ptr(), "AXFocusedWindow")?;
        if !apply_deadline_timeout(focused.as_ptr(), deadline) || is_sharing_indicator(focused.as_ptr(), Some(deadline)) {
            return None;
        }
        let id = ax_window_id(focused.as_ptr())?;
        let info = find_nonnegative_layer_window_by_id(pid, id).ok()??;
        is_eligible_implicit_window(&info, focused.as_ptr()).then_some((focused, id, Some(info)))
    }).flatten();
    let window_target = match menu_owner.map(Ok).unwrap_or_else(||
        select_target_window(pid, app_el.as_ptr(), requested_window_id, explicit_window, deadline)
    ) {
        Ok(found) => Some(found),
        Err(_) if surface == ObserveSurface::Menubar && requested_window_id.is_none() => None,
        Err(err) => return Err(err),
    };
    if !is_live() {
        return Err(DriverError::refused(RefusalCode::LeaseRevoked, "lease revoked during window selection"));
    }
    if surface == ObserveSurface::Window {
        enable_web_ax_attrs(app_el.as_ptr(), deadline, is_live, enabled_attrs, &mut on_web_ax);
    }

    let root = if let Some((win_el, resolved_wid, prechecked_info)) = window_target {
        let live_info = prechecked_info.or_else(|| find_nonnegative_layer_window_by_id(pid, resolved_wid).ok().flatten());
        let win_title = live_info
            .as_ref()
            .map(|w| w.title.clone())
            .filter(|t| !t.trim().is_empty())
            .or_else(|| {
                apply_deadline_timeout(win_el.as_ptr(), deadline)
                    .then(|| copy_ax_string(win_el.as_ptr(), "AXTitle"))
                    .flatten()
            })
            .unwrap_or_default();
        let win_bounds = live_info
            .map(|w| w.bounds)
            .or_else(|| {
                apply_deadline_timeout(win_el.as_ptr(), deadline).then(|| read_element_bounds(win_el.as_ptr())).flatten()
            })
            .unwrap_or_default();
        resolve_surface_root(
            &SurfaceContext {
                pid,
                app_el: app_el.as_ptr(),
                win_el: &win_el,
                window_id: resolved_wid,
                explicit_window,
                win_title: &win_title,
                win_bounds,
                deadline,
                check_open_menu,
            },
            surface,
        )?
    } else {
        super::surface::resolve_windowless_menubar(pid, app_el.as_ptr(), deadline)?
    };

    let window_root = surface == ObserveSurface::Window && root.root_kind == RootKind::Window;
    let include_menu_shortcuts =
        matches!(surface, ObserveSurface::Menubar | ObserveSurface::Menu) || root.root_kind == RootKind::Menu;
    let batch_keys = build_batch_attr_array(include_menu_shortcuts, whole || window_root)
        .ok_or_else(|| DriverError::new("failed to allocate AX attribute batch array"))?;

    let table_key = (pid, root.window_id);
    let mut id_table = take_id_table(table_key)?;
    let mut used_ids = HashSet::with_capacity(256);

    let clean_query = query.map(str::trim).filter(|s| !s.is_empty());
    let walk_max_nodes = if clean_query.is_some() { MAX_WALK_NODES * 2 } else { MAX_WALK_NODES };
    let walk_max_chars = if clean_query.is_some() { max_chars.saturating_mul(4) } else { max_chars };
    let chromium = window_root && is_chromium_or_electron_pid(pid);
    let cold_native_window = window_root && !chromium && id_table.next_id == 1;
    let mut walker = AxWalker {
        is_live,
        web_host_deadline: Instant::now() + if cold_native_window { Duration::from_millis(200) } else { Duration::ZERO },
        deadline,
        max_nodes: walk_max_nodes,
        max_chars: walk_max_chars,
        estimated_chars: 0,
        whole,
        query: clean_query,
        id_table: &mut id_table,
        used_ids: &mut used_ids,
        nodes: Vec::with_capacity(256),
        elements: HashMap::with_capacity(256),
        visited: HashMap::with_capacity(256),
        traversal_complete: true,
        incomplete_reason: None,
        exhausted: false,
        saw_web_area: false,
        web_area_populated: false,
        include_menu_shortcuts,
        include_geometry: whole,
        menubar_top_level_only: false,
        window_bounds: root.bounds,
        batch_keys,
    };

    walker.visit(&root.element, None, 0, false);

    // Same-PID popups, tooltips and floating panels stacked over the window are part of what the
    // user sees there; a window read that skips them hides their controls from `find`.
    if window_root {
        for overlay in same_pid_overlays(pid, app_el.as_ptr(), root.window_id, root.bounds, deadline) {
            if walker.exhausted {
                break;
            }
            walker.visit(&overlay, None, 0, false);
        }
    }

    // Append the app's top-level native AXMenuBar (plus any currently open dropdown menu) to
    // standard window reads so all apps — including bare GTK3/Quartz/Canvas windows — expose
    // native menu items inline (~8 nodes, <1 ms when closed).
    if window_root
        && !walker.exhausted
        && walker.nodes.len() + 24 < walker.max_nodes
        && walker.estimated_chars + 512 < walker.max_chars
        && apply_deadline_timeout(app_el.as_ptr(), deadline)
        && let Some(bar) = copy_ax_ui_element(app_el.as_ptr(), "AXMenuBar")
        && ax_element_pid_checked(bar.as_ptr()) == Ok(pid)
    {
        walker.menubar_top_level_only = true;
        walker.visit(&bar, None, 0, false);
        walker.menubar_top_level_only = false;
    }

    // An AXWebArea can be absent until the renderer's asynchronous AX bridge starts.
    // Only expect a web area unconditionally in a known browser or Electron host.
    if window_root && !walker.exhausted && !walker.web_area_populated
        && (walker.saw_web_area || chromium)
    {
        walker.mark_incomplete("web content still loading");
    }

    let AxWalker { mut nodes, mut elements, traversal_complete, incomplete_reason, .. } = walker;
    // Only a complete window can establish that a button identifier is unique.
    let mut keys = HashMap::new();
    for (key, _) in elements.values().filter_map(|e| e.button_key.as_ref()) {
        *keys.entry(key.clone()).or_insert(0usize) += 1;
    }
    for item in elements.values_mut() {
        if !window_root || !traversal_complete || query.is_some()
            || item.button_key.as_ref().is_some_and(|(k, _)| keys[k] != 1)
        {
            item.button_key = None;
        }
    }
    let mut focused = nodes.iter().filter(|node| node.flags.focused);
    let mut focused_id = focused.next().map(|node| node.id);
    if focused.next().is_some() {
        focused_id = apply_deadline_timeout(app_el.as_ptr(), deadline)
            .then(|| copy_ax_ui_element(app_el.as_ptr(), "AXFocusedUIElement")).flatten()
            .and_then(|target| elements.iter().find_map(|(&id, item)| {
                super::verify::same_element(&target, &item.handle).then_some(id)
            }));
        for node in &mut nodes {
            node.flags.focused = Some(node.id) == focused_id;
        }
    }
    if !is_live() {
        return Err(DriverError::refused(
            RefusalCode::LeaseRevoked,
            "lease revoked mid-observe; discarding walk results without mutating ID tables",
        ));
    }

    let retained_ids = retained_ids_for_window(table_key);
    id_table.prune_after_walk(&used_ids, &retained_ids, window_root && traversal_complete);
    put_id_table(table_key, id_table)?;

    Ok(WalkOutcome {
        tree: AxTree {
            root_kind: root.root_kind,
            window_id: root.window_id,
            title: plain_label(&root.title, MAX_LABEL_CHARS),
            bounds: root.bounds,
            nodes,
            focused_id,
            traversal_complete,
            incomplete_reason,
        },
        elements,
    })
}

/// A recreated button must have the same unique application identifier, exact name,
/// window object and position. Never transfer identity solely from a reused row slot.
pub(super) fn refreshed_button(
    pid: u32, wid: u64, old: &RetainedElement, label: &str,
) -> Option<CfRef> {
    let (key, before) = old.button_key.as_ref()?;
    if label.trim().is_empty() || label.ends_with('…') {
        return None;
    }
    let fresh = walk_surface(
        pid, Some(wid), true, ObserveSurface::Window, false, 32_768, None, true,
        &|| super::fence::check_fence().is_ok(), |_| Ok(WindowElementIdTable::default()),
        |_| HashSet::new(), |_, _| Ok(()), &["AXEnhancedUserInterface", "AXManualAccessibility"], |_| {},
    ).ok()?;
    if fresh.tree.window_id != wid {
        return None;
    }
    let node = fresh.tree.nodes.iter().find(|n| n.role == "AXButton" && n.label == label
        && fresh.elements.get(&n.id).and_then(|item| item.button_key.as_ref()).is_some_and(|(k, _)| k == key))?;
    let item = fresh.elements.get(&node.id)?;
    let (_, after) = item.button_key.as_ref()?;
    (same_button_position(*before, *after)
        && super::verify::same_element(old.button_root.as_ref()?, item.button_root.as_ref()?)
        && element_window_id(item.handle.as_ptr()) == Some(wid)
        && ax_element_pid_checked(item.handle.as_ptr()) == Ok(pid))
        .then(|| item.handle.clone())
}

fn same_button_position(a: Rect, b: Rect) -> bool {
    a.width > 0.0 && a.height > 0.0 && b.width > 0.0 && b.height > 0.0
        && (a.width - b.width).abs() <= 2.0 && (a.height - b.height).abs() <= 2.0
        && (a.x - b.x).abs() <= (a.width / 4.0).min(6.0)
        && (a.y - b.y).abs() <= (a.height / 4.0).min(6.0)
}

/// On-screen same-PID windows above `window_id` at a raised level (`layer > 0`) that overlap it,
/// front to back, as AX windows (sharing indicators excluded).
fn same_pid_overlays(pid: u32, app_el: AXUIElementRef, window_id: u64, bounds: Rect, deadline: Instant) -> Vec<CfRef> {
    let Ok(wid) = u32::try_from(window_id) else {
        return Vec::new();
    };
    let wanted: Vec<u64> = super::capture::query_above_window_records(wid)
        .into_iter()
        .filter(|r| r.owner_pid == pid && r.layer > 0 && r.window_id != wid && r.bounds.intersects(&bounds))
        .map(|r| u64::from(r.window_id))
        .collect();
    if wanted.is_empty() || !apply_deadline_timeout(app_el, deadline) {
        return Vec::new();
    }
    let mut found: Vec<(u64, CfRef)> = Vec::new();
    for attr in ["AXWindows", "AXChildren"] {
        for win in copy_ax_element_array_paged(app_el, attr, 64) {
            if !apply_deadline_timeout(win.as_ptr(), deadline) {
                break;
            }
            if let Some(id) = ax_window_id(win.as_ptr())
                && wanted.contains(&id)
                && !found.iter().any(|(f, _)| *f == id)
                && !is_sharing_indicator(win.as_ptr(), Some(deadline))
            {
                found.push((id, win));
            }
        }
    }
    found.sort_by_key(|(id, _)| wanted.iter().position(|w| w == id));
    found.into_iter().map(|(_, w)| w).collect()
}

/// Locate the exact `AXWindow` handle for `(pid, window_id)` via `_AXUIElementGetWindow`.
pub(super) fn find_ax_window(pid: u32, window_id: u64) -> Option<CfRef> {
    let pid_i32 = i32::try_from(pid).ok()?;
    // SAFETY: Creates owned AX application handle.
    let app_el = CfRef::from_owned(unsafe { AXUIElementCreateApplication(pid_i32) })?;
    // SAFETY: Short messaging timeout prevents hung apps from stalling actions.
    unsafe {
        let _ = AXUIElementSetMessagingTimeout(app_el.as_ptr(), APP_MESSAGING_TIMEOUT_SECS);
    }
    let deadline = Instant::now() + Duration::from_millis(500);
    select_target_window(pid, app_el.as_ptr(), Some(window_id), true, deadline).ok().map(|(win, _, _)| win)
}

pub(super) fn app_windows(pid: u32) -> Vec<CfRef> {
    let Ok(pid_i32) = i32::try_from(pid) else { return Vec::new() };
    // SAFETY: Creates an owned AX application handle.
    let Some(app_el) = CfRef::from_owned(unsafe { AXUIElementCreateApplication(pid_i32) }) else { return Vec::new() };
    set_ax_timeout_secs(app_el.as_ptr(), APP_MESSAGING_TIMEOUT_SECS);
    copy_ax_element_array_paged(app_el.as_ptr(), "AXWindows", 16)
}

/// Return the verifiable `CGWindowID`s of any same-PID sheets attached to `(pid, window_id)`. AppKit on macOS 26 lists
/// them only as children of the window; older versions also in `AXSheets`.
#[must_use]
pub(super) fn attached_sheet_window_ids(pid: u32, window_id: u64) -> Vec<u64> {
    let Some(win_el) = find_ax_window(pid, window_id) else {
        return Vec::new();
    };
    set_ax_timeout_secs(win_el.as_ptr(), 0.15);
    let mut sheets = copy_ax_element_array_paged(win_el.as_ptr(), "AXSheets", 4);
    if sheets.is_empty() {
        sheets = copy_ax_element_array_paged(win_el.as_ptr(), "AXChildren", 64);
        sheets.retain(|child| {
            set_ax_timeout_secs(child.as_ptr(), 0.05);
            copy_ax_string(child.as_ptr(), "AXRole").as_deref() == Some("AXSheet")
        });
    }
    sheets
        .into_iter()
        .filter(|s| super::ax_filters::ax_element_pid(s.as_ptr()) == Some(pid))
        // Its own id: the `AXWindow` of a sheet is the window it is attached to.
        .filter_map(|s| ax_window_id(s.as_ptr()))
        .collect()
}

pub(super) fn is_dialog(el: AXUIElementRef) -> bool {
    copy_ax_bool_or_int(el, "AXModal") == Some(true)
        || matches!(copy_ax_string(el, "AXRole").as_deref(), Some("AXSheet" | "AXDialog" | "AXAlert"))
        || matches!(copy_ax_string(el, "AXSubrole").as_deref(),
            Some("AXDialog" | "AXSystemDialog" | "AXSheet" | "AXStandardAlert" | "AXAlert"))
}

fn is_eligible_implicit_window(info: &WindowInfo, ax_el: AXUIElementRef) -> bool {
    info.on_screen && info.selectable && (!is_untitled_helper(info) || is_dialog(ax_el))
}

/// When a newer same-PID window is stacked over the AX-focused window `focused_wid`, resolve and
/// return that window if it passes implicit eligibility (including small untitled modals).
fn prefer_stacked_window(
    pid: u32,
    app_el: AXUIElementRef,
    focused_wid: u64,
    deadline: Instant,
) -> Option<(CfRef, u64, Option<WindowInfo>)> {
    let windows = list_cg_windows(Some(pid)).ok()?;
    // Check the actual top window in AX even when CG cannot distinguish a small modal from a notice.
    let focused = windows.iter().find(|w| w.window_id == focused_wid && w.layer == 0)?;
    let top = windows.iter().find(|w| w.on_screen && w.selectable && w.layer == 0)?;
    let candidate_wid = (top.pid == focused.pid && top.window_id > focused.window_id && top.bounds.intersects(&focused.bounds))
        .then_some(top.window_id)?;
    let info = windows.into_iter().find(|w| w.window_id == candidate_wid)?;
    for attr in ["AXWindows", "AXChildren"] {
        if !apply_deadline_timeout(app_el, deadline) {
            return None;
        }
        for win in copy_ax_element_array_paged(app_el, attr, 64) {
            if apply_deadline_timeout(win.as_ptr(), deadline)
                && ax_window_id(win.as_ptr()) == Some(candidate_wid)
                && is_eligible_implicit_window(&info, win.as_ptr())
            {
                return Some((win, candidate_wid, Some(info)));
            }
        }
    }
    None
}

/// The app's `AXFocusedWindow` id, bounded by a short AX timeout.
pub(super) fn ax_focused_window_id(pid: u32) -> Option<u64> {
    let pid_i32 = i32::try_from(pid).ok()?;
    // SAFETY: Creates an owned AX application handle for a read-only attribute query.
    let app_el = CfRef::from_owned(unsafe { AXUIElementCreateApplication(pid_i32) })?;
    set_ax_timeout_secs(app_el.as_ptr(), 0.5);
    copy_ax_ui_element(app_el.as_ptr(), "AXFocusedWindow").and_then(|win| ax_window_id(win.as_ptr()))
}

fn select_target_window(
    pid: u32,
    app_el: AXUIElementRef,
    requested_wid: Option<u64>,
    explicit_window: bool,
    deadline: Instant,
) -> Result<(CfRef, u64, Option<crate::protocol::WindowInfo>), DriverError> {
    const MAX_DISCOVERY_WINDOWS: usize = 64;
    if !apply_deadline_timeout(app_el, deadline) {
        return Err(DriverError::new("observe deadline exceeded before inspecting windows"));
    }
    if let Some(target_wid) = requested_wid {
        // When the caller did not explicitly pin a windowId, automatically follow the app's
        // current on-screen AXFocusedWindow (e.g. newly opened dialogs/sheets/sub-windows such as
        // GTK3/AppKit dialogs that do not set AXModal or layer > 0) instead of staying stuck on an
        // obscured earlier window. Explicit `{ windowId }` remains strictly pinned.
        if !explicit_window
            && let Some(focused) = copy_ax_ui_element(app_el, "AXFocusedWindow")
            && apply_deadline_timeout(focused.as_ptr(), deadline)
            && !is_sharing_indicator(focused.as_ptr(), Some(deadline))
            && let Some(fwid) = ax_window_id(focused.as_ptr())
        {
            if let Some(stacked) = prefer_stacked_window(pid, app_el, fwid, deadline) {
                return Ok(stacked);
            }
            if fwid != target_wid
                && let Ok(Some(info)) = find_nonnegative_layer_window_by_id(pid, fwid)
                && is_eligible_implicit_window(&info, focused.as_ptr())
            {
                return Ok((focused, fwid, Some(info)));
            }
        }
        // When `!explicit_window`, never stay pinned on a hidden/off-space, non-selectable, or tiny
        // untitled helper window; fall through to `discover_default_window`.
        let implicit_target_info = (!explicit_window)
            .then(|| find_nonnegative_layer_window_by_id(pid, target_wid).ok().flatten())
            .flatten();
        let implicit_target_visible = explicit_window
            || implicit_target_info.as_ref().is_some_and(|info| info.on_screen && info.selectable);
        let accept_target = |el: AXUIElementRef| {
            explicit_window || implicit_target_info.as_ref().is_some_and(|info| is_eligible_implicit_window(info, el))
        };
        for attempt in 0..2 {
            if !implicit_target_visible {
                break;
            }
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(60));
                if !apply_deadline_timeout(app_el, deadline) {
                    break;
                }
            }
            if let Some(focused) = copy_ax_ui_element(app_el, "AXFocusedWindow")
                && apply_deadline_timeout(focused.as_ptr(), deadline)
                && ax_window_id(focused.as_ptr()) == Some(target_wid)
                && accept_target(focused.as_ptr())
            {
                return Ok((focused, target_wid, None));
            }
            if apply_deadline_timeout(app_el, deadline)
                && let Some(main_win) = copy_ax_ui_element(app_el, "AXMainWindow")
                && apply_deadline_timeout(main_win.as_ptr(), deadline)
                && ax_window_id(main_win.as_ptr()) == Some(target_wid)
                && accept_target(main_win.as_ptr())
            {
                return Ok((main_win, target_wid, None));
            }
            if apply_deadline_timeout(app_el, deadline) {
                for attr in ["AXWindows", "AXChildren"] {
                    if !apply_deadline_timeout(app_el, deadline) {
                        break;
                    }
                    let candidate_windows = copy_ax_element_array_paged(app_el, attr, MAX_DISCOVERY_WINDOWS);
                    for win in &candidate_windows {
                        if !apply_deadline_timeout(win.as_ptr(), deadline) {
                            break;
                        }
                        if ax_window_id(win.as_ptr()) == Some(target_wid) && accept_target(win.as_ptr()) {
                            return Ok((win.clone(), target_wid, None));
                        }
                    }
                }
            }
            if !explicit_window || Instant::now() + Duration::from_millis(80) >= deadline {
                break;
            }
        }
        if explicit_window {
            if let Ok(Some(info)) = find_nonnegative_layer_window_by_id(pid, target_wid)
                && !info.on_screen
            {
                let label = if info.title.is_empty() {
                    String::new()
                } else {
                    format!(" ({:?})", info.title)
                };
                return Err(DriverError::refused(
                    RefusalCode::SurfaceIdentityUnproven,
                    format!(
                        "requested window {target_wid}{label} is on another macOS Space or hidden (off-space) \
                         and cannot be observed via AX on the current Space; switch Spaces or open a window via menubar"
                    ),
                ));
            }
            return Err(DriverError::refused(
                RefusalCode::WindowMoved,
                format!("requested window {target_wid} is not present in accessible windows"),
            ));
        }
    }

    type WindowRank = (bool, bool, bool, bool, bool, bool, bool, u64);
    type BestWindow = (WindowRank, CfRef, u64, WindowInfo, bool);
    let discover_default_window = || -> Option<(CfRef, u64, Option<WindowInfo>)> {
        let mut best: Option<BestWindow> = None;
        let mut seen = HashSet::new();
        let mut focused_wid = None;
        let mut main_wid = None;
        let mut consider = |candidate: CfRef, wid: u64, info: WindowInfo, is_focused: bool, is_main: bool| {
            if !seen.insert(wid) || !is_eligible_implicit_window(&info, candidate.as_ptr()) {
                return;
            }
            let rank = default_window_priority(&info, is_focused, is_main);
            if best.as_ref().is_none_or(|(prev, ..)| rank > *prev) {
                best = Some((rank, candidate, wid, info, is_focused));
            }
        };

        for (attr, is_focused, is_main) in [("AXFocusedWindow", true, false), ("AXMainWindow", false, true)] {
            if !apply_deadline_timeout(app_el, deadline) {
                break;
            }
            if let Some(candidate) = copy_ax_ui_element(app_el, attr)
                && apply_deadline_timeout(candidate.as_ptr(), deadline)
                && !is_sharing_indicator(candidate.as_ptr(), Some(deadline))
                && let Some(wid) = ax_window_id(candidate.as_ptr())
                && let Ok(Some(info)) = find_nonnegative_layer_window_by_id(pid, wid)
            {
                if is_focused {
                    focused_wid = Some(wid);
                    // Fast path: normal on-screen titled focused document window needs no AXWindows scan.
                    if info.on_screen && info.selectable && is_untitled_helper(&info) && is_dialog(candidate.as_ptr()) {
                        return Some((candidate, wid, Some(info)));
                    }
                    if is_fast_path_focused_window(&info) {
                        return prefer_stacked_window(pid, app_el, wid, deadline)
                            .or_else(|| Some((candidate, wid, Some(info))));
                    }
                } else {
                    main_wid = Some(wid);
                }
                consider(candidate, wid, info, is_focused, is_main);
            }
        }
        if apply_deadline_timeout(app_el, deadline) {
            for attr in ["AXWindows", "AXChildren"] {
                if !apply_deadline_timeout(app_el, deadline) {
                    break;
                }
                let windows = copy_ax_element_array_paged(app_el, attr, MAX_DISCOVERY_WINDOWS);
                for candidate in windows {
                    if !apply_deadline_timeout(candidate.as_ptr(), deadline) {
                        break;
                    }
                    if is_sharing_indicator(candidate.as_ptr(), Some(deadline)) {
                        continue;
                    }
                    if let Some(wid) = ax_window_id(candidate.as_ptr())
                        && let Ok(Some(info)) = find_nonnegative_layer_window_by_id(pid, wid)
                        && (attr == "AXWindows" || super::capture::is_supported_cg_window(&info))
                    {
                        consider(candidate, wid, info, Some(wid) == focused_wid, Some(wid) == main_wid);
                    }
                }
            }
        }
        let (_, candidate, wid, info, is_focused) = best?;
        if !info.on_screen || !info.selectable {
            return None;
        }
        if is_focused
            && let Some(stacked) = prefer_stacked_window(pid, app_el, wid, deadline)
        {
            return Some(stacked);
        }
        Some((candidate, wid, Some(info)))
    };
    if let Some(found) = discover_default_window() {
        return Ok(found);
    }
    for wait_ms in [80_u64, 120, 150] {
        if Instant::now() + Duration::from_millis(wait_ms + 40) >= deadline {
            break;
        }
        // Retry across brief settles so transient LibreOffice/GTK3/AppKit modal-dialog closes or
        // swaps do not misreport the app as off-space while the replacement window is mapping.
        std::thread::sleep(Duration::from_millis(wait_ms));
        if let Some(found) = discover_default_window() {
            return Ok(found);
        }
    }
    let off_space_count = list_cg_windows(Some(pid))
        .map(|wins| wins.into_iter().filter(|w| w.selectable && !w.on_screen).count())
        .unwrap_or(0);
    if off_space_count > 0 {
        return Err(DriverError::refused(
            RefusalCode::SurfaceIdentityUnproven,
            format!(
                "target application has {off_space_count} window(s) on another macOS Space (off-space) \
                 and 0 accessible windows on the current Space; switch Spaces or open a window via menubar"
            ),
        ));
    }
    Err(DriverError::refused(
        RefusalCode::SurfaceIdentityUnproven,
        "target application exposes no accessible window with verifiable CGWindowID",
    ))
}

/// Fast-path predicate for `select_target_window`: only a titled, substantial, on-screen,
/// selectable, layer-0 focused window may skip the full `AXWindows` priority scan.
#[must_use]
fn is_fast_path_focused_window(info: &WindowInfo) -> bool {
    info.on_screen
        && info.selectable
        && info.layer == 0
        && info.bounds.width >= 200.0
        && info.bounds.height >= 120.0
        && !info.title.trim().is_empty()
}

/// Rank candidate windows for default `window_id == None` selection so an on-screen,
/// selectable, layer-0, substantial focused document window always beats off-space, tiny,
/// or untitled helper windows (e.g. LibreOffice `285x89` off-space helper vs `1180x780` workbook).
#[must_use]
fn default_window_priority(
    info: &WindowInfo,
    is_ax_focused: bool,
    is_ax_main: bool,
) -> (bool, bool, bool, bool, bool, bool, bool, u64) {
    let substantial = info.bounds.width >= 200.0 && info.bounds.height >= 120.0;
    let titled = !info.title.trim().is_empty();
    let area = (info.bounds.width.max(0.0) * info.bounds.height.max(0.0)) as u64;
    (
        info.on_screen,
        info.selectable,
        info.layer == 0,
        substantial,
        is_ax_focused || info.focused,
        is_ax_main,
        titled,
        area,
    )
}

/// Distinguish truly minimized windows (`AXMinimized == true`), genuinely off-space windows on
/// inactive macOS Spaces, and closed/ordered-out windows that macOS 27 keeps tagged with the
/// active Space while removing them from `AXWindows` and `on_screen` (dropping the closed ghosts).
pub(super) fn classify_offscreen_windows(pid: u32, windows: &mut Vec<WindowInfo>) {
    if !windows.iter().any(|w| w.selectable && !w.on_screen) {
        return;
    }
    let Ok(pid_i32) = i32::try_from(pid) else {
        return;
    };
    // SAFETY: Standard read-only AXUIElementCreateApplication with a tight 150 ms timeout.
    let Some(app_el) = CfRef::from_owned(unsafe { AXUIElementCreateApplication(pid_i32) }) else {
        return;
    };
    set_ax_timeout_secs(app_el.as_ptr(), 0.15);
    let ax_windows = copy_ax_element_array_paged(app_el.as_ptr(), "AXWindows", 32);
    let mut ax_minimized_by_id: HashMap<u64, bool> = HashMap::with_capacity(ax_windows.len());
    for win in &ax_windows {
        set_ax_timeout_secs(win.as_ptr(), 0.05);
        if let Some(wid) = ax_window_id(win.as_ptr()) {
            let is_min = copy_ax_bool_or_int(win.as_ptr(), "AXMinimized").unwrap_or(false);
            ax_minimized_by_id.insert(wid, is_min);
        }
    }
    apply_offscreen_classification(windows, &ax_minimized_by_id);
    if windows.iter().any(|w| w.off_space)
        && let Some(active) = super::cf_helpers::active_space_ids()
    {
        windows.retain(|w| !w.off_space || super::cf_helpers::window_is_on_inactive_space(w.window_id, &active) != Some(false));
    }
}

fn apply_offscreen_classification(windows: &mut [WindowInfo], ax_minimized_by_id: &HashMap<u64, bool>) {
    for win in windows.iter_mut() {
        if win.on_screen || !win.selectable {
            continue;
        }
        match ax_minimized_by_id.get(&win.window_id).copied() {
            Some(true) => {
                win.minimized = true;
                win.off_space = false;
            }
            Some(false) => {
                win.minimized = false;
                win.off_space = false;
            }
            None if super::capture::is_standard_or_panel_layer(win.layer) => {
                win.minimized = false;
                win.off_space = true;
            }
            None => {}
        }
    }
}

#[derive(Clone, Copy)]
enum WalkScope<'a> {
    Native,
    Document,
    Viewport(&'a HashMap<usize, Vec<&'a CfRef>>),
}

fn element_hash(el: &CfRef) -> usize {
    // SAFETY: el is a live AXUIElementRef.
    unsafe { CFHash(el.as_ptr()) }
}

struct AxWalker<'a> {
    is_live: &'a dyn Fn() -> bool,
    web_host_deadline: Instant,
    deadline: Instant,
    max_nodes: usize,
    max_chars: usize,
    estimated_chars: usize,
    whole: bool,
    query: Option<&'a str>,
    id_table: &'a mut WindowElementIdTable,
    used_ids: &'a mut HashSet<u32>,
    nodes: Vec<AxNode>,
    elements: HashMap<u32, RetainedElement>,
    visited: HashMap<usize, Vec<CfRef>>,
    traversal_complete: bool,
    incomplete_reason: Option<String>,
    exhausted: bool,
    saw_web_area: bool,
    web_area_populated: bool,
    include_menu_shortcuts: bool,
    include_geometry: bool,
    menubar_top_level_only: bool,
    window_bounds: Rect,
    batch_keys: CfRef,
}

impl AxWalker<'_> {
    fn mark_visited(&mut self, el: &CfRef, scope: WalkScope<'_>) -> bool {
        let hash = element_hash(el);
        if let WalkScope::Viewport(visible) = scope
            && !visible.get(&hash).is_some_and(|hits| hits.iter().any(|hit| super::verify::same_element(hit, el)))
        {
            return false;
        }
        let bucket = self.visited.entry(hash).or_default();
        for existing in bucket.iter() {
            // SAFETY: Both `existing` and `el` are live CF objects.
            if unsafe { CFEqual(existing.as_ptr(), el.as_ptr()) != 0 } {
                return false;
            }
        }
        bucket.push(el.clone());
        true
    }

    // WKWebView initially exposes an empty group while the web process connects. Re-read
    // only that group's children. Share one short grace period across the entire window.
    fn children(&self, el: &CfRef, batch: &CfRef, role: &str, scope: WalkScope<'_>) -> (Vec<CfRef>, bool) {
        // AXVisibleChildren can return only the first page of a scrolled list. We already
        // have a viewport filter, so walk the real children in their original order.
        if matches!(scope, WalkScope::Viewport(_)) {
            return batch_children(batch);
        }
        let children = extract_batch_children(el.as_ptr(), batch, role);
        if !matches!(scope, WalkScope::Native) || role != "AXGroup" || self.saw_web_area
            || batch_bool(batch, 4) != Some(true) || batch_ref(batch, 1).is_some() || batch_ref(batch, 7).is_some()
        {
            return children;
        }
        let until = self.web_host_deadline.min(self.deadline);
        while Instant::now() < until && (self.is_live)() {
            std::thread::sleep(Duration::from_millis(25).min(until.saturating_duration_since(Instant::now())));
            if !(self.is_live)() || !apply_deadline_timeout(el.as_ptr(), self.deadline) {
                break;
            }
            if let Some(fresh) = copy_multiple_attributes(el.as_ptr(), self.batch_keys.as_ptr()) {
                let next = extract_batch_children(el.as_ptr(), &fresh, role);
                if !next.0.is_empty() {
                    return next;
                }
            }
        }
        children
    }

    fn visit(&mut self, el: &CfRef, parent_id: Option<u32>, depth: usize, parent_is_menubar: bool) -> Option<u32> {
        let mut out = Vec::with_capacity(1);
        self.visit_into(el, el, parent_id, depth, 0, parent_is_menubar, WalkScope::Native, &mut out);
        out.into_iter().next()
    }

    #[allow(clippy::too_many_arguments, reason = "internal recursive AX walker state")]
    fn visit_into(
        &mut self,
        root: &CfRef,
        el: &CfRef,
        parent_id: Option<u32>,
        depth: usize,
        raw_depth: usize,
        parent_is_menubar: bool,
        scope: WalkScope<'_>,
        out_ids: &mut Vec<u32>,
    ) {
        let in_web_area = !matches!(scope, WalkScope::Native);
        if !self.mark_visited(el, scope) {
            return;
        }
        if !(self.is_live)() {
            self.exhausted = true;
            self.mark_incomplete("lease revoked during walk");
            return;
        }
        if self.nodes.len() >= self.max_nodes {
            self.exhausted = true;
            self.mark_incomplete("node budget (1500) reached");
            return;
        }
        if self.estimated_chars >= self.max_chars {
            self.exhausted = true;
            self.mark_incomplete("character budget reached");
            return;
        }
        if Instant::now() >= self.deadline {
            self.exhausted = true;
            self.mark_incomplete("walk wall-clock deadline reached");
            return;
        }
        if depth > MAX_WALK_DEPTH || raw_depth > MAX_WALK_DEPTH * 2 {
            self.mark_incomplete("maximum depth reached");
            return;
        }

        if !apply_deadline_timeout(el.as_ptr(), self.deadline) {
            self.exhausted = true;
            self.mark_incomplete("walk wall-clock deadline reached");
            return;
        }

        let Some(batch) = copy_multiple_attributes(el.as_ptr(), self.batch_keys.as_ptr()) else {
            self.mark_incomplete("accessibility attributes unavailable");
            return;
        };
        let (raw_role, subrole, role_unclassified, secure) = classify_batch_role_security(&batch);
        let title_res = batch_optional_label_checked(&batch, 2);
        let desc_res = batch_optional_label_checked(&batch, 3);
        let help_res = batch_optional_label_checked(&batch, 8);
        let title = title_res.as_ref().ok().and_then(|v| v.clone());
        let desc = desc_res.as_ref().ok().and_then(|v| v.clone());
        let help = help_res.as_ref().ok().and_then(|v| v.clone());
        if (parent_is_menubar && role_unclassified)
            || ((parent_is_menubar || raw_role == "AXMenuBarItem")
                && (title_res.is_err()
                    || desc_res.is_err()
                    || is_blocked_menubar_labels(title.as_deref(), desc.as_deref())))
        {
            return;
        }
        let enabled = batch_bool(&batch, 4).unwrap_or(true);
        let focused = batch_bool(&batch, 5).unwrap_or(false);
        let selected = batch_bool(&batch, 6).unwrap_or(false);
        let geom_base: isize = if self.include_menu_shortcuts { 13 } else { 9 };
        let (pos, size) = if self.include_geometry || raw_role == "AXButton" {
            (
                batch_ref(&batch, geom_base).and_then(ax_value_point),
                batch_ref(&batch, geom_base + 1).and_then(ax_value_size),
            )
        } else {
            (None, None)
        };

        let role = match subrole.as_deref() {
            Some("AXSecureTextField") => "AXSecureTextField".to_string(),
            _ => raw_role,
        };
        let label_sensitive_target = is_text_input_role(&role) || is_value_bearing_role(&role);
        let (placeholder_res, num_chars) = if label_sensitive_target && !secure {
            if let Some(meta_batch) =
                text_meta_attr_array().and_then(|keys| copy_multiple_attributes(el.as_ptr(), keys.as_ptr()))
            {
                (batch_optional_label_checked(&meta_batch, 0), batch_i64(&meta_batch, 1))
            } else {
                (Err(-1), None)
            }
        } else {
            (Ok(None), None)
        };
        let placeholder = placeholder_res.as_ref().ok().and_then(|v| v.clone());
        // Only expose `expanded` on genuinely expandable/disclosure controls so Electron/Chromium
        // `AXGroup`/`AXWebArea`/`AXStaticText` nodes stop spamming `(collapsed)` and bogus expand verbs.
        let expanded =
            if is_expandable_role(&role, subrole.as_deref()) { copy_ax_bool_or_int(el.as_ptr(), "AXExpanded") } else { None };
        let mut label = choose_label(
            title.as_deref(), desc.as_deref(), help.as_deref(), placeholder.as_deref(),
            subrole.as_deref().filter(|_| role == "AXButton"),
        );
        // Native macOS dialogs (e.g. Save/Open panels) often link an unlabeled input control to
        // its static text label via `AXTitleUIElement`.
        if label.is_empty()
            && !secure
            && (is_text_input_role(&role)
                || matches!(role.as_str(), "AXPopUpButton" | "AXComboBox" | "AXCheckBox" | "AXRadioButton"))
            && let Some(title_el) = copy_ax_ui_element(el.as_ptr(), "AXTitleUIElement")
            && let Some(linked) = copy_ax_string(title_el.as_ptr(), "AXValue")
                .or_else(|| copy_ax_string(title_el.as_ptr(), "AXTitle"))
        {
            let cleaned = plain_label(&linked, MAX_LABEL_CHARS);
            if !cleaned.is_empty() {
                label = cleaned;
            }
        }
        let sensitive = label_sensitive_target
            && (title_res.is_err()
                || desc_res.is_err()
                || help_res.is_err()
                || placeholder_res.is_err()
                || is_sensitive_field_label(&label)
                || [title.as_deref(), desc.as_deref(), help.as_deref(), placeholder.as_deref()]
                    .into_iter()
                    .flatten()
                    .any(is_sensitive_field_label));
        let mut busy = if matches!(role.as_str(), "AXWebArea" | "AXBusyIndicator") {
            if let Some(status_batch) =
                busy_status_attr_array().and_then(|keys| copy_multiple_attributes(el.as_ptr(), keys.as_ptr()))
            {
                let element_busy = batch_bool(&status_batch, 0).unwrap_or(false);
                let loaded = batch_bool(&status_batch, 1);
                element_busy || (role == "AXWebArea" && loaded == Some(false))
            } else {
                false
            }
        } else {
            false
        };
        if role == "AXBusyIndicator" {
            // A spinner proven hidden never marks the tree busy, even if it reports `AXElementBusy`.
            busy = !is_hidden_spinner(el.as_ptr(), self.window_bounds, self.deadline);
        }

        // Read value lazily AFTER proving non-secure and non-sensitive so secrets/giant buffers are never pulled.
        let (value, value_total_chars, checked) = if secure || sensitive {
            (None, None, None)
        } else if role == "AXCheckBox" || role == "AXRadioButton" {
            let ck = match copy_ax_checked_state(el.as_ptr()) {
                Some(CheckedState::Checked) => Some(true),
                Some(CheckedState::Unchecked) => Some(false),
                Some(CheckedState::Mixed) | None => None,
            };
            (None, None, ck)
        } else if let Some(total) = num_chars
            && total > LONG_TEXT_THRESHOLD
        {
            let slice = read_visible_text_range(el.as_ptr()).or_else(|| {
                (total <= 16_384 && is_value_bearing_role(&role)).then(|| copy_ax_string(el.as_ptr(), "AXValue")).flatten()
            });
            (slice, usize::try_from(total).ok(), None)
        } else if is_value_bearing_role(&role) {
            let val = if matches!(role.as_str(), "AXIncrementor" | "AXSlider") {
                copy_ax_value_text(el.as_ptr())
            } else {
                copy_ax_string(el.as_ptr(), "AXValue")
            };
            let total = val.as_ref().map(|s| s.chars().count());
            (val, total, None)
        } else {
            (None, None, None)
        };

        let bounds = match (pos, size) {
            (Some(p), Some(s)) if s.width >= 0.0 && s.height >= 0.0 => {
                Some(Rect { x: p.x, y: p.y, width: s.width, height: s.height })
            }
            _ => None,
        };

        let settable =
            !secure && !sensitive && is_potentially_settable_role(&role) && is_attr_settable(el.as_ptr(), "AXValue");
        let scrollable = role == "AXScrollArea";
        let shortcut = if is_menu_role(&role) {
            let (cmd_char_res, cmd_mods_res, cmd_vk_res, cmd_glyph_res) = if self.include_menu_shortcuts {
                (
                    batch_string_checked(&batch, 9),
                    batch_i64_checked(&batch, 10),
                    batch_i64_checked(&batch, 11),
                    batch_i64_checked(&batch, 12),
                )
            } else if let Some(menu_batch) = menu_shortcut_attr_array()
                .and_then(|keys| copy_multiple_attributes(el.as_ptr(), keys.as_ptr()))
            {
                (
                    batch_string_checked(&menu_batch, 0),
                    batch_i64_checked(&menu_batch, 1),
                    batch_i64_checked(&menu_batch, 2),
                    batch_i64_checked(&menu_batch, 3),
                )
            } else {
                (Err(-1), Err(-1), Err(-1), Err(-1))
            };
            if cmd_char_res.is_err() || cmd_mods_res.is_err() || cmd_vk_res.is_err() || cmd_glyph_res.is_err() {
                Some("\u{E000}".to_string())
            } else {
                select_menu_shortcut(
                    &role,
                    cmd_char_res.ok().flatten().as_deref(),
                    cmd_mods_res.ok().flatten(),
                    cmd_vk_res.ok().flatten(),
                    cmd_glyph_res.ok().flatten(),
                )
            }
        } else {
            None
        };
        let secondary_actions = if should_read_secondary_actions(&role, subrole.as_deref(), in_web_area) {
            read_secondary_actions(el.as_ptr(), &role)
        } else {
            Vec::new()
        };

        // Collapse unlabeled, non-interactive structural wrappers (both inside web areas and native
        // AppKit/Electron chrome) and duplicate leaf static text so real controls and content fit
        // cleanly inside the character budget with readable nesting depth.
        let value_blank = value.as_deref().is_none_or(|v| v.trim().is_empty());
        let plain_flags = !secure
            && !sensitive
            && !focused
            && !selected
            && !settable
            && !scrollable
            && !busy
            && checked.is_none()
            && expanded.is_none()
            && shortcut.is_none()
            && secondary_actions.is_empty();
        let dup_parent_static_text = in_web_area
            && role == "AXStaticText"
            && plain_flags
            && parent_id.is_some_and(|pid| {
                let text = if !label.is_empty() { label.trim() } else { value.as_deref().unwrap_or("").trim() };
                !text.is_empty()
                    && self.nodes.iter().rev().find(|n| n.id == pid).is_some_and(|p| {
                        p.label.trim() == text
                            || p.value.as_deref().is_some_and(|pv| pv.trim() == text)
                    })
            });
        let skippable_web_wrapper = plain_flags
            && if in_web_area {
                ((is_web_structural_role(&role) || role == "AXStaticText" || role == "AXListMarker")
                    && label.is_empty()
                    && value_blank)
                    || dup_parent_static_text
            } else {
                depth > 0
                    && matches!(role.as_str(), "AXGroup" | "AXGenericElement" | "AXSplitGroup")
                    && label.is_empty()
                    && value_blank
            };
        if skippable_web_wrapper {
            if !dup_parent_static_text {
                let (child_elements, children_complete) = self.children(el, &batch, &role, scope);
                if !children_complete {
                    self.mark_incomplete("accessibility child coverage incomplete");
                }
                for child in child_elements {
                    self.visit_into(root, &child, parent_id, depth, raw_depth + 1, false, scope, out_ids);
                    if self.exhausted {
                        break;
                    }
                }
            }
            return;
        }

        let id = self.id_table.id_for(el, self.used_ids);
        let estimated = depth * 2 + role.len() + label.len() + value.as_ref().map_or(0, String::len) + 28;
        self.estimated_chars = self.estimated_chars.saturating_add(estimated);

        let stamp = value.as_deref().filter(|_| (role == "AXPopUpButton" || (settable && is_text_input_role(&role)))
            && num_chars.is_none_or(|total| total <= LONG_TEXT_THRESHOLD)).map(text_stamp);
        let table_stamp = match role.as_str() {
            "AXTable" | "AXGrid" => title.as_deref().filter(|name| !name.is_empty()).map(text_stamp),
            "AXTextField" => parent_id.and_then(|parent| self.elements.get(&parent)?.table_stamp),
            _ => None,
        };
        let button_key = if role == "AXButton" && !secure && !sensitive && enabled {
            batch_string_checked(&batch, geom_base + 2).ok().flatten()
                .filter(|key| !key.trim().is_empty()).zip(bounds)
        } else {
            None
        };
        let node_idx = self.nodes.len();
        self.nodes.push(AxNode {
            id,
            parent_id,
            depth,
            role: role.clone(),
            label,
            value,
            value_total_chars,
            bounds: bounds.filter(|_| self.include_geometry),
            flags: AxFlags {
                enabled,
                focused,
                selected,
                settable,
                checked,
                secure,
                sensitive,
                scrollable,
                expanded,
                busy,
            },
            shortcut,
            secondary_actions,
            children: Vec::new(),
        });
        let button_root = (role == "AXButton").then(|| root.clone());
        self.elements.insert(id, RetainedElement { handle: el.clone(), button_root, button_key, editor: None, text_stamp: stamp, table_stamp });

        let mut viewport_only = false;
        let (mut child_elements, children_complete) = if role == "AXWebArea" {
            const QUERY_PREDICATE_LIMIT: i32 = 250;
            self.saw_web_area = true;
            let limit = if self.nodes.len() < self.max_nodes { MAX_WEB_PREDICATE_RESULTS } else { 0 };
            let run_web_query = |target: AXUIElementRef, q: &str| -> (Vec<CfRef>, usize) {
                let hits = web_area_search_predicate(target, QUERY_PREDICATE_LIMIT, false, Some(q));
                let raw_hits = hits.len();
                // Pull each hit's immediate parent container (e.g. its AXRow/AXGroup) first so
                // sibling action buttons (Edit/Delete/Approve) alongside matched text stay visible.
                let mut expanded = Vec::with_capacity(raw_hits * 2);
                for hit in hits {
                    if let Some(parent) = copy_ax_ui_element(hit.as_ptr(), "AXParent")
                        && copy_ax_string(parent.as_ptr(), "AXRole").as_deref() != Some("AXWebArea")
                    {
                        expanded.push(parent);
                    }
                    expanded.push(hit);
                }
                (expanded, raw_hits)
            };
            let (mut via_predicate, query_hits_raw) = self.query
                .filter(|_| limit > 0)
                .map(|q| run_web_query(el.as_ptr(), q))
                .unwrap_or_default();
            // AXSearchText does not match roles or flags. Keep the visible tree available
            // for the driver's own query projection when the provider has no text hits.
            if via_predicate.is_empty() && limit > 0 {
                if self.whole {
                    via_predicate = web_area_search_predicate(el.as_ptr(), limit, false, None);
                } else {
                    (via_predicate, viewport_only) = select_web_area_nodes(el.as_ptr(), limit);
                }
            }
            let page_web_children = |target: AXUIElementRef, max_budget: usize, dl: Instant| -> (Vec<CfRef>, bool) {
                const PAGE_SIZE: usize = 64;
                if max_budget == 0 {
                    return (Vec::new(), false);
                }
                let cap = max_budget.min(512);
                let mut out = Vec::new();
                let mut offset = 0_usize;
                let mut complete = true;
                while out.len() < cap && Instant::now() < dl {
                    let want = PAGE_SIZE.min(cap - out.len());
                    let Some((elems, raw_count)) = copy_ax_element_array_paged_from(target, "AXChildren", offset, want) else {
                        return (out, false);
                    };
                    if elems.len() != raw_count {
                        complete = false;
                    }
                    out.extend(elems);
                    offset += raw_count;
                    if raw_count < want {
                        return (out, complete);
                    }
                }
                if out.len() >= cap {
                    let more = copy_ax_element_array_paged_from(target, "AXChildren", offset, 1)
                        .is_some_and(|(_, raw_count)| raw_count > 0);
                    return (out, complete && !more);
                }
                (out, false)
            };
            let remaining_budget = self.max_nodes.saturating_sub(self.nodes.len());
            let fallback_children = if via_predicate.is_empty() {
                if self.query.is_some() {
                    page_web_children(el.as_ptr(), remaining_budget, self.deadline)
                } else {
                    self.children(el, &batch, &role, scope)
                }
            } else {
                (Vec::new(), true)
            };
            // Chromium can return the web area itself as the only search result.
            if via_predicate.iter().any(|hit| !super::verify::same_element(hit, el)) || !fallback_children.0.is_empty() {
                self.web_area_populated = true;
            }
            if via_predicate.is_empty() {
                fallback_children
            } else {
                let below_limit = if query_hits_raw > 0 {
                    query_hits_raw < QUERY_PREDICATE_LIMIT as usize
                } else {
                    via_predicate.len() < limit as usize
                };
                (via_predicate, below_limit)
            }
        } else if self.menubar_top_level_only
            && ((role == "AXMenuBarItem" && !selected) || (role == "AXMenuItem" && depth >= 3))
        {
            (Vec::new(), true)
        } else {
            self.children(el, &batch, &role, scope)
        };
        if !children_complete {
            self.mark_incomplete("accessibility child coverage incomplete");
        }
        if role == "AXMenuBar" && !child_elements.is_empty() {
            // Child 0 of every macOS AXMenuBar is the Apple system menu; always skip it.
            child_elements.remove(0);
        }

        let child_is_menubar = role == "AXMenuBar";
        // A visible group can contain thousands of offscreen children. Preserve nesting
        // while restricting recursive expansion to the same visible predicate results.
        let mut visible = HashMap::<usize, Vec<&CfRef>>::new();
        let child_scope = if viewport_only {
            for hit in &child_elements {
                visible.entry(element_hash(hit)).or_default().push(hit);
            }
            WalkScope::Viewport(&visible)
        } else if role == "AXWebArea" {
            WalkScope::Document
        } else {
            scope
        };
        let combo = role == "AXComboBox" && stamp.is_some() && children_complete && child_elements.len() == 1;
        let mut child_ids = Vec::with_capacity(child_elements.len());
        for child in &child_elements {
            self.visit_into(root, child, Some(id), depth + 1, raw_depth + 1, child_is_menubar, child_scope, &mut child_ids);
            if self.exhausted {
                break;
            }
        }
        if combo && let [child] = child_ids.as_slice()
            && self.nodes.get(node_idx + 1).is_some_and(|node| node.id == *child && node.role == "AXTextArea" && node.flags.enabled)
            && let Some(editor) = self.elements.get(child).filter(|item| item.text_stamp == stamp).map(|item| item.handle.clone())
            && let Some(parent) = self.elements.get_mut(&id)
        {
            parent.editor = Some(editor);
        }
        if let Some(node) = self.nodes.get_mut(node_idx) {
            node.children = child_ids;
        }
        out_ids.push(id);
    }

    fn mark_incomplete(&mut self, reason: &str) {
        if self.traversal_complete {
            self.traversal_complete = false;
            self.incomplete_reason = Some(reason.to_string());
        }
    }
}

fn classify_batch_role_security(batch: &CfRef) -> (String, Option<String>, bool, bool) {
    let raw_role_res = batch_string_checked(batch, 0);
    let raw_role_nonblank =
        raw_role_res.as_ref().ok().and_then(|v| v.as_deref()).map(str::trim).filter(|s| !s.is_empty());
    let role_unclassified = raw_role_res.is_err() || raw_role_nonblank.is_none();
    let subrole_res = batch_subrole_checked(batch, 1, raw_role_nonblank);
    let raw_role = raw_role_nonblank.unwrap_or("AXUnknown").to_string();
    let subrole = subrole_res.as_ref().ok().and_then(|v| v.clone());
    let effective_role = match subrole.as_deref() {
        Some("AXSecureTextField") => "AXSecureTextField",
        _ => raw_role.as_str(),
    };
    let secure = role_unclassified
        || subrole_res.is_err()
        || is_password_node(effective_role, false)
        || subrole.as_deref().is_some_and(|s| is_password_node(s, false));
    (raw_role, subrole, role_unclassified, secure)
}

fn is_web_structural_role(role: &str) -> bool {
    matches!(
        role,
        "AXGroup"
            | "AXGenericElement"
            | "AXList"
            | "AXRow"
            | "AXCell"
            | "AXColumn"
            | "AXTable"
            | "AXSplitGroup"
            | "AXLayoutArea"
    )
}

fn is_expandable_role(role: &str, subrole: Option<&str>) -> bool {
    matches!(
        role,
        "AXDisclosureTriangle" | "AXOutlineRow" | "AXComboBox" | "AXPopUpButton" | "AXMenuButton" | "AXTreeItem"
    ) || subrole == Some("AXDisclosureTriangle")
}

fn is_value_bearing_role(role: &str) -> bool {
    matches!(
        role,
        "AXTextField"
            | "AXTextArea"
            | "AXSearchField"
            | "AXComboBox"
            | "AXPopUpButton"
            | "AXStaticText"
            | "AXSlider"
            | "AXScrollBar"
            | "AXProgressIndicator"
            | "AXValueIndicator"
            | "AXIncrementor"
            | "AXDateField"
    )
}

fn is_potentially_settable_role(role: &str) -> bool {
    is_value_bearing_role(role)
        && !matches!(role, "AXStaticText" | "AXProgressIndicator" | "AXValueIndicator")
}

/// CGWindowID of the window that contains `el` (`AXWindow`, or `el` itself when it is a window).
#[must_use]
pub(super) fn element_window_id(el: AXUIElementRef) -> Option<u64> {
    copy_ax_ui_element(el, "AXWindow").and_then(|win| ax_window_id(win.as_ptr())).or_else(|| ax_window_id(el))
}

/// Maximum full-document node count for which a normal (`whole=false`) web read returns the
/// complete `AXWebArea` instead of clipping to `AXVisibleOnly` — keeps compact Electron/web apps
/// (mail, chat, forms, settings) completely readable including buttons just below the fold while
/// preserving viewport-first scrolling on huge multi-hundred-row tables.
const COMPACT_WEB_AREA_NODE_LIMIT: usize = 400;

fn select_web_area_nodes(web_area: AXUIElementRef, limit: i32) -> (Vec<CfRef>, bool) {
    let probe_limit = (COMPACT_WEB_AREA_NODE_LIMIT as i32 + 1).min(limit);
    let all = web_area_search_predicate(web_area, probe_limit, false, None);
    if !all.is_empty() && all.len() <= COMPACT_WEB_AREA_NODE_LIMIT {
        return (all, false);
    }
    let vis = web_area_search_predicate(web_area, limit, true, None);
    if vis.is_empty() {
        (web_area_search_predicate(web_area, limit, false, None), false)
    } else {
        (vis, true)
    }
}

/// Enumerate web-area descendants quickly via `AXUIElementsForSearchPredicate`, optionally
/// scoping to the visible viewport (`AXVisibleOnly`) or searching the entire document (`AXSearchText`).
pub(super) fn web_area_search_predicate(
    web_area: AXUIElementRef,
    limit: i32,
    visible_only: bool,
    search_text: Option<&str>,
) -> Vec<CfRef> {
    if limit <= 0 {
        return Vec::new();
    }
    let (Some(k_search), Some(v_any), Some(k_dir), Some(v_next), Some(k_limit), Some(v_limit), Some(k_imm), Some(attr)) = (
        cf_string("AXSearchKey"),
        cf_string("AXAnyTypeSearchKey"),
        cf_string("AXDirection"),
        cf_string("AXDirectionNext"),
        cf_string("AXResultsLimit"),
        cf_number_from_i32(limit),
        cf_string("AXImmediateDescendantsOnly"),
        cf_string("AXUIElementsForSearchPredicate"),
    ) else {
        return Vec::new();
    };
    let k_vis = visible_only.then(|| cf_string("AXVisibleOnly")).flatten();
    let k_text = search_text.and_then(|_| cf_string("AXSearchText"));
    let v_text = search_text.and_then(cf_string);

    // SAFETY: All keys and values (including static CoreFoundation boolean constants) are valid live CF objects.
    let dict = CfRef::from_owned(unsafe {
        let mut keys: Vec<CFTypeRef> = vec![k_search.as_ptr(), k_dir.as_ptr(), k_limit.as_ptr(), k_imm.as_ptr()];
        let mut vals: Vec<CFTypeRef> = vec![v_any.as_ptr(), v_next.as_ptr(), v_limit.as_ptr(), kCFBooleanFalse];
        if let Some(kv) = &k_vis {
            keys.push(kv.as_ptr());
            vals.push(kCFBooleanTrue);
        }
        if let (Some(kt), Some(vt)) = (&k_text, &v_text) {
            keys.push(kt.as_ptr());
            vals.push(vt.as_ptr());
        }
        CFDictionaryCreate(
            ptr::null(),
            keys.as_ptr(),
            vals.as_ptr(),
            keys.len() as isize,
            &raw const kCFTypeDictionaryKeyCallBacks,
            &raw const kCFTypeDictionaryValueCallBacks,
        )
    });
    let Some(dict) = dict else {
        return Vec::new();
    };

    let mut out: CFTypeRef = ptr::null();
    // SAFETY: `web_area`, `attr`, and `dict` are valid live CF objects.
    let rc = unsafe { AXUIElementCopyParameterizedAttributeValue(web_area, attr.as_ptr(), dict.as_ptr(), &mut out) };
    if rc != K_AX_ERROR_SUCCESS {
        return Vec::new();
    }
    let Some(arr) = CfRef::from_owned(out) else {
        return Vec::new();
    };
    cf_array_to_ax_elements(arr.as_ptr())
}

/// Read only the visible slice of a huge text element via `AXVisibleCharacterRange` + `AXStringForRange`.
fn read_visible_text_range(el: AXUIElementRef) -> Option<String> {
    let range_attr = cf_string("AXVisibleCharacterRange")?;
    let mut range_val: CFTypeRef = ptr::null();
    // SAFETY: `el` and `range_attr` are valid live CF objects.
    let rc = unsafe { AXUIElementCopyAttributeValue(el, range_attr.as_ptr(), &mut range_val) };
    if rc != K_AX_ERROR_SUCCESS {
        return None;
    }
    let range_ref = CfRef::from_owned(range_val)?;
    let mut visible = ax_value_range(range_ref.as_ptr())?;
    visible.length = visible.length.clamp(0, 2_048);
    if visible.length == 0 {
        return Some(String::new());
    }
    let clamped_param = ax_create_range(CFRange { location: visible.location.max(0), length: visible.length })?;
    let str_attr = cf_string("AXStringForRange")?;
    let mut str_out: CFTypeRef = ptr::null();
    // SAFETY: `el`, `str_attr`, and `clamped_param` are valid live CF objects.
    let rc2 = unsafe {
        AXUIElementCopyParameterizedAttributeValue(el, str_attr.as_ptr(), clamped_param.as_ptr(), &mut str_out)
    };
    if rc2 != K_AX_ERROR_SUCCESS {
        return None;
    }
    let str_ref = CfRef::from_owned(str_out)?;
    cf_string_to_rust(str_ref.as_ptr())
}

const MAX_FALLBACK_FULL_VALUE_CHARS: usize = 262_144;
const MAX_CONTAINER_TEXT_NODES: usize = 256;

fn collect_container_text(root: AXUIElementRef, max_chars: usize) -> String {
    let mut out = String::new();
    let mut visited: HashSet<usize> = HashSet::new();
    let mut stack: Vec<CfRef> = copy_ax_element_array_paged(root, "AXChildren", 64);
    stack.reverse();
    let mut scanned = 0usize;
    while let Some(node) = stack.pop() {
        if scanned >= MAX_CONTAINER_TEXT_NODES || out.chars().count() >= max_chars {
            break;
        }
        // SAFETY: `node` is a live `AXUIElementRef`.
        let h = unsafe { CFHash(node.as_ptr()) };
        if !visited.insert(h) {
            continue;
        }
        scanned += 1;
        set_ax_timeout_secs(node.as_ptr(), PER_CALL_MAX_TIMEOUT_SECS);
        if check_live_element(node.as_ptr(), DeliveryMode::Background).is_err() {
            continue;
        }
        let role = copy_ax_string(node.as_ptr(), "AXRole").unwrap_or_default();
        if matches!(role.as_str(), "AXStaticText" | "AXTextArea" | "AXTextField" | "AXSearchField" | "AXHeading") {
            let piece = copy_ax_string(node.as_ptr(), "AXValue")
                .filter(|s| !s.is_empty())
                .or_else(|| copy_ax_string(node.as_ptr(), "AXDescription").filter(|s| !s.is_empty()))
                .or_else(|| copy_ax_string(node.as_ptr(), "AXTitle").filter(|s| !s.is_empty()));
            if let Some(txt) = piece {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str(&txt);
                continue;
            }
        }
        let mut kids = copy_ax_element_array_paged(node.as_ptr(), "AXChildren", 64);
        kids.reverse();
        stack.extend(kids);
    }
    out
}

fn read_text_range(el: AXUIElementRef, location: usize, length: usize) -> Option<String> {
    if length == 0 {
        return Some(String::new());
    }
    let loc = isize::try_from(location).ok()?;
    let len = isize::try_from(length).ok()?;
    let range_param = ax_create_range(CFRange { location: loc, length: len })?;
    let str_attr = cf_string("AXStringForRange")?;
    let mut str_out: CFTypeRef = ptr::null();
    // SAFETY: `el`, `str_attr`, and `range_param` are valid live CF objects.
    let rc = unsafe {
        AXUIElementCopyParameterizedAttributeValue(el, str_attr.as_ptr(), range_param.as_ptr(), &mut str_out)
    };
    if rc != K_AX_ERROR_SUCCESS {
        return None;
    }
    let str_ref = CfRef::from_owned(str_out)?;
    cf_string_to_rust(str_ref.as_ptr())
}

/// Read lossless multiline text from a retained `AXUIElementRef`, preserving newlines up to
/// `max_chars` (capped at `MAX_READ_TEXT_CHARS`) behind live session, PID, window, and password/sensitive checks.
pub(super) fn read_element_text(
    el: AXUIElementRef,
    pid: u32,
    expected_window_id: u64,
    from: usize,
    max_chars: usize,
) -> Result<(String, Option<usize>, bool), DriverError> {
    let (screen_locked, secure_input) = query_session_security();
    if screen_locked {
        return Err(DriverError::refused(
            RefusalCode::ScreenLocked,
            "screen is locked; cannot read element text",
        ));
    }
    if secure_input {
        return Err(DriverError::refused(
            RefusalCode::SecureInput,
            "OS Secure Event Input is active; cannot read element text",
        ));
    }
    set_ax_timeout_secs(el, APP_MESSAGING_TIMEOUT_SECS);
    if ax_element_pid_checked(el).ok() != Some(pid) {
        return Err(DriverError::refused(
            RefusalCode::StaleElement,
            "element no longer belongs to the leased application",
        ));
    }
    if let Some(actual_wid) = element_window_id(el)
        && actual_wid != expected_window_id
        && !attached_sheet_window_ids(pid, expected_window_id).contains(&actual_wid)
    {
        return Err(DriverError::refused(
            RefusalCode::StaleElement,
            format!("element moved to window {actual_wid} (expected {expected_window_id})"),
        ));
    }
    if let Err(effect) = check_live_element(el, DeliveryMode::Background) {
        return match effect {
            ActionEffect::Refused { code, reason } => Err(DriverError::refused(code, reason)),
            _ => Err(DriverError::refused(
                RefusalCode::PasswordField,
                "live element security check refused text read",
            )),
        };
    }

    let limit = max_chars.clamp(1, MAX_READ_TEXT_CHARS);
    // Only use `AXNumberOfCharacters` + `AXStringForRange` when `total > 0` and `AXStringForRange`
    // returns non-empty text; Chromium/Electron `AXStaticText` nodes frequently report
    // `AXNumberOfCharacters == 0` or empty `AXStringForRange` while holding full text in `AXValue`.
    if let Some(total_raw) = copy_ax_i64(el, "AXNumberOfCharacters")
        && total_raw > 0
    {
        let total = usize::try_from(total_raw).unwrap_or(usize::MAX);
        if from >= total {
            return Ok((String::new(), Some(total), false));
        }
        let want = (total - from).min(limit);
        if let Some(chunk) = read_text_range(el, from, want)
            && !chunk.is_empty()
        {
            let normalized = if chunk.contains('\r') {
                chunk.replace("\r\n", "\n").replace('\r', "\n")
            } else {
                chunk
            };
            let truncated = from.saturating_add(want) < total;
            return Ok((normalized, Some(total), truncated));
        }
        if total > MAX_FALLBACK_FULL_VALUE_CHARS {
            return Err(DriverError::new(format!(
                "element exposes {total} characters without AXStringForRange support; refusing unbounded AXValue copy"
            )));
        }
    }

    let role = copy_ax_string(el, "AXRole").unwrap_or_default();
    let is_container = matches!(
        role.as_str(),
        "AXGroup" | "AXScrollArea" | "AXWebArea" | "AXSection" | "AXDocument" | "AXList" | "AXTable"
    );
    let mut raw = copy_ax_string(el, "AXValue").filter(|s| !s.is_empty()).unwrap_or_default();
    if raw.is_empty() && is_container {
        raw = collect_container_text(el, from.saturating_add(limit).saturating_add(1));
    }
    if raw.is_empty() {
        raw = copy_ax_string(el, "AXDescription")
            .filter(|s| !s.is_empty())
            .or_else(|| copy_ax_string(el, "AXTitle").filter(|s| !s.is_empty()))
            .unwrap_or_default();
    }
    if raw.is_empty() && !is_container {
        raw = collect_container_text(el, from.saturating_add(limit).saturating_add(1));
    }
    let (sliced, total, truncated) = crate::engine::slice_chars_window(&raw, from, limit);
    Ok((sliced, Some(total), truncated))
}

fn build_batch_attr_array_uncached(include_menu_shortcuts: bool, include_geometry: bool) -> Option<CfRef> {
    let cap = BASE_BATCH_ATTR_NAMES.len()
        + usize::from(include_menu_shortcuts) * MENU_SHORTCUT_BATCH_ATTR_NAMES.len()
        + usize::from(include_geometry) * GEOMETRY_BATCH_ATTR_NAMES.len();
    let mut owned = Vec::with_capacity(cap);
    for name in BASE_BATCH_ATTR_NAMES {
        owned.push(cf_string(name)?);
    }
    if include_menu_shortcuts {
        for name in MENU_SHORTCUT_BATCH_ATTR_NAMES {
            owned.push(cf_string(name)?);
        }
    }
    if include_geometry {
        for name in GEOMETRY_BATCH_ATTR_NAMES {
            owned.push(cf_string(name)?);
        }
    }
    let ptrs: Vec<CFTypeRef> = owned.iter().map(CfRef::as_ptr).collect();
    cf_array_from_refs(&ptrs)
}

fn menu_shortcut_attr_array() -> Option<CfRef> {
    static MENU_ONLY: OnceLock<Option<CfRef>> = OnceLock::new();
    MENU_ONLY
        .get_or_init(|| {
            let mut owned = Vec::with_capacity(MENU_SHORTCUT_BATCH_ATTR_NAMES.len());
            for name in MENU_SHORTCUT_BATCH_ATTR_NAMES {
                owned.push(cf_string(name)?);
            }
            let ptrs: Vec<CFTypeRef> = owned.iter().map(CfRef::as_ptr).collect();
            cf_array_from_refs(&ptrs)
        })
        .clone()
}

fn text_meta_attr_array() -> Option<CfRef> {
    static TEXT_META: OnceLock<Option<CfRef>> = OnceLock::new();
    TEXT_META
        .get_or_init(|| {
            let mut owned = Vec::with_capacity(TEXT_META_BATCH_ATTR_NAMES.len());
            for name in TEXT_META_BATCH_ATTR_NAMES {
                owned.push(cf_string(name)?);
            }
            let ptrs: Vec<CFTypeRef> = owned.iter().map(CfRef::as_ptr).collect();
            cf_array_from_refs(&ptrs)
        })
        .clone()
}

fn busy_status_attr_array() -> Option<CfRef> {
    static BUSY_STATUS: OnceLock<Option<CfRef>> = OnceLock::new();
    BUSY_STATUS
        .get_or_init(|| {
            let mut owned = Vec::with_capacity(BUSY_STATUS_BATCH_ATTR_NAMES.len());
            for name in BUSY_STATUS_BATCH_ATTR_NAMES {
                owned.push(cf_string(name)?);
            }
            let ptrs: Vec<CFTypeRef> = owned.iter().map(CfRef::as_ptr).collect();
            cf_array_from_refs(&ptrs)
        })
        .clone()
}

fn build_batch_attr_array(include_menu_shortcuts: bool, include_geometry: bool) -> Option<CfRef> {
    static BASE: OnceLock<Option<CfRef>> = OnceLock::new();
    static WITH_MENU: OnceLock<Option<CfRef>> = OnceLock::new();
    static WITH_GEOM: OnceLock<Option<CfRef>> = OnceLock::new();
    static WITH_BOTH: OnceLock<Option<CfRef>> = OnceLock::new();
    let slot = match (include_menu_shortcuts, include_geometry) {
        (false, false) => BASE.get_or_init(|| build_batch_attr_array_uncached(false, false)),
        (true, false) => WITH_MENU.get_or_init(|| build_batch_attr_array_uncached(true, false)),
        (false, true) => WITH_GEOM.get_or_init(|| build_batch_attr_array_uncached(false, true)),
        (true, true) => WITH_BOTH.get_or_init(|| build_batch_attr_array_uncached(true, true)),
    };
    slot.clone()
}

fn copy_multiple_attributes(el: AXUIElementRef, attrs: CFTypeRef) -> Option<CfRef> {
    let mut values: CFTypeRef = ptr::null();
    // SAFETY: `el` and `attrs` are valid live CF objects; `values` receives an owned CFArrayRef.
    let rc = unsafe { AXUIElementCopyMultipleAttributeValues(el, attrs, 0, &mut values) };
    if rc != K_AX_ERROR_SUCCESS {
        return None;
    }
    CfRef::from_owned(values)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unreadable_ax_element_cannot_prove_tree_coverage() -> Result<(), &'static str> {
        // SAFETY: Creates an AX application proxy for an impossible PID without sending input.
        let dead = CfRef::from_owned(unsafe { AXUIElementCreateApplication(i32::MAX) }).ok_or("AX proxy")?;
        let mut id_table = WindowElementIdTable::default();
        let mut used_ids = HashSet::new();
        let always_live = || true;
        let mut walker = AxWalker {
            is_live: &always_live,
            web_host_deadline: Instant::now(),
            deadline: Instant::now() + Duration::from_secs(1),
            max_nodes: 10,
            max_chars: 1000,
            estimated_chars: 0,
            whole: false,
            query: None,
            id_table: &mut id_table,
            used_ids: &mut used_ids,
            nodes: Vec::new(),
            elements: HashMap::new(),
            visited: HashMap::new(),
            traversal_complete: true,
            incomplete_reason: None,
            exhausted: false,
            saw_web_area: false,
            web_area_populated: false,
            include_menu_shortcuts: false,
            include_geometry: false,
            menubar_top_level_only: false,
            window_bounds: Rect::default(),
            batch_keys: build_batch_attr_array(false, false).ok_or("batch attr array")?,
        };
        assert_eq!(walker.visit(&dead, None, 0, false), None);
        assert!(!walker.traversal_complete);
        assert!(walker.incomplete_reason.is_some());
        Ok(())
    }

    #[test]
    fn expandable_role_gate_suppresses_non_disclosure_nodes() {
        for role in ["AXDisclosureTriangle", "AXOutlineRow", "AXComboBox"] {
            assert!(is_expandable_role(role, None), "{role}");
        }
        assert!(is_expandable_role("AXButton", Some("AXDisclosureTriangle")));
        for role in ["AXGroup", "AXWebArea", "AXStaticText", "AXRow"] {
            assert!(!is_expandable_role(role, None), "{role}");
        }
    }

    #[test]
    fn persistent_id_table_prunes_unvisited_refs_after_complete_window_walk() -> Result<(), &'static str> {
        let mut table = WindowElementIdTable::default();
        let mut walk1 = HashSet::new();
        let mut keep_refs = Vec::new();
        let mut keep_ids = HashSet::new();

        for i in 0..=(MAX_PERSISTENT_IDS_PER_WINDOW as i32) {
            // SAFETY: Creates distinct AX application proxies for synthetic PIDs without sending input.
            let el = CfRef::from_owned(unsafe { AXUIElementCreateApplication(i32::MAX - 10 - i) }).ok_or("AX proxy")?;
            let id = table.id_for(&el, &mut walk1);
            if i < 3 {
                keep_refs.push((el, id));
                keep_ids.insert(id);
            }
        }
        assert_eq!(table.total_entries, MAX_PERSISTENT_IDS_PER_WINDOW + 1);

        let empty_retained = HashSet::new();
        // An incomplete walk just over 1,500 preserves unvisited IDs (no spurious ID churn).
        table.prune_after_walk(&keep_ids, &empty_retained, false);
        assert_eq!(table.total_entries, MAX_PERSISTENT_IDS_PER_WINDOW + 1);

        // A complete window walk over 1,500 prunes all unvisited AXUIElementRefs cleanly.
        table.prune_after_walk(&keep_ids, &empty_retained, true);
        assert_eq!(table.total_entries, keep_ids.len());

        // Surviving elements retain their exact original IDs on the next read.
        let mut walk2 = HashSet::new();
        for (el, expected_id) in &keep_refs {
            assert_eq!(table.id_for(el, &mut walk2), *expected_id);
        }
        Ok(())
    }

    #[test]
    fn persistent_id_table_lru_prune_preserves_recently_seen_and_retained_ids_past_hard_cap() -> Result<(), &'static str>
    {
        let mut table = WindowElementIdTable::default();
        let mut walk1 = HashSet::new();
        let total = HARD_MAX_PERSISTENT_IDS_PER_WINDOW + 50;
        let mut refs: Vec<(CfRef, u32)> = Vec::with_capacity(total);

        for i in 0..(total as i32) {
            // SAFETY: Creates distinct AX application proxies for synthetic PIDs without sending input.
            let el =
                CfRef::from_owned(unsafe { AXUIElementCreateApplication(i32::MAX - 5000 - i) }).ok_or("AX proxy")?;
            let id = table.id_for(&el, &mut walk1);
            refs.push((el, id));
        }
        assert_eq!(table.total_entries, total);

        // Re-touch the very oldest element (index 0) in a later walk so its LRU timestamp becomes newest.
        let mut walk2 = HashSet::new();
        let refreshed_id = table.id_for(&refs[0].0, &mut walk2);
        assert_eq!(refreshed_id, refs[0].1);

        // Protect an older element (index 2) as still held by a retained snapshot, even though it
        // was NOT visited in walk2.
        let mut retained_ids = HashSet::new();
        retained_ids.insert(refs[2].1);

        // Incomplete walk past 3,000 must evict only the 50 oldest unreferenced entries (NOT wipe
        // everything down to walk2's 1 live ID!).
        table.prune_after_walk(&walk2, &retained_ids, false);
        assert_eq!(table.total_entries, HARD_MAX_PERSISTENT_IDS_PER_WINDOW);

        // Verify the refreshed element (0), retained snapshot element (2), and the newest entries
        // all retained their exact original IDs, while the oldest unreferenced entry (index 1) was evicted.
        let mut walk3 = HashSet::new();
        assert_eq!(table.id_for(&refs[0].0, &mut walk3), refs[0].1, "recently seen ID must survive LRU prune");
        assert_eq!(table.id_for(&refs[2].0, &mut walk3), refs[2].1, "retained snapshot ID must survive LRU prune");
        assert_eq!(
            table.id_for(&refs[total - 1].0, &mut walk3),
            refs[total - 1].1,
            "newest entry must survive LRU prune"
        );
        // Index 1 was the oldest unreferenced entry and should have been evicted (gets a brand new ID).
        let reassigned_oldest = table.id_for(&refs[1].0, &mut walk3);
        assert_ne!(reassigned_oldest, refs[1].1, "oldest unreferenced entry should be evicted first");
        Ok(())
    }

    fn make_ax_error_sentinel(code: i32) -> Result<CfRef, &'static str> {
        use super::super::ffi::{AXValueCreate, K_AX_VALUE_AXERROR_TYPE};
        // SAFETY: `code` is a valid stack `i32` matching `kAXValueAXErrorType`.
        CfRef::from_owned(unsafe { AXValueCreate(K_AX_VALUE_AXERROR_TYPE, (&raw const code).cast()) })
            .ok_or("AXError sentinel")
    }

    fn make_role_subrole_batch(role: Result<&str, i32>, subrole: Result<&str, i32>) -> Result<CfRef, &'static str> {
        let role_ref = match role {
            Ok(s) => cf_string(s).ok_or("role cf_string")?,
            Err(code) => make_ax_error_sentinel(code)?,
        };
        let subrole_ref = match subrole {
            Ok(s) => cf_string(s).ok_or("subrole cf_string")?,
            Err(code) => make_ax_error_sentinel(code)?,
        };
        let ptrs = [role_ref.as_ptr(), subrole_ref.as_ptr()];
        cf_array_from_refs(&ptrs).ok_or("batch array")
    }

    #[test]
    fn ax_button_appkit_subrole_error_is_not_marked_secure() -> Result<(), &'static str> {
        use super::super::ffi::{K_AX_ERROR_ATTRIBUTE_UNSUPPORTED, K_AX_ERROR_FAILURE, K_AX_ERROR_NOT_IMPLEMENTED};

        for code in [K_AX_ERROR_FAILURE, K_AX_ERROR_NOT_IMPLEMENTED, K_AX_ERROR_ATTRIBUTE_UNSUPPORTED] {
            let batch = make_role_subrole_batch(Ok("AXButton"), Err(code))?;
            let (raw_role, subrole, unclassified, secure) = classify_batch_role_security(&batch);
            assert_eq!(raw_role, "AXButton");
            assert_eq!(subrole, None);
            assert!(!unclassified);
            assert!(!secure, "AXButton with AXSubrole error {code} must not be marked secure");
        }
        Ok(())
    }

    #[test]
    fn text_value_unknown_and_ipc_errors_still_fail_closed_as_secure() -> Result<(), &'static str> {
        use super::super::ffi::{
            K_AX_ERROR_CANNOT_COMPLETE, K_AX_ERROR_FAILURE, K_AX_ERROR_INVALID_UI_ELEMENT, K_AX_ERROR_NOT_IMPLEMENTED,
        };

        for role in ["AXTextField", "AXTextArea", "AXComboBox", "AXSearchField", "AXWebArea", "AXUnknown", ""] {
            for code in [K_AX_ERROR_FAILURE, K_AX_ERROR_NOT_IMPLEMENTED] {
                let batch = make_role_subrole_batch(Ok(role), Err(code))?;
                let (_, _, _, secure) = classify_batch_role_security(&batch);
                assert!(secure, "role {role:?} with AXSubrole error {code} must fail closed as secure");
            }
        }
        let missing_role = make_role_subrole_batch(Err(K_AX_ERROR_FAILURE), Err(K_AX_ERROR_FAILURE))?;
        assert!(classify_batch_role_security(&missing_role).3);

        // IPC / invalid element errors must still fail closed even on AXButton.
        for code in [K_AX_ERROR_CANNOT_COMPLETE, K_AX_ERROR_INVALID_UI_ELEMENT] {
            let batch = make_role_subrole_batch(Ok("AXButton"), Err(code))?;
            assert!(classify_batch_role_security(&batch).3, "AXButton with IPC error {code} must fail closed");
        }
        Ok(())
    }

    #[test]
    fn explicit_secure_subroles_always_fail_closed_as_secure() -> Result<(), &'static str> {
        for (role, subrole) in [
            ("AXTextField", "AXSecureTextField"),
            ("AXButton", "AXSecureTextField"),
            ("AXButton", "AXSecureCustom"),
        ] {
            let batch = make_role_subrole_batch(Ok(role), Ok(subrole))?;
            let (_, parsed_subrole, _, secure) = classify_batch_role_security(&batch);
            assert_eq!(parsed_subrole.as_deref(), Some(subrole));
            assert!(secure, "{role}/{subrole} must fail closed as secure");
        }
        Ok(())
    }

    #[test]
    fn offscreen_classification_covers_layer_0_and_panel_layers_1_to_20() {
        use std::collections::HashMap;

        use super::apply_offscreen_classification;
        use crate::protocol::{Rect, WindowInfo};

        let make = |wid: u64, layer: i32| WindowInfo {
            dialog: false,
            window_id: wid,
            pid: 1000,
            title: "Win".into(),
            bounds: Rect { x: 0.0, y: 0.0, width: 300.0, height: 200.0 },
            focused: false,
            selectable: true,
            minimized: true,
            off_space: false,
            on_screen: false,
            layer,
        };

        let mut windows = vec![make(1, 0), make(2, 3), make(3, 8), make(4, 25), make(5, 3)];
        let ax_min = HashMap::from([(5u64, true)]);
        apply_offscreen_classification(&mut windows, &ax_min);

        for w in &windows[..3] {
            assert!(w.off_space && !w.minimized, "layer {}", w.layer);
        }
        assert!(!windows[3].off_space);
        assert!(windows[4].minimized && !windows[4].off_space);
    }

    #[test]
    fn default_window_priority_prefers_onscreen_focused_document_over_offspace_or_tiny_helper() {
        use super::default_window_priority;
        use crate::protocol::{Rect, WindowInfo};

        let win = |title: &str, width, height, on_screen: bool| WindowInfo {
            dialog: false,
            window_id: 1,
            pid: 1000,
            title: title.into(),
            bounds: Rect { x: 0.0, y: 0.0, width, height },
            focused: false,
            selectable: true,
            minimized: !on_screen,
            off_space: !on_screen,
            on_screen,
            layer: 0,
        };
        let offspace_helper = win("", 285.0, 89.0, false);
        let onscreen_tiny = win("", 285.0, 89.0, true);
        let workbook = win("Budget.ods — LibreOffice Calc", 1180.0, 780.0, true);
        let dialog = win("Find", 420.0, 260.0, true);

        assert!(default_window_priority(&workbook, true, true) > default_window_priority(&offspace_helper, true, false));
        assert!(default_window_priority(&workbook, false, true) > default_window_priority(&onscreen_tiny, true, false));
        assert!(default_window_priority(&dialog, true, false) > default_window_priority(&workbook, false, true));

        let untitled_helper = win("   ", 400.0, 220.0, true);
        assert!(!is_fast_path_focused_window(&untitled_helper));
        assert!(is_fast_path_focused_window(&workbook));
    }
}
