//! Window and process identity proofs: AT-SPI2 <-> X11 window matching, Xvfb detection through the
//! display socket's peer credentials, `/proc`-backed application records, bounded lock-screen checks,
//! Wayland portal probing, and safe freedesktop `.desktop` launch resolution.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::atspi::{DbusPool, Obj, is_timeout_error, is_transport_error, read_proc_exe};
use crate::driver::DriverError;
use crate::policy::{blocked_app_reason, plain_label};
use crate::protocol::{AppInfo, Rect};
use crate::receipt::RefusalCode;

const GEOMETRY_MATCH_TOLERANCE: f64 = 8.0;
const SCREEN_LOCK_BUDGET: Duration = Duration::from_millis(450);
const PORTAL_PROBE_BUDGET: Duration = Duration::from_millis(450);

/// Trusted system directories searched when resolving bare Linux `Exec=` / `app_id` binary names
/// (never inherited `PATH`).
pub const TRUSTED_BIN_DIRS: &[&str] =
    &["/usr/bin", "/bin", "/usr/local/bin", "/usr/sbin", "/sbin", "/snap/bin", "/var/lib/flatpak/exports/bin"];

const SCREENSAVER_SERVICES: &[(&str, &str, &str)] = &[
    ("org.freedesktop.ScreenSaver", "/org/freedesktop/ScreenSaver", "org.freedesktop.ScreenSaver"),
    ("org.gnome.ScreenSaver", "/org/gnome/ScreenSaver", "org.gnome.ScreenSaver"),
    ("org.mate.ScreenSaver", "/org/mate/ScreenSaver", "org.mate.ScreenSaver"),
    ("org.cinnamon.ScreenSaver", "/org/cinnamon/ScreenSaver", "org.cinnamon.ScreenSaver"),
    ("org.xfce.ScreenSaver", "/org/xfce/ScreenSaver", "org.xfce.ScreenSaver"),
];

/// Detected xdg-desktop-portal capabilities for Wayland sessions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PortalCapabilities {
    pub remote_desktop_version: Option<u32>,
    pub screencast_version: Option<u32>,
}

/// Unique same-PID X11 client matching an AT-SPI2 window: title + geometry beats title beats geometry;
/// ties or no evidence leave the identity unproven (`None`).
#[must_use]
pub fn match_x11_window(candidates: &[(u64, String, Rect)], title: &str, extents: Rect) -> Option<u64> {
    let score = |(_, t, b): &(u64, String, Rect)| {
        let title_eq = !title.is_empty() && t == title;
        let geometry =
            extents.width > 0.0 && extents.height > 0.0 && !b.moved_beyond(&extents, GEOMETRY_MATCH_TOLERANCE);
        u8::from(title_eq) * 2 + u8::from(geometry)
    };
    let best = candidates.iter().map(score).max().filter(|s| *s > 0)?;
    let mut hits = candidates.iter().filter(|c| score(c) == best);
    let first = hits.next()?;
    hits.next().is_none().then_some(first.0)
}

/// Stable non-zero surface identifier derived from `(pid, atspi_bus_name, atspi_object_path)`.
pub(super) fn derive_surface_id(pid: u32, bus: &str, path: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in pid.to_le_bytes().into_iter().chain(bus.bytes()).chain([0xff]).chain(path.bytes()) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    if hash == 0 { 1 } else { hash }
}

/// Local display number of `:N`, `:N.S`, or `unix:N`.
#[must_use]
pub fn local_display_number(display: &str) -> Option<u32> {
    let rest = display.strip_prefix(':').or_else(|| display.strip_prefix("unix:"))?;
    rest.split('.').next()?.parse().ok()
}

/// True only when the process actually listening on the display's Unix socket is `Xvfb` (kernel
/// `SO_PEERCRED` + `/proc/<pid>/exe`), never on an environment flag.
pub(super) fn is_xvfb_display(display: &str) -> bool {
    let Some(num) = local_display_number(display) else { return false };
    peer_pid(&format!("/tmp/.X11-unix/X{num}"))
        .and_then(read_proc_exe)
        .is_some_and(|exe| Path::new(&exe).file_name().is_some_and(|n| n == "Xvfb"))
}

/// True only when the peer process on an already-connected local X11 socket fd is `Xvfb`.
pub(super) fn is_xvfb_fd(fd: std::ffi::c_int) -> bool {
    peer_pid_of_fd(fd)
        .and_then(read_proc_exe)
        .is_some_and(|exe| Path::new(&exe).file_name().is_some_and(|n| n == "Xvfb"))
}

#[allow(unsafe_code, reason = "SO_PEERCRED has no safe std wrapper on stable Rust")]
fn peer_pid_of_fd(fd: std::ffi::c_int) -> Option<u32> {
    if fd < 0 {
        return None;
    }
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = libc::socklen_t::try_from(size_of::<libc::ucred>()).ok()?;
    // SAFETY: `fd` is a valid socket descriptor and `cred`/`len` describe a live, correctly sized buffer.
    let rc = unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len) };
    (rc == 0).then(|| u32::try_from(cred.pid).ok()).flatten().filter(|p| *p > 0)
}

fn peer_pid(socket: &str) -> Option<u32> {
    use std::os::fd::AsRawFd;
    let stream = std::os::unix::net::UnixStream::connect(socket).ok()?;
    peer_pid_of_fd(stream.as_raw_fd())
}

/// Bare runtime/interpreter executables that host multiple unrelated desktop apps (Python, Electron, Java, etc.).
#[must_use]
pub fn is_generic_runtime(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "python"
            | "python2"
            | "python3"
            | "electron"
            | "node"
            | "nodejs"
            | "java"
            | "javaw"
            | "ruby"
            | "perl"
            | "wish"
            | "mono"
            | "dotnet"
            | "sh"
            | "bash"
            | "dash"
            | "zsh"
    ) || lower.starts_with("python3.")
        || lower.starts_with("python2.")
        || lower.starts_with("wrapper-")
}

/// True when `/proc/<pid>/exe` points to a Chromium/Electron/browser runtime (by executable name
/// or adjacent Chromium/Electron resource pack files such as `icudtl.dat` / `resources.pak`).
#[must_use]
pub fn is_chromium_or_electron_exe(exe_path: &str) -> bool {
    let path = Path::new(exe_path);
    let base = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_ascii_lowercase();
    if [
        "chromium",
        "chrome",
        "electron",
        "brave",
        "msedge",
        "vivaldi",
        "opera",
        "firefox",
        "webkit",
        "cef",
    ]
    .iter()
    .any(|needle| base.contains(needle))
    {
        return true;
    }
    path.parent().is_some_and(|dir| {
        dir.join("icudtl.dat").exists()
            || dir.join("resources.pak").exists()
            || dir.join("chrome_100_percent.pak").exists()
    })
}

/// Disambiguate colliding Linux `app_id`s with `#pid` and ensure generic runtimes (`electron`,
/// `python`, `python3`, `java`, etc.) populate `app.name` from their primary window title (and
/// colliding multi-instance Electron packages disambiguate via per-instance AT-SPI2 / WM_CLASS
/// or primary window title while single-instance packages keep their immutable `package.json` name).
pub fn disambiguate_linux_apps(apps: &mut [AppInfo], primary_titles: &HashMap<u32, String>) {
    let empty = HashMap::new();
    disambiguate_linux_apps_with_meta(apps, primary_titles, &empty, &empty);
}

pub fn disambiguate_linux_apps_with_meta(
    apps: &mut [AppInfo],
    primary_titles: &HashMap<u32, String>,
    wm_classes: &HashMap<u32, String>,
    atspi_names: &HashMap<u32, String>,
) {
    let mut id_counts: HashMap<String, usize> = HashMap::new();
    for a in apps.iter() {
        *id_counts.entry(a.app_id.to_ascii_lowercase()).or_insert(0) += 1;
    }
    for a in apps.iter_mut() {
        let orig_id = a.app_id.clone();
        let count = id_counts.get(&orig_id.to_ascii_lowercase()).copied().unwrap_or(0);
        let exe_name = a
            .bundle_path
            .as_deref()
            .and_then(|p| Path::new(p).file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("");
        if is_libreoffice_exe(exe_name)
            && is_libreoffice_suite_wrapper(&a.name)
            && let Some(title) = primary_titles.get(&a.pid)
            && let Some(product) = infer_libreoffice_component_from_title(title).and_then(libreoffice_product_name)
        {
            a.name = product.to_string();
        }
        let generic = is_generic_runtime(&a.app_id)
            || is_generic_runtime(&a.name)
            || (is_generic_runtime(exe_name) && a.name.eq_ignore_ascii_case(exe_name));
        if count > 1 {
            a.app_id = format!("{}#{}", a.app_id, a.pid);
        }
        if generic
            && let Some(title) = primary_titles.get(&a.pid).filter(|t| !t.trim().is_empty())
        {
            a.name = plain_label(title, 80);
        } else if count > 1 && is_generic_runtime(exe_name) {
            // Multiple running processes share one unpacked runtime package (e.g. a multi-mode
            // Electron suite): prefer a distinct non-generic per-instance AT-SPI2/WM_CLASS label,
            // falling back to its primary window title so sibling apps remain distinguishable.
            let specific = |raw: Option<&String>| {
                raw.map(|s| plain_label(s, 80))
                    .filter(|s| !s.is_empty() && !is_generic_runtime(s) && !s.eq_ignore_ascii_case(&orig_id))
            };
            if let Some(label) = specific(atspi_names.get(&a.pid))
                .or_else(|| specific(wm_classes.get(&a.pid)))
                .or_else(|| primary_titles.get(&a.pid).map(|t| plain_label(t, 80)).filter(|t| !t.is_empty()))
            {
                a.name = label;
            }
        }
    }
}

/// Read immutable `productName` (or `name`) from an unpacked Electron app's `package.json` named on its
/// command line (capped at 16 KiB cmdline / 32 KiB manifest). Never consults mutable window titles.
/// Electron's browser process rewrites `/proc/<pid>/cmdline` into one space-joined string, so a lone entry
/// is split on spaces and rejoined to find paths that contain spaces; relative paths resolve against `cwd`.
fn read_electron_package_name_from_cmdline(cmdline: &[u8], cwd: &Path) -> Option<String> {
    let parts: Vec<String> =
        cmdline.split(|&b| b == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned()).collect();
    let tokens: Vec<&str> = match parts.as_slice() {
        [joined] => joined.split(' ').take(64).collect(),
        _ => parts.iter().map(String::as_str).take(64).collect(),
    };
    for i in 1..tokens.len() {
        if tokens[i].is_empty() || tokens[i].starts_with('-') {
            continue;
        }
        for j in (i..tokens.len()).rev() {
            if let Some(name) = package_name_at(&cwd.join(tokens[i..=j].join(" "))) {
                return Some(name);
            }
        }
    }
    None
}

fn package_name_at(app: &Path) -> Option<String> {
    let dir = if app.is_dir() { app } else { app.parent().filter(|_| app.is_file())? };
    let pkg_path = dir.join("package.json");
    let meta = fs::metadata(&pkg_path).ok()?;
    if !meta.is_file() || meta.len() > 32 * 1024 {
        return None;
    }
    let parsed: serde_json::Value = serde_json::from_str(&fs::read_to_string(&pkg_path).ok()?).ok()?;
    let candidate = parsed["productName"].as_str().or_else(|| parsed["name"].as_str())?;
    let cleaned = plain_label(candidate, 80);
    (!cleaned.is_empty() && !is_generic_runtime(&cleaned)).then_some(cleaned)
}

fn read_electron_package_name(pid: u32, exe: Option<&str>) -> Option<String> {
    let exe = Path::new(exe?);
    if !exe.file_name()?.to_str()?.eq_ignore_ascii_case("electron") {
        return None;
    }
    let resources = exe.parent()?.join("resources");
    if resources.join("app.asar").try_exists().ok()? {
        return None;
    }
    let app = resources.join("app");
    if app.is_dir() {
        return package_name_at(&app);
    }
    let bytes = fs::read(format!("/proc/{pid}/cmdline")).ok().filter(|bytes| bytes.len() <= 16 * 1024)?;
    let cwd = fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
    read_electron_package_name_from_cmdline(&bytes, &cwd)
}

/// Specificity rank for choosing a primary `WM_CLASS` across multiple X11 windows of the same PID:
/// specific app/component classes (`libreoffice-calc`, `Chromium`) outrank suite wrappers
/// (`libreoffice-startcenter`, `Soffice`), which outrank generic runtimes (`electron`, `python3`).
#[must_use]
pub(super) fn wm_class_specificity_rank(cls: &str) -> u8 {
    let lower = cls.trim().to_ascii_lowercase();
    if lower.is_empty() || is_generic_runtime(&lower) {
        0
    } else if is_libreoffice_suite_wrapper(&lower) {
        1
    } else {
        2
    }
}

const OFFICE_COMPONENTS: [(&str, &str); 6] = [
    ("libreoffice-calc", "LibreOffice Calc"),
    ("libreoffice-writer", "LibreOffice Writer"),
    ("libreoffice-impress", "LibreOffice Impress"),
    ("libreoffice-draw", "LibreOffice Draw"),
    ("libreoffice-base", "LibreOffice Base"),
    ("libreoffice-math", "LibreOffice Math"),
];

fn is_libreoffice_suite_wrapper(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "soffice"
            | "soffice.bin"
            | "libreoffice"
            | "libreoffice-startcenter"
            | "vclsalframe"
            | "vclsalframe.documentwindow"
    ) || lower.starts_with("libreoffice ") && !OFFICE_COMPONENTS.iter().any(|(id, _)| {
        id.strip_prefix("libreoffice-").is_some_and(|part| lower.contains(part))
    })
}

/// Infer the specific LibreOffice component (`libreoffice-calc`, `libreoffice-writer`, etc.) from
/// a primary window title (e.g. `"budget.ods — LibreOffice Calc"`) when `soffice.bin` was started
/// without component flags and its X11 `WM_CLASS` stayed on a suite wrapper.
#[must_use]
pub fn infer_libreoffice_component_from_title(title: &str) -> Option<&'static str> {
    OFFICE_COMPONENTS.into_iter().find_map(|(id, product)| {
        title.as_bytes().windows(product.len()).any(|part| part.eq_ignore_ascii_case(product.as_bytes())).then_some(id)
    })
}

/// Stable `app_id` of the LibreOffice suite process (`soffice.bin`), which hosts every component.
pub const LIBREOFFICE_APP_ID: &str = "libreoffice";

fn is_libreoffice_exe(exe_name: &str) -> bool {
    matches!(exe_name.to_ascii_lowercase().as_str(), "soffice.bin" | "soffice")
}

/// Product name (`"LibreOffice Calc"`) for a component id or class (`libreoffice-calc`, `LibreOffice Calc`).
#[must_use]
pub fn libreoffice_product_name(component: &str) -> Option<&'static str> {
    let name = component.trim();
    OFFICE_COMPONENTS.into_iter().find_map(|(id, product)| {
        (name.eq_ignore_ascii_case(id) || name.eq_ignore_ascii_case(product)).then_some(product)
    })
}

/// Infer the specific LibreOffice component (`libreoffice-calc`, `libreoffice-writer`, etc.) from
/// immutable `/proc/<pid>/cmdline` flags (`--calc`, `--writer`, ...) or launched document extensions
/// when `WM_CLASS` only reports a suite wrapper (`soffice` / `libreoffice-startcenter`).
pub(super) fn read_libreoffice_component_from_cmdline(cmdline: &[u8]) -> Option<String> {
    let mut args = cmdline.split(|&b| b == 0).map(|s| String::from_utf8_lossy(s)).filter(|s| !s.is_empty());
    let _argv0 = args.next()?;
    let mut from_ext: Option<&'static str> = None;
    for arg in args {
        let s = arg.trim();
        let lower = s.to_ascii_lowercase();
        if let Some(flag) = lower.strip_prefix("--").or_else(|| lower.strip_prefix('-'))
            && let Some((id, _)) = OFFICE_COMPONENTS.iter().find(|(id, _)| id.strip_prefix("libreoffice-") == Some(flag))
        {
            return Some((*id).to_string());
        }
        if from_ext.is_none() && !s.starts_with('-') {
            let ext = Path::new(s).extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
            from_ext = match ext.as_deref() {
                Some("ods" | "fods" | "xlsx" | "xls" | "xlsm" | "csv" | "tsv") => Some("libreoffice-calc"),
                Some("odt" | "fodt" | "docx" | "doc" | "rtf") => Some("libreoffice-writer"),
                Some("odp" | "fodp" | "pptx" | "ppt") => Some("libreoffice-impress"),
                Some("odg" | "fodg") => Some("libreoffice-draw"),
                Some("odb") => Some("libreoffice-base"),
                Some("odf") => Some("libreoffice-math"),
                _ => None,
            };
        }
    }
    from_ext.map(ToString::to_string)
}

fn read_libreoffice_component(pid: u32, exe: Option<&str>) -> Option<String> {
    let exe_base = exe
        .and_then(|p| Path::new(p).file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("");
    if !is_libreoffice_exe(exe_base) {
        return None;
    }
    let bytes = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    if bytes.len() > 16 * 1024 {
        return None;
    }
    read_libreoffice_component_from_cmdline(&bytes)
}

/// True when a `chrome` binary lives inside a Chromium installation directory (e.g. Debian/Ubuntu
/// `/usr/lib/chromium/chrome`, snap `/snap/chromium/.../chrome`, or Playwright `chromium-.../chrome`).
fn exe_is_chromium_bundle(exe_path: &str) -> bool {
    let path = Path::new(exe_path);
    let base = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_ascii_lowercase();
    if base != "chrome" {
        return false;
    }
    path.ancestors().skip(1).filter_map(|p| p.file_name()?.to_str()).any(|seg| {
        let lower = seg.to_ascii_lowercase();
        lower == "chromium" || lower == "chromium-browser" || lower.starts_with("chromium-")
    })
}

/// Resolves Linux `AppInfo` from `/proc/<pid>/exe`, `/proc/<pid>/comm`, AT-SPI2 app name, and X11 `WM_CLASS`.
/// Generic runtimes use their specific `WM_CLASS`, AT-SPI2 app name, or immutable Electron `package.json`
/// name as `app_id` so multiple hosted apps do not collide on one executable name, while `bundle_path`
/// always remains pinned to kernel `/proc/<pid>/exe`.
#[cfg(test)]
pub(super) fn resolve_app_info(
    pid: u32,
    exe: Option<String>,
    comm: Option<String>,
    atspi_name: Option<String>,
    wm_class: Option<String>,
    active: bool,
) -> AppInfo {
    resolve_app_info_with_pkg(pid, exe, comm, atspi_name, wm_class, None, active)
}

#[cfg(test)]
pub(super) fn resolve_app_info_with_pkg(
    pid: u32,
    exe: Option<String>,
    comm: Option<String>,
    atspi_name: Option<String>,
    wm_class: Option<String>,
    pkg_name: Option<String>,
    active: bool,
) -> AppInfo {
    resolve_app_info_full(pid, exe, comm, atspi_name, wm_class, pkg_name, None, active)
}

#[allow(clippy::too_many_arguments, reason = "pure Linux app-identity resolver inputs")]
pub(super) fn resolve_app_info_full(
    pid: u32,
    exe: Option<String>,
    comm: Option<String>,
    atspi_name: Option<String>,
    wm_class: Option<String>,
    pkg_name: Option<String>,
    suite_component: Option<String>,
    active: bool,
) -> AppInfo {
    let exe_name = exe
        .as_deref()
        .and_then(|p| std::path::Path::new(p).file_name())
        .and_then(|n| n.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let clean_atspi = atspi_name.map(|s| plain_label(&s, 80)).filter(|s| !s.is_empty());
    let clean_class = wm_class.map(|s| plain_label(&s, 80)).filter(|s| !s.is_empty());
    let clean_comm = comm.map(|s| plain_label(&s, 80)).filter(|s| !s.is_empty());
    let clean_pkg = pkg_name.map(|s| plain_label(&s, 80)).filter(|s| !s.is_empty());
    let clean_suite = suite_component.map(|s| plain_label(&s, 80)).filter(|s| !s.is_empty());

    let specific_atspi = clean_atspi.as_ref().filter(|n| !is_generic_runtime(n)).cloned();
    let effective_class = match (clean_class.as_ref(), clean_suite.as_ref()) {
        (Some(cls), Some(suite)) if is_libreoffice_suite_wrapper(cls) => Some(suite.clone()),
        (None, Some(suite)) => Some(suite.clone()),
        _ => clean_class.clone(),
    };
    let specific_class = effective_class.as_ref().filter(|n| !is_generic_runtime(n)).cloned();
    let specific_pkg = clean_pkg.as_ref().filter(|n| !is_generic_runtime(n)).cloned();

    // When AT-SPI2 merely echoes the raw binary basename (e.g. `soffice` / `soffice.bin` or
    // `chrome`), prefer the more specific `WM_CLASS` / suite component name (e.g.
    // `libreoffice-calc` or `Chromium-browser`) for display matching while keeping `app_id`
    // pinned to `exe_name` for non-generic native executables.
    fn strip_bin_ext(s: &str) -> &str {
        s.strip_suffix(".bin").or_else(|| s.strip_suffix(".BIN")).unwrap_or(s)
    }
    let atspi_is_raw_exe = specific_atspi
        .as_deref()
        .zip(exe_name.as_deref())
        .is_some_and(|(a, e)| strip_bin_ext(a).eq_ignore_ascii_case(strip_bin_ext(e)))
        || specific_atspi.as_deref().is_some_and(is_libreoffice_suite_wrapper);

    let mut name = specific_pkg
        .clone()
        .or_else(|| if atspi_is_raw_exe { specific_class.clone() } else { None })
        .or_else(|| specific_atspi.clone())
        .or_else(|| specific_class.clone())
        .or(clean_atspi)
        .or(effective_class)
        .or(clean_comm)
        .unwrap_or_else(|| pid.to_string());

    // Snap/deb/Playwright Chromium packages ship a `chrome` executable inside a `chromium*` path;
    // when neither AT-SPI2 nor WM_CLASS reported a distinct Chromium name, expose `"Chromium"` so
    // `list_apps()` and allowlist matching recognize it accurately.
    if exe.as_deref().is_some_and(exe_is_chromium_bundle) && name.eq_ignore_ascii_case("chrome") {
        name = "Chromium".to_string();
    }

    // LibreOffice runs every component in one `soffice.bin`: expose the product (`libreoffice` /
    // `"LibreOffice Calc"`, or `"LibreOffice"` for the Start Center and suite dialogs) rather than
    // internal names (`soffice.bin`, `libreoffice-startcenter`, `Soffice`) no user or allowlist names.
    if exe_name.as_deref().is_some_and(is_libreoffice_exe) {
        let component = [specific_class.as_deref(), clean_suite.as_deref(), specific_atspi.as_deref()]
            .into_iter()
            .flatten()
            .find_map(libreoffice_product_name);
        return AppInfo {
            app_id: LIBREOFFICE_APP_ID.to_string(),
            name: component.unwrap_or("LibreOffice").to_string(),
            pid,
            bundle_path: exe,
            code_identity: None,
            active,
            hidden: false,
        };
    }

    let app_id = match exe_name {
        Some(ref bin) if is_generic_runtime(bin) => {
            specific_pkg.or(specific_class).or(specific_atspi).unwrap_or_else(|| bin.clone())
        }
        Some(bin) => bin,
        None => name.clone(),
    };

    AppInfo { app_id, name: plain_label(&name, 80), pid, bundle_path: exe, code_identity: None, active, hidden: false }
}

pub(super) fn app_info(pid: u32, name: Option<String>, wm_class: Option<String>, active: bool) -> AppInfo {
    let exe = read_proc_exe(pid);
    let pkg = read_electron_package_name(pid, exe.as_deref());
    let suite = read_libreoffice_component(pid, exe.as_deref());
    let comm = fs::read_to_string(format!("/proc/{pid}/comm")).ok().map(|s| s.trim().to_string());
    resolve_app_info_full(pid, exe, comm, name, wm_class, pkg, suite, active)
}

/// Observed inputs to the fail-closed Linux screen-lock decision.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScreenLockInputs {
    /// True ONLY when the live display connection is currently verified headless `Xvfb`.
    pub verified_xvfb: bool,
    /// True when the session bus was reached and every screensaver service was probed cleanly.
    pub session_probed_completely: bool,
    /// True if any screensaver service returned `GetActive == true`.
    pub any_locker_locked: bool,
    /// True if at least one owned screensaver service returned `GetActive == false`.
    pub any_locker_unlocked: bool,
    /// True if any owned screensaver service failed or timed out on `GetActive` (or `NameHasOwner` failed).
    pub any_owned_locker_failed: bool,
    /// `org.freedesktop.login1.Session.LockedHint` (`Some(true)` is an immediate veto; `Some(false)`
    /// NEVER authorizes unlock without an authoritative screensaver answer on a real desktop).
    pub logind_locked_hint: Option<bool>,
    /// True if the screen-lock wall-clock budget elapsed or a probe timed out before completing.
    pub timed_out: bool,
    /// True if no screensaver service owns its D-Bus name (the probe still has to be complete).
    pub no_locker_service: bool,
    /// True if a known screen locker process runs (`i3lock`, `xsecurelock`, `xscreensaver`, ...).
    pub locker_process_running: bool,
    /// True if the X display answered just now. A dead display proves nothing about lockers.
    pub display_reachable: bool,
}

/// Screen lockers by `/proc/<pid>/comm` (kernel-truncated to 15 bytes). None of the non-D-Bus ones
/// can be asked whether they are locked, so any of them running keeps the fail-closed answer.
const LOCKER_PROCESSES: &[&str] = &[
    "i3lock",
    "i3lock-color",
    "xsecurelock",
    "slock",
    "xlock",
    "xtrlock",
    "physlock",
    "sxlock",
    "alock",
    "xscreensaver",
    "light-locker",
    "gnome-screensav",
    "mate-screensave",
    "cinnamon-screen",
    "xfce4-screensav",
    "kscreenlocker_g",
    "betterlockscree",
];

/// True if any process on this machine is a known screen locker.
pub(super) fn locker_process_running() -> bool {
    let Ok(dir) = fs::read_dir("/proc") else { return true };
    dir.flatten()
        .filter(|e| e.file_name().to_str().is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit())))
        .filter_map(|e| fs::read_to_string(e.path().join("comm")).ok())
        .any(|comm| LOCKER_PROCESSES.contains(&comm.trim_end()))
}

/// Pure fail-closed Linux screen-lock decision:
/// - Any positive lock signal (`GetActive == true` or `LockedHint == Some(true)`) is an immediate veto.
/// - Any owned locker failure/timeout or budget exhaustion fails closed on real desktops (an earlier
///   `GetActive == false` never survives a later timeout or owned-locker failure).
/// - On a real desktop, `LockedHint == Some(false)` NEVER overrides a missing/unverified screensaver;
///   unlock requires at least one authoritative `GetActive == false` with all other lockers clean.
/// - A reachable desktop with no screensaver service and no known locker process has nothing that could lock it.
/// - Only a live verified headless `Xvfb` display is exempt when no locker reports locked.
#[must_use]
pub fn evaluate_screen_locked(inputs: ScreenLockInputs) -> bool {
    if inputs.any_locker_locked || inputs.logind_locked_hint == Some(true) {
        return true;
    }
    if inputs.any_owned_locker_failed || inputs.timed_out {
        return !inputs.verified_xvfb;
    }
    if inputs.session_probed_completely && (inputs.any_locker_unlocked || (inputs.no_locker_service && inputs.display_reachable && !inputs.locker_process_running)) {
        return false;
    }
    !inputs.verified_xvfb
}

/// Checks Linux desktop lock-screen state via cached session `ScreenSaver.GetActive` (GNOME,
/// freedesktop, MATE, Cinnamon, XFCE) and cached system `org.freedesktop.login1` `LockedHint`,
/// strictly bounded by `SCREEN_LOCK_BUDGET` (450 ms).
pub(super) fn is_screen_locked(pool: &DbusPool, verified_xvfb: bool, display_reachable: bool) -> bool {
    let deadline = Instant::now() + SCREEN_LOCK_BUDGET;
    let mut inputs = ScreenLockInputs { verified_xvfb, display_reachable, ..ScreenLockInputs::default() };

    let rem = || deadline.saturating_duration_since(Instant::now());
    if let Ok(session) = pool.session_within(rem()) {
        let mut all_checked = true;
        let mut any_owned = false;
        for &(bus, path, iface) in SCREENSAVER_SERVICES {
            if Instant::now() >= deadline {
                inputs.timed_out = true;
                all_checked = false;
                break;
            }
            let owned = match session.call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "NameHasOwner",
                &(bus,),
            ) {
                Ok(reply) => match reply.body().deserialize::<bool>() {
                    Ok(v) => v,
                    Err(_) => {
                        inputs.any_owned_locker_failed = true;
                        all_checked = false;
                        break;
                    }
                },
                Err(err) if is_transport_error(&err) => {
                    pool.invalidate_session();
                    inputs.any_owned_locker_failed = true;
                    all_checked = false;
                    break;
                }
                Err(err) => {
                    if is_timeout_error(&err) {
                        inputs.timed_out = true;
                    }
                    inputs.any_owned_locker_failed = true;
                    all_checked = false;
                    break;
                }
            };
            if !owned {
                continue;
            }
            any_owned = true;
            if Instant::now() >= deadline {
                inputs.timed_out = true;
                all_checked = false;
                break;
            }
            match session.call_method(Some(bus), path, Some(iface), "GetActive", &()) {
                Ok(reply) => match reply.body().deserialize::<bool>() {
                    Ok(true) => return true,
                    Ok(false) => {
                        inputs.any_locker_unlocked = true;
                    }
                    Err(_) => {
                        inputs.any_owned_locker_failed = true;
                        all_checked = false;
                        break;
                    }
                },
                Err(err) if is_transport_error(&err) => {
                    pool.invalidate_session();
                    inputs.any_owned_locker_failed = true;
                    all_checked = false;
                    break;
                }
                Err(err) => {
                    if is_timeout_error(&err) {
                        inputs.timed_out = true;
                    }
                    inputs.any_owned_locker_failed = true;
                    all_checked = false;
                    break;
                }
            }
        }
        inputs.session_probed_completely = all_checked;
        inputs.no_locker_service = all_checked && !any_owned;
    } else if Instant::now() >= deadline {
        inputs.timed_out = true;
    }

    // Even when a screensaver answered unlocked (or on Xvfb), check logind LockedHint as an
    // immediate lock veto within the remaining wall-clock budget.
    if !inputs.timed_out
        && let Some(left) = deadline.checked_duration_since(Instant::now())
    {
        match pool.system_within(left) {
            Ok(system) => {
                if Instant::now() >= deadline {
                    inputs.timed_out = true;
                } else {
                    match system.call_method(
                        Some("org.freedesktop.login1"),
                        "/org/freedesktop/login1",
                        Some("org.freedesktop.login1.Manager"),
                        "GetSessionByPID",
                        &(std::process::id(),),
                    ) {
                        Ok(reply) => {
                            if Instant::now() >= deadline {
                                inputs.timed_out = true;
                            } else if let Ok(session_path) =
                                reply.body().deserialize::<zbus::zvariant::OwnedObjectPath>()
                            {
                                match system.call_method(
                                    Some("org.freedesktop.login1"),
                                    session_path.as_str(),
                                    Some("org.freedesktop.DBus.Properties"),
                                    "Get",
                                    &("org.freedesktop.login1.Session", "LockedHint"),
                                ) {
                                    Ok(prop_reply) => {
                                        if let Ok(val) = prop_reply.body().deserialize::<zbus::zvariant::OwnedValue>()
                                            && let Ok(locked) = bool::try_from(&val)
                                        {
                                            inputs.logind_locked_hint = Some(locked);
                                        }
                                    }
                                    Err(err) if is_transport_error(&err) => {
                                        pool.invalidate_system();
                                        inputs.timed_out = true;
                                    }
                                    Err(err) if is_timeout_error(&err) => {
                                        inputs.timed_out = true;
                                    }
                                    Err(_) => {}
                                }
                            }
                        }
                        Err(err) if is_transport_error(&err) => {
                            pool.invalidate_system();
                        }
                        Err(err) if is_timeout_error(&err) => {
                            inputs.timed_out = true;
                        }
                        Err(_) => {}
                    }
                }
            }
            Err(err) => {
                if Instant::now() >= deadline || err.contains("timed out") {
                    inputs.timed_out = true;
                }
            }
        }
    }

    if inputs.no_locker_service && display_reachable && !verified_xvfb {
        inputs.locker_process_running = locker_process_running();
    }
    evaluate_screen_locked(inputs)
}

/// Probes `org.freedesktop.portal.Desktop` for `RemoteDesktop` and `ScreenCast` presence/versions
/// over the cached session D-Bus with a strict short timeout (<500ms) so Wayland-only desktops
/// (GNOME 49 / Fedora 43+) accurately report capabilities and never crash or hang.
pub(super) fn probe_desktop_portals(pool: &DbusPool) -> PortalCapabilities {
    let deadline = Instant::now() + PORTAL_PROBE_BUDGET;
    let Ok(session) = pool.session_within(deadline.saturating_duration_since(Instant::now())) else {
        return PortalCapabilities::default();
    };
    let portal = Obj::new("org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop");
    let mut caps = PortalCapabilities::default();
    let mut need_introspect = false;
    let mut service_missing = false;
    let mut transport_failed = false;

    for (iface, slot) in [
        ("org.freedesktop.portal.RemoteDesktop", &mut caps.remote_desktop_version),
        ("org.freedesktop.portal.ScreenCast", &mut caps.screencast_version),
    ] {
        if Instant::now() >= deadline {
            break;
        }
        match session.call_method(
            Some(portal.bus.as_str()),
            portal.path.as_str(),
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(iface, "version"),
        ) {
            Ok(reply) => {
                if let Ok(val) = reply.body().deserialize::<zbus::zvariant::OwnedValue>()
                    && let Ok(ver) = u32::try_from(val)
                    && ver > 0
                {
                    *slot = Some(ver);
                }
            }
            Err(err) if is_transport_error(&err) => {
                pool.invalidate_session();
                transport_failed = true;
                break;
            }
            Err(zbus::Error::MethodError(name, _, _))
                if name.as_str() == "org.freedesktop.DBus.Error.ServiceUnknown"
                    || name.as_str() == "org.freedesktop.DBus.Error.NameHasNoOwner" =>
            {
                service_missing = true;
                break;
            }
            Err(_) => {
                need_introspect = true;
            }
        }
    }

    if !transport_failed && need_introspect && !service_missing && Instant::now() < deadline {
        match session.call_method(
            Some(portal.bus.as_str()),
            portal.path.as_str(),
            Some("org.freedesktop.DBus.Introspectable"),
            "Introspect",
            &(),
        ) {
            Ok(reply) => {
                if let Ok(xml) = reply.body().deserialize::<String>() {
                    if caps.remote_desktop_version.is_none() && xml.contains("org.freedesktop.portal.RemoteDesktop") {
                        caps.remote_desktop_version = Some(1);
                    }
                    if caps.screencast_version.is_none() && xml.contains("org.freedesktop.portal.ScreenCast") {
                        caps.screencast_version = Some(1);
                    }
                }
            }
            Err(err) if is_transport_error(&err) => pool.invalidate_session(),
            Err(_) => {}
        }
    }

    caps
}

/// Disallowed shells, generic wrappers/interpreters, and privilege-escalation binaries that
/// `launch_app_background` will never spawn (checked both before and after symlink canonicalization).
#[must_use]
pub fn is_disallowed_launcher_binary(program: &str) -> bool {
    let base = Path::new(program).file_name().and_then(|n| n.to_str()).unwrap_or(program).trim().to_ascii_lowercase();
    matches!(
        base.as_str(),
        "sh" | "bash"
            | "dash"
            | "zsh"
            | "fish"
            | "ksh"
            | "csh"
            | "tcsh"
            | "ash"
            | "busybox"
            | "env"
            | "sudo"
            | "su"
            | "pkexec"
            | "doas"
            | "gksu"
            | "kdesu"
            | "gksudo"
            | "kdesudo"
            | "xdg-open"
            | "gio"
            | "perl"
            | "python"
            | "python2"
            | "python3"
            | "ruby"
            | "node"
            | "nodejs"
            | "awk"
            | "gawk"
    ) || base.starts_with("python")
        || base.starts_with("perl")
}

/// Validates a Linux app/desktop identifier before filesystem lookup (no path traversal, flags, or shell chars).
#[must_use]
pub fn is_safe_linux_app_id(app_id: &str) -> bool {
    !app_id.is_empty()
        && app_id.len() <= 255
        && !app_id.starts_with('-')
        && !app_id.contains("..")
        && app_id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

fn is_safe_desktop_env_assignment(tok: &str) -> bool {
    let Some((key, _)) = tok.split_once('=') else {
        return false;
    };
    if key.is_empty()
        || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        || key.bytes().next().is_some_and(|b| b.is_ascii_digit())
    {
        return false;
    }
    let upper = key.to_ascii_uppercase();
    // Reject loader/interpreter/shell-hijack environment variables unconditionally.
    !(upper.starts_with("LD_")
        || upper.starts_with("PYTHON")
        || upper.starts_with("PERL")
        || upper.starts_with("RUBY")
        || upper.starts_with("NODE_")
        || upper.starts_with("BASH_")
        || matches!(
            upper.as_str(),
            "PATH" | "ENV" | "IFS" | "PROMPT_COMMAND" | "GCONV_PATH" | "HOSTALIASES" | "TMPDIR" | "SHELL"
        ))
}

/// Validates a Linux launch query (`app_id` or human-readable desktop `Name`, e.g. `"LibreOffice Calc"`):
/// permits ASCII spaces in display names while rejecting path traversal, flags, control/shell chars.
fn is_safe_linux_launch_query(query: &str) -> bool {
    let trimmed = query.trim();
    !trimmed.is_empty()
        && trimmed.len() <= 255
        && !trimmed.starts_with('-')
        && !trimmed.contains("..")
        && trimmed.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' '))
}

/// Normalize a desktop app identifier or display name into lowercase space-separated words.
fn normalize_launch_words(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = true;
    for ch in raw.trim().chars() {
        if matches!(ch, '-' | '_' | ' ') {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch.to_ascii_lowercase());
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Context from the enclosing `[Desktop Entry]` section used for spec-compliant `%c`, `%k`, and `%i`
/// field-code expansion.
#[derive(Debug, Clone, Default)]
pub struct DesktopEntryContext<'a> {
    pub name: Option<&'a str>,
    pub icon: Option<&'a str>,
    pub desktop_path: Option<&'a str>,
}

fn is_valid_strippable_field_code(code: char) -> bool {
    matches!(code, 'f' | 'F' | 'u' | 'U' | 'd' | 'D' | 'n' | 'N' | 'v' | 'm')
}

/// Parse a freedesktop Desktop Entry `Exec=` value into `(program, args)` per the Desktop Entry spec:
/// - preserves quoted empty arguments (`""`)
/// - unescapes `%%` -> `%`
/// - strips ONLY valid standalone file/URL/deprecated field codes (`%f`, `%F`, `%u`, `%U`, `%d`, `%D`, `%n`, `%N`, `%v`, `%m`)
/// - expands `%c` (`Name`), `%k` (desktop file path), and `%i` (`--icon` + `Icon` when present)
/// - rejects unknown `%X` field codes, unclosed quotes, control characters, disallowed wrappers, and blocked apps.
#[must_use]
pub fn parse_desktop_exec_with_context(
    exec_line: &str,
    ctx: &DesktopEntryContext<'_>,
) -> Option<(String, Vec<String>)> {
    if exec_line.chars().any(char::is_control) {
        return None;
    }
    let mut tokens: Vec<(String, bool)> = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut has_token = false;
    let mut was_quoted = false;

    for ch in exec_line.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            has_token = true;
            continue;
        }
        if in_quotes {
            match ch {
                '\\' => escaped = true,
                '"' => in_quotes = false,
                c => {
                    cur.push(c);
                    has_token = true;
                }
            }
            continue;
        }
        match ch {
            '"' => {
                in_quotes = true;
                has_token = true;
                was_quoted = true;
            }
            '\\' => {
                escaped = true;
                has_token = true;
            }
            c if c.is_ascii_whitespace() => {
                if has_token {
                    tokens.push((std::mem::take(&mut cur), was_quoted));
                    has_token = false;
                    was_quoted = false;
                }
            }
            c => {
                cur.push(c);
                has_token = true;
            }
        }
    }
    if in_quotes || escaped {
        return None;
    }
    if has_token {
        tokens.push((cur, was_quoted));
    }
    if tokens.is_empty() {
        return None;
    }

    let (mut raw_program, _) = tokens.remove(0);
    // Unwrap Snap/freedesktop `Exec=env BAMF_DESKTOP_FILE_HINT=... /snap/bin/<app> ...` ONLY when
    // `env` is immediately followed by one or more benign `KEY=VALUE` assignments and a real
    // non-disallowed executable (never permits bare `env <cmd>`, `env -S`, or loader env vars).
    let prog_base = Path::new(&raw_program)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(raw_program.as_str())
        .to_ascii_lowercase();
    if prog_base == "env" {
        let mut assignment_count = 0usize;
        while let Some((tok, quoted)) = tokens.first() {
            if !*quoted && is_safe_desktop_env_assignment(tok) {
                tokens.remove(0);
                assignment_count += 1;
            } else {
                break;
            }
        }
        if assignment_count == 0 || tokens.is_empty() {
            return None;
        }
        raw_program = tokens.remove(0).0;
    }
    // Reject field codes in argv[0]; allow only literal `%%` -> `%`.
    let mut program = String::with_capacity(raw_program.len());
    let mut pchars = raw_program.chars().peekable();
    while let Some(c) = pchars.next() {
        if c == '%' {
            if pchars.next() == Some('%') {
                program.push('%');
            } else {
                return None;
            }
        } else {
            program.push(c);
        }
    }

    if program.is_empty() || is_disallowed_launcher_binary(&program) {
        return None;
    }
    if let Some(base) = Path::new(&program).file_name().and_then(|n| n.to_str())
        && blocked_app_reason(base).is_some()
    {
        return None;
    }

    let mut args = Vec::with_capacity(tokens.len());
    for (tok, quoted) in tokens {
        if tok.is_empty() {
            if quoted {
                args.push(String::new());
            }
            continue;
        }
        // Standalone two-character `%X` tokens.
        if !quoted && tok.len() == 2 && tok.starts_with('%') {
            let code = tok.chars().nth(1)?;
            match code {
                '%' => {
                    args.push("%".to_string());
                    continue;
                }
                c if is_valid_strippable_field_code(c) => {
                    continue;
                }
                'c' => {
                    if let Some(name) = ctx.name.filter(|s| !s.is_empty()) {
                        args.push(name.to_string());
                    }
                    continue;
                }
                'k' => {
                    if let Some(path) = ctx.desktop_path.filter(|s| !s.is_empty()) {
                        args.push(path.to_string());
                    }
                    continue;
                }
                'i' => {
                    if let Some(icon) = ctx.icon.filter(|s| !s.is_empty()) {
                        args.push("--icon".to_string());
                        args.push(icon.to_string());
                    }
                    continue;
                }
                _ => return None,
            }
        }
        // Embedded `%` sequences inside a longer (or quoted) token.
        let mut expanded = String::with_capacity(tok.len());
        let mut chars = tok.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '%' {
                match chars.next() {
                    Some('%') => expanded.push('%'),
                    Some('c') => {
                        if let Some(name) = ctx.name {
                            expanded.push_str(name);
                        }
                    }
                    Some('k') => {
                        if let Some(path) = ctx.desktop_path {
                            expanded.push_str(path);
                        }
                    }
                    // Unknown `%X`, lone trailing `%`, or non-standalone `%i`/file/URL codes are rejected.
                    _ => return None,
                }
            } else {
                expanded.push(c);
            }
        }
        if !expanded.is_empty() || quoted {
            args.push(expanded);
        }
    }
    Some((program, args))
}

/// Parse a freedesktop Desktop Entry `Exec=` value without surrounding entry metadata.
#[must_use]
pub fn parse_desktop_exec(exec_line: &str) -> Option<(String, Vec<String>)> {
    parse_desktop_exec_with_context(exec_line, &DesktopEntryContext::default())
}

/// Parse the `[Desktop Entry]` section of a `.desktop` file into `(program, args)`, expanding `%c`,
/// `%i`, and `%k` (when `desktop_path` is provided).
#[must_use]
pub fn parse_desktop_entry_with_path(contents: &str, desktop_path: Option<&Path>) -> Option<(String, Vec<String>)> {
    let mut in_desktop_entry = false;
    let mut is_application = false;
    let mut hidden = false;
    let mut exec_raw: Option<&str> = None;
    let mut name_raw: Option<&str> = None;
    let mut icon_raw: Option<&str> = None;

    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_desktop_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_desktop_entry {
            continue;
        }
        if let Some((key, val)) = line.split_once('=') {
            let key = key.trim();
            let val = val.trim();
            match key {
                "Type" => is_application = val == "Application",
                "Hidden" => hidden = val.eq_ignore_ascii_case("true"),
                "Exec" => exec_raw = Some(val),
                "Name" => name_raw = Some(val),
                "Icon" => icon_raw = Some(val),
                _ => {}
            }
        }
    }
    if !is_application || hidden {
        return None;
    }
    let ctx =
        DesktopEntryContext { name: name_raw, icon: icon_raw, desktop_path: desktop_path.and_then(|p| p.to_str()) };
    parse_desktop_exec_with_context(exec_raw?, &ctx)
}

/// Parse the `[Desktop Entry]` section of a `.desktop` file into `(program, args)`.
#[must_use]
pub fn parse_desktop_entry(contents: &str) -> Option<(String, Vec<String>)> {
    parse_desktop_entry_with_path(contents, None)
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111) != 0)
}

/// Resolve `program` strictly through `trusted_dirs` (never inherited `PATH`), canonicalize symlinks,
/// and verify that neither the requested basename nor the canonical target is a disallowed wrapper or
/// blocked application.
pub fn resolve_and_verify_executable_in_dirs(program: &str, trusted_dirs: &[&Path]) -> Result<PathBuf, DriverError> {
    if program.is_empty() || program.chars().any(char::is_control) {
        return Err(DriverError::refused(RefusalCode::InvalidAction, "invalid executable path"));
    }
    if is_disallowed_launcher_binary(program) {
        return Err(DriverError::refused(
            RefusalCode::BlockedApp,
            format!("refusing to spawn generic shell/wrapper binary \"{program}\""),
        ));
    }
    if let Some(base) = Path::new(program).file_name().and_then(|n| n.to_str())
        && let Some(reason) = blocked_app_reason(base)
    {
        return Err(DriverError::refused(RefusalCode::BlockedApp, format!("{program} is blocked: {reason}")));
    }

    let candidate = if program.contains('/') {
        let p = Path::new(program);
        if !p.is_absolute() {
            return Err(DriverError::refused(
                RefusalCode::InvalidAction,
                format!("relative executable path \"{program}\" is not permitted"),
            ));
        }
        if !is_executable_file(p) {
            return Err(DriverError::new(format!("executable \"{program}\" not found or not executable")));
        }
        p.to_path_buf()
    } else {
        let mut found = None;
        for dir in trusted_dirs {
            let p = dir.join(program);
            if is_executable_file(&p) {
                found = Some(p);
                break;
            }
        }
        found.ok_or_else(|| {
            DriverError::new(format!("executable \"{program}\" not found in trusted system directories"))
        })?
    };

    let canonical = fs::canonicalize(&candidate).map_err(|err| {
        DriverError::new(format!("failed to canonicalize executable \"{}\": {err}", candidate.display()))
    })?;
    if !is_executable_file(&canonical) {
        return Err(DriverError::new(format!(
            "canonical target \"{}\" is not an executable file",
            canonical.display()
        )));
    }
    let canonical_str = canonical.to_string_lossy();
    if is_disallowed_launcher_binary(&canonical_str) {
        return Err(DriverError::refused(
            RefusalCode::BlockedApp,
            format!("canonical executable \"{canonical_str}\" is a disallowed shell/wrapper binary"),
        ));
    }
    if let Some(reason) = blocked_app_reason(&canonical_str) {
        return Err(DriverError::refused(RefusalCode::BlockedApp, format!("{canonical_str} is blocked: {reason}")));
    }
    if let Some(base) = canonical.file_name().and_then(|n| n.to_str())
        && let Some(reason) = blocked_app_reason(base)
    {
        return Err(DriverError::refused(RefusalCode::BlockedApp, format!("{canonical_str} is blocked: {reason}")));
    }
    Ok(canonical)
}

fn desktop_search_dirs(home_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::with_capacity(6);
    if let Some(home) = home_dir {
        dirs.push(home.join(".local/share/applications"));
        dirs.push(home.join(".local/share/flatpak/exports/share/applications"));
    }
    dirs.push(PathBuf::from("/usr/local/share/applications"));
    dirs.push(PathBuf::from("/usr/share/applications"));
    dirs.push(PathBuf::from("/var/lib/flatpak/exports/share/applications"));
    dirs.push(PathBuf::from("/var/lib/snapd/desktop/applications"));
    dirs
}

fn verify_desktop_entry_in_dirs(
    app_id: &str,
    desktop_path: &Path,
    contents: &str,
    trusted_bin_dirs: &[&Path],
) -> Result<(String, Vec<String>), DriverError> {
    if let Some(stem) = desktop_path.file_stem().and_then(|s| s.to_str())
        && let Some(reason) = blocked_app_reason(stem)
    {
        return Err(DriverError::refused(RefusalCode::BlockedApp, format!("{stem} is blocked: {reason}")));
    }
    let (raw_program, args) = parse_desktop_entry_with_path(contents, Some(desktop_path)).ok_or_else(|| {
        DriverError::refused(
            RefusalCode::BlockedApp,
            format!("desktop entry for {app_id} is missing a safe, non-blocked Application Exec command"),
        )
    })?;
    let canonical = resolve_and_verify_executable_in_dirs(&raw_program, trusted_bin_dirs)?;
    Ok((canonical.to_string_lossy().into_owned(), args))
}

const MAX_DESKTOP_SCAN_BYTES: u64 = 512 * 1024;

struct DesktopEntryMeta {
    is_application: bool,
    hidden: bool,
    no_display: bool,
    name: Option<String>,
    wm_class: Option<String>,
}

fn parse_desktop_meta(contents: &str) -> DesktopEntryMeta {
    let mut in_desktop_entry = false;
    let mut meta = DesktopEntryMeta {
        is_application: false,
        hidden: false,
        no_display: false,
        name: None,
        wm_class: None,
    };
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_desktop_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_desktop_entry {
            continue;
        }
        if let Some((key, val)) = line.split_once('=') {
            let key = key.trim();
            let val = val.trim();
            match key {
                "Type" => meta.is_application = val == "Application",
                "Hidden" => meta.hidden = val.eq_ignore_ascii_case("true"),
                "NoDisplay" => meta.no_display = val.eq_ignore_ascii_case("true"),
                "Name" if meta.name.is_none() => meta.name = Some(val.to_string()),
                "StartupWMClass" if meta.wm_class.is_none() => meta.wm_class = Some(val.to_string()),
                _ => {}
            }
        }
    }
    meta
}

fn strip_browser_suffix(s: &str) -> &str {
    s.strip_suffix("-browser")
        .or_else(|| s.strip_suffix("_browser"))
        .or_else(|| s.strip_suffix(" web browser"))
        .or_else(|| s.strip_suffix(" browser"))
        .unwrap_or(s)
}

fn desktop_meta_matches_query(meta: &DesktopEntryMeta, stem: &str, query: &str) -> Option<u8> {
    if !meta.is_application || meta.hidden {
        return None;
    }
    let q_low = query.trim().to_ascii_lowercase();
    let q_words = normalize_launch_words(&q_low);
    let q_base = strip_browser_suffix(&q_low);
    let q_base_words = strip_browser_suffix(&q_words);
    let q_hyphen = q_words.replace(' ', "-");

    let stem_low = stem.to_ascii_lowercase();
    let stem_words = normalize_launch_words(&stem_low);
    let stem_base = strip_browser_suffix(&stem_low);

    // Tier 1: exact stem, hyphenated display-name stem, snap `<id>_<id>`, or `<id>-browser`.
    if stem_low == q_low || stem_low == q_hyphen {
        return Some(1);
    }
    let snap_stem = format!("{q_base}_{q_base}");
    if stem_low == snap_stem
        || stem_base == q_base
        || stem_words == q_words
        || (q_low == "chrome" && stem_low == "google-chrome")
    {
        return Some(2);
    }

    // Tier 3: reverse-DNS last segment (e.g. `org.chromium.Chromium`, `com.google.Chrome`).
    if let Some((_, last_seg)) = stem_low.rsplit_once('.')
        && (last_seg == q_low || last_seg == q_base)
    {
        return Some(3);
    }

    // Tier 4: `StartupWMClass` match (handling `-browser` on either side and `google-chrome` for `chrome`).
    if let Some(wm) = meta.wm_class.as_deref() {
        let wm_low = wm.trim().to_ascii_lowercase();
        let wm_base = strip_browser_suffix(&wm_low);
        if wm_low == q_low
            || wm_base == q_base
            || wm_low == q_hyphen
            || (q_low == "chrome" && wm_low == "google-chrome")
        {
            return Some(4);
        }
    }

    // Tier 5: `[Desktop Entry] Name=` match (exact, word-normalized, stripping `Web Browser`, or `Google Chrome` for `chrome`).
    if let Some(name) = meta.name.as_deref() {
        let name_words = normalize_launch_words(name);
        let name_base_words = strip_browser_suffix(&name_words);
        if name_words == q_words
            || name_base_words == q_base_words
            || (q_low == "chrome" && name_words == "google chrome")
        {
            return Some(5);
        }
    }
    None
}

/// Safely resolve `app_id` (desktop stem, `StartupWMClass`, or display `Name` such as
/// `"LibreOffice Calc"`) to `(canonical_program, args)` from freedesktop `.desktop` entries or
/// trusted system binary directories, with zero shell invocation, zero `PATH` lookup, symlink
/// canonicalization, and strict blocked-app/wrapper enforcement.
pub(super) fn resolve_launch_command_in(
    app_id: &str,
    desktop_dirs: &[PathBuf],
    trusted_bin_dirs: &[&Path],
) -> Result<(String, Vec<String>), DriverError> {
    let trimmed = app_id.trim();
    if let Some(reason) = blocked_app_reason(trimmed) {
        return Err(DriverError::refused(RefusalCode::BlockedApp, format!("{trimmed} is blocked: {reason}")));
    }
    if !is_safe_linux_launch_query(trimmed) {
        return Err(DriverError::refused(
            RefusalCode::InvalidAction,
            format!("\"{app_id}\" is not a valid Linux application identifier"),
        ));
    }
    let want_hyphen = normalize_launch_words(trimmed).replace(' ', "-");
    let direct_files: Vec<String> = if want_hyphen.eq_ignore_ascii_case(trimmed) {
        vec![format!("{trimmed}.desktop")]
    } else {
        vec![format!("{trimmed}.desktop"), format!("{want_hyphen}.desktop")]
    };
    let mut best_match: Option<((u8, bool), PathBuf, String)> = None;
    for dir in desktop_dirs {
        for candidate_file in &direct_files {
            if !candidate_file.contains(' ') {
                let exact = dir.join(candidate_file);
                if let Ok(contents) = fs::read_to_string(&exact) {
                    return verify_desktop_entry_in_dirs(trimmed, &exact, &contents, trusted_bin_dirs);
                }
            }
        }
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                let Some(stem) = name_str.strip_suffix(".desktop").or_else(|| name_str.strip_suffix(".DESKTOP")) else {
                    continue;
                };
                let path = entry.path();
                if !fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() <= MAX_DESKTOP_SCAN_BYTES) {
                    continue;
                }
                let Ok(contents) = fs::read_to_string(&path) else {
                    continue;
                };
                let meta = parse_desktop_meta(&contents);
                let Some(tier) = desktop_meta_matches_query(&meta, stem, trimmed) else {
                    continue;
                };
                // Lower `(tier, no_display)` wins: exact visible entries beat `NoDisplay=true` entries.
                let key = (tier, meta.no_display);
                if key == (1, false) {
                    return verify_desktop_entry_in_dirs(trimmed, &path, &contents, trusted_bin_dirs);
                }
                if best_match.as_ref().is_none_or(|(best_key, _, _)| key < *best_key) {
                    best_match = Some((key, path, contents));
                }
            }
        }
    }
    if let Some((_, path, contents)) = best_match {
        return verify_desktop_entry_in_dirs(trimmed, &path, &contents, trusted_bin_dirs);
    }
    if !is_safe_linux_app_id(trimmed) {
        return Err(DriverError::new(format!("no desktop entry found for \"{trimmed}\"")));
    }
    if is_disallowed_launcher_binary(trimmed) {
        return Err(DriverError::refused(
            RefusalCode::BlockedApp,
            format!("refusing to spawn generic shell/wrapper binary \"{trimmed}\""),
        ));
    }
    let mut bin_candidates: Vec<String> = vec![trimmed.to_string()];
    let lower = trimmed.to_ascii_lowercase();
    if let Some(stripped) = lower.strip_suffix(".bin")
        && !stripped.is_empty()
    {
        bin_candidates.push(stripped.to_string());
    }
    let stripped_browser = strip_browser_suffix(&lower);
    if stripped_browser != lower && !stripped_browser.is_empty() {
        bin_candidates.push(stripped_browser.to_string());
    }
    if lower == "chrome" {
        bin_candidates.push("google-chrome".to_string());
        bin_candidates.push("google-chrome-stable".to_string());
    }
    let mut last_err = None;
    for cand in &bin_candidates {
        match resolve_and_verify_executable_in_dirs(cand, trusted_bin_dirs) {
            Ok(canonical) => return Ok((canonical.to_string_lossy().into_owned(), Vec::new())),
            Err(err) if err.refusal.is_some() => return Err(err),
            Err(err) => {
                if last_err.is_none() {
                    last_err = Some(err);
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| {
        DriverError::new(format!("executable \"{trimmed}\" not found in trusted system directories"))
    }))
}

pub(super) fn resolve_launch_command(
    app_id: &str,
    home_dir: Option<&Path>,
) -> Result<(String, Vec<String>), DriverError> {
    let desktop_dirs = desktop_search_dirs(home_dir);
    let bin_dirs: Vec<&Path> = TRUSTED_BIN_DIRS.iter().map(Path::new).collect();
    resolve_launch_command_in(app_id, &desktop_dirs, &bin_dirs)
}

#[cfg(test)]
mod tests {
    use super::{is_safe_linux_app_id, parse_desktop_entry, parse_desktop_exec, resolve_app_info};
    use crate::policy::blocked_app_info_reason;

    #[test]
    fn generic_runtimes_use_distinct_wm_class_and_atspi_ids() {
        let app_a = resolve_app_info(
            101,
            Some("/usr/bin/python3.12".into()),
            Some("python3".into()),
            Some("SampleApp".into()),
            Some("SampleApp".into()),
            true,
        );
        let app_b = resolve_app_info(
            102,
            Some("/usr/bin/python3.12".into()),
            Some("python".into()),
            None,
            Some("WatcherApp".into()),
            false,
        );
        assert_eq!(app_a.app_id, "SampleApp");
        assert_eq!(app_a.name, "SampleApp");
        assert_eq!(app_b.app_id, "WatcherApp");
        assert_eq!(app_b.name, "WatcherApp");
        assert_ne!(app_a.app_id, app_b.app_id);

        let mail = resolve_app_info(
            201,
            Some("/opt/electron/electron".into()),
            Some("electron".into()),
            Some("MailClient".into()),
            Some("MailClient".into()),
            false,
        );
        let chat = resolve_app_info(
            202,
            Some("/opt/electron/electron".into()),
            Some("electron".into()),
            Some("TeamChat".into()),
            Some("TeamChat".into()),
            false,
        );
        assert_eq!(mail.app_id, "MailClient");
        assert_eq!(chat.app_id, "TeamChat");
    }

    #[test]
    fn native_and_blocked_binaries_preserve_executable_identity() {
        let kp = resolve_app_info(
            301,
            Some("/usr/bin/keepassxc".into()),
            Some("keepassxc".into()),
            Some("KeePassXC".into()),
            Some("NotKeePass".into()),
            false,
        );
        assert_eq!(kp.app_id, "keepassxc");
        assert!(blocked_app_info_reason(&kp).is_some());

        // Multi-component launcher whose AT-SPI echoes the raw `.bin` binary prefers WM_CLASS for display name.
        let suite = resolve_app_info(
            302,
            Some("/usr/lib/office/program/suite.bin".into()),
            Some("suite.bin".into()),
            Some("suite.bin".into()),
            Some("office-sheet".into()),
            false,
        );
        assert_eq!(suite.app_id, "suite.bin");
        assert_eq!(suite.name, "office-sheet");
    }

    #[test]
    fn electron_package_json_yields_immutable_app_identity() -> std::io::Result<()> {
        let dir = std::env::temp_dir().join(format!("computah-pkg-test-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("package.json"), r#"{"name":"sample-desk","productName":"Sample Desk"}"#)?;
        let cmdline = format!("/opt/electron/electron\0--no-sandbox\0{}\0", dir.display());
        let parsed = super::read_electron_package_name_from_cmdline(cmdline.as_bytes(), std::path::Path::new("/"));
        assert_eq!(parsed.as_deref(), Some("Sample Desk"));
        // Electron rewrites its cmdline into one space-joined string; paths with spaces still resolve.
        let spaced = dir.join("My App");
        std::fs::create_dir_all(&spaced)?;
        std::fs::write(spaced.join("package.json"), r#"{"name":"my-app","productName":"My App"}"#)?;
        std::fs::write(spaced.join("main.js"), "")?;
        let joined = "/opt/electron/electron --no-sandbox My App/main.js --flag\0";
        assert_eq!(super::read_electron_package_name_from_cmdline(joined.as_bytes(), &dir).as_deref(), Some("My App"));
        assert_eq!(super::read_electron_package_name_from_cmdline(b"/opt/electron/electron .\0", &spaced).as_deref(), Some("My App"));
        let info = super::resolve_app_info_with_pkg(
            401,
            Some("/opt/electron/electron".into()),
            Some("electron".into()),
            Some("electron".into()),
            Some("Electron".into()),
            parsed,
            false,
        );
        assert_eq!(info.app_id, "Sample Desk");
        assert_eq!(info.name, "Sample Desk");

        // Multi-instance shared package disambiguates sibling apps while single-instance stays immutable.
        let mut shared = vec![
            super::resolve_app_info_with_pkg(501, Some("/opt/electron/electron".into()), Some("electron".into()), Some("Alpha Mail".into()), Some("AlphaMail".into()), Some("Shared Suite".into()), false),
            super::resolve_app_info_with_pkg(502, Some("/opt/electron/electron".into()), Some("electron".into()), Some("Shared Suite".into()), Some("Shared Suite".into()), Some("Shared Suite".into()), false),
            info.clone(),
        ];
        let titles = std::collections::HashMap::from([(501, "Inbox".into()), (502, "Beta Chat".into()), (401, "Same document".into())]);
        let classes = std::collections::HashMap::from([(501, "AlphaMail".into()), (502, "Shared Suite".into()), (401, "SharedClass".into())]);
        let atspis = std::collections::HashMap::from([(501, "Alpha Mail".into()), (502, "Shared Suite".into()), (401, "Session Label".into())]);
        super::disambiguate_linux_apps_with_meta(&mut shared, &titles, &classes, &atspis);
        assert_eq!((shared[0].app_id.as_str(), shared[0].name.as_str()), ("Shared Suite#501", "Alpha Mail"));
        assert_eq!((shared[1].app_id.as_str(), shared[1].name.as_str()), ("Shared Suite#502", "Beta Chat"));
        assert_eq!((shared[2].app_id.as_str(), shared[2].name.as_str()), ("Sample Desk", "Sample Desk"));

        drop(std::fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn desktop_exec_parser_strips_field_codes_and_blocks_shells_and_password_managers() {
        assert_eq!(
            parse_desktop_exec("/usr/bin/gedit --new-window %U"),
            Some(("/usr/bin/gedit".into(), vec!["--new-window".into()]))
        );
        assert_eq!(
            parse_desktop_exec("\"/opt/My App/bin/app\" --title \"Hello World\" %%literal %f"),
            Some(("/opt/My App/bin/app".into(), vec!["--title".into(), "Hello World".into(), "%literal".into()]))
        );
        // Reject shells, privilege escalators, and blocked password managers.
        assert_eq!(parse_desktop_exec("/bin/sh -c 'xterm'"), None);
        assert_eq!(parse_desktop_exec("bash -c evil"), None);
        assert_eq!(parse_desktop_exec("pkexec /usr/bin/gparted"), None);
        assert_eq!(parse_desktop_exec("/usr/bin/keepassxc %f"), None);
        assert_eq!(parse_desktop_exec("/usr/bin/gnome-calculator\nrm -rf /"), None);

        let valid_desktop = "[Desktop Entry]\nType=Application\nName=Calc\nExec=/usr/bin/gnome-calculator %u\n";
        assert_eq!(parse_desktop_entry(valid_desktop), Some(("/usr/bin/gnome-calculator".into(), vec![])));
        let hidden_desktop = "[Desktop Entry]\nType=Application\nHidden=true\nExec=/usr/bin/gnome-calculator\n";
        assert_eq!(parse_desktop_entry(hidden_desktop), None);

        assert!(is_safe_linux_app_id("org.gnome.Calculator"));
        assert!(!is_safe_linux_app_id("../etc/passwd"));
        assert!(!is_safe_linux_app_id("--evil"));
        assert!(!is_safe_linux_app_id("app;rm -rf /"));
    }

    #[test]
    fn soffice_atspi_defers_to_specific_libreoffice_component_wm_class() {
        let info = super::resolve_app_info(
            501,
            Some("/usr/lib/libreoffice/program/soffice.bin".into()),
            Some("soffice.bin".into()),
            Some("soffice".into()),
            Some("libreoffice-calc".into()),
            false,
        );
        assert_eq!(info.app_id, "libreoffice");
        assert_eq!(info.name, "LibreOffice Calc");
        assert_eq!(
            super::super::x11::choose_wm_class_name(Some("libreoffice-calc".into()), Some("Soffice".into())),
            Some("libreoffice-calc".into())
        );
        assert_eq!(
            super::super::x11::choose_wm_class_name(Some("libreoffice-calc".into()), Some("libreoffice".into())),
            Some("libreoffice-calc".into())
        );
        assert_eq!(
            super::super::x11::choose_wm_class_name(Some("libreoffice-calc".into()), Some("libreoffice-startcenter".into())),
            Some("libreoffice-calc".into())
        );
        assert_eq!(
            super::super::x11::choose_wm_class_name(Some("libreoffice-startcenter".into()), Some("Soffice".into())),
            Some("libreoffice-startcenter".into())
        );
        assert_eq!(
            super::super::x11::choose_wm_class_name(Some("navigator".into()), Some("Firefox".into())),
            Some("Firefox".into())
        );
    }

    #[test]
    fn libreoffice_cmdline_upgrades_startcenter_wrapper_without_overriding_specific_wm_class() {
        let calc_flag = b"/usr/lib/libreoffice/program/soffice.bin\0--calc\0/tmp/budget.xlsx\0";
        assert_eq!(super::read_libreoffice_component_from_cmdline(calc_flag).as_deref(), Some("libreoffice-calc"));
        let calc_file = b"/usr/lib/libreoffice/program/soffice.bin\0/tmp/sheet.ods\0";
        assert_eq!(super::read_libreoffice_component_from_cmdline(calc_file).as_deref(), Some("libreoffice-calc"));
        let writer_flag = b"/usr/lib/libreoffice/program/soffice.bin\0--writer\0";
        assert_eq!(super::read_libreoffice_component_from_cmdline(writer_flag).as_deref(), Some("libreoffice-writer"));
        let bare = b"/usr/lib/libreoffice/program/soffice.bin\0";
        assert_eq!(super::read_libreoffice_component_from_cmdline(bare), None);

        // Startcenter WM_CLASS gets upgraded by immutable cmdline component.
        let upgraded = super::resolve_app_info_full(
            502,
            Some("/usr/lib/libreoffice/program/soffice.bin".into()),
            Some("soffice.bin".into()),
            Some("soffice.bin".into()),
            Some("libreoffice-startcenter".into()),
            None,
            Some("libreoffice-calc".into()),
            true,
        );
        assert_eq!(upgraded.app_id, "libreoffice");
        assert_eq!(upgraded.name, "LibreOffice Calc");

        // Specific visible WM_CLASS (e.g. Writer opened later) beats launch-time cmdline component.
        let specific_wins = super::resolve_app_info_full(
            503,
            Some("/usr/lib/libreoffice/program/soffice.bin".into()),
            Some("soffice.bin".into()),
            Some("soffice".into()),
            Some("libreoffice-writer".into()),
            None,
            Some("libreoffice-calc".into()),
            true,
        );
        assert_eq!(specific_wins.name, "LibreOffice Writer");

        // Generic "LibreOffice" AT-SPI2 app name and VCLSalFrame WM_CLASS defer to specific component.
        assert_eq!(
            super::super::x11::choose_wm_class_name(Some("libreoffice-calc".into()), Some("VCLSalFrame".into())),
            Some("libreoffice-calc".into())
        );
        let generic_atspi = super::resolve_app_info_full(
            504,
            Some("/usr/lib/libreoffice/program/soffice.bin".into()),
            Some("soffice.bin".into()),
            Some("LibreOffice".into()),
            Some("libreoffice-calc".into()),
            None,
            None,
            true,
        );
        assert_eq!(generic_atspi.name, "LibreOffice Calc");

        // StartCenter-launched soffice.bin upgraded from primary window title when WM_CLASS stayed generic.
        assert_eq!(
            super::infer_libreoffice_component_from_title("budget.ods — LibreOffice Calc"),
            Some("libreoffice-calc")
        );
        let mut apps = vec![super::resolve_app_info_full(
            505,
            Some("/usr/lib/libreoffice/program/soffice.bin".into()),
            Some("soffice.bin".into()),
            Some("soffice".into()),
            Some("libreoffice-startcenter".into()),
            None,
            None,
            true,
        )];
        let titles = std::collections::HashMap::from([(505u32, "budget.ods — LibreOffice Calc".to_string())]);
        super::disambiguate_linux_apps(&mut apps, &titles);
        assert_eq!(apps[0].app_id, "libreoffice");
        assert_eq!(apps[0].name, "LibreOffice Calc");
    }

    #[test]
    fn libreoffice_suite_without_component_is_named_libreoffice_not_internal_classes() {
        let lo = |atspi: &str, class: Option<&str>, suite: Option<&str>| {
            super::resolve_app_info_full(
                600,
                Some("/usr/lib/libreoffice/program/soffice.bin".into()),
                Some("soffice.bin".into()),
                Some(atspi.into()),
                class.map(Into::into),
                None,
                suite.map(Into::into),
                true,
            )
        };
        // Start Center (`libreoffice-startcenter`) and suite dialogs (`Soffice`, e.g. Document Recovery).
        for class in [Some("libreoffice-startcenter"), Some("Soffice"), Some("VCLSalFrame"), None] {
            let info = lo("soffice", class, None);
            assert_eq!((info.app_id.as_str(), info.name.as_str()), ("libreoffice", "LibreOffice"), "{class:?}");
        }
        // Snap / other prefixes keep the same identity; the exe stays pinned in bundle_path.
        let snap = super::resolve_app_info(
            601,
            Some("/snap/libreoffice/350/lib/libreoffice/program/soffice.bin".into()),
            None,
            None,
            Some("libreoffice-impress".into()),
            false,
        );
        assert_eq!((snap.app_id.as_str(), snap.name.as_str()), ("libreoffice", "LibreOffice Impress"));
        assert_eq!(snap.bundle_path.as_deref(), Some("/snap/libreoffice/350/lib/libreoffice/program/soffice.bin"));
        // A Start Center process whose document frame title names a component is upgraded.
        let mut apps = vec![lo("soffice", Some("libreoffice-startcenter"), None)];
        let titles = std::collections::HashMap::from([(600u32, "notes.odt — LibreOffice Writer".to_string())]);
        super::disambiguate_linux_apps(&mut apps, &titles);
        assert_eq!(apps[0].name, "LibreOffice Writer");
        assert_eq!(super::libreoffice_product_name("LibreOffice Math"), Some("LibreOffice Math"));
        assert_eq!(super::libreoffice_product_name("libreoffice-startcenter"), None);
        assert_eq!(super::libreoffice_product_name("calc"), None);
    }

    #[test]
    fn chromium_variants_and_snap_desktop_entries_resolve_cleanly() {
        // Standard deb /usr/lib/chromium/chromium
        let deb = resolve_app_info(
            601,
            Some("/usr/lib/chromium/chromium".into()),
            Some("chromium".into()),
            Some("chromium".into()),
            Some("Chromium".into()),
            true,
        );
        assert_eq!(deb.app_id, "chromium");
        assert_eq!(deb.name, "Chromium");

        // Snap /snap/chromium/.../chrome with Chromium-browser WM_CLASS
        let snap = resolve_app_info(
            602,
            Some("/snap/chromium/2993/usr/lib/chromium-browser/chrome".into()),
            Some("chrome".into()),
            Some("chrome".into()),
            Some("Chromium-browser".into()),
            true,
        );
        assert_eq!(snap.app_id, "chrome");
        assert_eq!(snap.name, "Chromium-browser");

        // Snap/Playwright chrome binary inside chromium* dir when WM_CLASS is Chrome or absent
        let raw_chrome = resolve_app_info(
            603,
            Some("/snap/chromium/2993/usr/lib/chromium-browser/chrome".into()),
            Some("chrome".into()),
            Some("chrome".into()),
            Some("Chrome".into()),
            false,
        );
        assert_eq!(raw_chrome.app_id, "chrome");
        assert_eq!(raw_chrome.name, "Chromium");

        // Google Chrome remains Google Chrome (must NOT be rewritten to Chromium)
        let gchrome = resolve_app_info(
            604,
            Some("/opt/google/chrome/chrome".into()),
            Some("chrome".into()),
            Some("Google Chrome".into()),
            Some("Google-chrome".into()),
            true,
        );
        assert_eq!(gchrome.app_id, "chrome");
        assert_eq!(gchrome.name, "Google Chrome");
    }

    #[test]
    fn resolve_launch_command_handles_ubuntu_libreoffice_snap_env_and_chrome_aliases() -> std::io::Result<()> {
        let dir = std::env::temp_dir().join(format!("computah-ubuntu-desktop-test-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        let bin_dir = dir.join("bin");
        let app_dir = dir.join("applications");
        std::fs::create_dir_all(&bin_dir)?;
        std::fs::create_dir_all(&app_dir)?;
        let make_exec = |name: &str| -> std::io::Result<std::path::PathBuf> {
            let p = bin_dir.join(name);
            std::fs::write(&p, "#!/bin/sh\n")?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755))?;
            }
            Ok(p)
        };
        let lo_bin = make_exec("libreoffice")?;
        let soffice_bin = make_exec("soffice")?;
        let snap_chromium = make_exec("snap-chromium")?;
        let gchrome = make_exec("google-chrome-stable")?;

        std::fs::write(
            app_dir.join("libreoffice-calc.desktop"),
            "[Desktop Entry]\nType=Application\nName=LibreOffice Calc\nStartupWMClass=libreoffice-calc\nExec=libreoffice --calc %U\n",
        )?;
        std::fs::write(
            app_dir.join("chromium_chromium.desktop"),
            format!(
                "[Desktop Entry]\nType=Application\nName=Chromium Web Browser\nStartupWMClass=chromium-browser\nExec=env BAMF_DESKTOP_FILE_HINT=/var/lib/snapd/desktop/applications/chromium_chromium.desktop {} %U\n",
                snap_chromium.display()
            ),
        )?;
        std::fs::write(
            app_dir.join("google-chrome.desktop"),
            format!(
                "[Desktop Entry]\nType=Application\nName=Google Chrome\nStartupWMClass=google-chrome\nExec={} %U\n",
                gchrome.display()
            ),
        )?;
        std::fs::write(
            app_dir.join("com.google.Chrome.desktop"),
            format!(
                "[Desktop Entry]\nType=Application\nNoDisplay=true\nName=Google Chrome\nStartupWMClass=google-chrome\nExec={} %U\n",
                gchrome.display()
            ),
        )?;

        let dirs = std::slice::from_ref(&app_dir);
        let bins = [bin_dir.as_path()];

        let check = |query: &str, want_bin: &std::path::Path, want_args: &[&str]| {
            let resolved = super::resolve_launch_command_in(query, dirs, &bins);
            assert!(resolved.is_ok(), "{query} should resolve: {resolved:?}");
            if let Ok((prog, args)) = resolved {
                assert_eq!(std::path::Path::new(&prog).file_name(), want_bin.file_name(), "query={query}");
                let want: Vec<String> = want_args.iter().map(|s| (*s).to_string()).collect();
                assert_eq!(args, want, "query={query}");
            }
        };

        check("libreoffice-calc", &lo_bin, &["--calc"]);
        check("LibreOffice Calc", &lo_bin, &["--calc"]);
        check("soffice", &soffice_bin, &[]);
        check("soffice.bin", &soffice_bin, &[]);
        check("chromium", &snap_chromium, &[]);
        check("chromium-browser", &snap_chromium, &[]);
        check("chrome", &gchrome, &[]);

        // Security: dangerous env vars or bare `env` wrapper MUST still be rejected.
        assert_eq!(parse_desktop_exec("env /usr/bin/app"), None);
        assert_eq!(parse_desktop_exec("env LD_PRELOAD=/evil.so /usr/bin/app"), None);
        assert_eq!(parse_desktop_exec("env PATH=/tmp /usr/bin/app"), None);
        assert_eq!(parse_desktop_exec("env BAMF_DESKTOP_FILE_HINT=ok /bin/sh -c id"), None);

        drop(std::fs::remove_dir_all(&dir));
        Ok(())
    }
}
