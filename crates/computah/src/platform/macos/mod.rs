//! Native macOS 15+ `SurfaceDriver` implementation uniting fast batched AX perception,
//! zero-focus-steal background input, explicit HID foreground lock, SkyLight-primary + SCK-fallback
//! capture, native OS sharing indicator pill, fast PID-based SecCode pinning, and in-place TCC disclaim.

#![allow(unsafe_code, reason = "delegates to isolated macOS FFI submodules")]

pub mod ax;
mod ax_actions;
mod ax_filters;
mod ax_security;
pub mod capture;
mod desktop;
mod cf_helpers;
pub mod cursor_overlay;
pub mod disclaim;
mod fence;
mod ffi;
pub mod focus;
pub mod focus_tap;
pub mod foreground;
mod indicator;
pub mod input;
mod batch;
pub(crate) use batch::emergency_release;
mod keyboard;
mod menu;
mod objc_rt;
mod observer;
pub mod paste;
mod pointer;
mod sck;
mod settings;
mod surface;
pub mod tap_list;
mod verify;
pub mod virtual_display;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

use crate::driver::{ActionContext, DriverError, FOREGROUND_KEPT, SurfaceDriver};
use crate::platform::StartupEnv;
use crate::platform::foreground_lease::{CrossAgentForegroundLease, ForegroundLeaseConfig};
use crate::protocol::{
    ActionKind, AppInfo, CapturedImage, DeliveryMode, DisplayInfo, OBSERVE_JPEG_QUALITY, ObserveSurface,
    PermissionStatus, PlatformCapabilities, Rect, WindowInfo,
};
use crate::receipt::{ActionEffect, RefusalCode};
use crate::tree::AxTree;

use self::cf_helpers::{
    bundle_identifier_for_path, bundle_root_from_exec, frontmost_application_pid, is_responsible_self,
    macos_product_version, optional_spis, pid_code_identity, process_path, query_session_security,
    verify_pid_code_identity,
};
use self::fence::{FenceScope, check_fence};
use self::ffi::{AXIsProcessTrusted, CGPreflightListenEventAccess, CGPreflightScreenCaptureAccess};
use self::focus::MakeKeyState;
use self::foreground::{EscapeCallback, EscapeLatch, ForegroundGuard};
use self::indicator::SharingIndicatorManager;
use self::keyboard::background_key_focus_available;

/// Return the frontmost macOS application's PID (used in live focus-preservation tests).
#[must_use]
pub fn frontmost_pid() -> Option<u32> {
    cf_helpers::frontmost_application_pid()
}

/// Kernel-recorded responsible PID for the current process (or self PID if unavailable).
#[must_use]
pub fn current_responsible_pid() -> u32 {
    cf_helpers::responsible_pid_for(std::process::id()).unwrap_or_else(std::process::id)
}

/// True when macOS attributes TCC grants directly to this process (e.g. `.app` bundle or `--disclaim`).
#[must_use]
pub fn is_self_responsible() -> bool {
    cf_helpers::is_responsible_self()
}

/// `open -g` does not stop an app from activating itself once it finishes launching (TextEdit
/// does) or raising a layer-0 window above the user when opening a document (Chrome does). Until
/// 10 s after `open` returns, or 3 s after the app first took the front, put the user's app back
/// whenever the launched app takes frontmost or jumps above `user_pid` at layer 0, unless the user
/// switched apps or an agent holds a foreground lease. `opening` is dropped when `open` returns:
/// on a busy Mac a launch alone can take many seconds.
fn return_focus_after_launch(user_pid: u32, bundle_id: String, since_ms: u64, opening: Weak<()>) {
    let watch = move || {
        let start = Instant::now();
        let fast_until = start + Duration::from_millis(600);
        let mut deadline = None;
        let pid_matches_bundle = |pid: u32| {
            process_path(pid)
                .as_deref()
                .and_then(bundle_root_from_exec)
                .and_then(|root| bundle_identifier_for_path(&root))
                .is_some_and(|id| id.eq_ignore_ascii_case(&bundle_id))
        };
        loop {
            if deadline.is_none() && opening.strong_count() == 0 {
                deadline = Some(Instant::now() + Duration::from_secs(10));
            }
            if deadline.is_some_and(|end| Instant::now() >= end) {
                return;
            }
            let step = if Instant::now() < fast_until { Duration::from_millis(10) } else { Duration::from_millis(50) };
            thread::sleep(step);
            if FOREGROUND_HELD.load(Ordering::Acquire) || foreground::user_switched_app_since(since_ms) {
                return;
            }
            let Some(front) = frontmost_application_pid() else {
                continue;
            };
            if front == user_pid {
                if let Some(jumped_pid) = focus::layer0_pid_above_user(user_pid, pid_matches_bundle) {
                    focus::restore_user_z_order_if_jumped(user_pid, jumped_pid, 0);
                }
                continue;
            }
            if !pid_matches_bundle(front) {
                return;
            }
            focus::restore_user_z_order_if_jumped(user_pid, front, 0);
            if opening.strong_count() == 0 {
                let settled = Instant::now() + Duration::from_secs(3);
                deadline = Some(deadline.map_or(settled, |end| end.min(settled)));
            }
        }
    };
    drop(thread::Builder::new().name("computah-launch-focus".to_string()).spawn(watch));
}

#[derive(Clone, Copy)]
struct FrontWatch {
    user_pid: u32,
    since_ms: u64,
    until: Instant,
}

const FRONT_WATCH: Duration = Duration::from_millis(2500);
static FRONT_WATCHES: Mutex<BTreeMap<u32, FrontWatch>> = Mutex::new(BTreeMap::new());

/// A background action can make an app activate itself some 40-250 ms later (TextEdit does when closing a window opens
/// its save prompt), which macOS allows while the user's front app is an accessory such as a launcher or dictation
/// panel. For a moment after each action, hand the front back unless the user switched apps or an agent holds the
/// foreground. One thread per target app; a newer action extends its watch.
fn keep_user_in_front(user_pid: u32, target_pid: u32) {
    let watch = FrontWatch {
        user_pid,
        since_ms: crate::lease::now_epoch_ms(),
        until: Instant::now() + FRONT_WATCH,
    };
    let Ok(mut watches) = FRONT_WATCHES.lock() else { return };
    if watches.insert(target_pid, watch).is_some() {
        return;
    }
    let guard = move || {
        loop {
            thread::sleep(Duration::from_millis(15));
            let Ok(mut watches) = FRONT_WATCHES.lock() else { return };
            let Some(watch) = watches.get(&target_pid).copied() else { return };
            let stolen = frontmost_application_pid() == Some(target_pid);
            if Instant::now() >= watch.until
                || FOREGROUND_HELD.load(Ordering::Acquire)
                || (stolen && foreground::user_switched_app_since(watch.since_ms))
            {
                watches.remove(&target_pid);
                return;
            }
            drop(watches);
            if stolen {
                focus::restore_user_z_order_if_jumped(watch.user_pid, target_pid, 0);
            }
        }
    };
    if thread::Builder::new().name("computah-keep-front".to_string()).spawn(guard).is_err() {
        watches.remove(&target_pid);
    }
}

const MAX_KNOWN_BUNDLE_PATHS: usize = 256;

fn record_known_bundle_paths(cache: &mut HashMap<String, String>, apps: &[AppInfo]) {
    for app in apps {
        let Some(path) = app.bundle_path.as_deref() else {
            continue;
        };
        let key = app.app_id.trim().to_ascii_lowercase();
        if key.is_empty() || path.trim().is_empty() {
            continue;
        }
        if !cache.contains_key(&key)
            && cache.len() >= MAX_KNOWN_BUNDLE_PATHS
            && let Some(evict) = cache.keys().next().cloned()
        {
            cache.remove(&evict);
        }
        cache.insert(key, path.to_string());
    }
}

fn lookup_known_bundle_path(cache: &HashMap<String, String>, bundle_id: &str) -> Option<String> {
    let key = bundle_id.trim().to_ascii_lowercase();
    let path = cache.get(&key)?;
    Path::new(path).exists().then(|| path.clone())
}

/// Run `/usr/bin/open -g <flag> <target> [-- <canonical_paths>]` without a shell, bounded by
/// `deadline` and cancelled promptly on shutdown, followed by post-launch focus restoration.
fn run_open_background(
    flag: &str,
    target: &str,
    focus_bundle_id: &str,
    paths: &[String],
    deadline: Instant,
    shutting_down: &AtomicBool,
) -> Result<(), DriverError> {
    let user_pid = frontmost_application_pid().filter(|&p| p != std::process::id());
    let since_ms = crate::lease::now_epoch_ms();
    let mut cmd = Command::new("/usr/bin/open");
    cmd.args(["-g", flag, target]);
    if !paths.is_empty() {
        cmd.arg("--").args(paths);
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| DriverError::new(format!("failed to run /usr/bin/open: {err}")))?;
    let opening = Arc::new(());
    if let Some(user_pid) = user_pid {
        return_focus_after_launch(user_pid, focus_bundle_id.to_string(), since_ms, Arc::downgrade(&opening));
    }
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => {
                return Ok(());
            }
            Ok(Some(status)) => {
                return Err(DriverError::new(format!("/usr/bin/open -g {flag} {target} failed ({status})")));
            }
            Ok(None) => {
                if shutting_down.load(Ordering::Acquire) {
                    drop(child.kill());
                    drop(child.wait());
                    return Err(DriverError::refused(
                        RefusalCode::LeaseRevoked,
                        "helper is shutting down; cancelled background launch",
                    ));
                }
                if Instant::now() >= deadline {
                    drop(child.kill());
                    drop(child.wait());
                    return Err(DriverError::new(format!(
                        "/usr/bin/open -g {flag} {target} timed out before the launch deadline"
                    )));
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                thread::sleep(Duration::from_millis(25).min(remaining));
            }
            Err(err) => {
                drop(child.kill());
                drop(child.wait());
                return Err(DriverError::new(format!("failed waiting for /usr/bin/open: {err}")));
            }
        }
    }
}

fn action_is_navigation(kind: &ActionKind) -> bool {
    match kind {
        ActionKind::PressKey { chord, .. } => chord
            .split(['+', '-'])
            .map(|part| part.trim().to_ascii_lowercase())
            .any(|tok| {
                matches!(
                    tok.as_str(),
                    "cmd"
                        | "command"
                        | "meta"
                        | "ctrl"
                        | "control"
                        | "alt"
                        | "option"
                        | "return"
                        | "enter"
                        | "tab"
                        | "escape"
                        | "esc"
                        | "up"
                        | "down"
                        | "left"
                        | "right"
                        | "pageup"
                        | "pagedown"
                        | "home"
                        | "end"
                        | "space"
                )
            }),
        ActionKind::InvokeMenu { .. } | ActionKind::SelectOption { .. } | ActionKind::SecondaryAction { .. } | ActionKind::WindowOp { .. } => true,
        _ => false,
    }
}

fn is_helper_service_path(exec_path: &str) -> bool {
    exec_path.contains(".xpc/") || exec_path.contains(".appex/")
}

/// Set while any foreground reservation holds the native lock, so the post-launch focus watcher
/// never fights an activation the agent asked for.
static FOREGROUND_HELD: AtomicBool = AtomicBool::new(false);
/// The lock file all agents on this desktop share for the foreground.
static FOREGROUND_LOCK: OnceLock<PathBuf> = OnceLock::new();

/// The app the user had frontmost when a foreground reservation began, and the app it activated.
struct ReturnFocus {
    foreground_id: String,
    user_pid: u32,
    target_pid: Option<u32>,
}

#[derive(Default)]
struct ForegroundSlot {
    active: Option<(String, ForegroundGuard)>,
    retired: VecDeque<String>,
    return_focus: Option<ReturnFocus>,
}

impl ForegroundSlot {
    fn retire(&mut self, foreground_id: &str) -> Option<ForegroundGuard> {
        if !self.retired.iter().any(|id| id == foreground_id) {
            if self.retired.len() >= 64 {
                self.retired.pop_front();
            }
            self.retired.push_back(foreground_id.to_string());
        }
        self.active.take_if(|(id, _)| id == foreground_id).map(|(_, guard)| guard)
    }
}

fn missing_keyboard_target(id: u32) -> String {
    format!("element [{id}] handle is no longer retained; keyboard target cannot be pinned")
}

#[derive(Clone)]
struct RetainedSnapshot {
    pid: u32,
    window_id: u64,
    elements: HashMap<u32, ax::RetainedElement>,
}

/// Atomic per-PID cleanup and lifecycle state shared between `observe_surface_tree`,
/// `on_lease_started`, `on_lease_stopped`, and `on_app_unleased` so a late `observe` finishing
/// after stop/revocation can never re-insert ID tables or leave web AX attributes enabled.
#[derive(Default)]
struct PidCleanupState {
    unlease_epochs: HashMap<u32, u64>,
    unleased_pids: HashSet<u32>,
    stopped_leases: VecDeque<String>,
    enhanced_ax_attrs: HashMap<u32, Vec<&'static str>>,
    element_id_tables: HashMap<(u32, u64), ax::WindowElementIdTable>,
}

impl PidCleanupState {
    fn on_lease_started(&mut self, lease_id: &str, pid: u32) {
        if self.stopped_leases.iter().any(|id| id == lease_id) {
            return;
        }
        self.unleased_pids.remove(&pid);
    }

    fn on_lease_stopped(&mut self, lease_id: &str) {
        if !self.stopped_leases.iter().any(|id| id == lease_id) {
            if self.stopped_leases.len() >= 128 {
                self.stopped_leases.pop_front();
            }
            self.stopped_leases.push_back(lease_id.to_string());
        }
    }

    fn on_app_unleased(&mut self, pid: u32) -> Option<Vec<&'static str>> {
        let epoch = self.unlease_epochs.entry(pid).or_insert(0);
        *epoch = epoch.saturating_add(1);
        self.unleased_pids.insert(pid);
        self.element_id_tables.retain(|&(p, _), _| p != pid);
        self.enhanced_ax_attrs.remove(&pid)
    }

    fn begin_observe(&self, pid: u32, fence_revoked: bool) -> Result<u64, DriverError> {
        if fence_revoked || self.unleased_pids.contains(&pid) {
            return Err(DriverError::refused(
                RefusalCode::LeaseRevoked,
                format!("pid {pid} is no longer leased; observe aborted"),
            ));
        }
        Ok(self.unlease_epochs.get(&pid).copied().unwrap_or(0))
    }

    fn is_observe_live(&self, pid: u32, start_epoch: u64, fence_revoked: bool) -> bool {
        !fence_revoked
            && !self.unleased_pids.contains(&pid)
            && self.unlease_epochs.get(&pid).copied().unwrap_or(0) == start_epoch
    }

    /// Record a web AX attribute toggled on by `observe`, or return `true` when the caller
    /// must immediately revert it because the PID was already unleased or the fence was revoked.
    fn record_web_ax_or_need_revert(&mut self, pid: u32, fence_revoked: bool, attr: &'static str) -> bool {
        if fence_revoked || self.unleased_pids.contains(&pid) {
            return true;
        }
        let entry = self.enhanced_ax_attrs.entry(pid).or_default();
        if !entry.contains(&attr) {
            entry.push(attr);
        }
        false
    }

    fn take_id_table(
        &mut self,
        key: (u32, u64),
        start_epoch: u64,
        fence_revoked: bool,
    ) -> Result<ax::WindowElementIdTable, DriverError> {
        if !self.is_observe_live(key.0, start_epoch, fence_revoked) {
            return Err(DriverError::refused(
                RefusalCode::LeaseRevoked,
                format!("pid {} was unleased or revoked before observe checkout", key.0),
            ));
        }
        Ok(self.element_id_tables.remove(&key).unwrap_or_default())
    }

    fn put_id_table(
        &mut self,
        key: (u32, u64),
        start_epoch: u64,
        fence_revoked: bool,
        table: ax::WindowElementIdTable,
    ) -> Result<(), DriverError> {
        if !self.is_observe_live(key.0, start_epoch, fence_revoked) {
            return Err(DriverError::refused(
                RefusalCode::LeaseRevoked,
                format!("pid {} was unleased or revoked during observe; discarding ID table", key.0),
            ));
        }
        self.element_id_tables.insert(key, table);
        Ok(())
    }
}

pub struct MacOsDriver {
    os_major: u32,
    os_version: String,
    foreground_lease_cfg: ForegroundLeaseConfig,
    retained_snapshots: Mutex<HashMap<String, RetainedSnapshot>>,
    known_bundle_paths: Mutex<HashMap<String, String>>,
    pid_state: Mutex<PidCleanupState>,
    last_self_input: Mutex<Option<Instant>>,
    alternate_ui: Mutex<HashMap<String, ffi::CfRef>>,
    make_key: MakeKeyState,
    observers: observer::AxObserverRegistry,
    foreground: Mutex<ForegroundSlot>,
    indicator: SharingIndicatorManager,
    cursor_overlay: cursor_overlay::AgentCursorOverlay,
    virtual_displays: virtual_display::VirtualDisplayRegistry,
    escaped: EscapeLatch,
    escape_callback: Mutex<Option<EscapeCallback>>,
}

impl MacOsDriver {
    #[must_use]
    pub fn new(env: &StartupEnv) -> Self {
        let (os_major, os_version) = macos_product_version();
        let _ = FOREGROUND_LOCK.set(env.foreground_lease_config().lock_path);
        Self {
            os_major,
            os_version,
            foreground_lease_cfg: env.foreground_lease_config(),
            alternate_ui: Mutex::default(),
            retained_snapshots: Mutex::new(HashMap::new()),
            known_bundle_paths: Mutex::new(HashMap::new()),
            pid_state: Mutex::new(PidCleanupState::default()),
            last_self_input: Mutex::new(None),
            make_key: MakeKeyState::new(),
            observers: observer::AxObserverRegistry::default(),
            foreground: Mutex::new(ForegroundSlot::default()),
            indicator: SharingIndicatorManager::new(),
            cursor_overlay: cursor_overlay::AgentCursorOverlay::new(env.agent_cursor),
            virtual_displays: virtual_display::VirtualDisplayRegistry::default(),
            escaped: Arc::default(),
            escape_callback: Mutex::new(None),
        }
    }

    fn open_background_with_fallback(
        &self,
        bundle_id: &str,
        paths: &[String],
        deadline: Instant,
        shutting_down: &AtomicBool,
    ) -> Result<(), DriverError> {
        match run_open_background("-b", bundle_id, bundle_id, paths, deadline, shutting_down) {
            Ok(()) => Ok(()),
            Err(err) => {
                if err.refusal.is_some() || shutting_down.load(Ordering::Acquire) || Instant::now() >= deadline {
                    return Err(err);
                }
                let Some(bundle_path) = self
                    .known_bundle_paths
                    .lock()
                    .ok()
                    .and_then(|cache| lookup_known_bundle_path(&cache, bundle_id))
                else {
                    return Err(err);
                };
                run_open_background("-a", &bundle_path, bundle_id, paths, deadline, shutting_down)
            }
        }
    }
}

impl Drop for MacOsDriver {
    fn drop(&mut self) {
        self.observers.stop_all();
        self.indicator.stop_all();
        self.virtual_displays.remove_all();
        focus::stop_all_sessions();
        focus::reset_all_synthetic_focus();
    }
}

/// Bare runtime/interpreter names that host unrelated desktop apps on macOS (`Electron`, `Python`,
/// `Java`, etc.) and should be disambiguated by representative window title even for 1 instance.
fn is_generic_runtime_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "electron"
            | "python"
            | "python2"
            | "python3"
            | "java"
            | "javaw"
            | "node"
            | "nodejs"
            | "ruby"
            | "perl"
            | "wish"
            | "mono"
            | "dotnet"
    ) || lower.starts_with("python3.")
        || lower.starts_with("python2.")
}

fn is_generic_runtime_bundle_id(bundle_id: &str) -> bool {
    matches!(
        bundle_id.trim().to_ascii_lowercase().as_str(),
        "com.github.electron" | "org.python.python" | "net.java.openjdk.java" | "com.oracle.java"
    )
}

fn is_generic_runtime_app(app: &AppInfo) -> bool {
    if app.bundle_path.is_some() {
        is_generic_runtime_name(&app.name) || is_generic_runtime_bundle_id(&app.app_id)
    } else {
        is_generic_runtime_name(&app.name) || is_generic_runtime_name(&app.app_id)
    }
}

fn representative_window_title(windows: &[WindowInfo], pid: u32) -> Option<String> {
    windows
        .iter()
        .filter(|w| w.pid == pid && !w.title.trim().is_empty())
        .max_by(|a, b| {
            a.on_screen
                .cmp(&b.on_screen)
                .then((a.layer == 0).cmp(&(b.layer == 0)))
                .then(a.focused.cmp(&b.focused))
                .then(a.selectable.cmp(&b.selectable))
                .then_with(|| {
                    let area_a = a.bounds.width * a.bounds.height;
                    let area_b = b.bounds.width * b.bounds.height;
                    area_a.total_cmp(&area_b)
                })
        })
        .map(|w| crate::policy::plain_label(&w.title, 80))
        .filter(|t| !t.is_empty())
}

/// Disambiguate generic runtime processes (`Electron`, `Python`, `Java`, etc.) using their
/// representative window title even when only 1 instance is running, and append `#<pid>` to
/// colliding `app_id`s across multi-instance processes without altering normal `.app` bundles.
fn disambiguate_macos_apps(apps: &mut [AppInfo], title_by_pid: &HashMap<u32, String>) {
    let mut id_counts: HashMap<String, usize> = HashMap::new();
    let mut name_counts: HashMap<String, usize> = HashMap::new();
    for app in apps.iter() {
        *id_counts.entry(app.app_id.to_ascii_lowercase()).or_insert(0) += 1;
        *name_counts.entry(app.name.to_ascii_lowercase()).or_insert(0) += 1;
    }
    for app in apps.iter_mut() {
        let generic = is_generic_runtime_app(app);
        let colliding_id = id_counts.get(&app.app_id.to_ascii_lowercase()).copied().unwrap_or(0) > 1;
        let colliding_name = name_counts.get(&app.name.to_ascii_lowercase()).copied().unwrap_or(0) > 1;
        if generic {
            if let Some(title) = title_by_pid.get(&app.pid)
                && !is_generic_runtime_name(title)
            {
                app.name = title.clone();
            }
        } else if colliding_id
            && colliding_name
            && let Some(title) = title_by_pid.get(&app.pid)
        {
            app.name = format!("{} — {title}", app.name);
        }
        if colliding_id {
            app.app_id = format!("{}#{}", app.app_id, app.pid);
        }
    }
}

impl SurfaceDriver for MacOsDriver {
    fn platform_name(&self) -> &'static str {
        "macos"
    }

    fn minimum_os(&self) -> &'static str {
        "15.0"
    }

    fn supported_os(&self) -> bool {
        self.os_major >= 15
    }

    fn capabilities(&self) -> PlatformCapabilities {
        let spis = optional_spis();
        PlatformCapabilities {
            platform: "macos".to_string(),
            os_version: self.os_version.clone(),
            background_semantic_ax: true,
            background_input_routing: spis.cg_event_set_window_location.is_some(),
            foreground_input_lock: true,
            occlusion_proof_capture: self.os_major >= 15 || spis.sls_hw_capture_window_list.is_some(),
            human_activity_yield: true,
            binary_signature_pinning: true,
            self_disclaim_available: disclaim::self_disclaim_available(),
            optional_spi_focus_preserve: background_key_focus_available(),
            optional_spi_window_location: spis.cg_event_set_window_location.is_some(),
        }
    }

    fn permissions(&self) -> PermissionStatus {
        // SAFETY: Pure read-only TCC preflight queries taking no pointers.
        let (ax_ok, screen_ok, listen_ok) = unsafe {
            (AXIsProcessTrusted() != 0, CGPreflightScreenCaptureAccess() != 0, CGPreflightListenEventAccess() != 0)
        };
        let (screen_locked, secure_input_active) = query_session_security();
        PermissionStatus {
            accessibility_trusted: ax_ok,
            screen_recording_trusted: screen_ok,
            input_monitoring_trusted: listen_ok,
            screen_locked,
            secure_input_active,
            responsible_self: is_responsible_self(),
        }
    }

    fn session_security(&self) -> (bool, bool) {
        query_session_security()
    }

    fn read_clipboard(&self) -> Result<Vec<crate::ClipboardItem>, DriverError> {
        let pid = frontmost_application_pid().ok_or_else(|| DriverError::new("no active app"))?;
        let path = process_path(pid).ok_or_else(|| DriverError::new("unknown active app"))?;
        let id = bundle_root_from_exec(&path).as_deref().and_then(bundle_identifier_for_path);
        if id.as_deref().and_then(crate::policy::blocked_app_reason).is_some() {
            return Err(DriverError::refused(RefusalCode::BlockedApp, "active app is protected"));
        }
        let items = paste::read_clipboard()?;
        if frontmost_application_pid() != Some(pid) {
            return Err(DriverError::refused(RefusalCode::UserActive, "active app changed during clipboard read"));
        }
        Ok(items)
    }

    fn list_apps(&self) -> Result<Vec<AppInfo>, DriverError> {
        let windows = capture::list_windows(None)?;
        let mut by_pid: HashMap<u32, (bool, bool)> = HashMap::new();
        for win in &windows {
            let entry = by_pid.entry(win.pid).or_insert((false, true));
            entry.0 |= win.focused;
            entry.1 &= !win.on_screen;
        }
        let front = cf_helpers::frontmost_application_pid();
        for pid in cf_helpers::workspace_pids(false).unwrap_or_default() {
            by_pid.entry(pid).or_insert((front == Some(pid), front != Some(pid)));
        }
        let title_by_pid = by_pid.keys().filter_map(|&pid| representative_window_title(&windows, pid).map(|title| (pid, title))).collect();
        let mut apps = Vec::with_capacity(by_pid.len());
        for (pid, (active, hidden)) in by_pid {
            let exec_path = process_path(pid);
            if exec_path.is_none() && !windows.iter().any(|win| win.pid == pid) { continue; }
            let bundle_path = exec_path.as_deref().and_then(bundle_root_from_exec);
            let bundle_id = bundle_path.as_deref().and_then(bundle_identifier_for_path);
            let code_info = pid_code_identity(pid);
            let signing_id = code_info.as_ref().filter(|c| !c.signing_id.is_empty()).map(|c| c.signing_id.clone());
            let fallback_name = exec_path
                .as_deref()
                .and_then(|p| Path::new(p).file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("unknown")
                .to_string();
            let app_id = bundle_id.or(signing_id).unwrap_or_else(|| fallback_name.clone());
            let name = bundle_path
                .as_deref()
                .and_then(|p| Path::new(p).file_stem())
                .and_then(|s| s.to_str())
                .map(ToString::to_string)
                .unwrap_or(fallback_name);
            let code_identity = code_info.map(|c| c.code_identity);
            let app = AppInfo { app_id, name, pid, bundle_path, code_identity, active, hidden };
            // XPC view services and app extensions own windows but are not apps an agent can drive.
            // Blocked ones stay listed so the engine still hides their windows.
            if exec_path.as_deref().is_some_and(is_helper_service_path)
                && crate::policy::blocked_app_info_reason(&app).is_none()
            {
                continue;
            }
            apps.push(app);
        }
        if let Ok(mut cache) = self.known_bundle_paths.lock() {
            record_known_bundle_paths(&mut cache, &apps);
        }
        disambiguate_macos_apps(&mut apps, &title_by_pid);
        apps.sort_by(|a, b| a.name.cmp(&b.name).then(a.pid.cmp(&b.pid)));
        Ok(apps)
    }

    fn desktop(&self, apps: &[AppInfo], screenshot: bool, target: Option<(&crate::desktop::Item, &crate::RevocationFence)>) -> Result<crate::desktop::Desktop, DriverError> {
        if screenshot && !self.permissions().screen_recording_trusted {
            return Err(DriverError::refused(RefusalCode::PermissionDenied, "Screen Recording permission required"));
        }
        desktop::observe(apps, screenshot, target)
    }

    fn list_displays(&self) -> Result<Vec<DisplayInfo>, DriverError> {
        capture::list_displays()
    }

    fn create_virtual_display(
        &self,
        width: u32,
        height: u32,
        hi_dpi: bool,
        name: Option<&str>,
    ) -> Result<DisplayInfo, DriverError> {
        self.virtual_displays.create(width, height, hi_dpi, name)
    }

    fn remove_virtual_display(&self, display_id: u32) -> Result<bool, DriverError> {
        Ok(self.virtual_displays.remove(display_id))
    }

    fn clear_virtual_displays(&self) {
        self.virtual_displays.remove_all();
    }

    fn settle(&self, lease: &crate::lease::LeaseRecord, window_id: Option<u64>, timeout_ms: u64) -> bool {
        self.observers.settle_after_input(lease, window_id, timeout_ms)
    }

    fn list_windows(&self, pid: Option<u32>) -> Result<Vec<WindowInfo>, DriverError> {
        let mut windows = capture::list_windows(pid)?;
        if let Some(target_pid) = pid {
            ax::classify_offscreen_windows(target_pid, &mut windows);
            let focus = ax::ax_focused_window_id(target_pid);
            // A compact window can still be a real dialog. Prove that before filtering notices.
            let top = windows.iter().find(|w| w.on_screen && w.selectable && w.layer == 0).map(|w| w.window_id);
            let preferred = capture::preferred_focused_window(&windows, focus);
            for w in windows.iter_mut().filter(|w| w.on_screen && (Some(w.window_id) == preferred ||
                (capture::is_untitled_helper(w) && [focus, top].contains(&Some(w.window_id))))) {
                if let Some(el) = ax::find_ax_window(target_pid, w.window_id) {
                    w.dialog = ax::is_dialog(el.as_ptr());
                }
            }
            capture::mark_focused_window(&mut windows, focus);
        }
        windows.sort_by(|a, b| {
            b.on_screen
                .cmp(&a.on_screen)
                .then((b.layer == 0).cmp(&(a.layer == 0)))
                .then(b.focused.cmp(&a.focused))
        });
        Ok(windows)
    }

    /// `/usr/bin/open -g -b <bundle_id>` (falling back to `-a <cached_bundle_path>` for unpacked
    /// `.app` bundles): no shell, launched behind the frontmost app, bounded by `deadline`.
    fn launch_app_background(
        &self,
        bundle_id: &str,
        deadline: Instant,
        shutting_down: &AtomicBool,
    ) -> Result<(), DriverError> {
        self.open_background_with_fallback(bundle_id, &[], deadline, shutting_down)
    }

    /// `/usr/bin/open -g -b <bundle_id> -- <canonical_paths>` (falling back to `-a <cached_bundle_path>`):
    /// opens documents in the target app without activating it, bounded by `deadline`, followed by
    /// post-launch focus restoration.
    fn open_documents_background(
        &self,
        bundle_id: &str,
        paths: &[String],
        deadline: Instant,
        shutting_down: &AtomicBool,
    ) -> Result<(), DriverError> {
        self.open_background_with_fallback(bundle_id, paths, deadline, shutting_down)
    }

    fn window_bounds(&self, pid: u32, window_id: u64) -> Result<Option<Rect>, DriverError> {
        Ok(capture::find_nonnegative_layer_window_by_id(pid, window_id)?.map(|w| w.bounds))
    }

    fn has_unmapped_window(&self, pid: u32, window_id: u64) -> bool {
        ax::find_ax_window(pid, window_id).is_some()
    }

    fn verify_app_identity(&self, app: &AppInfo) -> Result<(), RefusalCode> {
        // Fail CLOSED: unsigned or unverifiable running processes cannot be automated.
        let Some(expected) = &app.code_identity else {
            return Err(RefusalCode::AppIdentityChanged);
        };
        match verify_pid_code_identity(app.pid) {
            Some(current) if &current.code_identity == expected => Ok(()),
            _ => Err(RefusalCode::AppIdentityChanged),
        }
    }

    fn human_interacted_since(&self, pid: u32, window_id: u64, since_epoch_ms: u64) -> bool {
        let last_self = self.last_self_input.lock().ok().and_then(|g| *g);
        let fg_non_self_hid_ms =
            self.foreground.lock().ok().and_then(|g| g.active.as_ref().map(|(_, guard)| guard.last_non_self_hid_ms()));
        foreground::human_interacted_with_target(pid, window_id, since_epoch_ms, last_self, fg_non_self_hid_ms)
    }

    fn observe_tree(
        &self,
        pid: u32,
        window_id: Option<u64>,
        whole: bool,
        max_chars: usize,
        snapshot_slot: &str,
    ) -> Result<AxTree, DriverError> {
        self.observe_surface_tree(
            pid,
            window_id,
            window_id.is_some(),
            ObserveSurface::Window,
            whole,
            max_chars,
            snapshot_slot,
        )
    }

    fn observe_surface_tree(
        &self,
        pid: u32,
        window_id: Option<u64>,
        explicit_window: bool,
        surface: ObserveSurface,
        whole: bool,
        max_chars: usize,
        snapshot_slot: &str,
    ) -> Result<AxTree, DriverError> {
        self.observe_surface_tree_with_query(
            pid,
            window_id,
            explicit_window,
            surface,
            whole,
            max_chars,
            snapshot_slot,
            None,
        )
    }

    fn observe_surface_tree_with_query(
        &self,
        pid: u32,
        window_id: Option<u64>,
        explicit_window: bool,
        surface: ObserveSurface,
        whole: bool,
        max_chars: usize,
        snapshot_slot: &str,
        query: Option<&str>,
    ) -> Result<AxTree, DriverError> {
        let (start_epoch, enabled_attrs) = {
            let state = self.pid_state.lock().map_err(|_| DriverError::new("internal pid cleanup lock poisoned"))?;
            let epoch = state.begin_observe(pid, check_fence().is_err())?;
            (epoch, state.enhanced_ax_attrs.get(&pid).cloned().unwrap_or_default())
        };

        let is_live = || {
            let fence_revoked = check_fence().is_err();
            self.pid_state.lock().ok().is_some_and(|state| state.is_observe_live(pid, start_epoch, fence_revoked))
        };

        let check_open_menu = frontmost_application_pid() == Some(pid) || self.observers.is_menu_open(pid);

        let outcome =
            ax::walk_surface(
                pid,
                window_id,
                explicit_window,
                surface,
                whole,
                max_chars,
                query,
                check_open_menu,
                &is_live,
                |key| {
                    self.pid_state
                        .lock()
                        .map_err(|_| DriverError::new("internal pid cleanup lock poisoned"))?
                        .take_id_table(key, start_epoch, check_fence().is_err())
                },
                |(p, wid)| {
                    let mut ids = HashSet::new();
                    if let Ok(snaps) = self.retained_snapshots.lock() {
                        for snap in snaps.values() {
                            if snap.pid == p && snap.window_id == wid {
                                ids.extend(snap.elements.keys().copied());
                            }
                        }
                    }
                    ids
                },
                |key, table| {
                    self.pid_state
                        .lock()
                        .map_err(|_| DriverError::new("internal pid cleanup lock poisoned"))?
                        .put_id_table(key, start_epoch, check_fence().is_err(), table)
                },
                &enabled_attrs,
                |attr| {
                    let should_revert = match self.pid_state.lock() {
                        Ok(mut state) => state.record_web_ax_or_need_revert(pid, check_fence().is_err(), attr),
                        Err(_) => true,
                    };
                    if should_revert {
                        ax::revert_web_ax(pid, &[attr]);
                    }
                },
            )?;

        // Lock order: `pid_state` -> `retained_snapshots`, atomic against `on_app_unleased`.
        let pid_guard = self.pid_state.lock().map_err(|_| DriverError::new("internal pid cleanup lock poisoned"))?;
        if !pid_guard.is_observe_live(pid, start_epoch, check_fence().is_err()) {
            return Err(DriverError::refused(
                RefusalCode::LeaseRevoked,
                format!("pid {pid} was unleased or revoked during observe; discarding snapshot"),
            ));
        }
        if let Ok(mut guard) = self.retained_snapshots.lock() {
            guard.insert(
                snapshot_slot.to_string(),
                RetainedSnapshot { pid, window_id: outcome.tree.window_id, elements: outcome.elements },
            );
        }
        drop(pid_guard);
        Ok(outcome.tree)
    }

    fn preflight_action(&self, ctx: &ActionContext<'_>) -> Result<(), DriverError> {
        if ctx.delivery_mode == DeliveryMode::Background && matches!(ctx.kind, ActionKind::Paste { .. })
            && !ctx.resolved_element.is_some_and(|el| self.retained_snapshots.lock().ok().is_some_and(|slots| {
                slots.get(&ctx.snapshot.snapshot_id).is_some_and(|snap| snap.elements.contains_key(&el.element_id))
            }))
        {
            return Err(DriverError::refused(RefusalCode::BackgroundUnavailable, "background paste requires a retained field ref"));
        }
        // Targeted keyboard/paste actions whose retained AX handle is gone cannot be pinned:
        // refuse before dispatch or touching the pasteboard.
        if matches!(ctx.kind, ActionKind::TypeText { .. } | ActionKind::PressKey { .. } | ActionKind::Paste { .. })
            && let Some(summary) = ctx.resolved_element
        {
            let retained = self.retained_snapshots.lock().ok().is_some_and(|slots| {
                slots.get(&ctx.snapshot.snapshot_id).is_some_and(|snap| snap.elements.contains_key(&summary.element_id))
            });
            if !retained {
                return Err(DriverError::refused(RefusalCode::StaleElement, missing_keyboard_target(summary.element_id)));
            }
        }
        Ok(())
    }

    fn read_element_text(
        &self,
        pid: u32,
        window_id: u64,
        snapshot_slot: &str,
        element_id: u32,
        from: usize,
        max_chars: usize,
    ) -> Result<Option<(String, Option<usize>, bool)>, DriverError> {
        let el = self
            .retained_snapshots
            .lock()
            .ok()
            .and_then(|slots| {
                let snap = slots.get(snapshot_slot)?;
                (snap.pid == pid && snap.window_id == window_id).then(|| snap.elements.get(&element_id).cloned())?
            })
            .ok_or_else(|| {
                DriverError::refused(
                    RefusalCode::StaleElement,
                    format!("element [{element_id}] handle is no longer retained; read the window again"),
                )
            })?;
        ax::read_element_text(el.handle.as_ptr(), pid, window_id, from, max_chars).map(Some)
    }

    fn capture_window(&self, pid: u32, window_id: u64, max_side: u32) -> Result<CapturedImage, DriverError> {
        capture::capture_window(pid, window_id, max_side, OBSERVE_JPEG_QUALITY)
    }

    fn capture_window_with_quality(
        &self,
        pid: u32,
        window_id: u64,
        max_side: u32,
        jpeg_quality: f64,
    ) -> Result<CapturedImage, DriverError> {
        capture::capture_window(pid, window_id, max_side, jpeg_quality)
    }

    fn capture_window_with_options(
        &self,
        pid: u32,
        window_id: u64,
        max_side: u32,
        jpeg_quality: f64,
        region: Option<Rect>,
    ) -> Result<(CapturedImage, Option<Rect>), DriverError> {
        capture::capture_window_with_options(pid, window_id, max_side, jpeg_quality, region)
    }

    fn perform_action(&self, ctx: &ActionContext<'_>) -> ActionEffect {
        // These shell owners can host permission prompts. Only the desktop path can
        // dispatch a narrowly classified semantic action, even under foreground control.
        if matches!(ctx.lease.app.app_id.to_ascii_lowercase().as_str(),
            "com.apple.notificationcenterui" | "com.apple.dock" | "com.apple.controlcenter" |
            "com.apple.systemuiserver" | "com.apple.coreservices.uiagent" | "com.apple.usernotificationcenter") {
            return ActionEffect::refused(RefusalCode::InvalidAction, "Use desktop refs for shell actions. System dialogs are read-only.");
        }
        // A foreground fence is armed on its reservation's native lock so Escape trips it from the
        // tap thread; with no matching lock installed, nothing may be posted at all.
        if let Some(fg_id) = ctx.fence.foreground_id() {
            let attached = self.foreground.lock().ok().is_some_and(|fg| match fg.active.as_ref() {
                Some((id, guard)) if id == fg_id => {
                    guard.attach_fence(ctx.fence);
                    true
                }
                _ => false,
            });
            if !attached {
                ctx.fence.revoke();
            }
        }
        let (retained_el, secondary_el) = {
            let slots = self.retained_snapshots.lock().ok();
            let snap = slots.as_ref().and_then(|items| items.get(&ctx.snapshot.snapshot_id));
            let get = |id| snap?.elements.get(&id).cloned();
            (ctx.resolved_element.and_then(|item| get(item.element_id)),
             ctx.secondary_element.and_then(|item| get(item.element_id)))
        };
        // A targeted keystroke or paste whose retained AX handle is gone can no longer be pinned: refuse.
        if matches!(ctx.kind, ActionKind::TypeText { .. } | ActionKind::PressKey { .. } | ActionKind::Paste { .. })
            && let Some(summary) = ctx.resolved_element
            && retained_el.is_none()
        {
            return ActionEffect::refused(RefusalCode::StaleElement, missing_keyboard_target(summary.element_id));
        }
        let _fence = FenceScope::install(ctx.fence);
        if self.cursor_overlay.is_enabled() {
            let cursor_pt = ctx
                .resolved_point
                .or_else(|| ctx.resolved_element.and_then(|e| e.bounds).map(|b| (b.x + b.width * 0.5, b.y + b.height * 0.5)))
                .or_else(|| {
                    retained_el
                        .as_ref()
                        .and_then(|el| ax_filters::read_element_bounds(el.handle.as_ptr()))
                        .map(|b| (b.x + b.width * 0.5, b.y + b.height * 0.5))
                })
                .or_else(|| {
                    let b = ctx.snapshot.window_bounds;
                    (b.width > 0.0 && b.height > 0.0).then_some((b.x + b.width * 0.5, b.y + b.height * 0.5))
                });
            if let Some(pt) = cursor_pt {
                let (kind, ripple) = match ctx.kind {
                    ActionKind::Click { .. } => ("click", true),
                    ActionKind::Drag { .. } => ("drag", true),
                    ActionKind::TypeText { .. } | ActionKind::SetValue { .. } | ActionKind::Paste { .. } => {
                        ("type", true)
                    }
                    ActionKind::Scroll { .. } => ("scroll", false),
                    ActionKind::Hover { .. } => ("hover", false),
                    _ => ("action", true),
                };
                self.cursor_overlay.emit_action(&ctx.lease.lease_id, kind, pt, ripple);
            }
        }
        let is_nav = action_is_navigation(ctx.kind);
        let pending = self.observers.arm(ctx.lease, ctx.snapshot.window_id, is_nav, ctx.fence);
        let target_pid = ctx.lease.app.pid;
        let user_pid = (ctx.delivery_mode == DeliveryMode::Background)
            .then(frontmost_application_pid)
            .flatten()
            .filter(|&p| p != target_pid && p != std::process::id());
        // Handing the front back raises the user's window, which mid-drag can cover the drop point. A drag guards the
        // front itself, in an order that keeps its window where it was, so the watch starts once it is over.
        let dragging = matches!(ctx.kind, ActionKind::Drag { .. });
        if let Some(user_pid) = user_pid.filter(|_| !dragging) {
            keep_user_in_front(user_pid, target_pid);
        }
        let effect = input::dispatch_action(self, ctx, retained_el.as_ref(), secondary_el.as_ref());
        if let Some(user_pid) = user_pid.filter(|_| dragging) {
            keep_user_in_front(user_pid, target_pid);
        }
        if let Ok(mut watches) = FRONT_WATCHES.lock()
            && let Some(watch) = watches.get_mut(&target_pid)
        {
            watch.until = Instant::now() + FRONT_WATCH;
        }
        if !matches!(effect, ActionEffect::Refused { .. }) {
            self.observers.finish(ctx.lease, pending);
        }
        if matches!(ctx.kind, ActionKind::Drag { .. })
            && let Some(end_pt) = ctx.secondary_point
        {
            self.cursor_overlay.emit_action(&ctx.lease.lease_id, "drag_end", end_pt, true);
        }
        effect
    }

    fn foreground_wait(&self) -> Duration {
        self.foreground_lease_cfg.wait_duration()
    }

    fn enter_foreground(&self, foreground_id: &str, _reason: &str) -> Result<(), DriverError> {
        focus::stop_idle_sessions();
        let cross_agent = CrossAgentForegroundLease::acquire_with_config(&self.foreground_lease_cfg, foreground_id)?;
        let user_pid = frontmost_application_pid().filter(|&p| p != std::process::id());
        let on_escape = self.escape_callback.lock().ok().and_then(|g| g.clone());
        let guard = ForegroundGuard::engage(foreground_id, Arc::clone(&self.escaped), on_escape, cross_agent)?;
        let replaced = {
            // A reservation retired during tap startup must never displace a newer tap.
            let mut slot = self.foreground.lock().ok()
                .filter(|slot| !slot.retired.iter().any(|id| id == foreground_id))
                .ok_or_else(|| DriverError::refused(
                    RefusalCode::LeaseRevoked,
                    format!("foreground reservation {foreground_id} was already retired before tap install"),
                ))?;
            FOREGROUND_HELD.store(true, Ordering::Release);
            slot.return_focus = user_pid.map(|user_pid| ReturnFocus {
                foreground_id: foreground_id.to_string(), user_pid, target_pid: None,
            });
            slot.active.replace((foreground_id.to_string(), guard))
        };
        drop(replaced);
        Ok(())
    }

    fn activate_foreground_app(&self, foreground_id: &str, pid: u32, window_id: Option<u64>) -> Result<(), &'static str> {
        // Real foreground activation sends OS deactivation events to background apps, so any prior
        // background key-window priming must be re-run before the next background mutation.
        focus::clear_all_primed_key_windows();
        if let Ok(mut slot) = self.foreground.lock()
            && let Some(ret) = slot.return_focus.as_mut().filter(|r| r.foreground_id == foreground_id)
        {
            ret.target_pid = Some(pid);
        }
        let is_live = || {
            self.foreground
                .lock()
                .ok()
                .is_some_and(|slot| slot.active.as_ref().is_some_and(|(id, _)| id == foreground_id))
        };
        verify::activate_foreground_app(pid, window_id, &is_live).then_some(()).ok_or(FOREGROUND_KEPT)
    }

    /// Tear down only the native lock owned by `foreground_id`; any other id is a no-op, so a late
    /// release for an old reservation can never drop a newer tap (and an unowned tap never lingers).
    fn leave_foreground(&self, foreground_id: &str) {
        let (mut owned, return_focus) = self.foreground.lock().map_or((None, None), |mut slot| {
            let owned = slot.retire(foreground_id);
            if slot.active.is_none() {
                FOREGROUND_HELD.store(false, Ordering::Release);
            }
            let ret = slot.return_focus.take_if(|r| r.foreground_id == foreground_id);
            (owned, ret)
        });
        // Stop filtering user input now, but keep the cross-agent lock until focus is restored.
        if let Some(guard) = &mut owned {
            guard.stop_tap();
        }
        // Hand focus back only while the app we activated is still frontmost: if the user switched
        // elsewhere meanwhile, their choice wins.
        if let Some(ReturnFocus { user_pid, target_pid: Some(target), .. }) = return_focus
            && user_pid != target
            && frontmost_application_pid() == Some(target)
        {
            focus::give_front_back(user_pid, target, 0);
        }
    }

    fn set_escape_callback(&self, callback: EscapeCallback) {
        if let Ok(mut guard) = self.escape_callback.lock() {
            *guard = Some(callback);
        }
    }

    fn set_sharing_stopped_callback(&self, callback: Arc<dyn Fn(String, String) + Send + Sync>) {
        self.indicator.set_callback(callback);
    }

    fn on_lease_started(&self, lease_id: &str, generation: u64, pid: u32, window_id: Option<u64>) {
        if let Ok(mut state) = self.pid_state.lock() {
            state.on_lease_started(lease_id, pid);
        }
        self.indicator.ensure_started(lease_id, generation, pid, window_id);
    }

    fn on_lease_stopped(&self, lease_id: &str) {
        if let Ok(mut state) = self.pid_state.lock() {
            state.on_lease_stopped(lease_id);
        }
        input::end_hover(self, lease_id);
        self.observers.cancel(lease_id);
        self.indicator.stop_lease(lease_id);
        self.cursor_overlay.hide(lease_id);
    }

    fn on_app_unleased(&self, pid: u32) {
        // Lock order: `pid_state` -> `retained_snapshots` (matches `observe_surface_tree`).
        let attrs = if let Ok(mut state) = self.pid_state.lock() {
            let attrs = state.on_app_unleased(pid);
            if let Ok(mut snaps) = self.retained_snapshots.lock() {
                snaps.retain(|_, snap| snap.pid != pid);
            }
            attrs
        } else {
            None
        };
        if let Some(attrs) = attrs {
            ax::revert_web_ax(pid, &attrs);
        }
        self.observers.stop_pid(pid);
        focus::stop_session_for_pid(pid);
        focus::reset_synthetic_focus(pid);
    }

    fn take_escape_triggered(&self) -> Option<String> {
        self.escaped.lock().ok().and_then(|mut latch| latch.take())
    }

    fn inherit_snapshot_handles(&self, from_slot: &str, to_slot: &str) {
        if let Ok(mut guard) = self.retained_snapshots.lock()
            && let Some(src) = guard.get(from_slot).filter(|snap| !snap.elements.is_empty()).cloned()
        {
            if let Some(dst) = guard.get_mut(to_slot) {
                for (id, el) in src.elements {
                    dst.elements.entry(id).or_insert(el);
                }
            } else {
                guard.insert(to_slot.to_string(), src);
            }
        }
    }

    fn release_snapshot(&self, snapshot_slot: &str) {
        if let Ok(mut guard) = self.retained_snapshots.lock() {
            guard.remove(snapshot_slot);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{PidCleanupState, is_helper_service_path};
    use crate::receipt::RefusalCode;

    #[test]
    fn helper_services_and_extensions_are_not_listed_as_apps() {
        assert!(is_helper_service_path(
            "/System/Library/PrivateFrameworks/TextInputUIMacHelper.framework/Versions/A/XPCServices/\
             CursorUIViewService.xpc/Contents/MacOS/CursorUIViewService"
        ));
        assert!(is_helper_service_path(
            "/System/Library/Frameworks/AppKit.framework/Versions/C/XPCServices/\
             com.apple.appkit.xpc.openAndSavePanelService.xpc/Contents/MacOS/com.apple.appkit.xpc.openAndSavePanelService"
        ));
        assert!(is_helper_service_path(
            "/Applications/Foo.app/Contents/PlugIns/Share.appex/Contents/MacOS/Share"
        ));
        assert!(!is_helper_service_path("/System/Applications/TextEdit.app/Contents/MacOS/TextEdit"));
        assert!(!is_helper_service_path("/Applications/CodexBar.app/Contents/MacOS/CodexBar"));
    }

    #[test]
    fn late_observe_after_unlease_cannot_reinsert_id_table_or_web_ax() -> Result<(), String> {
        let mut state = PidCleanupState::default();
        let pid = 4242;
        let key = (pid, 100);

        state.on_lease_started("lease-1", pid);
        let epoch = state.begin_observe(pid, false).map_err(|e| e.message)?;
        let table = state.take_id_table(key, epoch, false).map_err(|e| e.message)?;
        assert!(!state.record_web_ax_or_need_revert(pid, false, "AXEnhancedUserInterface"));

        // Lease stops and app is unleased while observe is still in flight.
        state.on_lease_stopped("lease-1");
        let reverted = state.on_app_unleased(pid);
        assert_eq!(reverted, Some(vec!["AXEnhancedUserInterface"]));

        // Late observe finishing after unlease must NOT re-insert ID table or Chromium AX attrs.
        assert!(!state.is_observe_live(pid, epoch, false));
        assert_eq!(
            state.put_id_table(key, epoch, false, table).err().and_then(|e| e.refusal),
            Some(RefusalCode::LeaseRevoked)
        );
        assert!(!state.element_id_tables.contains_key(&key));

        assert!(
            state.record_web_ax_or_need_revert(pid, false, "AXManualAccessibility"),
            "late web AX toggle after unlease must request immediate revert"
        );
        assert!(!state.enhanced_ax_attrs.contains_key(&pid));

        // A stale racing `on_lease_started` for the already-stopped lease must not clear unleased state.
        state.on_lease_started("lease-1", pid);
        assert_eq!(state.begin_observe(pid, false).err().and_then(|e| e.refusal), Some(RefusalCode::LeaseRevoked));

        // A brand-new lease clears unleased state, but the old observe's epoch is still rejected!
        state.on_lease_started("lease-2", pid);
        assert!(!state.is_observe_live(pid, epoch, false));
        let new_epoch = state.begin_observe(pid, false).map_err(|e| e.message)?;
        assert!(new_epoch > epoch);
        let new_table = state.take_id_table(key, new_epoch, false).map_err(|e| e.message)?;
        state.put_id_table(key, new_epoch, false, new_table).map_err(|e| e.message)?;
        assert!(state.element_id_tables.contains_key(&key));

        // Revoked fence also blocks table putback and forces immediate AX revert.
        let taken = state.take_id_table(key, new_epoch, false).map_err(|e| e.message)?;
        assert_eq!(
            state.put_id_table(key, new_epoch, true, taken).err().and_then(|e| e.refusal),
            Some(RefusalCode::LeaseRevoked)
        );
        assert!(state.record_web_ax_or_need_revert(pid, true, "AXEnhancedUserInterface"));
        Ok(())
    }

    #[test]
    fn generic_runtime_disambiguation_handles_single_and_multi_instance_without_altering_app_bundles() {
        use std::collections::HashMap;

        use super::{disambiguate_macos_apps, representative_window_title};
        use crate::policy::blocked_app_info_reason;
        use crate::protocol::{AppInfo, Rect, WindowInfo};

        let make_app = |pid: u32, app_id: &str, name: &str, bundle_path: Option<&str>| AppInfo {
            app_id: app_id.into(),
            name: name.into(),
            pid,
            bundle_path: bundle_path.map(str::to_string),
            code_identity: None,
            active: false,
            hidden: false,
        };

        let mut apps = vec![
            // Single Python.app instance
            make_app(101, "org.python.python", "Python", Some("/opt/homebrew/Python.app")),
            // Single bare Java process
            make_app(102, "java", "java", None),
            // Two Electron.app instances sharing com.github.Electron
            make_app(201, "com.github.Electron", "Electron", Some("/tmp/Electron.app")),
            make_app(202, "com.github.Electron", "Electron", Some("/tmp/Electron.app")),
            // Single untitled Python process keeps base name
            make_app(103, "python3.14", "python3.14", None),
            // Normal .app bundles must NEVER be rewritten by window titles
            make_app(301, "com.microsoft.VSCode", "Visual Studio Code", Some("/Applications/Visual Studio Code.app")),
            make_app(302, "com.apple.Notes", "Notes", Some("/System/Applications/Notes.app")),
            make_app(303, "com.apple.keychainaccess", "Keychain Access", Some("/System/Applications/Utilities/Keychain Access.app")),
        ];

        let titles = HashMap::from([
            (101, "Local Python Fixture".to_string()),
            (102, "Diagram Studio".to_string()),
            (201, "Mail Workspace".to_string()),
            (202, "Chat Workspace".to_string()),
            (301, "README.md — repo".to_string()),
            (302, "Shopping List".to_string()),
            (303, "login".to_string()),
        ]);

        disambiguate_macos_apps(&mut apps, &titles);
        let by_pid: HashMap<u32, &AppInfo> = apps.iter().map(|a| (a.pid, a)).collect();
        for (pid, name, app_id) in [
            // Single-instance generic runtimes take their window title while preserving app_id.
            (101, "Local Python Fixture", "org.python.python"),
            (102, "Diagram Studio", "java"),
            (103, "python3.14", "python3.14"),
            // Multi-instance generic runtimes get distinct `#<pid>` app_ids and distinct window-title names.
            (201, "Mail Workspace", "com.github.Electron#201"),
            (202, "Chat Workspace", "com.github.Electron#202"),
            // Normal `.app` bundles keep their exact bundle name & bundle ID.
            (301, "Visual Studio Code", "com.microsoft.VSCode"),
            (302, "Notes", "com.apple.Notes"),
        ] {
            assert_eq!((by_pid[&pid].name.as_str(), by_pid[&pid].app_id.as_str()), (name, app_id));
        }

        // Blocked apps remain blocked.
        assert!(blocked_app_info_reason(by_pid[&303]).is_some());

        // Representative window title selection prefers on-screen standard windows, then floating panels.
        let offscreen = WindowInfo {
            dialog: false,
            window_id: 1,
            pid: 400,
            title: "Offscreen Doc".into(),
            bounds: Rect { x: 0.0, y: 0.0, width: 900.0, height: 700.0 },
            focused: false,
            selectable: true,
            minimized: true,
            off_space: false,
            on_screen: false,
            layer: 0,
        };
        let panel = WindowInfo {
            window_id: 2,
            title: "Floating Inspector".into(),
            bounds: Rect { x: 50.0, y: 50.0, width: 260.0, height: 140.0 },
            minimized: false,
            on_screen: true,
            layer: 3,
            ..offscreen.clone()
        };
        assert_eq!(representative_window_title(&[offscreen, panel], 400).as_deref(), Some("Floating Inspector"));
    }

    #[test]
    fn known_bundle_path_cache_records_case_insensitively_bounds_size_and_checks_disk() {
        use std::collections::HashMap;

        use super::{MAX_KNOWN_BUNDLE_PATHS, lookup_known_bundle_path, record_known_bundle_paths};
        use crate::protocol::AppInfo;

        let existing = std::env::temp_dir().to_string_lossy().into_owned();
        let make_app = |app_id: &str, bundle_path: Option<String>| AppInfo {
            app_id: app_id.into(),
            name: "App".into(),
            pid: 1,
            bundle_path,
            code_identity: None,
            active: false,
            hidden: false,
        };

        let mut cache = HashMap::new();
        record_known_bundle_paths(
            &mut cache,
            &[
                make_app("com.Example.Unpacked", Some(existing.clone())),
                make_app("com.example.missing", Some("/nonexistent/computah-missing.app".into())),
                make_app("com.example.nobundle", None),
            ],
        );
        assert_eq!(lookup_known_bundle_path(&cache, "COM.EXAMPLE.UNPACKED").as_deref(), Some(existing.as_str()));
        assert_eq!(lookup_known_bundle_path(&cache, "com.example.missing"), None);
        assert_eq!(lookup_known_bundle_path(&cache, "com.example.nobundle"), None);
        assert_eq!(lookup_known_bundle_path(&cache, "com.example.unknown"), None);

        let overflow: Vec<AppInfo> =
            (0..300).map(|i| make_app(&format!("com.example.app{i}"), Some(existing.clone()))).collect();
        record_known_bundle_paths(&mut cache, &overflow);
        assert!(cache.len() <= MAX_KNOWN_BUNDLE_PATHS);
    }
}
