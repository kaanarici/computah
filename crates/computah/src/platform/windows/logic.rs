//! Pure-Rust Windows driver logic shared between the native Windows implementation and
//! cross-platform contract tests (`tests/windows_contract.rs`).

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};

use crate::policy::{is_sensitive_field_label, plain_label};
use crate::protocol::{AppInfo, ObserveSurface, Rect, WindowInfo};
use crate::receipt::{ActionEffect, ReadbackEvidence};

/// Generic runtime host executables whose processes host arbitrary distinct desktop applications.
/// Each PID gets a unique `<exe>#<pid>` `app_id` and a window-title-derived display `name`.
pub(crate) const GENERIC_WINDOWS_RUNTIMES: &[&str] =
    &["electron.exe", "python.exe", "pythonw.exe", "javaw.exe", "java.exe", "node.exe"];

/// Win32 style constants mirrored as plain `u32` so pure-Rust policy checks run on every OS.
pub(crate) const WIN_WS_CAPTION: u32 = 0x00C0_0000;
pub(crate) const WIN_WS_DLGFRAME: u32 = 0x0040_0000;
pub(crate) const WIN_WS_POPUP: u32 = 0x8000_0000;
pub(crate) const WIN_WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
pub(crate) const WIN_WS_EX_NOACTIVATE: u32 = 0x0800_0000;

/// Sentinel BGRA pattern written into a fresh DIB before `PrintWindow` so unpainted corner pixels
/// can be distinguished from intentionally painted black pixels during overlay compositing.
pub(crate) const UNPAINTED_BGRA: [u8; 4] = [0x01, 0xfe, 0x03, 0xad];

/// Maximum number of same-PID popup overlays composited onto a single base window screenshot.
#[allow(dead_code, reason = "consumed by windows/capture.rs on target_os = windows")]
pub(crate) const MAX_CAPTURE_OVERLAYS: usize = 16;

/// Bounded retry backoff schedule (ms) after waking Chromium/Electron renderer accessibility.
pub(crate) const CHROMIUM_WARMUP_BACKOFF_MS: &[u64] = &[100, 150, 250, 350, 450];

/// Total wall-clock budget (ms) for Chromium/Electron UIA warm-up polling.
#[allow(dead_code, reason = "consumed by windows/surface.rs on target_os = windows")]
pub(crate) const CHROMIUM_WARMUP_BUDGET_MS: u64 = 1_500;

/// Maximum Euclidean center distance (in physical pixels) permitted when rebinding a stale UIA
/// element after a dynamic DOM re-render mutated its `RuntimeId`.
pub(crate) const REBIND_MAX_CENTER_DISTANCE_PX: f64 = 120.0;

/// Tighter center distance (in physical pixels) required when disambiguating among multiple
/// same-role/same-name candidates or rebinding an unlabeled control.
pub(crate) const REBIND_TIGHT_CENTER_DISTANCE_PX: f64 = 48.0;

/// Minimum separation (in physical pixels) between the closest and second-closest matching
/// candidates before disambiguating by proximity instead of failing closed.
pub(crate) const REBIND_MIN_AMBIGUITY_MARGIN_PX: f64 = 16.0;

// ---------------------------------------------------------------------------
// 1. Generic runtime disambiguation & Windows app identity
// ---------------------------------------------------------------------------

/// Split a Windows (or POSIX) executable path into `(file_name, file_stem)` without relying on
/// host-OS path separator conventions.
pub(crate) fn windows_exe_file_and_stem(path: &str) -> (Option<&str>, Option<&str>) {
    let trimmed = path.trim().trim_end_matches(['\\', '/']);
    let file = trimmed.rsplit(['\\', '/']).next().filter(|s| !s.is_empty());
    let stem = file.map(|name| match name.rfind('.') {
        Some(dot) if dot > 0 => &name[..dot],
        _ => name,
    });
    (file, stem)
}

/// True when `exe_or_path` names a generic runtime host (`electron.exe`, `python.exe`,
/// `pythonw.exe`, `javaw.exe`, `java.exe`, `node.exe`).
pub(crate) fn is_generic_windows_runtime(exe_or_path: &str) -> bool {
    let Some(file) = windows_exe_file_and_stem(exe_or_path).0 else {
        return false;
    };
    let base = strip_pid_suffix(file);
    GENERIC_WINDOWS_RUNTIMES.iter().any(|rt| base.eq_ignore_ascii_case(rt))
}

/// Strip a trailing `#<digits>` PID suffix from an `app_id` (e.g. `electron.exe#4242` ->
/// `electron.exe`) while leaving UWP AUMIDs and normal executable names untouched.
pub(crate) fn strip_pid_suffix(app_id: &str) -> &str {
    app_id
        .rsplit_once('#')
        .filter(|(head, tail)| !head.is_empty() && !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()))
        .map_or(app_id, |(head, _)| head)
}

/// Build the `CreateProcessW` command line for `launch_app_background`, preserving UWP AUMIDs and
/// stripping any `#<pid>` disambiguation suffix if passed directly.
pub(crate) fn windows_launch_command(bundle_id: &str) -> String {
    let trimmed = bundle_id.trim();
    if trimmed.contains('!') {
        format!("explorer.exe shell:AppsFolder\\{trimmed}")
    } else {
        strip_pid_suffix(trimmed).to_string()
    }
}

/// Choose the primary visible window title for a process from all its enumerated windows.
/// Prefers unowned top-level windows (`layer == 0`), non-minimized selectable windows, focused
/// windows, and larger surface area; sanitizes via `plain_label`.
pub(crate) fn select_primary_window_title(windows: &[&WindowInfo]) -> Option<String> {
    let best = windows
        .iter()
        .copied()
        .filter_map(|w| {
            let label = plain_label(&w.title, 80);
            if label.is_empty() {
                return None;
            }
            let area = (w.bounds.width.max(0.0) * w.bounds.height.max(0.0)).round() as u64;
            let key = (w.layer == 0, w.selectable && !w.minimized, w.focused, area);
            Some((key, label))
        })
        .max_by(|(ka, _), (kb, _)| ka.cmp(kb));
    best.map(|(_, label)| label)
}

/// Build the running `AppInfo` list for Windows from enumerated windows and per-PID process
/// identities (`(exe_path, creation_time)`).
///
/// - UWP / WinUI apps hosted inside `ApplicationFrameHost.exe` retain per-window `uwp:<slug>` IDs.
/// - Generic runtime hosts (`electron.exe`, `python.exe`, `pythonw.exe`, `javaw.exe`, `java.exe`,
///   `node.exe`) always emit per-PID unique `<exe>#<pid>` `app_id` and derive `name` from the
///   sanitized primary visible window title (falling back to `<exe>` when untitled), even when
///   only a single instance is running.
/// - Standard `.exe` applications (`notepad.exe`, `chrome.exe`, etc.) preserve their existing
///   `<exe>` `app_id` and executable stem `name`.
pub(crate) fn build_windows_apps<F>(windows: &[WindowInfo], identity_for_pid: F) -> Vec<AppInfo>
where
    F: Fn(u32) -> Option<(String, u64)>,
{
    let mut id_cache: HashMap<u32, Option<(String, u64)>> = HashMap::new();
    let mut grouped: BTreeMap<(u32, Option<String>), Vec<&WindowInfo>> = BTreeMap::new();

    for win in windows {
        let identity = id_cache.entry(win.pid).or_insert_with(|| identity_for_pid(win.pid));
        let exe_stem = identity.as_ref().and_then(|(path, _)| windows_exe_file_and_stem(path).1);
        let uwp_title = exe_stem
            .filter(|s| s.eq_ignore_ascii_case("ApplicationFrameHost"))
            .and_then(|_| (!win.title.is_empty()).then(|| win.title.clone()));
        grouped.entry((win.pid, uwp_title)).or_default().push(win);
    }

    let mut apps = Vec::with_capacity(grouped.len());
    let mut primary_titles: Vec<Option<String>> = Vec::with_capacity(grouped.len());
    let mut id_counts: HashMap<String, usize> = HashMap::new();
    for ((pid, uwp_title), wins) in grouped {
        let identity = id_cache.get(&pid).and_then(|v| v.as_ref());
        let code_identity = identity.map(|(path, creation)| format!("{path}@{creation}"));
        let exe_path = identity.map(|(path, _)| path.clone());
        let (exe_file, exe_stem) =
            exe_path.as_deref().map_or((None, None), windows_exe_file_and_stem);
        let primary_title = select_primary_window_title(&wins);
        let active = wins.iter().any(|w| w.focused);
        let hidden = wins.iter().all(|w| w.minimized);

        let (app_id, name) = if let Some(title) = uwp_title {
            let id = format!("uwp:{}", title.to_ascii_lowercase().replace(' ', "-"));
            (id, title)
        } else if let Some(file) = exe_file.filter(|f| is_generic_windows_runtime(f)) {
            let id = format!("{file}#{pid}");
            let display = primary_title.clone().unwrap_or_else(|| file.to_string());
            (id, display)
        } else {
            let id = exe_file.map_or_else(|| format!("pid-{pid}"), ToString::to_string);
            let display = exe_stem
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .or_else(|| primary_title.clone())
                .unwrap_or_else(|| format!("process-{pid}"));
            (id, display)
        };

        *id_counts.entry(app_id.to_ascii_lowercase()).or_insert(0) += 1;
        primary_titles.push(primary_title);
        apps.push(AppInfo { app_id, name, pid, bundle_path: exe_path, code_identity, active, hidden });
    }

    // Disambiguate colliding multi-instance executables (e.g. multiple apps sharing one custom-named
    // Electron/runtime shell binary) with `<exe>#<pid>` and their primary window title.
    for (app, title) in apps.iter_mut().zip(primary_titles) {
        if !app.app_id.starts_with("uwp:")
            && !app.app_id.contains('#')
            && id_counts.get(&app.app_id.to_ascii_lowercase()).copied().unwrap_or(0) > 1
        {
            app.app_id = format!("{}#{}", app.app_id, app.pid);
            if let Some(window_title) = title {
                app.name = window_title;
            }
        }
    }

    apps.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.app_id.cmp(&b.app_id)).then_with(|| a.pid.cmp(&b.pid)));
    apps
}

/// Resolve a user/caller query against Windows `AppInfo` entries, supporting:
/// 1. Exact `app_id` match (`electron.exe#4242`, `notepad.exe`, `uwp:calculator`)
/// 2. Exact `name` match (window-title-derived name for generic runtimes, stem for standard apps)
/// 3. Unambiguous plain `<exe>` match against `<exe>#<pid>` entries (refusing when ambiguous
///    across multiple running instances of the same runtime).
#[allow(dead_code, reason = "pure-Rust Windows app query contract helper verified in windows_contract")]
pub(crate) fn resolve_windows_app_query<'a>(apps: &'a [AppInfo], query: &str) -> Option<&'a AppInfo> {
    let q = query.trim();
    if q.is_empty() {
        return None;
    }
    if let Some(found) = apps.iter().find(|a| a.app_id.eq_ignore_ascii_case(q)) {
        return Some(found);
    }
    let by_name: Vec<&AppInfo> = apps.iter().filter(|a| a.name.eq_ignore_ascii_case(q)).collect();
    if by_name.len() == 1 {
        return Some(by_name[0]);
    }
    if !q.contains('#') {
        let by_base: Vec<&AppInfo> = apps
            .iter()
            .filter(|a| strip_pid_suffix(&a.app_id).eq_ignore_ascii_case(q))
            .collect();
        if by_base.len() == 1 {
            return Some(by_base[0]);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// 2. Popup overlay classification & BGRA composition math
// ---------------------------------------------------------------------------

/// True when two screen-space rectangles have positive overlapping area.
pub(crate) fn rects_intersect(a: Rect, b: Rect) -> bool {
    let a_right = a.x + a.width;
    let a_bottom = a.y + a.height;
    let b_right = b.x + b.width;
    let b_bottom = b.y + b.height;
    a.width > 0.0 && a.height > 0.0 && b.width > 0.0 && b.height > 0.0 && a.x < b_right && a_right > b.x && a.y < b_bottom && a_bottom > b.y
}

/// True when `class_name` is a standard Win32 transient popup/tooltip/combo/menu window class.
pub(crate) fn is_known_popup_class(class_name: &str) -> bool {
    let c = class_name.trim();
    c.eq_ignore_ascii_case("tooltips_class32")
        || c.eq_ignore_ascii_case("msctls_tooltip32")
        || c.eq_ignore_ascii_case("combolbox")
        || c == "#32768"
        || c.eq_ignore_ascii_case("sysdragimage")
}

/// Decide whether a visible, non-cloaked, same-PID window stacked above the base window should be
/// composited onto the base window capture.
///
/// Includes owned dialogs/menus/popovers (`is_owned_by_base`), standard Win32 tooltip/combo/menu
/// classes, and captionless `WS_POPUP` / `WS_EX_TOOLWINDOW` popovers, while excluding unrelated
/// sibling top-level windows with their own titlebars (`WS_CAPTION`).
pub(crate) fn is_overlay_popup_candidate(
    is_owned_by_base: bool,
    class_name: &str,
    style: u32,
    ex_style: u32,
    base_bounds: Rect,
    ov_bounds: Rect,
) -> bool {
    if !rects_intersect(base_bounds, ov_bounds) {
        return false;
    }
    if is_owned_by_base || is_known_popup_class(class_name) {
        return true;
    }
    let has_caption = (style & WIN_WS_CAPTION) == WIN_WS_CAPTION;
    let is_popup = (style & WIN_WS_POPUP) != 0;
    let is_tool = (ex_style & WIN_WS_EX_TOOLWINDOW) != 0;
    !has_caption && (is_popup || is_tool)
}

/// Composite a captured BGRA overlay buffer (`overlay_bgra`) onto a base window BGRA buffer
/// (`base_bgra`) using their virtual-desktop `Rect` coordinates and pixel buffer dimensions.
///
/// - Handles negative relative offsets (overlay extends left/above base window) and right/bottom
///   clipping safely with zero panics or integer underflow.
/// - Handles DPI scaling whenever buffer pixel dimensions differ from `Rect` dimensions.
/// - Distinguishes DWM/layered buffers (any pixel with `alpha > 0`: blends alpha, skips `a == 0`)
///   from GDI buffers (all pixels `alpha == 0`: skips pixels still matching `UNPAINTED_BGRA` and
///   copies painted pixels opaquely).
///
/// Returns the number of destination pixels written.
pub(crate) fn composite_bgra_overlay(
    base_bgra: &mut [u8],
    base_size: (u32, u32),
    base_bounds: Rect,
    overlay_bgra: &[u8],
    overlay_size: (u32, u32),
    overlay_bounds: Rect,
) -> usize {
    let (bw, bh) = base_size;
    let (ow, oh) = overlay_size;
    if bw == 0 || bh == 0 || ow == 0 || oh == 0 || base_bounds.width <= 0.0 || base_bounds.height <= 0.0 {
        return 0;
    }
    let Some(expected_base) = (bw as usize).checked_mul(bh as usize).and_then(|n| n.checked_mul(4)) else {
        return 0;
    };
    let Some(expected_ov) = (ow as usize).checked_mul(oh as usize).and_then(|n| n.checked_mul(4)) else {
        return 0;
    };
    if base_bgra.len() != expected_base || overlay_bgra.len() != expected_ov {
        return 0;
    }

    let scale_x = f64::from(bw) / base_bounds.width;
    let scale_y = f64::from(bh) / base_bounds.height;
    let dst_x0 = ((overlay_bounds.x - base_bounds.x) * scale_x).round() as i64;
    let dst_y0 = ((overlay_bounds.y - base_bounds.y) * scale_y).round() as i64;
    let dst_w = (overlay_bounds.width * scale_x).round() as i64;
    let dst_h = (overlay_bounds.height * scale_y).round() as i64;
    if dst_w <= 0 || dst_h <= 0 {
        return 0;
    }

    let clip_x0 = dst_x0.max(0);
    let clip_y0 = dst_y0.max(0);
    let clip_x1 = (dst_x0 + dst_w).min(i64::from(bw));
    let clip_y1 = (dst_y0 + dst_h).min(i64::from(bh));
    if clip_x0 >= clip_x1 || clip_y0 >= clip_y1 {
        return 0;
    }

    // Detect whether the overlay carries meaningful alpha (DWM / layered window) versus classic
    // GDI where all painted pixels have alpha == 0.
    let has_alpha = overlay_bgra
        .as_chunks::<4>()
        .0
        .iter()
        .any(|px| *px != UNPAINTED_BGRA && px[3] != 0);

    let mut written = 0usize;
    for dy in clip_y0..clip_y1 {
        let sy = (((dy - dst_y0) * i64::from(oh)) / dst_h).clamp(0, i64::from(oh) - 1) as usize;
        let dst_row = dy as usize * bw as usize;
        let src_row = sy * ow as usize;
        for dx in clip_x0..clip_x1 {
            let sx = (((dx - dst_x0) * i64::from(ow)) / dst_w).clamp(0, i64::from(ow) - 1) as usize;
            let s_idx = (src_row + sx) * 4;
            let src = [overlay_bgra[s_idx], overlay_bgra[s_idx + 1], overlay_bgra[s_idx + 2], overlay_bgra[s_idx + 3]];
            if src == UNPAINTED_BGRA {
                continue;
            }
            let d_idx = (dst_row + dx as usize) * 4;
            if has_alpha {
                let a = u16::from(src[3]);
                if a == 0 {
                    continue;
                }
                if a == 255 {
                    base_bgra[d_idx] = src[0];
                    base_bgra[d_idx + 1] = src[1];
                    base_bgra[d_idx + 2] = src[2];
                    base_bgra[d_idx + 3] = 255;
                } else {
                    let inv = 255 - a;
                    // Support both premultiplied DWM pixels (channel <= alpha) and straight alpha.
                    let premul = src[0] <= src[3] && src[1] <= src[3] && src[2] <= src[3];
                    for ch in 0..3 {
                        let dst_c = u16::from(base_bgra[d_idx + ch]);
                        let src_c = u16::from(src[ch]);
                        let blended = if premul {
                            src_c + (dst_c * inv + 127) / 255
                        } else {
                            (src_c * a + dst_c * inv + 127) / 255
                        };
                        base_bgra[d_idx + ch] = blended.min(255) as u8;
                    }
                    base_bgra[d_idx + 3] = 255;
                }
            } else {
                base_bgra[d_idx] = src[0];
                base_bgra[d_idx + 1] = src[1];
                base_bgra[d_idx + 2] = src[2];
                base_bgra[d_idx + 3] = 255;
            }
            written += 1;
        }
    }
    written
}

// ---------------------------------------------------------------------------
// 3. Owned modal/floating dialog surfacing & default window selection
// ---------------------------------------------------------------------------

/// Metadata for a visible same-PID window candidate considered during default window selection.
#[derive(Debug, Clone)]
pub(crate) struct WindowCandidate {
    pub(crate) window_id: u64,
    pub(crate) layer: i32,
    pub(crate) selectable: bool,
    pub(crate) focused: bool,
    pub(crate) enabled: bool,
    pub(crate) owner_disabled: bool,
    pub(crate) is_dialog_like: bool,
    pub(crate) is_noise_strip: bool,
    pub(crate) z_index: usize,
}

/// Raw Win32 style and geometry inputs used to classify a window as a viewable dialog or noise strip.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WindowStyleInfo<'a> {
    pub(crate) layer: i32,
    pub(crate) title: &'a str,
    pub(crate) class_name: &'a str,
    pub(crate) style: u32,
    pub(crate) ex_style: u32,
    pub(crate) bounds: Rect,
    pub(crate) focused: bool,
    pub(crate) owner_disabled: bool,
}

/// True when an enumerated owned window is a sub-8px untitled ghost HWND that should be excluded
/// from `list_windows` altogether.
pub(crate) fn is_tiny_ghost_window(owned: bool, title: &str, bounds: Rect) -> bool {
    owned && title.trim().is_empty() && (bounds.width < 8.0 || bounds.height < 8.0)
}

/// Classify a Win32 window's styles and dimensions into `(is_dialog_like, is_noise_strip)` for
/// default observation selection.
pub(crate) fn classify_window_style(info: WindowStyleInfo<'_>) -> (bool, bool) {
    if is_known_popup_class(info.class_name) {
        return (false, true);
    }
    let has_title = !info.title.trim().is_empty();
    let has_caption = (info.style & WIN_WS_CAPTION) == WIN_WS_CAPTION;
    let has_dlgframe = (info.style & WIN_WS_DLGFRAME) != 0;
    let is_std_dialog = info.class_name.trim() == "#32770";
    let is_tool = (info.ex_style & WIN_WS_EX_TOOLWINDOW) != 0;
    let is_noactivate = (info.ex_style & WIN_WS_EX_NOACTIVATE) != 0;

    if info.layer == 0 {
        let tiny_untitled = !has_title && (info.bounds.width < 48.0 || info.bounds.height < 32.0);
        return (false, tiny_untitled);
    }

    // Owned window (`layer != 0`): filter out tiny helpers, non-activating HUDs, and tool strips
    // unless the window is an active modal disabling its owner.
    if info.bounds.width < 120.0 || info.bounds.height < 80.0 {
        return (false, true);
    }
    if is_noactivate && !info.owner_disabled {
        return (false, true);
    }
    if is_tool
        && !info.owner_disabled
        && (!(is_std_dialog || has_dlgframe || has_caption) || info.bounds.width < 160.0 || info.bounds.height < 100.0)
    {
        return (false, true);
    }

    let is_dialog_like = info.owner_disabled
        || is_std_dialog
        || has_dlgframe
        || has_caption
        || (info.focused && has_title)
        || (has_title && info.bounds.width >= 160.0 && info.bounds.height >= 100.0);

    (is_dialog_like, !is_dialog_like)
}

/// Select the default target window for `observe` / foreground activation when the caller did not
/// pin an explicit `window_id`.
///
/// - For `ObserveSurface::Menubar`, prefers the primary `layer == 0` window (modal dialogs do not
///   host the application menubar).
/// - For `ObserveSurface::Window` and transient surfaces:
///   1. Active owned modal dialogs (`layer != 0`, `enabled`, `is_dialog_like`, `owner_disabled`)
///      win over their disabled parent even when the app is unfocused in the background.
///   2. Focused owned dialogs (`layer != 0`, `enabled`, `is_dialog_like`, `focused`) win over an
///      unfocused parent.
///   3. Focused primary (`layer == 0`) windows win over unfocused modeless floating windows.
///   4. Viewable owned dialogs stacked above the primary window (`z_index < parent.z_index`) win
///      over an obscured parent (covering toolkits that show modal dialogs without calling
///      `EnableWindow(parent, FALSE)`).
///   5. Ghost windows, tooltips, menus, and tool strips (`is_noise_strip`) are never promoted.
pub(crate) fn select_default_window(candidates: &[WindowCandidate], surface: ObserveSurface) -> Option<u64> {
    if surface == ObserveSurface::Menubar {
        return candidates
            .iter()
            .filter(|c| c.selectable && c.layer == 0 && !c.is_noise_strip)
            .max_by_key(|c| (c.focused, Reverse(c.z_index)))
            .or_else(|| candidates.iter().find(|c| c.selectable && c.layer == 0))
            .or_else(|| candidates.iter().find(|c| c.selectable))
            .map(|c| c.window_id);
    }

    let eligible: Vec<&WindowCandidate> =
        candidates.iter().filter(|c| c.selectable && !c.is_noise_strip).collect();

    // Tier 1: Active modal dialog whose owner window is disabled (works in background too!).
    if let Some(modal) = eligible
        .iter()
        .copied()
        .filter(|c| c.layer != 0 && c.is_dialog_like && c.enabled && c.owner_disabled)
        .max_by_key(|c| (c.focused, Reverse(c.z_index)))
    {
        return Some(modal.window_id);
    }

    // Tier 2: Focused owned dialog.
    if let Some(dialog) = eligible
        .iter()
        .copied()
        .filter(|c| c.layer != 0 && c.is_dialog_like && c.enabled && c.focused)
        .max_by_key(|c| Reverse(c.z_index))
    {
        return Some(dialog.window_id);
    }

    // Tier 3: Focused primary top-level window (still enabled).
    if let Some(primary) = eligible
        .iter()
        .copied()
        .filter(|c| c.layer == 0 && c.enabled && c.focused)
        .max_by_key(|c| Reverse(c.z_index))
    {
        return Some(primary.window_id);
    }

    // Best primary top-level window (by enabled, then topmost Z-order).
    let best_primary = eligible
        .iter()
        .copied()
        .filter(|c| c.layer == 0)
        .max_by_key(|c| (c.enabled, Reverse(c.z_index)));

    // Tier 4: Viewable owned dialog stacked above the best primary window (or when no primary exists,
    // or when the primary window is disabled).
    let best_dialog = eligible
        .iter()
        .copied()
        .filter(|c| c.layer != 0 && c.is_dialog_like && c.enabled)
        .max_by_key(|c| Reverse(c.z_index));

    if let Some(dialog) = best_dialog {
        let promote = match best_primary {
            None => true,
            Some(primary) => !primary.enabled || dialog.z_index < primary.z_index,
        };
        if promote {
            return Some(dialog.window_id);
        }
    }

    if let Some(primary) = best_primary {
        return Some(primary.window_id);
    }

    candidates.iter().find(|c| c.selectable).map(|c| c.window_id)
}

// ---------------------------------------------------------------------------
// 4. Stale UIA element semantic rebind (fail-closed)
// ---------------------------------------------------------------------------

/// Normalize a UIA element name for stale-element rebinding and option matching: strip control
/// characters, trim edges, collapse internal whitespace, and lowercase ASCII.
pub(crate) fn normalize_uia_name(raw: &str) -> String {
    let cleaned = plain_label(raw, 256);
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase()
}

/// Snapshot identity of a previously observed element used for stale-element fallback rebinding.
#[derive(Debug, Clone)]
pub(crate) struct RebindTarget {
    pub(crate) control_type: i32,
    pub(crate) name: String,
    pub(crate) automation_id: String,
    pub(crate) bounds: Option<Rect>,
    pub(crate) is_password: bool,
}

/// Candidate live element found inside the pinned window during bounded BFS fallback.
#[derive(Debug, Clone)]
pub(crate) struct RebindCandidate {
    pub(crate) control_type: i32,
    pub(crate) name: String,
    pub(crate) automation_id: String,
    pub(crate) bounds: Option<Rect>,
    pub(crate) is_password: bool,
    pub(crate) is_offscreen: bool,
    pub(crate) is_input_role: bool,
    pub(crate) is_writable_value: bool,
}

fn rect_center(r: Rect) -> (f64, f64) {
    (r.x + r.width * 0.5, r.y + r.height * 0.5)
}

fn center_distance(a: Rect, b: Rect) -> f64 {
    let (ax, ay) = rect_center(a);
    let (bx, by) = rect_center(b);
    (ax - bx).hypot(ay - by)
}

fn rect_iou(a: Rect, b: Rect) -> f64 {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = (a.x + a.width).min(b.x + b.width);
    let y1 = (a.y + a.height).min(b.y + b.height);
    if x1 <= x0 || y1 <= y0 {
        return 0.0;
    }
    let inter = (x1 - x0) * (y1 - y0);
    let union = a.width * a.height + b.width * b.height - inter;
    if union <= 0.0 { 0.0 } else { inter / union }
}

/// Choose at most one safe stale-element rebind candidate index from `candidates` within the
/// pinned window. Fails closed (`None`) on:
/// - Password or sensitive targets/candidates
/// - Offscreen candidates
/// - Control-type mismatch
/// - Conflicting non-empty `AutomationId`
/// - Out-of-range bounds drift
/// - Ambiguous multiple matches without clear bounds proximity winner
pub(crate) fn select_rebind_candidate(target: &RebindTarget, candidates: &[RebindCandidate]) -> Option<usize> {
    if target.is_password {
        return None;
    }
    let want_name = normalize_uia_name(&target.name);
    let want_auto_id = target.automation_id.trim();
    let has_name = !want_name.is_empty();
    let has_auto_id = !want_auto_id.is_empty();

    if !has_name && !has_auto_id && target.bounds.is_none() {
        return None;
    }

    let mut matched: Vec<(usize, bool, f64)> = Vec::new();
    for (idx, cand) in candidates.iter().enumerate() {
        if cand.is_password || cand.is_offscreen || cand.control_type != target.control_type {
            continue;
        }
        let cand_raw_name = plain_label(&cand.name, 256);
        if is_sensitive_field_label(&cand_raw_name) && (cand.is_input_role || cand.is_writable_value) {
            continue;
        }

        let cand_auto_id = cand.automation_id.trim();
        let auto_id_exact = has_auto_id && !cand_auto_id.is_empty() && cand_auto_id == want_auto_id;
        if has_auto_id && !cand_auto_id.is_empty() && cand_auto_id != want_auto_id {
            continue;
        }

        let cand_name = normalize_uia_name(&cand.name);
        if has_name {
            if cand_name != want_name {
                continue;
            }
        } else if !has_auto_id && !cand_name.is_empty() {
            // Unlabeled target must not jump onto an unrelated named control.
            continue;
        }

        let dist = match (target.bounds, cand.bounds) {
            (Some(tb), Some(cb)) => {
                let d = center_distance(tb, cb);
                if !has_name && !auto_id_exact {
                    // Unlabeled control without AutomationId requires tight geometric overlap.
                    if d > 12.0 || rect_iou(tb, cb) < 0.5 {
                        continue;
                    }
                } else if d > REBIND_MAX_CENTER_DISTANCE_PX {
                    continue;
                }
                d
            }
            (Some(_), None) => {
                // Target had onscreen bounds, candidate lost bounds: only accept if AutomationId matches.
                if !auto_id_exact {
                    continue;
                }
                0.0
            }
            (None, _) => {
                if !has_name && !auto_id_exact {
                    continue;
                }
                0.0
            }
        };

        matched.push((idx, auto_id_exact, dist));
    }

    match matched.as_slice() {
        [] => None,
        [(only, _, _)] => Some(*only),
        _ => {
            // Prefer exact AutomationId matches when only one has it.
            let auto_exact: Vec<(usize, f64)> =
                matched.iter().filter(|(_, exact, _)| *exact).map(|&(i, _, d)| (i, d)).collect();
            if auto_exact.len() == 1 {
                return Some(auto_exact[0].0);
            }
            // Otherwise disambiguate only if target had bounds and the nearest candidate is tightly
            // aligned and clearly separated from the runner-up.
            target.bounds?;
            let mut by_dist: Vec<(usize, f64)> = matched.into_iter().map(|(i, _, d)| (i, d)).collect();
            by_dist.sort_by(|a, b| a.1.total_cmp(&b.1));
            let (best_idx, best_dist) = by_dist[0];
            let (_, second_dist) = by_dist[1];
            if best_dist <= REBIND_TIGHT_CENTER_DISTANCE_PX
                && (second_dist - best_dist >= REBIND_MIN_AMBIGUITY_MARGIN_PX
                    || (best_dist > 0.0 && second_dist >= best_dist * 2.0))
            {
                Some(best_idx)
            } else {
                None
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 5. Chromium/Electron UIA warm-up & ComboBox / ValuePattern read-back
// ---------------------------------------------------------------------------

/// True when an observed UIA tree already contains a populated web `document` subtree.
pub(crate) fn has_populated_document(nodes: &[crate::tree::AxNode]) -> bool {
    nodes.iter().any(|n| n.role == "document" && !n.children.is_empty())
}

/// Decide whether a Chromium/Electron/WebView2 window needs an accessibility wake + bounded poll.
/// Triggers on the first walk whenever no populated `document` is present, OR on subsequent walks
/// if the window still exposes only a bare root/titlebar shell (`<= 8` nodes and no document).
pub(crate) fn chromium_needs_warmup(
    is_first_walk: bool,
    surface: ObserveSurface,
    root_children_cached: bool,
    is_chromium: bool,
    nodes: &[crate::tree::AxNode],
) -> bool {
    if surface != ObserveSurface::Window || !root_children_cached || !is_chromium {
        return false;
    }
    if has_populated_document(nodes) {
        return false;
    }
    is_first_walk || nodes.len() <= 8
}

/// Case-insensitive, whitespace-normalized match for ComboBox option labels.
pub(crate) fn option_label_matches(candidate: &str, wanted: &str) -> bool {
    let want = normalize_uia_name(wanted);
    !want.is_empty() && normalize_uia_name(candidate) == want
}

fn values_match_with_newlines(actual: &str, expected: &str) -> bool {
    actual == expected || actual.replace("\r\n", "\n") == expected.replace("\r\n", "\n")
}

/// Evaluate immediate UIA `ValuePattern` read-back after `SetValue`.
///
/// - Confirmed when read-back matches `expected` (allowing Win32 `\r\n` <-> `\n` normalization),
///   even if the UIA provider returned an error HRESULT despite applying the edit.
/// - `SuspectedNoop` when read-back returned a value that does not match `expected` (including
///   when the field stayed unchanged at `before`).
/// - `Unverifiable` when read-back is unavailable after a successful `SetValue`.
/// - Propagates `write_error` when the write failed and read-back did not prove the value landed.
pub(crate) fn evaluate_value_pattern_readback(
    element_id: u32,
    expected: &str,
    observed: Option<&str>,
    write_error: Option<ActionEffect>,
) -> ActionEffect {
    match observed {
        Some(actual) if values_match_with_newlines(actual, expected) => {
            ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
                element_id,
                observed_value: actual.to_string(),
                expected_value: Some(expected.to_string()),
            })
        }
        Some(_) => {
            if let Some(err) = write_error {
                err
            } else {
                ActionEffect::suspected_noop("UIA value did not match expected text")
            }
        }
        None => write_error.unwrap_or_else(|| ActionEffect::unverifiable("UIA value read-back unavailable")),
    }
}

/// Splice `replacement` into `full` over the inclusive-start, exclusive-end Unicode scalar range
/// `[start_chars, end_chars)`. Returns `None` if bounds are invalid or out of range.
#[allow(dead_code, reason = "consumed by windows/uia.rs on target_os = windows and tested cross-platform")]
pub(crate) fn splice_char_range(
    full: &str,
    start_chars: usize,
    end_chars: usize,
    replacement: &str,
) -> Option<String> {
    if start_chars > end_chars {
        return None;
    }
    let char_count = full.chars().count();
    if end_chars > char_count {
        return None;
    }
    let start_byte = if start_chars == char_count {
        full.len()
    } else {
        full.char_indices().nth(start_chars)?.0
    };
    let end_byte = if end_chars == char_count {
        full.len()
    } else {
        full.char_indices().nth(end_chars)?.0
    };
    let mut out = String::with_capacity(full.len() - (end_byte - start_byte) + replacement.len());
    out.push_str(&full[..start_byte]);
    out.push_str(replacement);
    out.push_str(&full[end_byte..]);
    Some(out)
}
