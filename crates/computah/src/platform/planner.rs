//! Portable pure-Rust cross-OS perception, capture, and dispatch planners.
//!
//! Compiled and unit-tested on EVERY host OS so Windows UIA/WGC and Linux AT-SPI2/X11/Wayland
//! invariants (`BackgroundUnavailable`, `SurfaceIdentityUnproven`, `WindowMoved`, `PasswordField`,
//! downscale ratios) are continuously verified without platform blind spots.

use crate::lease::WINDOW_MOVED_TOLERANCE_PT;
use crate::protocol::{ActionKind, DeliveryMode, MouseButton, Rect};
use crate::receipt::RefusalCode;

/// Target-scoped human-activity yield predicate shared across platforms.
///
/// Only yields when human HID input is active AND either foreground mode is held, the leased app
/// is frontmost, or the pointer is inside and directly over the leased window. Typing or clicking
/// in an unrelated app must NOT abort background automation.
#[must_use]
pub fn should_yield_to_human(
    in_foreground: bool,
    leased_pid: u32,
    frontmost_pid: Option<u32>,
    leased_window_bounds: Option<Rect>,
    cursor_point: Option<(f64, f64)>,
    top_window_is_leased: bool,
    hid_active: bool,
) -> bool {
    if !hid_active {
        return false;
    }
    if in_foreground || frontmost_pid == Some(leased_pid) {
        return true;
    }
    if let (Some(bounds), Some((cx, cy))) = (leased_window_bounds, cursor_point)
        && bounds.contains(cx, cy)
        && top_window_is_leased
    {
        return true;
    }
    false
}

/// Compute aspect-ratio-preserving downscale dimensions bounded by `max_side`.
/// Never upscales and never produces zero dimensions.
#[must_use]
pub fn compute_downscale_dimensions(src_w: u32, src_h: u32, max_side: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 {
        return (0, 0);
    }
    let limit = max_side.max(1);
    let longest = src_w.max(src_h);
    if longest <= limit {
        return (src_w, src_h);
    }
    let ratio = f64::from(limit) / f64::from(longest);
    let dst_w = ((f64::from(src_w) * ratio).round() as u32).clamp(1, limit);
    let dst_h = ((f64::from(src_h) * ratio).round() as u32).clamp(1, limit);
    (dst_w, dst_h)
}

/// Compute logical-point-per-image-pixel scaling factors for screenshot coordinate mapping.
#[must_use]
pub fn compute_scale_factors(window_bounds: Rect, image_w: u32, image_h: u32) -> (f64, f64) {
    (window_bounds.width / f64::from(image_w.max(1)), window_bounds.height / f64::from(image_h.max(1)))
}

/// Candidate window record inspected above a target window for SkyLight overlay compositing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowOverlayRecord {
    pub window_id: u32,
    pub owner_pid: u32,
    pub layer: i32,
    pub bounds: Rect,
}

/// Returns true when `(top_pid, top_wid)` is a valid same-PID foreground hit target for
/// `(leased_pid, leased_wid)`: either an exact match, or a same-PID nonzero-layer overlay
/// (popover, floating panel, popup menu, modal overlay) currently stacked above `leased_wid`,
/// or a verified attached sheet ID belonging to `leased_wid`.
///
/// Unrelated layer-0 sibling windows and any foreign-PID window are strictly rejected.
#[must_use]
pub fn is_same_pid_foreground_target(
    leased_pid: u32,
    leased_wid: u64,
    top: Option<(u32, u64)>,
    above_windows: &[WindowOverlayRecord],
    attached_sheet_wids: &[u64],
) -> bool {
    let Some((top_pid, top_wid)) = top else {
        return false;
    };
    if top_pid != leased_pid {
        return false;
    }
    if top_wid == leased_wid {
        return true;
    }
    if attached_sheet_wids.contains(&top_wid) {
        return true;
    }
    above_windows.iter().any(|rec| {
        rec.owner_pid == leased_pid && u64::from(rec.window_id) == top_wid && rec.layer > 0
    })
}

/// Collect window IDs in front-to-back compositing order for SkyLight hardware capture:
/// prepends same-PID overlay windows (`layer > 0`) whose bounds intersect `target_bounds`
/// (menus, popovers, sheets, tooltips — excluding layer-0 windows and other apps),
/// followed by `target_wid` itself.
#[must_use]
pub fn collect_composited_window_ids(
    target_wid: u32,
    target_pid: u32,
    target_bounds: Rect,
    above_windows: &[WindowOverlayRecord],
) -> Vec<u32> {
    let mut ids = Vec::with_capacity(above_windows.len().min(16) + 1);
    for rec in above_windows {
        if rec.window_id != target_wid
            && rec.owner_pid == target_pid
            && rec.layer > 0
            && target_bounds.intersects(&rec.bounds)
        {
            ids.push(rec.window_id);
        }
    }
    ids.push(target_wid);
    ids
}

/// One system event-tap row: `(tap_id, tap_point, tapping_pid, tapped_pid, events_of_interest)`.
pub type EventTapRow = (u32, u32, i32, i32, u64);

/// True when the session-wide tap(s) `self_pid` just created at `tap_point` (rows absent from
/// `before`) exist and every one still holds all `required` event bits, i.e. Quartz did not strip
/// them from the granted mask. Fails closed when no such tap is listed.
#[must_use]
pub fn new_event_tap_grants(
    before: &[u32],
    after: &[EventTapRow],
    self_pid: i32,
    tap_point: u32,
    required: u64,
) -> bool {
    let mut ours = after
        .iter()
        .filter(|&&(id, point, owner, tapped, _)| {
            owner == self_pid && point == tap_point && tapped == 0 && !before.contains(&id)
        })
        .peekable();
    ours.peek().is_some() && ours.all(|&(.., mask)| mask & required == required)
}

/// Ken Perlin's C2-continuous smootherstep easing `6t^5 - 15t^4 + 10t^3` clamped to `[0, 1]`.
#[must_use]
pub fn smootherstep(t: f64) -> f64 {
    let x = t.clamp(0.0, 1.0);
    x * x * x * (x * (x * 6.0 - 15.0) + 10.0)
}

/// Fitts's-law drag duration bounded strictly to `<= 0.20 s` (200 ms).
#[must_use]
pub fn drag_duration_secs(distance_pt: f64) -> f64 {
    let d = distance_pt.max(0.0);
    let w = 24.0;
    let raw = (0.05 + 0.15 * (d / w + 1.0).log2()).clamp(0.18, 1.4);
    let bounded = raw.min(1.1).min(0.35 + d.min(900.0) * 0.00035);
    (bounded * 0.65).clamp(0.05, 0.20)
}

/// Pure decision predicate for occluded native `AXBusyIndicator` filtering.
///
/// Returns `true` (spinner is hidden/occluded and should be ignored) iff the center hit-test
/// landed on a *different* element in the *same* window, and walking the spinner's `AXParent`
/// chain reached the root (`reached_root`) without hitting the hit-tested element or an `AXWebArea`.
#[must_use]
pub fn classify_spinner_occlusion(
    same_element: bool,
    same_window: bool,
    ancestor_roles_and_hit: &[(Option<&str>, bool)],
    reached_root: bool,
) -> bool {
    if same_element || !same_window {
        return false;
    }
    for &(role, is_hit) in ancestor_roles_and_hit {
        if is_hit || role == Some("AXWebArea") {
            return false;
        }
    }
    reached_root
}

/// Returns `true` when an AX window's children match macOS's native window-sharing pill
/// (`children.len() == 1 && child.AXTitle == "WindowSharingSessionButton"`).
#[must_use]
pub fn is_sharing_indicator_children(child_titles: &[Option<&str>]) -> bool {
    matches!(child_titles, [Some("WindowSharingSessionButton")])
}

// ============================================================================
// Windows 11 Planner (IUIAutomationCacheRequest, UIA-Invoke, WGC)
// ============================================================================

/// Bulk prefetch specification for `IUIAutomationCacheRequest` to eliminate per-node COM RPCs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiaCacheRequestSpec {
    pub property_ids: &'static [i32],
    pub pattern_ids: &'static [i32],
    pub max_nodes: usize,
    pub max_depth: usize,
}

/// Standard Win32 UI Automation Property & Pattern IDs prefetched in one cache request.
pub const WINDOWS_UIA_CACHE_SPEC: UiaCacheRequestSpec = UiaCacheRequestSpec {
    property_ids: &[
        30001, // UIA_RuntimeIdPropertyId
        30002, // UIA_BoundingRectanglePropertyId
        30003, // UIA_ProcessIdPropertyId
        30004, // UIA_ControlTypePropertyId
        30005, // UIA_NamePropertyId
        30008, // UIA_HasKeyboardFocusPropertyId
        30010, // UIA_IsEnabledPropertyId
        30011, // UIA_AutomationIdPropertyId
        30019, // UIA_IsPasswordPropertyId
        30020, // UIA_NativeWindowHandlePropertyId
        30022, // UIA_IsOffscreenPropertyId
        30045, // UIA_ValueValuePropertyId
        30046, // UIA_ValueIsReadOnlyPropertyId
        30070, // UIA_ExpandCollapseExpandCollapseStatePropertyId
        30077, // UIA_WindowIsModalPropertyId
        30079, // UIA_SelectionItemIsSelectedPropertyId
        30086, // UIA_ToggleToggleStatePropertyId
        30095, // UIA_LegacyIAccessibleRolePropertyId
    ],
    pattern_ids: &[
        10000, // UIA_InvokePatternId
        10002, // UIA_ValuePatternId
        10004, // UIA_ScrollPatternId
        10005, // UIA_ExpandCollapsePatternId
        10010, // UIA_SelectionItemPatternId
        10015, // UIA_TogglePatternId
    ],
    max_nodes: 1_500,
    max_depth: 48,
};

#[derive(Debug, Clone, PartialEq)]
pub struct WindowsTargetMeta {
    pub pid: u32,
    pub hwnd: u64,
    pub window_bounds: Rect,
    pub is_minimized: bool,
    pub is_occluded: bool,
    pub is_uwp_or_winui3: bool,
    pub local_drag_only: bool,
    pub is_password: bool,
    pub element_id: Option<u32>,
    pub supports_invoke: bool,
    pub supports_value: bool,
    pub supports_toggle: bool,
    pub supports_scroll: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowsDispatchPlan {
    UiaMenu { hwnd: u64 },
    BackgroundUiaInvoke {
        hwnd: u64,
        element_id: u32,
    },
    BackgroundUiaToggle {
        hwnd: u64,
        element_id: u32,
    },
    BackgroundUiaValue {
        hwnd: u64,
        element_id: u32,
    },
    BackgroundUiaScroll {
        hwnd: u64,
        element_id: u32,
    },
    BackgroundWin32PostMessage {
        hwnd: u64,
        client_x: i32,
        client_y: i32,
        button: MouseButton,
        click_count: u8,
        modifiers: Vec<String>,
    },
    BackgroundWin32Hover,
    BackgroundWin32Drag {
        hwnd: u64,
    },
    BackgroundWin32PostKey {
        hwnd: u64,
        chord: String,
    },
    ForegroundSendInput {
        hwnd: u64,
        button: Option<MouseButton>,
        click_count: u8,
        modifiers: Vec<String>,
    },
    Refuse {
        code: RefusalCode,
        reason: String,
    },
}

fn extract_click_meta(kind: &ActionKind) -> (Option<MouseButton>, u8, Vec<String>) {
    match kind {
        ActionKind::Click { button, click_count, modifiers, .. } => (Some(*button), *click_count, modifiers.clone()),
        _ => (None, 1, Vec::new()),
    }
}

/// Restore the user's clipboard only if nothing else wrote to it after our promise was installed.
#[must_use]
pub fn clipboard_restore_allowed(installed_change_count: isize, current_change_count: Option<isize>) -> bool {
    current_change_count == Some(installed_change_count)
}

/// Background text insertion has no caret-preserving primitive on Windows/Linux; whole-field
/// replacement stays reserved for explicit `set_value`, so insertions are refused instead.
fn insertion_refusal() -> (RefusalCode, String) {
    (
        RefusalCode::UnsupportedPlatform,
        "background paste/type_text would replace the whole field here; use set_value for whole-field replacement \
         or request foreground mode"
            .to_string(),
    )
}

/// True when `raw` is a plain, modifier-free navigation or submit key that Windows can safely
/// queue in background mode via `PostMessageW(WM_KEYDOWN/WM_CHAR/WM_KEYUP)` on non-UWP windows.
#[must_use]
pub fn is_windows_background_postable_key(raw: &str) -> bool {
    let Ok(normalized) = crate::policy::normalize_key_chord(raw) else {
        return false;
    };
    if normalized.contains('+') {
        return false;
    }
    matches!(
        normalized.as_str(),
        "return"
            | "tab"
            | "escape"
            | "space"
            | "backspace"
            | "delete"
            | "left"
            | "right"
            | "up"
            | "down"
            | "home"
            | "end"
            | "pageup"
            | "pagedown"
    )
}

/// Plan a Windows 11 action strictly enforcing zero silent focus steal in background mode
/// and preserving mouse button, click count, and modifier keys cleanly.
#[must_use]
pub fn plan_windows_action(
    meta: &WindowsTargetMeta,
    mode: DeliveryMode,
    kind: &ActionKind,
    resolved_point: Option<(f64, f64)>,
) -> WindowsDispatchPlan {
    if meta.is_password {
        return WindowsDispatchPlan::Refuse {
            code: RefusalCode::PasswordField,
            reason: "Windows UIA IsPassword control cannot be automated".to_string(),
        };
    }
    if meta.is_minimized {
        return WindowsDispatchPlan::Refuse {
            code: RefusalCode::BackgroundUnavailable,
            reason: "target HWND is minimized; restore window before acting".to_string(),
        };
    }
    if matches!(kind, ActionKind::SetChecked { .. } | ActionKind::SetExpanded { .. } | ActionKind::SelectText { .. }) {
        return WindowsDispatchPlan::Refuse {
            code: RefusalCode::BackgroundUnavailable,
            reason: "stateful check/expand/select_text read-back is not supported in Windows planner".to_string(),
        };
    }

    if matches!(kind, ActionKind::InvokeMenu { .. }) {
        return WindowsDispatchPlan::UiaMenu { hwnd: meta.hwnd };
    }
    if mode == DeliveryMode::Foreground {
        let (button, click_count, modifiers) = extract_click_meta(kind);
        return WindowsDispatchPlan::ForegroundSendInput { hwnd: meta.hwnd, button, click_count, modifiers };
    }

    // Background mode (default): zero taskbar flash & zero focus steal!
    match kind {
        ActionKind::Click { button, click_count, modifiers, .. } => {
            let is_plain_left_click = *button == MouseButton::Left && *click_count == 1 && modifiers.is_empty();
            if is_plain_left_click && let Some(el_id) = meta.element_id {
                if meta.supports_toggle {
                    return WindowsDispatchPlan::BackgroundUiaToggle { hwnd: meta.hwnd, element_id: el_id };
                }
                if meta.supports_invoke {
                    return WindowsDispatchPlan::BackgroundUiaInvoke { hwnd: meta.hwnd, element_id: el_id };
                }
            }
            // Non-UWP fallback via PostMessageW (never on WinUI3/UWP, never dropping modifiers).
            if !meta.is_uwp_or_winui3
                && !meta.is_occluded
                && modifiers.is_empty()
                && *button == MouseButton::Left
                && (*click_count == 1 || *click_count == 2)
                && let Some((x, y)) = resolved_point
            {
                return WindowsDispatchPlan::BackgroundWin32PostMessage {
                    hwnd: meta.hwnd,
                    client_x: (x - meta.window_bounds.x).round() as i32,
                    client_y: (y - meta.window_bounds.y).round() as i32,
                    button: *button,
                    click_count: *click_count,
                    modifiers: modifiers.clone(),
                };
            }
            WindowsDispatchPlan::Refuse {
                code: RefusalCode::BackgroundUnavailable,
                reason: if is_plain_left_click {
                    "target exposes no UIA Invoke/Toggle pattern for background delivery; request foreground mode instead of silent focus steal".to_string()
                } else {
                    "non-default mouse button, multi-click, or modifier click requires explicit Windows foreground mode"
                        .to_string()
                },
            }
        }
        ActionKind::SetValue { .. } | ActionKind::SelectOption { .. } => {
            if let Some(el_id) = meta.element_id
                && meta.supports_value
            {
                return WindowsDispatchPlan::BackgroundUiaValue { hwnd: meta.hwnd, element_id: el_id };
            }
            WindowsDispatchPlan::Refuse {
                code: RefusalCode::BackgroundUnavailable,
                reason: "target exposes no UIA ValuePattern for background text entry; request foreground mode"
                    .to_string(),
            }
        }
        ActionKind::TypeText { .. } | ActionKind::Paste { .. } => {
            let (code, reason) = insertion_refusal();
            WindowsDispatchPlan::Refuse { code, reason }
        }
        ActionKind::Scroll { .. } => {
            if let Some(el_id) = meta.element_id
                && meta.supports_scroll
            {
                return WindowsDispatchPlan::BackgroundUiaScroll { hwnd: meta.hwnd, element_id: el_id };
            }
            WindowsDispatchPlan::Refuse {
                code: RefusalCode::BackgroundUnavailable,
                reason: "target exposes no UIA ScrollPattern for background scroll; request foreground mode"
                    .to_string(),
            }
        }
        ActionKind::PressKey { chord, .. } => {
            if !meta.is_uwp_or_winui3 && !meta.is_occluded && is_windows_background_postable_key(chord) {
                WindowsDispatchPlan::BackgroundWin32PostKey { hwnd: meta.hwnd, chord: chord.clone() }
            } else {
                WindowsDispatchPlan::Refuse {
                    code: RefusalCode::BackgroundUnavailable,
                    reason: "action requires explicit Windows foreground SendInput mode".to_string(),
                }
            }
        }
        ActionKind::Hover { .. } if !meta.is_uwp_or_winui3 && !meta.is_occluded
            && resolved_point.and_then(|pt| meta.window_bounds.contained_point(pt)).is_some() =>
        {
            WindowsDispatchPlan::BackgroundWin32Hover
        }
        ActionKind::Drag { .. } if !meta.is_uwp_or_winui3 && meta.local_drag_only => {
            WindowsDispatchPlan::BackgroundWin32Drag { hwnd: meta.hwnd }
        }
        ActionKind::Input { .. } | ActionKind::Drag { .. } | ActionKind::Hover { .. } => WindowsDispatchPlan::Refuse {
            code: RefusalCode::BackgroundUnavailable,
            reason: "Windows pointer action requires foreground() to avoid interacting with another window".into(),
        },
        ActionKind::SecondaryAction { .. } => {
            if let Some(el_id) = meta.element_id
                && meta.supports_invoke
            {
                WindowsDispatchPlan::BackgroundUiaInvoke { hwnd: meta.hwnd, element_id: el_id }
            } else {
                WindowsDispatchPlan::Refuse {
                    code: RefusalCode::BackgroundUnavailable,
                    reason: "secondary action unavailable in background UIA mode".to_string(),
                }
            }
        }
        ActionKind::SetChecked { .. } | ActionKind::SetExpanded { .. } | ActionKind::SelectText { .. } => {
            unreachable!("handled above")
        }
        ActionKind::InvokeMenu { .. } => unreachable!("handled above"),
        ActionKind::WindowOp { .. } => WindowsDispatchPlan::ForegroundSendInput {
            hwnd: meta.hwnd,
            button: None,
            click_count: 1,
            modifiers: Vec::new(),
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WgcCaptureDecision {
    WindowsGraphicsCapture { target_w: u32, target_h: u32 },
    PrintWindowFallback { target_w: u32, target_h: u32 },
}

/// Validate Windows pre/post capture bounds and compute sender-side JPEG resize dimensions.
pub fn plan_windows_capture(
    before: Rect,
    after: Rect,
    minimized: bool,
    wgc_available: bool,
    src_px_w: u32,
    src_px_h: u32,
    max_side: u32,
) -> Result<WgcCaptureDecision, RefusalCode> {
    if minimized {
        return Err(RefusalCode::BackgroundUnavailable);
    }
    if before.moved_beyond(&after, WINDOW_MOVED_TOLERANCE_PT) {
        return Err(RefusalCode::WindowMoved);
    }
    let (target_w, target_h) = compute_downscale_dimensions(src_px_w, src_px_h, max_side);
    if wgc_available {
        Ok(WgcCaptureDecision::WindowsGraphicsCapture { target_w, target_h })
    } else {
        Ok(WgcCaptureDecision::PrintWindowFallback { target_w, target_h })
    }
}

// ============================================================================
// Linux Desktop & Cloud Headless VM Planner (AT-SPI2 / X11 / Xvfb / Wayland)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VirtualCompositor {
    Xvfb,
    WestonHeadless,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LinuxEnvSnapshot {
    pub display: Option<String>,
    pub wayland_display: Option<String>,
    pub xdg_session_type: Option<String>,
    pub xdg_current_desktop: Option<String>,
    pub at_spi_bus_address: Option<String>,
    pub enable_screen_reader: bool,
    pub is_xvfb: bool,
    pub is_weston_headless: bool,
    /// True only when running on an exclusively owned private Xvfb display
    /// (`COMPUTAH_XVFB_PRIVATE=1`). External/shared Xvfb displays stay `false` so
    /// `DeliveryMode::Background` never steals focus or moves the pointer on a shared desktop.
    pub owned_virtual: bool,
    pub has_xcomposite: bool,
    pub has_libei: bool,
    pub has_remote_desktop_portal: bool,
    pub has_screencast_portal: bool,
}

/// Decide whether setting `org.a11y.Status.ScreenReaderEnabled = true` is safe on this desktop.
///
/// On GNOME, Ubuntu, COSMIC, Cinnamon, and MATE, flipping `ScreenReaderEnabled` immediately
/// auto-launches the Orca screen reader aloud and persists the setting in dconf (`trycua/cua#7600`).
/// Only enable it on those desktops when explicitly opted in (`COMPUTAH_LINUX_SCREEN_READER=1`).
#[must_use]
pub fn should_enable_linux_screen_reader(xdg_current_desktop: Option<&str>, explicit_opt_in: bool) -> bool {
    if explicit_opt_in {
        return true;
    }
    let Some(raw) = xdg_current_desktop else {
        return true;
    };
    let lower = raw.to_ascii_lowercase();
    !["gnome", "ubuntu", "cosmic", "cinnamon", "mate"]
        .iter()
        .any(|de| lower.split(':').any(|part| part.trim().contains(de)))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinuxDisplayBackend {
    HeadlessVirtual {
        compositor: VirtualCompositor,
        display: String,
        owned_virtual: bool,
    },
    Wayland {
        wayland_display: String,
        desktop: String,
        has_libei: bool,
        has_remote_desktop_portal: bool,
        has_screencast_portal: bool,
    },
    X11 {
        display: String,
        has_xcomposite: bool,
    },
    Unavailable,
}

/// Deterministically classify the Linux display/VM session from startup environment facts.
#[must_use]
pub fn classify_linux_backend(env: &LinuxEnvSnapshot) -> LinuxDisplayBackend {
    if env.is_weston_headless {
        let disp = env.wayland_display.clone().unwrap_or_else(|| "wayland-headless".to_string());
        return LinuxDisplayBackend::HeadlessVirtual {
            compositor: VirtualCompositor::WestonHeadless,
            display: disp,
            owned_virtual: env.owned_virtual,
        };
    }
    if env.is_xvfb {
        let disp = env.display.clone().unwrap_or_else(|| ":99".to_string());
        return LinuxDisplayBackend::HeadlessVirtual {
            compositor: VirtualCompositor::Xvfb,
            display: disp,
            owned_virtual: env.owned_virtual,
        };
    }
    let session = env.xdg_session_type.as_deref().unwrap_or("").to_ascii_lowercase();
    if let Some(wd) = &env.wayland_display
        && !wd.is_empty()
        && (session == "wayland" || session.is_empty())
    {
        return LinuxDisplayBackend::Wayland {
            wayland_display: wd.clone(),
            desktop: env.xdg_current_desktop.clone().unwrap_or_else(|| "unknown".to_string()),
            has_libei: env.has_libei,
            has_remote_desktop_portal: env.has_remote_desktop_portal,
            has_screencast_portal: env.has_screencast_portal,
        };
    }
    if let Some(d) = &env.display
        && !d.is_empty()
    {
        return LinuxDisplayBackend::X11 { display: d.clone(), has_xcomposite: env.has_xcomposite };
    }
    LinuxDisplayBackend::Unavailable
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinuxSurfaceIdentity {
    Verified { pid: u32, window_id: u64, atspi_bus_name: Option<String>, atspi_object_path: Option<String> },
    Unproven { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinuxDispatchPlan {
    BackgroundHover { private_pointer: bool },
    /// Drag with a second X11 pointer on a desktop the user may be using.
    BackgroundDrag,
    AtSpiMenu { bus_name: String, object_path: String },
    BackgroundAtSpiAction {
        bus_name: String,
        object_path: String,
        action_name: Option<String>,
    },
    BackgroundAtSpiSetValue {
        bus_name: String,
        object_path: String,
    },
    HeadlessVirtualInput {
        compositor: VirtualCompositor,
        display: String,
        button: Option<MouseButton>,
        click_count: u8,
        modifiers: Vec<String>,
    },
    HyprlandShortcut,
    WaylandRemoteDesktop,
    WaylandLibeiPortal {
        window_id: u64,
        button: Option<MouseButton>,
        click_count: u8,
        modifiers: Vec<String>,
    },
    X11VerifiedPointer {
        display: String,
        window_id: u64,
        button: Option<MouseButton>,
        click_count: u8,
        modifiers: Vec<String>,
    },
    Refuse {
        code: RefusalCode,
        reason: String,
    },
}

/// Plan a Linux action strictly refusing any unproven surface identity (`SurfaceIdentityUnproven`)
/// and preserving mouse button, click count, modifier keys, and secondary action names.
#[must_use]
pub fn plan_linux_action(
    backend: &LinuxDisplayBackend,
    identity: &LinuxSurfaceIdentity,
    mode: DeliveryMode,
    kind: &ActionKind,
    supports_atspi_action: bool,
    supports_atspi_editable: bool,
    is_password: bool,
) -> LinuxDispatchPlan {
    if is_password {
        return LinuxDispatchPlan::Refuse {
            code: RefusalCode::PasswordField,
            reason: "AT-SPI2 ROLE_PASSWORD_TEXT control cannot be automated".to_string(),
        };
    }

    let (window_id, bus_name, object_path) = match identity {
        LinuxSurfaceIdentity::Verified { window_id, atspi_bus_name, atspi_object_path, .. } => {
            (*window_id, atspi_bus_name.clone(), atspi_object_path.clone())
        }
        LinuxSurfaceIdentity::Unproven { reason } => {
            return LinuxDispatchPlan::Refuse {
                code: RefusalCode::SurfaceIdentityUnproven,
                reason: format!("refusing blind Linux input on unproven surface: {reason}"),
            };
        }
    };

    if matches!(kind, ActionKind::InvokeMenu { .. }) {
        return match (bus_name, object_path) {
            (Some(bus_name), Some(object_path)) => LinuxDispatchPlan::AtSpiMenu { bus_name, object_path },
            _ => LinuxDispatchPlan::Refuse {
                code: RefusalCode::BackgroundUnavailable,
                reason: "menu invocation requires AT-SPI2".into(),
            },
        };
    }
    if matches!(kind, ActionKind::Input { .. })
        && (mode != DeliveryMode::Foreground || !matches!(backend, LinuxDisplayBackend::X11 { .. }
            | LinuxDisplayBackend::HeadlessVirtual { compositor: VirtualCompositor::Xvfb, .. }))
    {
        return LinuxDispatchPlan::Refuse {
            code: RefusalCode::BackgroundUnavailable,
            reason: "held input requires foreground() on X11 or Xvfb".into(),
        };
    }
    if mode == DeliveryMode::Background && matches!(kind, ActionKind::Hover { .. }) {
        let private_pointer = matches!(backend, LinuxDisplayBackend::HeadlessVirtual {
            compositor: VirtualCompositor::Xvfb, owned_virtual: true, ..
        });
        let x11 = matches!(backend, LinuxDisplayBackend::X11 { .. }
            | LinuxDisplayBackend::HeadlessVirtual { compositor: VirtualCompositor::Xvfb, .. });
        if !x11 && (bus_name.is_none() || object_path.is_none()) {
            return LinuxDispatchPlan::Refuse {
                code: RefusalCode::BackgroundUnavailable,
                reason: "Background hover requires an AT-SPI element or verified X11 window".into(),
            };
        }
        return LinuxDispatchPlan::BackgroundHover { private_pointer };
    }
    // 1. Prefer native D-Bus AT-SPI2 semantic action/value (zero Python, zero focus steal).
    if let (Some(bus), Some(path)) = (bus_name, object_path) {
        match kind {
            ActionKind::Click { button, click_count, modifiers, .. }
                if *button == MouseButton::Left
                    && *click_count == 1
                    && modifiers.is_empty()
                    && supports_atspi_action =>
            {
                return LinuxDispatchPlan::BackgroundAtSpiAction {
                    bus_name: bus,
                    object_path: path,
                    action_name: None,
                };
            }
            ActionKind::SecondaryAction { action_name, .. } if supports_atspi_action => {
                return LinuxDispatchPlan::BackgroundAtSpiAction {
                    bus_name: bus,
                    object_path: path,
                    action_name: Some(action_name.clone()),
                };
            }
            ActionKind::SetValue { .. } | ActionKind::SelectOption { .. } if supports_atspi_editable => {
                return LinuxDispatchPlan::BackgroundAtSpiSetValue { bus_name: bus, object_path: path };
            }
            _ => {}
        }
    }

    if matches!(kind, ActionKind::SetChecked { .. } | ActionKind::SetExpanded { .. } | ActionKind::SelectText { .. }) {
        return LinuxDispatchPlan::Refuse {
            code: RefusalCode::BackgroundUnavailable,
            reason: "stateful check/expand/select_text read-back is not supported on Linux".to_string(),
        };
    }
    // Nobody else uses a private Xvfb, so text is typed there with real keys, as `set_value` already is.
    let private_typing = matches!(kind, ActionKind::TypeText { .. })
        && matches!(backend, LinuxDisplayBackend::HeadlessVirtual {
            compositor: VirtualCompositor::Xvfb, owned_virtual: true, ..
        });
    if mode == DeliveryMode::Background && !private_typing
        && matches!(kind, ActionKind::TypeText { .. } | ActionKind::Paste { .. })
    {
        let (code, mut reason) = insertion_refusal();
        if !supports_atspi_editable {
            reason = "this field can't be typed into in the background; call foreground() and repeat the action".into();
        }
        return LinuxDispatchPlan::Refuse { code, reason };
    }

    if mode == DeliveryMode::Background
        && matches!(kind, ActionKind::Drag { .. })
        && matches!(backend, LinuxDisplayBackend::X11 { .. }
            | LinuxDisplayBackend::HeadlessVirtual { compositor: VirtualCompositor::Xvfb, owned_virtual: false, .. })
    {
        return LinuxDispatchPlan::BackgroundDrag;
    }

    let (button, click_count, modifiers) = extract_click_meta(kind);

    // 2. Display-backend routing.
    match backend {
        LinuxDisplayBackend::HeadlessVirtual { compositor, display, owned_virtual } => {
            if mode == DeliveryMode::Background && !*owned_virtual {
                LinuxDispatchPlan::Refuse {
                    code: RefusalCode::BackgroundUnavailable,
                    reason: "external/shared Xvfb requires foreground() or a private Xvfb (COMPUTAH_XVFB_PRIVATE=1)"
                        .to_string(),
                }
            } else {
                LinuxDispatchPlan::HeadlessVirtualInput {
                    compositor: *compositor,
                    display: display.clone(),
                    button,
                    click_count,
                    modifiers,
                }
            }
        }
        LinuxDisplayBackend::Wayland { desktop, .. } if matches!(kind, ActionKind::PressKey { .. })
            && desktop.split(':').any(|d| d.eq_ignore_ascii_case("Hyprland")) => LinuxDispatchPlan::HyprlandShortcut,
        LinuxDisplayBackend::Wayland { has_remote_desktop_portal: true, has_screencast_portal: true, .. }
            if mode == DeliveryMode::Foreground => LinuxDispatchPlan::WaylandRemoteDesktop,
        LinuxDisplayBackend::Wayland { has_libei, has_remote_desktop_portal, .. } => {
            if *has_libei && *has_remote_desktop_portal {
                LinuxDispatchPlan::WaylandLibeiPortal { window_id, button, click_count, modifiers }
            } else {
                LinuxDispatchPlan::Refuse {
                    code: RefusalCode::BackgroundUnavailable,
                    reason: "Wayland input requires foreground() and a RemoteDesktop portal grant".to_string(),
                }
            }
        }
        LinuxDisplayBackend::X11 { display, .. } => {
            if mode == DeliveryMode::Foreground {
                LinuxDispatchPlan::X11VerifiedPointer {
                    display: display.clone(),
                    window_id,
                    button,
                    click_count,
                    modifiers,
                }
            } else {
                LinuxDispatchPlan::Refuse {
                    code: RefusalCode::BackgroundUnavailable,
                    reason: "X11 pointer injection without AT-SPI2 semantic target requires foreground mode or dedicated Xvfb".to_string(),
                }
            }
        }
        LinuxDisplayBackend::Unavailable => LinuxDispatchPlan::Refuse {
            code: RefusalCode::UnsupportedPlatform,
            reason: "no X11, Wayland, or headless virtual display detected".to_string(),
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinuxCaptureMethod {
    HeadlessFramebuffer { compositor: VirtualCompositor, display: String },
    WaylandScreenCastPortal { window_id: u64 },
    X11XCompositeWindow { display: String, window_id: u64 },
}

/// Strictly choose a Linux window capture strategy; NEVER fake cropped desktop captures.
pub fn plan_linux_capture(
    backend: &LinuxDisplayBackend,
    identity: &LinuxSurfaceIdentity,
    overlapped_by_other_window: bool,
) -> Result<LinuxCaptureMethod, RefusalCode> {
    let window_id = match identity {
        LinuxSurfaceIdentity::Verified { window_id, .. } => *window_id,
        LinuxSurfaceIdentity::Unproven { .. } => {
            return Err(RefusalCode::SurfaceIdentityUnproven);
        }
    };

    match backend {
        LinuxDisplayBackend::HeadlessVirtual { compositor, display, .. } => {
            Ok(LinuxCaptureMethod::HeadlessFramebuffer { compositor: *compositor, display: display.clone() })
        }
        LinuxDisplayBackend::Wayland { has_screencast_portal, .. } => {
            if *has_screencast_portal {
                Ok(LinuxCaptureMethod::WaylandScreenCastPortal { window_id })
            } else {
                Err(RefusalCode::SurfaceIdentityUnproven)
            }
        }
        LinuxDisplayBackend::X11 { display, has_xcomposite } => {
            if *has_xcomposite || !overlapped_by_other_window {
                Ok(LinuxCaptureMethod::X11XCompositeWindow { display: display.clone(), window_id })
            } else {
                // Never return a cropped full-desktop image showing another app's pixels!
                Err(RefusalCode::SurfaceIdentityUnproven)
            }
        }
        LinuxDisplayBackend::Unavailable => Err(RefusalCode::UnsupportedPlatform),
    }
}

/// Year, month and day of a `YYYY-MM-DD` date, the form a web date field takes whatever order it shows.
#[allow(dead_code, reason = "used on macOS and Windows")]
pub(crate) fn iso_date(date: &str) -> Option<[u32; 3]> {
    let mut parts = date.trim().split('-').map(|part| part.parse::<u32>().ok());
    let [year, month, day] = [parts.next()??, parts.next()??, parts.next()??];
    (parts.next().is_none() && (1000..=9999).contains(&year) && (1..=12).contains(&month) && (1..=31).contains(&day))
        .then_some([year, month, day])
}

#[test]
fn a_date_is_year_month_day_or_nothing() {
    assert_eq!(iso_date(" 2026-02-05 "), Some([2026, 2, 5]));
    for wrong in ["05/02/2026", "2026-13-01", "2026-02", "26-02-05", "2026-02-05-1", ""] {
        assert_eq!(iso_date(wrong), None, "{wrong}");
    }
}
