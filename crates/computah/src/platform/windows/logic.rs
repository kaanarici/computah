//! Pure-Rust Windows driver logic shared between the native Windows implementation and
//! cross-platform contract tests (`tests/windows_contract.rs`).

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use crate::policy::{is_sensitive_field_label, plain_label};
use crate::protocol::{AppInfo, ObserveSurface, Rect, WindowInfo};
use crate::receipt::{ActionEffect, ReadbackEvidence, TextWant, text_readback};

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
#[allow(dead_code, reason = "consumed by windows/uia.rs on target_os = windows and tested cross-platform")]
pub(crate) const WIN_ES_PASSWORD: u32 = 0x0020;
#[allow(dead_code, reason = "consumed by windows/uia.rs on target_os = windows and tested cross-platform")]
pub(crate) const WIN_ES_READONLY: u32 = 0x0800;

/// Win11 invisible DWM shadow border & fractional-DPI rounding tolerance (physical pixels).
#[allow(dead_code, reason = "consumed by windows/uia.rs on target_os = windows and tested cross-platform")]
pub(crate) const DWM_BORDER_TOLERANCE_PX: f64 = 4.0;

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
/// One process in a parent chain, as `computah --process-ancestors` prints it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProcessLink {
    pub(crate) pid: u32,
    pub(crate) ppid: u32,
    pub(crate) name: String,
    pub(crate) exe: Option<String>,
}

/// `start` and its parents, nearest first, at most 24 deep. `parent_of(pid)` gives the parent PID and exe file name
/// from a process snapshot; `image_path(pid)` the full path when the process can be opened.
pub(crate) fn ancestor_chain(
    start: u32,
    parent_of: impl Fn(u32) -> Option<(u32, String)>,
    image_path: impl Fn(u32) -> Option<String>,
) -> Vec<ProcessLink> {
    let mut chain: Vec<ProcessLink> = Vec::new();
    let mut pid = start;
    while chain.len() < 24 && pid != 0 && !chain.iter().any(|link| link.pid == pid) {
        let Some((ppid, name)) = parent_of(pid) else { break };
        chain.push(ProcessLink { pid, ppid, name, exe: image_path(pid) });
        pid = ppid;
    }
    chain
}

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

fn quote_windows_arg(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut slashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => slashes += 1,
            '"' => { out.extend(std::iter::repeat_n('\\', slashes * 2 + 1)); out.push('"'); slashes = 0; }
            _ => { out.extend(std::iter::repeat_n('\\', slashes)); slashes = 0; out.push(ch); }
        }
    }
    out.extend(std::iter::repeat_n('\\', slashes * 2));
    out.push('"');
    out
}

fn strip_windows_verbatim_prefix(path: &str) -> std::borrow::Cow<'_, str> {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\").filter(|r| r.len() + 2 < 260) {
        return std::borrow::Cow::Owned(format!(r"\\{rest}"));
    }
    if let Some(rest) = path.strip_prefix(r"\\?\") {
        let b = rest.as_bytes();
        if (3..260).contains(&b.len()) && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' {
            return std::borrow::Cow::Borrowed(rest);
        }
    }
    std::borrow::Cow::Borrowed(path)
}

/// Build a `CreateProcessW` command line from `base_cmd` and Win32-quoted document paths
/// (`CommandLineToArgvW` rules, normalizing short `\\?\` prefixes from `std::fs::canonicalize`).
pub(crate) fn windows_open_documents_command(base_cmd: &str, paths: &[String]) -> String {
    let base = base_cmd.trim();
    let is_multi_token = base.split_once([' ', '\t']).is_some_and(|(first, _)| {
        let lower = first.to_ascii_lowercase();
        lower.ends_with(".exe") || lower.ends_with(".bin") || lower.ends_with(".com")
    });
    let mut cmd = if !base.is_empty() && !base.starts_with('"') && base.contains([' ', '\t']) && !is_multi_token {
        quote_windows_arg(base)
    } else {
        base.to_string()
    };
    for path in paths {
        if !cmd.is_empty() { cmd.push(' '); }
        cmd.push_str(&quote_windows_arg(&strip_windows_verbatim_prefix(path)));
    }
    cmd
}

/// Resolve the base executable/command and matching running PIDs for `open_documents_background`.
pub(crate) fn resolve_windows_open_target(apps: &[AppInfo], bundle_id: &str) -> (String, Vec<u32>) {
    let (want, want_base) = (bundle_id.trim(), strip_pid_suffix(bundle_id.trim()));
    fn exe_of(a: &AppInfo) -> Option<&str> { a.bundle_path.as_deref().map(str::trim).filter(|p| !p.is_empty()) }
    let running_pids = apps
        .iter()
        .filter(|a| a.app_id.eq_ignore_ascii_case(want) || strip_pid_suffix(&a.app_id).eq_ignore_ascii_case(want_base) || a.name.eq_ignore_ascii_case(want))
        .map(|a| a.pid)
        .collect();
    let base = apps
        .iter()
        .find_map(|a| a.app_id.eq_ignore_ascii_case(want).then(|| exe_of(a)).flatten())
        .or_else(|| apps.iter().find_map(|a| strip_pid_suffix(&a.app_id).eq_ignore_ascii_case(want_base).then(|| exe_of(a)).flatten()))
        .or_else(|| apps.iter().find_map(|a| a.name.eq_ignore_ascii_case(want).then(|| exe_of(a)).flatten()))
        .map_or_else(|| windows_launch_command(bundle_id), str::to_string);
    (base, running_pids)
}

/// Split a Windows command line the way `CommandLineToArgvW` does for arguments after argv[0].
pub(crate) fn split_windows_command_line(line: &str) -> Vec<String> {
    let (mut args, mut cur, mut quoted, mut slashes, mut started) = (Vec::new(), String::new(), false, 0usize, false);
    for c in line.chars() {
        match c {
            '\\' => slashes += 1,
            '"' => {
                cur.extend(std::iter::repeat_n('\\', slashes / 2));
                if slashes % 2 == 1 { cur.push('"') } else { quoted = !quoted }
                slashes = 0;
                started = true;
            }
            ' ' | '\t' if !quoted => {
                cur.extend(std::iter::repeat_n('\\', slashes));
                slashes = 0;
                if started || !cur.is_empty() {
                    args.push(std::mem::take(&mut cur));
                }
                started = false;
            }
            _ => {
                cur.extend(std::iter::repeat_n('\\', slashes));
                slashes = 0;
                cur.push(c);
            }
        }
    }
    cur.extend(std::iter::repeat_n('\\', slashes));
    if started || !cur.is_empty() {
        args.push(cur);
    }
    args
}

fn package_name_at(app: &std::path::Path) -> Option<String> {
    let dir = if app.is_dir() { app } else { app.parent().filter(|_| app.is_file())? };
    let pkg = dir.join("package.json");
    if std::fs::metadata(&pkg).ok().is_none_or(|m| !m.is_file() || m.len() > 32 * 1024) {
        return None;
    }
    let parsed: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(pkg).ok()?).ok()?;
    let name = parsed.get("productName").or_else(|| parsed.get("name")).and_then(serde_json::Value::as_str)?;
    let name = plain_label(name, 80);
    (!name.is_empty() && !name.eq_ignore_ascii_case("electron")).then_some(name)
}

/// Sanitize a Win32 PE `FileDescription` / `ProductName` string, filtering out empty strings,
/// generic runtime names, and Windows OS suite boilerplate.
#[allow(dead_code, reason = "called on Windows from platform::windows::mod and tested cross-platform")]
pub(crate) fn sanitize_pe_product_name(raw: &str) -> Option<String> {
    let name = plain_label(raw, 80);
    if name.is_empty() || is_generic_windows_runtime(&name) || name.eq_ignore_ascii_case("electron") {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    if lower.contains("windows") && lower.contains("operating system") {
        return None;
    }
    Some(name)
}

/// Product name (`productName`, else `name`) of an unpacked or bundled Electron app on Windows:
/// 1. `<exe_dir>/resources/app/package.json` (when no `resources/app.asar` bundle is present),
/// 2. the first command-line path argument (absolute, or relative to `cwd`) pointing at an app dir/file,
/// 3. `<app_dir>/package.json` when `exe_path` sits inside `<app_dir>/node_modules/electron/dist/`.
pub(crate) fn electron_product_name_with_context(
    command_line: Option<&str>,
    exe_path: Option<&str>,
    cwd: Option<&std::path::Path>,
) -> Option<String> {
    if let Some(exe) = exe_path.map(std::path::Path::new).and_then(std::path::Path::parent) {
        let resources = exe.join("resources");
        if !resources.join("app.asar").is_file() {
            let bundled = resources.join("app");
            if bundled.is_dir()
                && let Some(name) = package_name_at(&bundled)
            {
                return Some(name);
            }
        }
    }
    if let Some(cmd) = command_line {
        let args = split_windows_command_line(cmd);
        let found = args.iter().skip(1).filter(|a| !a.is_empty() && !a.starts_with('-')).find_map(|arg| {
            let p = std::path::Path::new(arg);
            if p.is_absolute() {
                package_name_at(p)
            } else {
                cwd.and_then(|base| package_name_at(&base.join(p)))
            }
        });
        if found.is_some() {
            return found;
        }
    }
    // `npm start` / `npx electron .` runs `<app_dir>/node_modules/electron/dist/electron.exe`.
    if let Some(dist_dir) = exe_path.map(std::path::Path::new).and_then(std::path::Path::parent)
        && dist_dir.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("dist"))
        && let Some(electron_dir) = dist_dir.parent()
        && electron_dir.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("electron"))
        && let Some(nm_dir) = electron_dir.parent()
        && nm_dir.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("node_modules"))
        && let Some(app_dir) = nm_dir.parent()
    {
        return package_name_at(app_dir);
    }
    None
}

/// Product name (`productName`, else `name`) of the unpacked Electron app an `electron.exe` command line
/// runs: the first absolute path argument that is the app directory or a file in it.
#[allow(dead_code, reason = "convenience wrapper tested in logic::tests")]
pub(crate) fn electron_product_name(command_line: &str) -> Option<String> {
    electron_product_name_with_context(Some(command_line), None, None)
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
///   `node.exe`) always emit per-PID unique `<exe>#<pid>` `app_id`, even for a single instance. `name` is
///   an unpacked Electron app's `package.json` product name, else the sanitized primary visible window
///   title, else `<exe>`.
/// - Standard `.exe` applications (`notepad.exe`, `chrome.exe`, etc.) preserve their existing
///   `<exe>` `app_id` and executable stem `name`.
pub(crate) fn build_windows_apps<F, P>(windows: &[WindowInfo], identity_for_pid: F, product_for_pid: P) -> Vec<AppInfo>
where
    F: Fn(u32) -> Option<(String, u64)>,
    P: Fn(u32) -> Option<String>,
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
    let mut electron_slugs: Vec<Option<String>> = Vec::with_capacity(grouped.len());
    let mut id_counts: HashMap<String, usize> = HashMap::new();
    let mut slug_counts: HashMap<String, usize> = HashMap::new();
    for ((pid, uwp_title), wins) in grouped {
        let identity = id_cache.get(&pid).and_then(|v| v.as_ref());
        let code_identity = identity.map(|(path, creation)| format!("{path}@{creation}"));
        let exe_path = identity.map(|(path, _)| path.clone());
        let (exe_file, exe_stem) =
            exe_path.as_deref().map_or((None, None), windows_exe_file_and_stem);
        let primary_title = select_primary_window_title(&wins);
        let active = wins.iter().any(|w| w.focused);
        let hidden = wins.iter().all(|w| w.minimized);
        let mut electron_slug = None;

        let (app_id, name) = if let Some(title) = uwp_title {
            let id = format!("uwp:{}", title.to_ascii_lowercase().replace(' ', "-"));
            (id, title)
        } else if let Some(file) = exe_file.filter(|f| is_generic_windows_runtime(f)) {
            let product = file.eq_ignore_ascii_case("electron.exe").then(|| product_for_pid(pid)).flatten();
            if let Some(prod) = product {
                let slug: String = prod
                    .to_ascii_lowercase()
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                    .collect::<String>()
                    .split('-')
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join("-");
                if !slug.is_empty() {
                    *slug_counts.entry(slug.clone()).or_insert(0) += 1;
                    electron_slug = Some(slug.clone());
                }
                let id = if slug.is_empty() { format!("{file}#{pid}") } else { format!("{slug}#{pid}") };
                (id, prod)
            } else {
                let display = primary_title.clone().unwrap_or_else(|| file.to_string());
                (format!("{file}#{pid}"), display)
            }
        } else if exe_file.is_some_and(|f| f.eq_ignore_ascii_case("soffice.bin") || f.eq_ignore_ascii_case("soffice.exe")) {
            let component = primary_title.as_deref().and_then(|t| {
                ["LibreOffice Calc", "LibreOffice Writer", "LibreOffice Impress", "LibreOffice Draw", "LibreOffice Base", "LibreOffice Math"]
                    .into_iter()
                    .find(|p| t.to_ascii_lowercase().contains(&p.to_ascii_lowercase()))
            });
            ("libreoffice".to_string(), component.unwrap_or("LibreOffice").to_string())
        } else {
            let id = exe_file.map_or_else(|| format!("pid-{pid}"), ToString::to_string);
            let pe_name = product_for_pid(pid).and_then(|p| sanitize_pe_product_name(&p));
            let display = pe_name
                .or_else(|| exe_stem.filter(|s| !s.is_empty()).map(ToString::to_string))
                .or_else(|| primary_title.clone())
                .unwrap_or_else(|| format!("process-{pid}"));
            (id, display)
        };

        *id_counts.entry(app_id.to_ascii_lowercase()).or_insert(0) += 1;
        primary_titles.push(primary_title);
        electron_slugs.push(electron_slug);
        apps.push(AppInfo { app_id, name, pid, bundle_path: exe_path, code_identity, active, hidden });
    }

    // Disambiguate colliding multi-instance executables (and multiple Electron processes sharing
    // one multi-mode package.json) with `#pid` and their primary window title.
    for ((app, title), slug) in apps.iter_mut().zip(primary_titles).zip(electron_slugs) {
        if !app.app_id.starts_with("uwp:")
            && !app.app_id.contains('#')
            && id_counts.get(&app.app_id.to_ascii_lowercase()).copied().unwrap_or(0) > 1
        {
            app.app_id = format!("{}#{}", app.app_id, app.pid);
            if let Some(window_title) = title {
                app.name = window_title;
            }
        } else if let Some(s) = slug
            && slug_counts.get(&s).copied().unwrap_or(0) > 1
            && let Some(window_title) = title
        {
            app.name = window_title;
        }
    }

    apps.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.app_id.cmp(&b.app_id)).then_with(|| a.pid.cmp(&b.pid)));
    apps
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

    // Owned window (`layer != 0`): active modals disabling their owner remain eligible unless
    // degenerate sub-minimum strips; other tiny helpers, non-activating HUDs, and tool strips
    // are filtered out as noise.
    let (min_w, min_h) = if info.owner_disabled { (48.0, 32.0) } else { (120.0, 80.0) };
    if info.bounds.width < min_w || info.bounds.height < min_h {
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

/// Choose the target window for `observe_surface_tree`:
/// - When `explicit_window` is true and `requested == Some(id)`, strictly require `id` to be
///   present (returning `None` -> fail-closed `SurfaceIdentityUnproven` if it closed/vanished).
/// - When `!explicit_window`:
///   - If `requested == Some(id)` is still present and selectable, keep it unless it is disabled
///     while an active owned dialog is open (for non-menubar surfaces), in which case surface the
///     dialog via `select_default_window`.
///   - If `requested == Some(id)` is no longer present or selectable (e.g., an owned modal dialog
///     just dismissed), fall back cleanly to `select_default_window(candidates, surface)`.
pub(crate) fn select_observe_window(
    candidates: &[WindowCandidate],
    requested: Option<u64>,
    explicit_window: bool,
    surface: ObserveSurface,
) -> Option<u64> {
    if explicit_window && let Some(id) = requested {
        return candidates.iter().find(|c| c.window_id == id).map(|c| c.window_id);
    }
    if let Some(id) = requested
        && let Some(cand) =
            candidates.iter().find(|c| c.window_id == id && c.selectable && (!c.is_noise_strip || c.owner_disabled))
    {
        let blocked_by_modal = surface != ObserveSurface::Menubar
            && !cand.enabled
            && candidates.iter().any(|c| {
                c.window_id != id
                    && c.selectable
                    && !c.is_noise_strip
                    && c.layer != 0
                    && c.is_dialog_like
                    && c.enabled
            });
        if !blocked_by_modal {
            return Some(cand.window_id);
        }
    }
    select_default_window(candidates, surface)
}

/// Pick a one-shot fallback window when an implicitly chosen `failed_window_id` closes or
/// invalidates mid-observe (for example, an owned modal dialog closing during `ElementFromHandle`).
/// Always returns `None` when `explicit_window` is true so explicit pins stay strictly fail-closed.
pub(crate) fn select_fallback_observe_window(
    candidates: &[WindowCandidate],
    failed_window_id: u64,
    explicit_window: bool,
    surface: ObserveSurface,
) -> Option<u64> {
    if explicit_window {
        return None;
    }
    let remaining: Vec<WindowCandidate> =
        candidates.iter().filter(|c| c.window_id != failed_window_id).cloned().collect();
    select_default_window(&remaining, surface)
}

/// Classification of the immediate raw UIA parent of an element returned directly by
/// `ElementFromHandle(target_hwnd)` when its own `NativeWindowHandle` property is null.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowRootParentKind {
    /// Raw parent is the UIA desktop root (`GetRootElement`) or absent.
    DesktopOrNone,
    /// Raw parent belongs to a verified same-PID window that owns `target_hwnd` (`GW_OWNER`).
    SamePidOwnerWindow,
    /// Raw parent is an unrelated window or belongs to a different process.
    Other,
}

/// Verify identity of a UIA window root element returned directly by `ElementFromHandle(target_hwnd)`.
///
/// - Always fails closed if `target_hwnd` is null, no longer owned by the target PID, or if the
///   element's live PID does not match the target PID / UWP core PID.
/// - When the element reports a non-null native HWND, it must belong to the target PID and match
///   `target_hwnd` directly or via `GetAncestor(native, GA_ROOT)`.
/// - When a custom UIA provider or owned dialog omits `NativeWindowHandle` (null), accept only if
///   `target_hwnd` and the element's live PID are verified and its raw UIA parent is either the
///   Desktop or its verified same-PID `GW_OWNER` window.
#[allow(clippy::too_many_arguments, reason = "explicit Win32/UIA identity predicates")]
pub(crate) fn window_root_identity_valid(
    target_hwnd: u64,
    target_hwnd_owned_by_pid: bool,
    element_pid_matches: bool,
    element_native_hwnd: Option<u64>,
    element_native_owned_by_pid: bool,
    element_native_ga_root: Option<u64>,
    raw_parent_kind: WindowRootParentKind,
) -> bool {
    if target_hwnd == 0 || !target_hwnd_owned_by_pid || !element_pid_matches {
        return false;
    }
    match element_native_hwnd.filter(|&h| h != 0) {
        Some(native) => {
            element_native_owned_by_pid && (native == target_hwnd || element_native_ga_root == Some(target_hwnd))
        }
        None => matches!(
            raw_parent_kind,
            WindowRootParentKind::DesktopOrNone | WindowRootParentKind::SamePidOwnerWindow
        ),
    }
}

/// True when a UIA element's root native HWND matches the verified target window HWND, OR (when
/// `allow_owned_popup` is true) belongs to a verified same-PID owned popup/modal dialog of that
/// window (`GW_OWNER` chain).
pub(crate) fn hwnd_matches_target(
    element_root_hwnd: u64,
    target_hwnd: u64,
    is_owned_popup: bool,
    allow_owned_popup: bool,
) -> bool {
    element_root_hwnd != 0
        && target_hwnd != 0
        && (element_root_hwnd == target_hwnd || (allow_owned_popup && is_owned_popup))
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
        if cand.is_password || cand.control_type != target.control_type {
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

        if cand.is_offscreen && !has_name && !auto_id_exact {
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
                } else if !auto_id_exact && d > REBIND_MAX_CENTER_DISTANCE_PX {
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
/// if the window still exposes only a bare root/titlebar shell (`<= 8` nodes) or an empty `document`.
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
    is_first_walk || nodes.len() <= 8 || nodes.iter().any(|n| n.role == "document")
}

/// Case-insensitive, whitespace-normalized match for ComboBox option labels.
pub(crate) fn option_label_matches(candidate: &str, wanted: &str) -> bool {
    let want = normalize_uia_name(wanted);
    !want.is_empty() && normalize_uia_name(candidate) == want
}

/// Win32 edits end lines with `\r\n` and RichEdit (Notepad's editor) with a bare `\r`; all read as `\n`.
/// RichEdit also reports the paragraph mark that ends its text (an empty one reads as `"\r"`).
pub(crate) fn values_match_with_newlines(actual: &str, expected: &str) -> bool {
    let lf = |s: &str| s.replace("\r\n", "\n").replace('\r', "\n");
    let (actual, expected) = (lf(actual), lf(expected));
    actual == expected || (!expected.ends_with('\n') && actual.strip_suffix('\n') == Some(expected.as_str()))
}

/// Evaluate immediate UIA `ValuePattern` read-back after `SetValue`.
///
/// - Confirmed when read-back matches `expected` (allowing Win32 `\r\n` / RichEdit `\r` <-> `\n`),
///   even if the UIA provider returned an error HRESULT despite applying the edit.
/// - Otherwise judged like any text read-back (`text_readback`): unchanged or other text pauses, a reformat does not.
/// - `Unverifiable` when read-back is unavailable after a successful `SetValue`.
/// - Propagates `write_error` when the write failed and read-back did not prove the value landed.
pub(crate) fn evaluate_value_pattern_readback(
    element_id: u32,
    expected: &str,
    before: Option<&str>,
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
        Some(actual) => write_error
            .unwrap_or_else(|| text_readback(element_id, &TextWant::Exact(expected), before, Some(actual.to_string()))),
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

// ---------------------------------------------------------------------------
// 6. Viewport intersection, pointer-hit verification & background type_text
// ---------------------------------------------------------------------------

/// Compute the positive-area screen-space intersection of two rectangles.
pub(crate) fn rect_intersection(a: Rect, b: Rect) -> Option<Rect> {
    if a.width <= 0.0 || a.height <= 0.0 || b.width <= 0.0 || b.height <= 0.0 {
        return None;
    }
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = (a.x + a.width).min(b.x + b.width);
    let y1 = (a.y + a.height).min(b.y + b.height);
    let w = x1 - x0;
    let h = y1 - y0;
    (w > 0.0 && h > 0.0 && w.is_finite() && h.is_finite()).then_some(Rect { x: x0, y: y0, width: w, height: h })
}

/// Convert a floating-point screen coordinate inside `bounds` into an exact physical pixel `(x, y)`
/// strictly inside `[bounds.x, bounds.x + bounds.width) x [bounds.y, bounds.y + bounds.height)`.
/// Handles sub-pixel rounding at the right/bottom interior edge without rejecting valid interior points.
pub(crate) fn point_to_screen_pixel(point: (f64, f64), bounds: Rect) -> Option<(i32, i32)> {
    let (raw_x, raw_y) = bounds.contained_point(point)?;
    let max_x_excl = bounds.x + bounds.width;
    let max_y_excl = bounds.y + bounds.height;
    if raw_x >= max_x_excl || raw_y >= max_y_excl || bounds.width < 1.0 || bounds.height < 1.0 {
        return None;
    }
    let min_x = bounds.x.ceil();
    let min_y = bounds.y.ceil();
    let max_x = max_x_excl.floor() - 1.0;
    let max_y = max_y_excl.floor() - 1.0;
    if min_x > max_x || min_y > max_y {
        return None;
    }
    let px = raw_x.round().clamp(min_x, max_x);
    let py = raw_y.round().clamp(min_y, max_y);
    if ![px, py].into_iter().all(|n| (f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&n)) {
        return None;
    }
    Some((px as i32, py as i32))
}

/// Pick an integer screen pixel inside the visible portion of `element_bounds` clipped to
/// `window_bounds`, returning `None` when the element lies completely outside `window_bounds`.
pub(crate) fn visible_point_in_window(element_bounds: Rect, window_bounds: Rect) -> Option<(i32, i32)> {
    let visible = rect_intersection(element_bounds, window_bounds)?;
    point_to_screen_pixel(visible.center(), visible).and_then(|(x, y)| {
        point_to_screen_pixel((f64::from(x), f64::from(y)), window_bounds)
    })
}

/// True when `point` lies inside `rect` expanded by `tolerance_px` on each edge.
pub(crate) fn point_in_rect_with_tolerance(point: (f64, f64), rect: Rect, tolerance_px: f64) -> bool {
    rect.width > 0.0
        && rect.height > 0.0
        && point.0.is_finite()
        && point.1.is_finite()
        && point.0 >= rect.x - tolerance_px
        && point.0 <= rect.x + rect.width + tolerance_px
        && point.1 >= rect.y - tolerance_px
        && point.1 <= rect.y + rect.height + tolerance_px
}

/// Clip `window_bounds` to `virtual_desktop` so foreground pointer targets stay within the
/// addressable virtual screen even for maximized windows with offscreen DWM borders or windows
/// extending past a smaller display.
pub(crate) fn clickable_window_bounds(window_bounds: Rect, virtual_desktop: Rect) -> Option<Rect> {
    rect_intersection(window_bounds, virtual_desktop)
}

/// True when a UIA `ControlType` ID is a non-leaf layout/chrome container that `ElementFromPoint`
/// may return instead of a child interactive control (or as same-window container chrome).
pub(crate) fn is_uia_container_control_type(control_type: i32) -> bool {
    matches!(
        control_type,
        50007 // ListItem
            | 50008 // List
            | 50017 // StatusBar
            | 50018 // Tab
            | 50019 // TabItem
            | 50021 // ToolBar
            | 50023 // Tree
            | 50024 // TreeItem
            | 50025 // Custom
            | 50026 // Group
            | 50028 // DataGrid
            | 50029 // DataItem
            | 50030 // Document
            | 50032 // Window
            | 50033 // Pane
            | 50034 // Header
            | 50035 // HeaderItem
            | 50036 // Table
            | 50037 // TitleBar
            | 50040 // AppBar
    )
}

/// Decide whether a pointer hit on `hit` may satisfy an expected target `expected` when `hit` is a
/// verified container ancestor of `expected` (never a sibling or covering popup/dialog).
pub(crate) fn can_accept_container_ancestor_hit(
    hit_is_ancestor_of_expected: bool,
    hit_control_type: i32,
    expected_is_enabled: bool,
    expected_is_offscreen: bool,
    expected_bounds: Option<Rect>,
    point: (f64, f64),
) -> bool {
    hit_is_ancestor_of_expected
        && is_uia_container_control_type(hit_control_type)
        && expected_is_enabled
        && !expected_is_offscreen
        && expected_bounds.is_some_and(|b| point_in_rect_with_tolerance(point, b, 2.0))
}

/// Decide whether a plain single left-click whose pointer hit-test failed with `CoveredTarget`
/// may fall back to semantic UIA dispatch instead of failing closed.
///
/// Strictly requires:
/// - The target supports a live semantic click operation (`Invoke`/`Toggle`/`Select`/etc.)
/// - The hit point lies inside the verified target window (zero foreign-window / cross-PID occlusion)
/// - Both hit and target share the same verified native root HWND (never a separate modal HWND)
/// - Hit passed full same-window `safe_control` checks and is not inside a dialog overlay
/// - Hit is non-sensitive container chrome (never another interactive sibling control)
#[allow(clippy::too_many_arguments, reason = "explicit occlusion and security invariants")]
pub(crate) fn can_fallback_semantic_click_for_chrome_obstruction(
    has_semantic_click_op: bool,
    hit_in_verified_window: bool,
    hit_and_target_same_root_hwnd: bool,
    hit_is_safe_in_window: bool,
    hit_or_ancestor_is_dialog: bool,
    hit_control_type: i32,
) -> bool {
    has_semantic_click_op
        && hit_in_verified_window
        && hit_and_target_same_root_hwnd
        && hit_is_safe_in_window
        && !hit_or_ancestor_is_dialog
        && is_uia_container_control_type(hit_control_type)
}

/// True when a plain single left click on a live, enabled, non-password UIA element can be
/// dispatched purely semantically via UIA patterns without requiring an in-window pointer point.
#[allow(clippy::too_many_arguments, reason = "explicit capability flags mirrored from live UIA patterns")]
pub(crate) fn can_dispatch_semantic_click(
    is_plain_left_single_click: bool,
    is_enabled: bool,
    is_password: bool,
    supports_toggle: bool,
    supports_invoke: bool,
    supports_select: bool,
    supports_legacy_action: bool,
    supports_expand: bool,
    is_combo_box: bool,
) -> bool {
    is_plain_left_single_click
        && is_enabled
        && !is_password
        && (supports_toggle
            || supports_invoke
            || supports_select
            || supports_legacy_action
            || (supports_expand && !is_combo_box))
}

/// Reconcile a UIA `TextPattern` selection splice against `ValuePattern` text (handling RichEdit's
/// synthetic trailing `\r` and `DocumentRange` vs `ValuePattern` length differences cleanly).
pub(crate) fn splice_text_pattern_selection(
    doc_text: Option<&str>,
    value_text: Option<&str>,
    start_chars: usize,
    sel_chars: usize,
    replacement: &str,
) -> Option<String> {
    match (doc_text, value_text) {
        (Some(doc), Some(val)) => {
            if doc.strip_suffix('\r') == Some(val) {
                let max_chars = val.chars().count();
                let start = start_chars.min(max_chars);
                let end = start_chars.saturating_add(sel_chars).min(max_chars);
                return splice_char_range(val, start, end, replacement);
            }
            splice_char_range(doc, start_chars, start_chars.saturating_add(sel_chars), replacement)
        }
        (Some(doc), None) => splice_char_range(doc, start_chars, start_chars.saturating_add(sel_chars), replacement),
        (None, Some(val)) => splice_char_range(val, start_chars, start_chars.saturating_add(sel_chars), replacement),
        (None, None) => None,
    }
}

/// Determine the next field value for Windows background `type_text`:
/// - Uses the surgical `TextPattern` selection splice when present.
/// - Allows writing into a provably empty field (`Some("")`).
/// - Fails closed (`None`) on non-empty fields with no active selection so whole-field replacement
///   remains strictly reserved for explicit `set_value`.
pub(crate) fn background_type_text_next_value(
    spliced: Option<String>,
    current_value: Option<&str>,
    text: &str,
) -> Option<String> {
    if spliced.is_some() {
        return spliced;
    }
    if current_value == Some("") {
        return Some(text.to_string());
    }
    None
}

// ---------------------------------------------------------------------------
// 7. Background Win32 / non-UWP delivery, DWM edge tolerance & UIA rebind
// ---------------------------------------------------------------------------

/// Convert a floating-point screen coordinate inside `bounds` (or within `tolerance_px` of its
/// edge due to Win11 invisible DWM shadow borders / fractional DPI rounding) into an exact
/// interior physical pixel inside `bounds`. Points further than `tolerance_px` outside fail closed.
#[allow(dead_code, reason = "consumed by windows/uia.rs on target_os = windows and tested cross-platform")]
pub(crate) fn point_to_screen_pixel_with_dwm_tolerance(
    point: (f64, f64),
    bounds: Rect,
    tolerance_px: f64,
) -> Option<(i32, i32)> {
    if let Some(exact) = point_to_screen_pixel(point, bounds) {
        return Some(exact);
    }
    if tolerance_px <= 0.0
        || bounds.width < 1.0
        || bounds.height < 1.0
        || !point_in_rect_with_tolerance(point, bounds, tolerance_px)
    {
        return None;
    }
    let min_x = bounds.x.ceil();
    let min_y = bounds.y.ceil();
    let max_x = (bounds.x + bounds.width).floor() - 1.0;
    let max_y = (bounds.y + bounds.height).floor() - 1.0;
    if min_x > max_x || min_y > max_y {
        return None;
    }
    let px = point.0.round().clamp(min_x, max_x);
    let py = point.1.round().clamp(min_y, max_y);
    if ![px, py].into_iter().all(|n| (f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&n)) {
        return None;
    }
    Some((px as i32, py as i32))
}

/// Pick an integer screen pixel inside `window_bounds` for `element_bounds`, allowing up to
/// `tolerance_px` (1–4 px) of Win11 DWM border / DPI overhang while strictly rejecting elements
/// scrolled outside the window.
#[allow(dead_code, reason = "consumed by windows/uia.rs on target_os = windows and tested cross-platform")]
pub(crate) fn visible_point_in_window_with_tolerance(
    element_bounds: Rect,
    window_bounds: Rect,
    tolerance_px: f64,
) -> Option<(i32, i32)> {
    if let Some(exact) = visible_point_in_window(element_bounds, window_bounds) {
        return Some(exact);
    }
    if tolerance_px <= 0.0 || element_bounds.width <= 0.0 || element_bounds.height <= 0.0 {
        return None;
    }
    let expanded = Rect {
        x: window_bounds.x - tolerance_px,
        y: window_bounds.y - tolerance_px,
        width: window_bounds.width + 2.0 * tolerance_px,
        height: window_bounds.height + 2.0 * tolerance_px,
    };
    let visible = rect_intersection(element_bounds, expanded)?;
    point_to_screen_pixel_with_dwm_tolerance(visible.center(), window_bounds, tolerance_px)
}

/// True when a live UIA element should attempt `ScrollItemPattern::ScrollIntoView()` before
/// computing bounds or invoking: either UIA reports it offscreen, its bounding rect is missing,
/// or its bounding rect does not intersect `window_bounds`.
#[allow(dead_code, reason = "consumed by windows/uia.rs on target_os = windows and tested cross-platform")]
pub(crate) fn element_needs_scroll_into_view(
    is_offscreen: bool,
    element_bounds: Option<Rect>,
    window_bounds: Rect,
) -> bool {
    is_offscreen || element_bounds.is_none_or(|b| rect_intersection(b, window_bounds).is_none())
}

/// True when a Win32 window class belongs to UWP, WinUI 3, or a XAML island host whose input
/// pipeline does not accept classic Win32 `PostMessageW` mouse/key messages safely.
#[allow(dead_code, reason = "consumed by windows/input.rs and mod.rs on target_os = windows")]
pub(crate) fn is_xaml_island_class(class_name: &str) -> bool {
    let c = class_name.trim().to_ascii_lowercase();
    matches!(
        c.as_str(),
        "applicationframewindow"
            | "windows.ui.core.corewindow"
            | "winuidesktopwin32windowclass"
            | "desktopwindowxamlsource"
            | "windows.ui.input.inputsite.windowclass"
            | "microsoft.ui.content.desktopchildsitebridge"
            | "windows.ui.composition.desktopwindowcontentbridge"
    ) || c.starts_with("windows.ui.composition.")
        || c.starts_with("microsoft.ui.content.")
        || c.starts_with("windows.ui.input.")
        || c.contains("xaml")
}

pub(crate) fn is_chromium_class(class: &str) -> bool {
    let class = class.trim().to_ascii_lowercase();
    class.starts_with("chrome_widgetwin_") || class == "chrome_renderwidgethosthwnd"
}

/// True when the top-level window, its UIA framework ID, or its resolved child HWND indicates
/// UWP / WinUI 3 / XAML island hosting (refusing `PostMessageW` background delivery).
/// Non-UWP frameworks (Win32, Chrome/Electron, LibreOffice `SALFRAME`, GnuCash/GTK, Qt,
/// WinForms, WPF, wxWidgets) return `false`.
#[allow(dead_code, reason = "consumed by windows/input.rs and mod.rs on target_os = windows")]
pub(crate) fn is_uwp_or_winui3_target(
    window_class: &str,
    framework_id: Option<&str>,
    child_class: Option<&str>,
) -> bool {
    if is_xaml_island_class(window_class) || child_class.is_some_and(is_xaml_island_class) {
        return true;
    }
    framework_id.is_some_and(|fw| matches!(fw.trim().to_ascii_lowercase().as_str(),
        "xaml" | "winui" | "winui3" | "winui 3" | "directui" | "uwp" | "microsoft.ui.xaml" | "windows.ui.xaml"))
}

/// Pure eligibility predicate for background `PostMessageW` mouse click delivery.
#[allow(dead_code, reason = "consumed by windows/input.rs on target_os = windows and tested cross-platform")]
#[allow(clippy::too_many_arguments, reason = "explicit Win32/security background click gates")]
pub(crate) fn can_background_post_click(
    is_uwp_or_winui3: bool,
    is_visible: bool,
    is_minimized: bool,
    is_enabled: bool,
    is_password_or_sensitive: bool,
    is_left_button: bool,
    click_count: u8,
    modifiers_empty: bool,
) -> bool {
    !is_uwp_or_winui3
        && is_visible
        && !is_minimized
        && is_enabled
        && !is_password_or_sensitive
        && is_left_button
        && (click_count == 1 || click_count == 2)
        && modifiers_empty
}

/// True when `class_name` is a native Win32/WinForms ComboBox that supports `CB_FINDSTRINGEXACT`,
/// `CB_SETCURSEL`, and `WM_COMMAND(CBN_SELCHANGE)` without opening a focus-stealing `ComboLBox`.
#[allow(dead_code, reason = "consumed by windows/uia.rs on target_os = windows and tested cross-platform")]
pub(crate) fn is_native_win32_combobox_class(class_name: &str) -> bool {
    let c = class_name.trim().to_ascii_lowercase();
    c == "combobox" || c == "comboboxex32" || c.starts_with("windowsforms10.combobox.")
}

/// True when `class_name` is a native Win32/WinForms Edit control supporting `WM_SETTEXT`
/// without UIA `EditProxy::SetValue` focus steal.
#[allow(dead_code, reason = "consumed by windows/uia.rs on target_os = windows and tested cross-platform")]
pub(crate) fn is_native_win32_edit_class(class_name: &str) -> bool {
    let c = class_name.trim().to_ascii_lowercase();
    c == "edit" || c.starts_with("windowsforms10.edit.")
}

/// RichEdit controls (`RICHEDIT50W`, WinForms `RichTextBox`, Notepad's `RichEditD2DPT`) take `WM_SETTEXT`
/// like an Edit does, while their UIA `SetValue` activates the window.
#[allow(dead_code, reason = "consumed by windows/uia.rs on target_os = windows and tested cross-platform")]
pub(crate) fn is_native_richedit_class(class_name: &str) -> bool {
    let c = class_name.trim().to_ascii_lowercase();
    c.starts_with("richedit") || c.starts_with("windowsforms10.richedit")
}

/// True when a native Win32 Edit control's `GWL_STYLE` is neither `ES_READONLY` nor `ES_PASSWORD`.
#[allow(dead_code, reason = "consumed by windows/uia.rs on target_os = windows and tested cross-platform")]
pub(crate) fn is_win32_edit_writable_non_password(style: u32) -> bool {
    (style & WIN_ES_READONLY) == 0 && (style & WIN_ES_PASSWORD) == 0
}

pub(super) fn is_winforms_button_class(class_name: &str) -> bool {
    class_name.trim().to_ascii_lowercase().starts_with("windowsforms10.button.")
}

fn is_win32_button_class(class_name: &str) -> bool {
    class_name.trim().eq_ignore_ascii_case("button") || is_winforms_button_class(class_name)
}

/// True when `(class_name, style)` is a native Win32/WinForms pushbutton (`BS_PUSHBUTTON`,
/// `BS_DEFPUSHBUTTON`, `BS_OWNERDRAW`, `BS_COMMANDLINK`, `BS_DEFCOMMANDLINK`).
#[allow(dead_code, reason = "consumed by windows/uia.rs on target_os = windows and tested cross-platform")]
pub(crate) fn is_native_win32_pushbutton(class_name: &str, style: u32) -> bool {
    is_win32_button_class(class_name) && matches!(style & 0x0f, 0x00 | 0x01 | 0x0b | 0x0e | 0x0f)
}

#[allow(dead_code, reason = "consumed by windows/uia.rs on target_os = windows and tested cross-platform")]
pub(crate) fn is_native_win32_checkbox(class_name: &str, style: u32) -> bool {
    is_win32_button_class(class_name)
        && (matches!(style & 0x0f, 0x02 | 0x03 | 0x05 | 0x06)
            || (style & 0x0f == 0x0b && !class_name.trim().eq_ignore_ascii_case("Button")))
}

/// True when `(class_name, style)` is a native Win32/WinForms radio button (`BS_RADIOBUTTON`,
/// `BS_AUTORADIOBUTTON`).
#[allow(dead_code, reason = "consumed by windows/uia.rs on target_os = windows and tested cross-platform")]
pub(crate) fn is_native_win32_radiobutton(class_name: &str, style: u32) -> bool {
    is_win32_button_class(class_name) && matches!(style & 0x0f, 0x04 | 0x09)
}

pub(crate) struct FocusWatch {
    pub(crate) action: String,
    pub(crate) prior: (u64, u32),
    pub(crate) target: (u64, u32),
    pub(crate) core: Option<u32>,
    pub(crate) input: u32,
    pub(crate) fence: crate::RevocationFence,
    pub(crate) until: Option<Instant>,
}

/// Keep watching a stable foreground (or a transient null HWND) through dispatch and for
/// delayed owner activation. A real change consumes the watch, even if a third app won.
pub(crate) fn check_focus(
    pending: &mut Vec<FocusWatch>, now: Option<(u64, u32)>, input: Option<u32>,
    time: Instant, finished: Option<(&str, bool)>,
) -> Option<(u64, u32)> {
    let mut restore = None;
    pending.retain_mut(|w| {
        let live = !w.fence.is_revoked() && w.until.is_none_or(|end| time < end) && input == Some(w.input);
        if now.is_some_and(|fg| fg != w.prior) {
            // An explicit background override can still carry the foreground owner's Escape fence.
            if should_restore_background_focus(true, Some(w.prior), now, w.target, w.core, live) {
                restore = Some(w.prior);
            }
            return false;
        }
        if let Some((_, dispatched)) = finished.filter(|(id, _)| *id == w.action) {
            w.until = Some(time + Duration::from_millis(250));
            return live && dispatched;
        }
        live
    });
    restore
}

/// The host PID alone cannot distinguish two UWP frames. A Win32 dialog, however, can close
/// and activate a different window of the same process after the action returns.
pub(crate) fn should_restore_background_focus(
    is_background: bool, prior: Option<(u64, u32)>, now: Option<(u64, u32)>,
    (target, pid): (u64, u32), core: Option<u32>, prior_valid: bool,
) -> bool {
    let (Some((before, owner)), Some((after, current))) = (prior, now) else { return false };
    let target_active = if current == pid { core.is_none() || after == target } else { core == Some(current) };
    is_background && prior_valid && target_active && before != 0 && after != 0 && target != 0
        && before != after && before != target && owner != 0 && current != 0 && pid != 0
        && owner != pid && core != Some(owner)
}

/// Look up cached UIA metadata for `element_id` first in the exact `snapshot_id`, then across
/// other currently retained snapshots for the exact same `(pid, window_id)` when `matches_summary`
/// confirms the identity (protecting multi-read / partial-walk sessions against spurious eviction).
#[allow(dead_code, reason = "consumed by windows/mod.rs on target_os = windows and tested cross-platform")]
pub(crate) fn lookup_retained_element_meta<'a, T>(
    exact_snapshot: Option<&'a HashMap<u32, T>>,
    same_window_snapshots: impl IntoIterator<Item = &'a HashMap<u32, T>>,
    element_id: u32,
    matches_summary: impl Fn(&T) -> bool,
) -> Option<&'a T> {
    if let Some(found) = exact_snapshot.and_then(|map| map.get(&element_id)) {
        return Some(found);
    }
    same_window_snapshots
        .into_iter()
        .find_map(|map| map.get(&element_id).filter(|entry| matches_summary(entry)))
}

/// Classification of a pre-mutation live UIA element check failure for one-shot rebind routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code, reason = "consumed by windows/uia.rs and mod.rs on target_os = windows")]
pub(crate) enum LiveCheckFailure {
    /// Security policy refusal (`PasswordField`, `SensitiveField`, `BlockedKeyChord`, `LeaseRevoked`): NEVER rebind.
    SecurityRefusal,
    /// Stale or detached COM/UIA handle (`UIA_E_ELEMENTNOTAVAILABLE`, `E_FAIL`, detached parent): safe to rebind once before mutation.
    StaleOrDetached,
    /// Verified foreign-window / mismatched target element: NEVER rebind.
    WindowMismatch,
    /// Other non-stale refusal.
    OtherRefusal,
}

/// True iff a pre-mutation live UIA verification error should trigger one-shot `rebind_target`.
#[allow(dead_code, reason = "consumed by windows/mod.rs on target_os = windows and tested cross-platform")]
pub(crate) fn should_retry_rebind_after_check(failure: LiveCheckFailure, already_mutated: bool) -> bool {
    !already_mutated && failure == LiveCheckFailure::StaleOrDetached
}

/// Win32 drops physical input aimed at a window disabled by `EnableWindow(FALSE)` (how a modal
/// dialog blocks its owner), but posted messages, `SendMessage` and UIA patterns bypass that gate.
/// Background delivery must honour it: refuse when the target HWND or any parent up to its
/// top-level window (`enabled_chain`, child first) is disabled, naming the open dialog if known.
#[allow(dead_code, reason = "consumed by windows/window.rs on target_os = windows and tested cross-platform")]
pub(crate) fn modal_block_reason(enabled_chain: &[bool], modal_title: Option<&str>) -> Option<String> {
    if !enabled_chain.contains(&false) {
        return None;
    }
    Some(match modal_title.map(|t| plain_label(t, 80)).filter(|t| !t.is_empty()) {
        Some(title) => format!(
            "target window is disabled behind the open dialog \u{201c}{title}\u{201d}; observe the app again and answer that dialog first"
        ),
        None => "target window is disabled (an open modal dialog blocks its input); observe the app again and handle the dialog first"
            .to_string(),
    })
}

/// Win32 UIA proxies report only a control's own `WS_DISABLED` bit, so controls behind a modal
/// dialog look actionable. Mark every node of a window snapshot disabled when its HWND is disabled.
#[allow(dead_code, reason = "consumed by windows/surface.rs on target_os = windows and tested cross-platform")]
pub(crate) fn mark_nodes_disabled_when_window_disabled(nodes: &mut [crate::tree::AxNode], window_enabled: bool) {
    if !window_enabled {
        for node in nodes {
            node.flags.enabled = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use crate::protocol::Rect;

    use super::{
        DWM_BORDER_TOLERANCE_PX, LiveCheckFailure, WIN_ES_PASSWORD, WIN_ES_READONLY, can_background_post_click,
        element_needs_scroll_into_view, is_native_win32_checkbox, is_native_win32_combobox_class,
        is_native_richedit_class, is_native_win32_edit_class, is_native_win32_pushbutton, is_native_win32_radiobutton,
        is_uwp_or_winui3_target,
        is_win32_edit_writable_non_password, is_xaml_island_class, lookup_retained_element_meta,
        mark_nodes_disabled_when_window_disabled, modal_block_reason, point_to_screen_pixel_with_dwm_tolerance, should_restore_background_focus, should_retry_rebind_after_check,
        visible_point_in_window_with_tolerance,
    };

    #[test]
    fn background_click_classification_rejects_uwp_and_allows_win32_chrome_salframe_gtk_qt() {
        // UWP / WinUI 3 / XAML islands must always be classified as UWP/WinUI3.
        assert!(is_uwp_or_winui3_target("ApplicationFrameWindow", Some("Win32"), None));
        assert!(is_uwp_or_winui3_target("Windows.UI.Core.CoreWindow", None, None));
        assert!(is_uwp_or_winui3_target("WinUIDesktopWin32WindowClass", Some("Win32"), None));
        assert!(is_uwp_or_winui3_target("MyHostWindow", Some("XAML"), None));
        assert!(is_uwp_or_winui3_target("MyHostWindow", Some("WinUI"), None));
        assert!(is_uwp_or_winui3_target("MyHostWindow", Some("Win32"), Some("DesktopWindowXamlSource")));
        assert!(is_xaml_island_class("Windows.UI.Input.InputSite.WindowClass"));
        assert!(is_xaml_island_class("Microsoft.UI.Content.DesktopChildSiteBridge"));

        // Non-UWP desktop frameworks are allowed for background PostMessage click delivery.
        for (cls, fw, child) in [
            ("Notepad", Some("Win32"), Some("Edit")),
            ("Chrome_WidgetWin_1", Some("Chrome"), Some("Chrome_RenderWidgetHostHWND")),
            ("SALFRAME", Some("Win32"), Some("SALSUBFRAME")),
            ("SALFRAME", None, None),
            ("gdkWindowToplevel", Some(""), Some("gdkWindowChild")),
            ("Qt6QWindowIcon", Some("Qt"), None),
            ("WindowsForms10.Window.8.app.0.141b42a", Some("WinForm"), None),
            ("wxWindowNR", Some("Win32"), None),
        ] {
            assert!(!is_uwp_or_winui3_target(cls, fw, child), "unexpected UWP classification for {cls}/{fw:?}");
        }

        // Eligibility enforces non-UWP, visible, non-minimized, enabled, non-password, left 1-2 clicks, no modifiers.
        assert!(can_background_post_click(false, true, false, true, false, true, 1, true));
        assert!(can_background_post_click(false, true, false, true, false, true, 2, true));
        assert!(!can_background_post_click(true, true, false, true, false, true, 1, true));
        assert!(!can_background_post_click(false, false, false, true, false, true, 1, true));
        assert!(!can_background_post_click(false, true, true, true, false, true, 1, true));
        assert!(!can_background_post_click(false, true, false, false, false, true, 1, true));
        assert!(!can_background_post_click(false, true, false, true, true, true, 1, true));
        assert!(!can_background_post_click(false, true, false, true, false, false, 1, true));
        assert!(!can_background_post_click(false, true, false, true, false, true, 3, true));
        assert!(!can_background_post_click(false, true, false, true, false, true, 1, false));
    }

    #[test]
    fn dwm_border_tolerance_clamps_small_edge_overhang_and_rejects_outside_elements() {
        let win = Rect { x: 100.0, y: 100.0, width: 800.0, height: 600.0 };
        // 3 px outside left edge due to Win11 invisible DWM shadow clamps cleanly to left edge.
        assert_eq!(point_to_screen_pixel_with_dwm_tolerance((97.0, 200.0), win, DWM_BORDER_TOLERANCE_PX), Some((100, 200)));
        // 3 px past right edge clamps to 899.
        assert_eq!(point_to_screen_pixel_with_dwm_tolerance((903.0, 200.0), win, DWM_BORDER_TOLERANCE_PX), Some((899, 200)));
        // 10 px outside fails closed.
        assert_eq!(point_to_screen_pixel_with_dwm_tolerance((90.0, 200.0), win, DWM_BORDER_TOLERANCE_PX), None);

        // Edge strip overhanging left border by 3 px is clamped inside `win`.
        let edge_strip = Rect { x: 97.0, y: 150.0, width: 3.0, height: 24.0 };
        assert_eq!(visible_point_in_window_with_tolerance(edge_strip, win, DWM_BORDER_TOLERANCE_PX), Some((100, 162)));
        // Element scrolled well below viewport returns None and triggers ScrollIntoView.
        let scrolled_below = Rect { x: 150.0, y: 820.0, width: 120.0, height: 30.0 };
        assert_eq!(visible_point_in_window_with_tolerance(scrolled_below, win, DWM_BORDER_TOLERANCE_PX), None);
        assert!(element_needs_scroll_into_view(false, Some(scrolled_below), win));
        assert!(element_needs_scroll_into_view(true, Some(Rect { x: 200.0, y: 200.0, width: 40.0, height: 20.0 }), win));
        assert!(element_needs_scroll_into_view(false, None, win));
        assert!(!element_needs_scroll_into_view(false, Some(Rect { x: 200.0, y: 200.0, width: 40.0, height: 20.0 }), win));
    }

    #[test]
    fn native_win32_control_classifiers_match_expected_classes_and_styles() {
        assert!(is_native_win32_combobox_class("ComboBox"));
        assert!(is_native_win32_combobox_class("ComboBoxEx32"));
        assert!(is_native_win32_combobox_class("WindowsForms10.COMBOBOX.app.0.378734a"));
        assert!(!is_native_win32_combobox_class("Chrome_WidgetWin_1"));

        assert!(is_native_win32_edit_class("Edit"));
        assert!(is_native_win32_edit_class("WindowsForms10.EDIT.app.0.378734a"));
        assert!(!is_native_win32_edit_class("RICHEDIT50W"));
        assert!(is_native_richedit_class("RICHEDIT50W"));
        assert!(is_native_richedit_class("RichEditD2DPT"));
        assert!(is_native_richedit_class("WindowsForms10.RICHEDIT50W.app.0.34f5582_r6_ad1"));
        assert!(!is_native_richedit_class("Edit"));
        assert!(is_win32_edit_writable_non_password(0x5001_0000));
        assert!(!is_win32_edit_writable_non_password(0x5001_0000 | WIN_ES_READONLY));
        assert!(!is_win32_edit_writable_non_password(0x5001_0000 | WIN_ES_PASSWORD));

        assert!(is_native_win32_pushbutton("Button", 0x5001_0000)); // BS_PUSHBUTTON
        assert!(is_native_win32_pushbutton("Button", 0x5001_0001)); // BS_DEFPUSHBUTTON
        assert!(is_native_win32_pushbutton("WindowsForms10.BUTTON.app.0.1", 0x5001_000b)); // BS_OWNERDRAW
        assert!(!is_native_win32_pushbutton("Button", 0x5001_0003)); // BS_AUTOCHECKBOX
        assert!(is_native_win32_checkbox("Button", 0x5001_0003));
        assert!(!is_native_win32_checkbox("Button", 0x5001_0000));
        assert!(is_native_win32_checkbox("WindowsForms10.BUTTON.app.0.1", 0x4601_000b));
        assert!(is_native_win32_checkbox("WindowsForms10.BUTTON.app.0.1", 0x4601_2d05));
        assert!(!is_native_win32_checkbox("Button", 0x5001_000b));
        assert!(is_native_win32_radiobutton("Button", 0x5001_0009));
        assert!(!is_native_win32_radiobutton("Button", 0x5001_0000));
    }

    #[test]
    fn background_focus_restore_only_fires_when_target_stole_from_another_process() {
        // Stolen by target PID -> restore.
        assert!(should_restore_background_focus(true, Some((10, 100)), Some((20, 200)), (20, 200), None, true));
        // Stolen by UWP hosted core PID -> restore.
        assert!(should_restore_background_focus(true, Some((10, 100)), Some((20, 201)), (20, 200), Some(201), true));
        // Foreground mode -> never restore.
        assert!(!should_restore_background_focus(false, Some((10, 100)), Some((20, 200)), (20, 200), None, true));
        // Prior is already foreground -> no-op.
        assert!(!should_restore_background_focus(true, Some((10, 100)), Some((10, 100)), (20, 200), None, true));
        // Prior belonged to target -> no-op.
        assert!(!should_restore_background_focus(true, Some((10, 200)), Some((20, 200)), (20, 200), None, true));
        // Unrelated third app took foreground -> never steal from user's third app.
        assert!(!should_restore_background_focus(true, Some((10, 100)), Some((30, 300)), (20, 200), None, true));
        // Prior window invalid/minimized -> do not restore.
        assert!(!should_restore_background_focus(true, Some((10, 100)), Some((20, 200)), (20, 200), None, false));
    }

    #[test]
    fn retained_snapshot_lookup_uses_exact_first_then_matching_same_window_fallback() {
        let mut exact = HashMap::new();
        exact.insert(1u32, "Submit");
        let mut older = HashMap::new();
        older.insert(2u32, "Controls");
        older.insert(3u32, "Other");

        assert_eq!(lookup_retained_element_meta(Some(&exact), [&older], 1, |_| false), Some(&"Submit"));
        assert_eq!(lookup_retained_element_meta(Some(&exact), [&older], 2, |&name| name == "Controls"), Some(&"Controls"));
        assert_eq!(lookup_retained_element_meta(Some(&exact), [&older], 2, |&name| name == "Wrong"), None);
        assert_eq!(lookup_retained_element_meta(None, [&older], 99, |_| true), None);
    }

    #[test]
    fn rebind_retry_policy_only_allows_pre_mutation_stale_checks() {
        assert!(should_retry_rebind_after_check(LiveCheckFailure::StaleOrDetached, false));
        assert!(!should_retry_rebind_after_check(LiveCheckFailure::StaleOrDetached, true));
        assert!(!should_retry_rebind_after_check(LiveCheckFailure::SecurityRefusal, false));
        assert!(!should_retry_rebind_after_check(LiveCheckFailure::WindowMismatch, false));
        assert!(!should_retry_rebind_after_check(LiveCheckFailure::OtherRefusal, false));
    }

    #[test]
    fn modal_block_refuses_only_disabled_windows_and_names_the_dialog() {
        assert_eq!(modal_block_reason(&[true], Some("Cookie preferences")), None);
        assert_eq!(modal_block_reason(&[true, true], None), None);
        assert_eq!(modal_block_reason(&[], None), None);

        let named = modal_block_reason(&[false], Some("Save changes before leaving?")).unwrap_or_default();
        assert!(named.contains("\u{201c}Save changes before leaving?\u{201d}"), "{named}");
        assert!(named.contains("answer that dialog first"), "{named}");

        // Disabled parent above an enabled child control still blocks.
        assert!(modal_block_reason(&[true, false], None).is_some_and(|r| r.contains("modal dialog")));
        // Blank or control-character titles fall back to the generic reason.
        for blank in [Some(""), Some("   "), Some("\u{7}"), None] {
            let reason = modal_block_reason(&[false], blank).unwrap_or_default();
            assert!(reason.starts_with("target window is disabled (an open modal dialog"), "{reason:?}");
        }
        // Long dialog titles are bounded.
        let long = "x".repeat(500);
        assert!(modal_block_reason(&[false], Some(&long)).is_some_and(|r| r.len() < 260));
    }

    #[test]
    fn disabled_window_marks_every_snapshot_node_disabled() {
        let node = |id: u32| crate::tree::AxNode {
            id,
            parent_id: None,
            depth: 0,
            role: "button".to_string(),
            label: format!("b{id}"),
            value: None,
            value_total_chars: None,
            bounds: None,
            flags: Default::default(),
            shortcut: None,
            secondary_actions: vec!["invoke".to_string()],
            children: Vec::new(),
        };
        let mut nodes = vec![node(1), node(2)];
        for n in &mut nodes {
            n.flags.enabled = true;
            n.flags.settable = true;
        }
        mark_nodes_disabled_when_window_disabled(&mut nodes, true);
        assert!(nodes.iter().all(|n| n.flags.enabled));
        mark_nodes_disabled_when_window_disabled(&mut nodes, false);
        assert!(nodes.iter().all(|n| !n.flags.enabled && n.flags.settable));
    }

    #[test]
    fn electron_command_line_yields_its_package_product_name() -> std::io::Result<()> {
        assert_eq!(
            super::split_windows_command_line(r#""C:\Program Files\e\electron.exe" --x "C:\My App" a\"b x\\"y z" "" c"#),
            [r"C:\Program Files\e\electron.exe", "--x", r"C:\My App", r#"a"b"#, r"x\y z", "", "c"]
        );
        let dir = std::env::temp_dir().join(format!("computah electron {}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("package.json"), r#"{"name":"sample-desk","productName":"Sample Desk"}"#)?;
        std::fs::write(dir.join("main.js"), "")?;
        let line = format!(r#"electron.exe --no-sandbox "{}""#, dir.display());
        assert_eq!(super::electron_product_name(&line).as_deref(), Some("Sample Desk"));
        let file = format!(r#""C:\e\electron.exe" "{}""#, dir.join("main.js").display());
        assert_eq!(super::electron_product_name(&file).as_deref(), Some("Sample Desk"));
        assert_eq!(super::electron_product_name("electron.exe . --flag"), None);
        // Relative arg resolves with CWD; bundled resources/app and node_modules/electron/dist also resolve.
        assert_eq!(
            super::electron_product_name_with_context(Some("electron.exe . --flag"), None, Some(&dir)).as_deref(),
            Some("Sample Desk")
        );
        let nm_exe = dir.join("node_modules").join("electron").join("dist").join("electron.exe");
        assert_eq!(
            super::electron_product_name_with_context(Some("electron.exe --flag"), nm_exe.to_str(), None).as_deref(),
            Some("Sample Desk")
        );
        let bundle = dir.join("bundle");
        let res_app = bundle.join("resources").join("app");
        std::fs::create_dir_all(&res_app)?;
        std::fs::write(res_app.join("package.json"), r#"{"productName":"Bundled App"}"#)?;
        assert_eq!(
            super::electron_product_name_with_context(None, bundle.join("electron.exe").to_str(), None).as_deref(),
            Some("Bundled App")
        );
        assert_eq!(
            super::sanitize_pe_product_name("Google Chrome for Testing").as_deref(),
            Some("Google Chrome for Testing")
        );
        assert_eq!(super::sanitize_pe_product_name("Microsoft® Windows® Operating System"), None);
        assert_eq!(super::sanitize_pe_product_name("Electron"), None);
        drop(std::fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn open_documents_command_round_trips_quotes_backslashes_and_verbatim_paths() {
        let paths: Vec<String> = [r"C:\Users\Alice\My Docs\Q1 Report.ods", r"C:\Folder With Trailing Slash\", r#"C:\dir\quote"in"name.txt"#, r#"C:\dir\\"both"\\"#].into_iter().map(str::to_string).collect();
        let parsed = super::split_windows_command_line(&super::windows_open_documents_command(r"C:\Program Files\LibreOffice\program\soffice.bin", &paths));
        assert_eq!(parsed[0], r"C:\Program Files\LibreOffice\program\soffice.bin");
        assert_eq!(&parsed[1..], paths.as_slice());
        assert_eq!(
            super::split_windows_command_line(&super::windows_open_documents_command("notepad.exe", &[r"\\?\C:\Users\Alice\notes.txt".into(), r"\\?\UNC\srv\share\a b.txt".into()])),
            ["notepad.exe", r"C:\Users\Alice\notes.txt", r"\\srv\share\a b.txt"]
        );
        let uwp = super::windows_launch_command("Microsoft.WindowsNotepad_8wekyb3d8bbwe!App");
        assert_eq!(super::windows_open_documents_command(&uwp, &[r"C:\a.txt".into()]), r#"explorer.exe shell:AppsFolder\Microsoft.WindowsNotepad_8wekyb3d8bbwe!App "C:\a.txt""#);
        assert_eq!(super::windows_open_documents_command(r#""C:\Program Files\App\app.exe""#, &[r"C:\a.txt".into()]), r#""C:\Program Files\App\app.exe" "C:\a.txt""#);
        assert_eq!(super::windows_open_documents_command("notepad.exe", &[]), "notepad.exe");
    }
}
