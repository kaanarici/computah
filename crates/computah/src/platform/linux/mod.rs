//! Native Linux `SurfaceDriver`: AT-SPI2 semantics over cached `zbus::blocking` connections, plus
//! runtime-loaded X11 (XComposite per-window capture, XTest input, EWMH window operations,
//! `XSetIOErrorExitHandler` disconnect survival, foreground Escape abort, and lossless clipboard
//! paste) for X11 and verified Xvfb, with consent-scoped Wayland portal input and capture.
//!
//! Window identity: X11 clients come from `_NET_CLIENT_LIST` pinned to their server-verified PID
//! (`XResQueryClientIds` / verified-Xvfb `_NET_WM_PID`), and each AT-SPI2 window is bound to the
//! same-PID X11 XID with matching title/geometry. A window without a proven XID never reaches
//! X11 capture, XTest, or window operations. Wayland uses live AT-SPI2 identity.

pub mod atspi;
pub mod capture;
mod desktop;
mod focus_fence;
pub mod identity;
pub mod input;
pub(crate) use input::emergency_release;
mod hyprland;
mod kwin;
mod spare_pointer;
mod wayland;
pub mod window;
mod x11;
mod xlib;

use std::collections::{HashMap, HashSet, VecDeque};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use zbus::blocking::Connection;

use self::atspi::{AtSpiAppCandidate, AtSpiRef, DbusPool, Obj, Walk, WindowElementIdStore, state};
use self::focus_fence::{Arm, FocusFence, Notices};
use self::identity::{
    PortalCapabilities, app_info, derive_surface_id, disambiguate_linux_apps_with_meta, is_xvfb_display, match_x11_window,
    probe_desktop_portals, resolve_launch_command,
};
use self::input::{ClipboardRestoreHolder, SelfEscapeGate, Stateful, XTarget};
use self::x11::{DoneSignal, WaitOutcome, XConn, new_wake_pipe, stop_wake_thread};
use crate::driver::{ActionContext, DriverError, FOREGROUND_KEPT, RevocationFence, SurfaceDriver};
use crate::platform::StartupEnv;
use crate::platform::foreground_lease::{CrossAgentForegroundLease, ForegroundLeaseConfig, ForegroundNow, foreground_held};
use crate::platform::planner::{
    LinuxCaptureMethod, LinuxDispatchPlan, LinuxDisplayBackend, LinuxSurfaceIdentity, VirtualCompositor,
    classify_linux_backend, plan_linux_action, plan_linux_capture,
};
use crate::policy::plain_label;
use crate::protocol::{
    ActionKind, ActionTarget, AppInfo, CapturedImage, DeliveryMode, DisplayInfo, MouseButton, NewlineMode, ObserveSurface,
    PermissionStatus, PlatformCapabilities, Rect, RootKind, WindowInfo,
};
use crate::receipt::{ActionEffect, ReadbackEvidence, RefusalCode, TextWant};
use crate::tree::{AxTree, NEEDS_RESTART_NOTICE};

const WALK_DEADLINE: Duration = Duration::from_millis(1500);
const WHOLE_DEADLINE: Duration = Duration::from_millis(3000);
const WEB_SETTLE_TIMEOUT: Duration = Duration::from_millis(1500);
const MAX_TRACKED_SURFACES: usize = 512;
const XK_ESCAPE: u64 = 0xff1b;
const MONITOR_READY_TIMEOUT: Duration = Duration::from_millis(1000);
/// How long the window manager gets to give the user their focus back. It can be busy, and an action that starts before it is
/// done finds the focus still in the app and loses it while it types.
const GIVE_BACK_TIME: Duration = Duration::from_millis(500);
const MONITOR_STOP_TIMEOUT: Duration = Duration::from_millis(250);

type EscapeCallback = Arc<dyn Fn(String) + Send + Sync>;
type EscapeLatch = Arc<Mutex<Option<String>>>;

/// Public predicate for `platform::planner` wiring: headless virtual background XTest input is
/// permitted ONLY on displays created/owned by `computah`, NEVER on external/shared Xvfb displays.
#[must_use]
pub fn allow_headless_virtual_background_input(owned_virtual_display: bool) -> bool {
    owned_virtual_display
}

/// Pure metadata used to select the active observe window while surfacing same-PID modal /
/// `WM_TRANSIENT_FOR` dialogs instead of letting a larger obscured parent window bury them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ObserveWindowCandidate {
    pub window_id: u64,
    pub compositor_window_id: Option<u64>,
    pub has_atspi: bool,
    pub has_title: bool,
    pub bounds: Rect,
    pub focused: bool,
    pub minimized: bool,
    pub viewable: bool,
    pub transient_for: Option<u64>,
    pub is_modal: bool,
}

fn transient_chain_depth(candidates: &[ObserveWindowCandidate], start_idx: usize, ancestor_xid: u64) -> Option<usize> {
    let mut cur = candidates.get(start_idx)?;
    for depth in 1..=4 {
        let tf = cur.transient_for?;
        if tf == ancestor_xid {
            return Some(depth);
        }
        cur = candidates.iter().find(|c| c.compositor_window_id == Some(tf) || c.window_id == tf)?;
    }
    None
}

/// Choose the target window index for `observe_surface_tree`:
/// - When `explicit_window` is true and `window_id == Some(id)`, strictly returns that window.
/// - When `!explicit_window`, prioritizes viewable non-minimized same-PID modal or
///   `WM_TRANSIENT_FOR` dialogs attached to the target (or any viewable modal/transient dialog when
///   `window_id == None`) over the larger obscured parent window.
#[must_use]
pub fn pick_observe_window_index(
    candidates: &[ObserveWindowCandidate],
    window_id: Option<u64>,
    explicit_window: bool,
) -> Option<usize> {
    if candidates.is_empty() {
        return None;
    }
    if explicit_window && let Some(id) = window_id {
        return candidates.iter().position(|c| c.window_id == id);
    }
    let dialog_rank = |c: &ObserveWindowCandidate, chain_depth: usize| {
        let area = (c.bounds.width.max(0.0) * c.bounds.height.max(0.0)).round() as u64;
        (chain_depth, c.is_modal, c.focused, c.compositor_window_id.is_some(), c.has_atspi, c.has_title, area)
    };
    let mut base_fallback = None;
    if let Some(id) = window_id {
        let base_idx = candidates.iter().position(|c| c.window_id == id);
        base_fallback = base_idx;
        let base_xid = base_idx.and_then(|i| candidates[i].compositor_window_id).unwrap_or(id);
        let surfaced = candidates
            .iter()
            .enumerate()
            .filter(|&(_, c)| c.window_id != id && c.viewable && !c.minimized)
            .filter_map(|(i, c)| {
                let chain = transient_chain_depth(candidates, i, base_xid);
                if chain.is_some() || c.is_modal {
                    Some((i, dialog_rank(c, chain.unwrap_or(0))))
                } else {
                    None
                }
            })
            .max_by_key(|&(_, rank)| rank)
            .map(|(i, _)| i);
        if surfaced.is_some() {
            return surfaced;
        }
        if let Some(idx) = base_idx
            && candidates[idx].viewable
            && !candidates[idx].minimized
        {
            return Some(idx);
        }
    }
    candidates
        .iter()
        .enumerate()
        .filter(|&(_, c)| c.viewable && !c.minimized)
        .max_by_key(|&(_, c)| {
            let area = (c.bounds.width.max(0.0) * c.bounds.height.max(0.0)).round() as u64;
            (
                c.is_modal || c.transient_for.is_some(),
                c.is_modal,
                c.focused,
                c.compositor_window_id.is_some(),
                c.has_atspi,
                c.has_title,
                area,
            )
        })
        .map(|(i, _)| i)
        .or(base_fallback)
        .or(Some(0))
}

#[derive(Clone, Debug)]
struct LinuxWindowSurface {
    pid: u32,
    atspi_app: Option<Obj>,
    atspi: Option<Obj>,
    compositor_window_id: Option<u64>,
}

#[derive(Clone, Debug)]
struct WindowRecord {
    window_id: u64,
    title: String,
    wm_class: Option<String>,
    bounds: Rect,
    focused: bool,
    minimized: bool,
    viewable: bool,
    transient_for: Option<u64>,
    is_modal: bool,
    surface: LinuxWindowSurface,
}

impl WindowRecord {
    fn has_tree_for(&self, target: &Self) -> bool {
        self.surface.pid == target.surface.pid && self.window_id == target.window_id && self.surface.atspi.is_some()
    }
}

struct RetainedSnapshot {
    pid: u32,
    window_id: u64,
    elements: HashMap<u32, AtSpiRef>,
}

#[derive(Default)]
struct EscapeFences {
    latched: bool,
    armed: Vec<Weak<AtomicBool>>,
}

impl EscapeFences {
    fn trip_all(&mut self) {
        self.latched = true;
        for flag in self.armed.drain(..).filter_map(|weak| weak.upgrade()) {
            flag.store(true, Ordering::Release);
        }
    }
}

/// Active Linux foreground reservation guard: observes Escape NON-GRABBINGLY (via XInput2
/// `XI_RawKeyPress` with `XQueryKeymap` fallback, gated by `SelfEscapeGate` so synthetic Escape
/// never self-aborts and normal app Escape is never consumed), waits for monitor readiness before
/// succeeding, and shuts down within a bounded timeout via a wake pipe.
struct LinuxForegroundGuard {
    portal: Option<Arc<wayland::PortalSession>>,
    stop_flag: Arc<AtomicBool>,
    wake_write: Option<OwnedFd>,
    done: Arc<(Mutex<bool>, Condvar)>,
    fences: Arc<Mutex<EscapeFences>>,
    thread: Option<JoinHandle<()>>,
    _cross_agent: CrossAgentForegroundLease,
}

impl LinuxForegroundGuard {
    fn engage(
        foreground_id: &str,
        x_display: Option<&str>,
        require_xvfb: bool,
        escape_gate: Arc<SelfEscapeGate>,
        escaped: EscapeLatch,
        on_escape: Option<EscapeCallback>,
        cross_agent: CrossAgentForegroundLease,
    ) -> Result<Self, DriverError> {
        let mut guard = Self {
            stop_flag: Arc::default(),
            wake_write: None,
            done: Arc::default(),
            fences: Arc::default(),
            thread: None,
            portal: None,
            _cross_agent: cross_agent,
        };
        let Some(display) = x_display.map(str::to_owned) else { return Ok(guard) };
        let (wake_read, wake_write) = new_wake_pipe().ok_or_else(|| {
            DriverError::refused(RefusalCode::BackgroundUnavailable, "failed to create Escape monitor wake pipe")
        })?;

        let (sender, ready) = mpsc::channel();
        let stop_clone = Arc::clone(&guard.stop_flag);
        let done_clone = Arc::clone(&guard.done);
        let fences_clone = Arc::clone(&guard.fences);
        let fg_id = foreground_id.to_string();

        let handle = thread::Builder::new()
            .name("computah-x11-esc".to_string())
            .spawn(move || {
                let _done_signal = DoneSignal(done_clone);
                let signal_ready = |res| drop(sender.send(res));
                let conn = match XConn::open(&display, false) {
                    Ok(c) => c,
                    Err(err) => {
                        signal_ready(Err(format!("Escape monitor failed to open X11 display: {err}")));
                        return;
                    }
                };
                if require_xvfb && !conn.peer_is_xvfb() {
                    signal_ready(Err("X11 display peer is no longer verified Xvfb".to_string()));
                    return;
                }
                let esc_code = conn.keycode(XK_ESCAPE);
                if esc_code == 0 {
                    signal_ready(Err("X11 keymap has no Escape keycode".to_string()));
                    return;
                }
                let xi2_raw = conn.select_raw_key_press();
                if conn.is_dead() {
                    signal_ready(Err("X11 display disconnected during Escape monitor setup".to_string()));
                    return;
                }
                signal_ready(Ok(()));

                let wake_fd = wake_read.as_raw_fd();
                let mut prev_pressed = !xi2_raw && conn.key_is_pressed(esc_code);
                while !stop_clone.load(Ordering::Acquire) && !conn.is_dead() {
                    match conn.wait_readable_or_wake(wake_fd, if xi2_raw { 50 } else { 10 }) {
                        WaitOutcome::Woken | WaitOutcome::Dead => break,
                        WaitOutcome::Readable | WaitOutcome::Timeout => {}
                    }
                    let triggered = if xi2_raw {
                        conn.poll_raw_key_presses().into_iter().any(|kc| kc == esc_code && !escape_gate.consume_raw_escape())
                    } else {
                        let pressed = conn.key_is_pressed(esc_code);
                        let edge = pressed && !prev_pressed && !escape_gate.is_poll_suppressed();
                        prev_pressed = pressed;
                        edge
                    };
                    if triggered {
                        if let Ok(mut f) = fences_clone.lock() {
                            f.trip_all();
                        }
                        if let Ok(mut latch) = escaped.lock() {
                            *latch = Some(fg_id.clone());
                        }
                        stop_clone.store(true, Ordering::Release);
                        if let Some(cb) = on_escape.clone() {
                            let id = fg_id.clone();
                            drop(thread::Builder::new().name("computah-escape".to_string()).spawn(move || cb(id)));
                        }
                        break;
                    }
                }
                drop(wake_read);
            })
            .map_err(|err| {
                DriverError::refused(
                    RefusalCode::BackgroundUnavailable,
                    format!("failed to spawn Escape monitor thread: {err}"),
                )
            })?;

        guard.wake_write = Some(wake_write);
        guard.thread = Some(handle);
        ready.recv_timeout(MONITOR_READY_TIMEOUT)
            .unwrap_or_else(|_| Err("timed out waiting for Escape monitor readiness".to_string()))
            .map_err(|reason| DriverError::refused(RefusalCode::BackgroundUnavailable, reason))?;
        Ok(guard)
    }

    fn attach_fence(&self, fence: &RevocationFence) {
        match self.fences.lock() {
            Ok(mut fences) if !fences.latched => {
                fences.armed.retain(|weak| weak.strong_count() > 0);
                fences.armed.push(fence.downgrade());
            }
            _ => fence.revoke(),
        }
    }
}

impl Drop for LinuxForegroundGuard {
    fn drop(&mut self) {
        if self.portal.is_some() && let Ok(mut fences) = self.fences.lock() {
            fences.trip_all();
        }
        // Stop monitoring before the OS releases the cross-agent lock.
        stop_wake_thread(&self.stop_flag, &mut self.wake_write, &self.done, &mut self.thread, MONITOR_STOP_TIMEOUT);
    }
}

#[derive(Default)]
struct ForegroundSlot {
    active: Option<(String, LinuxForegroundGuard)>,
    retired: VecDeque<String>,
}

impl ForegroundSlot {
    fn retire(&mut self, foreground_id: &str) -> Option<LinuxForegroundGuard> {
        if !self.retired.iter().any(|id| id == foreground_id) {
            if self.retired.len() >= 64 {
                self.retired.pop_front();
            }
            self.retired.push_back(foreground_id.to_string());
        }
        self.active.take_if(|(id, _)| id == foreground_id).map(|(_, guard)| guard)
    }
}

pub struct LinuxDriver {
    backend: LinuxDisplayBackend,
    portals: PortalCapabilities,
    hypr_signature: Option<String>,
    home_dir: Option<PathBuf>,
    foreground_lease_cfg: ForegroundLeaseConfig,
    dbus: DbusPool,
    x_display: Option<String>,
    started_as_xvfb: bool,
    verified_xvfb: AtomicBool,
    x11: Mutex<Option<XConn>>,
    element_id_store: Mutex<WindowElementIdStore>,
    retained: Mutex<HashMap<String, RetainedSnapshot>>,
    window_surfaces: Mutex<HashMap<u64, LinuxWindowSurface>>,
    foreground: Mutex<ForegroundSlot>,
    escape_gate: Arc<SelfEscapeGate>,
    escaped: EscapeLatch,
    escape_callback: Mutex<Option<EscapeCallback>>,
    clipboard_restore: Mutex<Option<ClipboardRestoreHolder>>,
    owned_virtual: bool,
    focus_fence: Mutex<Option<FocusFence>>,
    focus_notices: Arc<Mutex<Notices>>,
    /// The sessions told that the focus guard could not start, since it last ran.
    focus_fence_failed: Mutex<HashSet<String>>,
    /// How the apps the agent closed had been started, by app id and name, newest last.
    closed_apps: Mutex<Vec<([String; 2], identity::StartedAs)>>,
}

impl Drop for LinuxDriver {
    fn drop(&mut self) {
        if let Ok(fg) = self.foreground.get_mut() {
            drop(fg.active.take());
        }
        if let Ok(mut clip) = self.clipboard_restore.lock()
            && let Some(mut holder) = clip.take()
        {
            holder.stop();
        }
        self.dbus.restore_a11y_status();
    }
}

use spare_pointer::End;

type Point = (f64, f64);

impl LinuxDriver {
    #[must_use]
    pub fn new(env: &StartupEnv) -> Self {
        let mut snap = env.linux.clone();
        let display = snap.display.clone().filter(|d| !d.trim().is_empty());
        let conn = display.as_deref().and_then(|d| XConn::open(d, true).ok());
        // Verify live peer identity directly on the opened socket fd via kernel `SO_PEERCRED`.
        snap.is_xvfb = conn.as_ref().is_some_and(XConn::peer_is_xvfb);
        snap.has_xcomposite = conn.as_ref().is_some_and(XConn::has_composite);

        let is_headless_virtual = snap.is_xvfb || snap.is_weston_headless;
        let allow_screen_reader = atspi::should_enable_screen_reader_for_session(
            is_headless_virtual,
            env.linux.xdg_current_desktop.as_deref(),
            env.linux.enable_screen_reader,
        );
        let dbus = DbusPool::new(env.linux.at_spi_bus_address.clone(), allow_screen_reader);
        let portals = probe_desktop_portals(&dbus);
        snap.has_remote_desktop_portal = portals.remote_desktop_version.is_some();
        snap.has_screencast_portal = portals.screencast_version.is_some();

        let backend = classify_linux_backend(&snap);
        let x11_backend = matches!(
            backend,
            LinuxDisplayBackend::X11 { .. }
                | LinuxDisplayBackend::HeadlessVirtual { compositor: VirtualCompositor::Xvfb, .. }
        );
        let started_as_xvfb =
            matches!(backend, LinuxDisplayBackend::HeadlessVirtual { compositor: VirtualCompositor::Xvfb, .. });
        if let Some(c) = conn.as_ref().filter(|_| x11_backend) {
            spare_pointer::sweep(c);
        }
        // Eagerly enable desktop accessibility and resolve the AT-SPI2 bus address once so apps
        // launched after the driver starts see accessibility enabled immediately.
        dbus.ensure_a11y_enabled();
        let _ = dbus.a11y_address();
        Self {
            backend,
            portals,
            hypr_signature: env.hypr_signature.clone(),
            home_dir: env.home_dir.clone(),
            foreground_lease_cfg: env.foreground_lease_config(),
            dbus,
            x_display: display.filter(|_| x11_backend),
            started_as_xvfb,
            verified_xvfb: AtomicBool::new(started_as_xvfb && snap.is_xvfb),
            x11: Mutex::new(conn.filter(|_| x11_backend)),
            element_id_store: Mutex::new(WindowElementIdStore::default()),
            retained: Mutex::new(HashMap::new()),
            window_surfaces: Mutex::new(HashMap::new()),
            foreground: Mutex::new(ForegroundSlot::default()),
            escape_gate: Arc::default(),
            escaped: Arc::default(),
            escape_callback: Mutex::new(None),
            clipboard_restore: Mutex::new(None),
            owned_virtual: snap.owned_virtual,
            focus_fence: Mutex::new(None),
            focus_notices: Arc::default(),
            focus_fence_failed: Mutex::default(),
            closed_apps: Mutex::default(),
        }
    }

    /// True ONLY when this driver's active X11 display is a live verified Xvfb display explicitly
    /// opted in as private (`COMPUTAH_XVFB_PRIVATE=1`), NEVER for a shared Xvfb desktop.
    #[must_use]
    pub fn is_owned_virtual_display(&self) -> bool {
        self.owned_virtual && self.is_live_xvfb()
    }

    fn connect_a11y(&self) -> Result<Connection, DriverError> {
        self.dbus.a11y().map_err(DriverError::new)
    }

    /// True ONLY when this driver started on Xvfb AND the current live X11 peer is still verified `Xvfb`.
    /// Immediately drops headless privileges & lock exemption if a real desktop X server replaced Xvfb.
    fn is_live_xvfb(&self) -> bool {
        if !self.started_as_xvfb {
            return false;
        }
        let Some(display) = self.x_display.as_deref() else {
            return false;
        };
        if let Ok(mut guard) = self.x11.lock()
            && let Some(conn) = guard.as_ref()
        {
            if !conn.is_dead() {
                let live = conn.peer_is_xvfb();
                self.verified_xvfb.store(live, Ordering::Release);
                return live;
            }
            *guard = None;
        }
        let live = is_xvfb_display(display);
        self.verified_xvfb.store(live, Ordering::Release);
        live
    }

    /// Effective display backend reflecting live Xvfb peer verification (never keeps `HeadlessVirtual`
    /// privileges if a real desktop X server took over the same `DISPLAY`).
    fn effective_backend(&self) -> LinuxDisplayBackend {
        if self.started_as_xvfb && !self.is_live_xvfb() {
            return LinuxDisplayBackend::X11 {
                display: self.x_display.clone().unwrap_or_default(),
                has_xcomposite: false,
            };
        }
        match self.backend.clone() {
            LinuxDisplayBackend::HeadlessVirtual { compositor, display, .. } => LinuxDisplayBackend::HeadlessVirtual {
                compositor,
                display,
                owned_virtual: self.is_owned_virtual_display(),
            },
            other => other,
        }
    }

    /// Run `f` on the cached X11 connection, evicting dead connections automatically and reconnecting
    /// lazily on the next call while re-verifying the live server peer identity via `SO_PEERCRED`.
    /// Refuses reconnect and drops headless privileges if a real desktop X server replaced Xvfb.
    fn with_x<R>(&self, f: impl FnOnce(&mut XConn) -> R) -> Option<R> {
        let display = self.x_display.as_deref()?;
        let mut guard = self.x11.lock().ok()?;
        if guard.as_ref().is_some_and(XConn::is_dead) {
            *guard = None;
            if self.started_as_xvfb {
                self.verified_xvfb.store(false, Ordering::Release);
            }
        }
        if guard.is_none() {
            let new_conn = XConn::open(display, self.started_as_xvfb).ok()?;
            if self.started_as_xvfb {
                if !new_conn.peer_is_xvfb() {
                    // A non-Xvfb server took over this DISPLAY: drop headless privileges and refuse reconnect.
                    self.verified_xvfb.store(false, Ordering::Release);
                    return None;
                }
                self.verified_xvfb.store(true, Ordering::Release);
            }
            *guard = Some(new_conn);
        }
        let conn = guard.as_mut()?;
        let result = f(conn);
        if conn.is_dead() {
            *guard = None;
            if self.started_as_xvfb {
                self.verified_xvfb.store(false, Ordering::Release);
            }
            return None;
        }
        Some(result)
    }

    fn screen_locked(&self, live_xvfb: bool) -> bool {
        let hypr = self.hyprland();
        if hypr && self.hypr_unlocked() != Some(true) { return true; }
        if matches!(&self.backend, LinuxDisplayBackend::Wayland { desktop, .. } if desktop.split(':').any(|d| d.eq_ignore_ascii_case("sway"))) {
            return true; // No passive session-lock query. A focused node proves nothing.
        }
        identity::is_screen_locked(&self.dbus, live_xvfb, self.with_x(|_| ()).is_some(), hypr)
    }

    fn surface(&self, window_id: u64) -> Option<LinuxWindowSurface> {
        self.window_surfaces.lock().ok().and_then(|g| g.get(&window_id).cloned())
    }

    fn record_window_surface(&self, wid: u64, surface: LinuxWindowSurface) {
        if let Ok(mut guard) = self.window_surfaces.lock() {
            if guard.len() > MAX_TRACKED_SURFACES {
                guard.clear();
            }
            guard.insert(wid, surface);
        }
    }

    /// X11 clients and AT-SPI2 windows merged into one identity-proven list.
    /// Returns `Err` if X11 is configured but disconnected and AT-SPI2 is also unavailable.
    fn collect_windows_checked(&self, filter_pid: Option<u32>) -> Result<Vec<WindowRecord>, DriverError> {
        let x_clients = self.with_x(|c| c.clients(filter_pid));
        let a11y_conn = self.connect_a11y().ok();
        if self.x_display.is_some() && x_clients.is_none() && a11y_conn.is_none() {
            return Err(DriverError::new("X11 display connection unavailable"));
        }
        let clients: Vec<x11::ClientWindow> = x_clients.unwrap_or_default();
        let mut used = HashSet::new();
        let mut out = Vec::new();
        if let Some(conn) = a11y_conn.as_ref() {
            for (pid, app_obj, win) in atspi::app_windows_with_apps(conn, filter_pid) {
                let title = atspi::name(conn, &win).map(|t| plain_label(&t, 120)).unwrap_or_default();
                let extents = atspi::extents(conn, &win).unwrap_or_default();
                let unmatched = clients.iter().filter(|client| client.pid == Some(pid) && !used.contains(&client.xid));
                let candidates: Vec<_> = unmatched.clone()
                    .map(|client| (client.xid, plain_label(&client.title, 120), client.geometry.bounds)).collect();
                let xid = atspi::window_id_hint(conn, &win)
                    .filter(|hint| candidates.iter().any(|c| c.0 == *hint))
                    .or_else(|| match_x11_window(&candidates, &title, extents))
                    .or_else(|| {
                        // Reparenting WMs (Openbox, xfwm4) offset client geometry by `_NET_FRAME_EXTENTS`
                        // while AT-SPI2 `frame` extents often include the WM titlebar/borders.
                        let outer_candidates: Vec<_> = unmatched.filter_map(|client| {
                            let (left, right, top, bottom) = client.frame_extents?;
                            let mut bounds = client.geometry.bounds;
                            bounds.x -= f64::from(left);
                            bounds.y -= f64::from(top);
                            bounds.width += f64::from(left + right);
                            bounds.height += f64::from(top + bottom);
                            Some((client.xid, plain_label(&client.title, 120), bounds))
                        }).collect();
                        match_x11_window(&outer_candidates, &title, extents)
                    })
                    .or_else(|| match_x11_window_by_title_prefix(&candidates, &title));
                let client = xid.and_then(|x| clients.iter().find(|c| c.xid == x));
                if let Some(x) = xid {
                    used.insert(x);
                }
                let st = atspi::states(conn, &win).unwrap_or_default();
                let transient_for = client.and_then(|c| c.transient_for);
                let is_modal = client.is_some_and(|c| c.modal) || st.has(state::MODAL);
                out.push(WindowRecord {
                    window_id: xid.unwrap_or_else(|| derive_surface_id(pid, &win.bus, &win.path)),
                    title: if title.is_empty() {
                        client.map(|c| plain_label(&c.title, 120)).unwrap_or_default()
                    } else {
                        title
                    },
                    wm_class: client.and_then(|c| c.wm_class.clone()),
                    bounds: client.map_or(extents, |c| c.geometry.bounds),
                    focused: client.map_or(st.has(state::ACTIVE), |c| c.focused),
                    minimized: client.map_or(st.has(state::ICONIFIED), |c| c.minimized),
                    viewable: client.map_or(st.has(state::SHOWING) && extents.width > 0.0, |c| c.geometry.viewable),
                    transient_for,
                    is_modal,
                    surface: LinuxWindowSurface {
                        pid,
                        atspi_app: Some(app_obj),
                        atspi: Some(win),
                        compositor_window_id: xid,
                    },
                });
            }
        }
        for c in clients.iter().filter(|c| !used.contains(&c.xid)) {
            let Some(pid) = c.pid else { continue };
            out.push(WindowRecord {
                window_id: c.xid,
                title: plain_label(&c.title, 120),
                wm_class: c.wm_class.clone(),
                bounds: c.geometry.bounds,
                focused: c.focused,
                minimized: c.minimized,
                viewable: c.geometry.viewable,
                transient_for: c.transient_for,
                is_modal: c.modal,
                surface: LinuxWindowSurface { pid, atspi_app: None, atspi: None, compositor_window_id: Some(c.xid) },
            });
        }
        for rec in &out {
            self.record_window_surface(rec.window_id, rec.surface.clone());
        }
        Ok(out)
    }

    fn collect_windows(&self, filter_pid: Option<u32>) -> Vec<WindowRecord> {
        self.collect_windows_checked(filter_pid).unwrap_or_default()
    }

    fn retained_ids_for(&self, pid: u32, window_id: u64) -> HashSet<u32> {
        let mut ids = HashSet::new();
        if let Ok(snaps) = self.retained.lock() {
            for snap in snaps.values() {
                if snap.pid == pid && snap.window_id == window_id {
                    ids.extend(snap.elements.keys().copied());
                }
            }
        }
        ids
    }

    /// Walk `root` into an `AxTree` pinned to `rec`'s window identity and bounds, preserving
    /// persistent element IDs across walks and publishing only if `pid`'s unlease epoch matches
    /// `observe_epoch` (preventing stale walks from resurrecting tables after `on_app_unleased`).
    fn walk_tree_inner(
        &self,
        conn: &Connection,
        (root, root_kind): (&Obj, RootKind),
        rec: &WindowRecord,
        title: String,
        (whole, deadline, use_cache): (bool, Instant, bool),
        (snapshot_slot, observe_epoch): (&str, u64),
    ) -> (AxTree, Vec<Obj>) {
        let pid = rec.surface.pid;
        let wid = rec.window_id;
        let mut id_table = self
            .element_id_store
            .lock()
            .ok()
            .map(|mut store| store.take_if_epoch(pid, wid, observe_epoch))
            .unwrap_or_default();

        let mut walk =
            Walk::new(conn, &root.bus, deadline, &mut id_table, root_kind == RootKind::Window, whole, use_cache);
        let _ = walk.visit(root, None, 0, 0);
        let nodes = walk.nodes;
        let refs = walk.refs;
        let used_ids = walk.used_ids;
        let complete = walk.complete;
        let empty_web_docs = atspi::empty_web_doc_objs(&nodes, &refs);

        let retained_ids = self.retained_ids_for(pid, wid);
        id_table.prune_after_walk(&used_ids, &retained_ids, root_kind == RootKind::Window && complete);
        // Lock order: `element_id_store` then `retained` (matches `on_app_unleased`) so an unlease
        // running concurrently can never observe a resurrected table or retained snapshot.
        if let Ok(mut store) = self.element_id_store.lock()
            && store.publish_if_epoch(pid, wid, observe_epoch, id_table)
            && let Ok(mut guard) = self.retained.lock()
        {
            guard.insert(snapshot_slot.to_string(), RetainedSnapshot { pid, window_id: wid, elements: refs });
        }
        let focused_id = nodes.iter().find(|n| n.flags.focused).map(|n| n.id);
        (
            AxTree {
                root_kind,
                window_id: rec.window_id,
                title: plain_label(&title, 120),
                bounds: rec.bounds,
                nodes,
                focused_id,
                traversal_complete: complete,
                incomplete_reason: (!complete).then(|| "AT-SPI2 walk budget reached".to_string()),
            },
            empty_web_docs,
        )
    }

    fn walk_tree(
        &self,
        conn: &Connection,
        root: (&Obj, RootKind),
        rec: &WindowRecord,
        title: String,
        (whole, deadline): (bool, Instant),
        snapshot: (&str, u64),
    ) -> AxTree {
        self.walk_tree_inner(conn, root, rec, title, (whole, deadline, true), snapshot).0
    }

    fn retained_ref(&self, ctx: &ActionContext<'_>) -> Option<AtSpiRef> {
        let el = ctx.resolved_element?;
        let guard = self.retained.lock().ok()?;
        guard.get(&ctx.snapshot.snapshot_id).and_then(|s| s.elements.get(&el.element_id)).cloned()
    }

    /// Find the smallest-area retained AT-SPI2 element containing `(px, py)` on `bus`,
    /// flagging immediately if any password element in the snapshot covers `(px, py)`.
    fn retained_point_hit(&self, snapshot_id: &str, px: f64, py: f64) -> Result<Option<AtSpiRef>, ActionEffect> {
        let Ok(guard) = self.retained.lock() else { return Ok(None) };
        let Some(snap) = guard.get(snapshot_id) else { return Ok(None) };
        let mut best: Option<(&AtSpiRef, f64)> = None;
        // Every connection counts: a web page's password field may live in a helper process.
        for r in snap.elements.values() {
            let Some(b) = r.bounds else { continue };
            if b.width <= 0.0 || b.height <= 0.0 || !b.contains(px, py) {
                continue;
            }
            if r.is_password {
                return Err(ActionEffect::refused(
                    RefusalCode::PasswordField,
                    "target coordinate lies inside a password field",
                ));
            }
            let area = b.width * b.height;
            if best.is_none_or(|(_, best_area)| area < best_area) {
                best = Some((r, area));
            }
        }
        Ok(best.map(|(r, _)| r.clone()))
    }

    /// Collect retained `document web` / `document frame` objects on `bus` for direct AT-SPI2
    /// hit-testing in Electron/Chromium windows where outer Views panels do not forward
    /// `Component.GetAccessibleAtPoint` into the embedded web document.
    fn retained_web_docs(&self, snapshot_id: &str, bus: &str) -> Vec<Obj> {
        let Ok(guard) = self.retained.lock() else { return Vec::new() };
        let Some(snap) = guard.get(snapshot_id) else { return Vec::new() };
        let mut seen = HashSet::new();
        snap.elements.values()
            .filter(|node| node.obj.bus == bus && input::is_web_document_role(&node.role) && seen.insert(&node.obj))
            .take(8)
            .map(|node| node.obj.clone())
            .collect()
    }

    /// Collect bounded AT-SPI2 scroll seed candidates from the retained snapshot:
    /// smallest-area element containing `point` first (so nested scrollable containers win),
    /// followed by `scroll pane`, `document web`, and `document frame` nodes.
    fn retained_scroll_hints(&self, snapshot_id: &str, bus: &str, point: Option<(f64, f64)>) -> Vec<Obj> {
        let Ok(guard) = self.retained.lock() else { return Vec::new() };
        let Some(snap) = guard.get(snapshot_id) else { return Vec::new() };
        let mut hints = Vec::new();
        let mut seen = HashSet::new();
        let mut push_unique = |obj: &Obj| {
            if obj.bus == bus && hints.len() < 8 && seen.insert((obj.bus.clone(), obj.path.clone())) {
                hints.push(obj.clone());
            }
        };
        if let Some((px, py)) = point {
            let hit = snap
                .elements
                .values()
                .filter(|r| r.obj.bus == bus)
                .filter_map(|r| {
                    let b = r.bounds?;
                    if b.width > 0.0 && b.height > 0.0 && b.contains(px, py) {
                        Some((r, b.width * b.height))
                    } else {
                        None
                    }
                })
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(r, _)| r);
            if let Some(r) = hit {
                push_unique(&r.obj);
            }
        }
        for role_want in ["scroll pane", "document web", "document frame"] {
            for r in snap.elements.values() {
                if r.role == role_want {
                    push_unique(&r.obj);
                }
            }
        }
        hints
    }

    /// Resolve a snapshot-retained AT-SPI2 reference, safely rebinding within `win` by
    /// `(role, name, bounds proximity)` when dynamic React/Electron/web re-renders invalidate the
    /// cached object path, while preserving all security/non-secret invariants.
    fn resolve_semantic_ref(
        &self,
        conn: &Connection,
        win: &Obj,
        pid: u32,
        cached: &AtSpiRef,
        ctx: &ActionContext<'_>,
        editable: bool,
    ) -> Result<AtSpiRef, ActionEffect> {
        if cached.is_password {
            return Err(ActionEffect::refused(
                RefusalCode::PasswordField,
                "AT-SPI2 password field cannot be automated",
            ));
        }
        let expected_role = ctx
            .resolved_element
            .map(|e| e.role.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&cached.role);
        let expected_label = ctx
            .resolved_element
            .map(|e| e.label.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&cached.label);
        let expected_bounds = ctx.resolved_element.and_then(|e| e.bounds).or(cached.bounds);
        let fresh = input::resolve_live_or_rebind(
            conn,
            win,
            pid,
            cached,
            expected_role,
            expected_label,
            expected_bounds,
            editable,
        )?;
        if !atspi::in_window(conn, win, &fresh.obj) {
            return Err(ActionEffect::refused(
                RefusalCode::SurfaceIdentityUnproven,
                "this control's page is no longer part of the window; read again",
            ));
        }
        if fresh.obj != cached.obj
            && let Some(el) = ctx.resolved_element
            && let Ok(mut snaps) = self.retained.lock()
            && let Some(snap) = snaps.get_mut(&ctx.snapshot.snapshot_id)
        {
            snap.elements.insert(el.element_id, fresh.clone());
        }
        Ok(fresh)
    }

    /// Live-verified XID of the snapshot window, when its owning PID still matches the leased PID.
    fn proven_xid(&self, surface: Option<&LinuxWindowSurface>, pid: u32) -> Option<u64> {
        let xid = surface.filter(|s| s.pid == pid)?.compositor_window_id?;
        (self.with_x(|c| c.window_pid(xid)) == Some(Some(pid))).then_some(xid)
    }

    fn portal_session(&self, foreground_id: Option<&str>) -> Option<Arc<wayland::PortalSession>> {
        let slot = self.foreground.lock().ok()?;
        let (id, guard) = slot.active.as_ref()?;
        guard.portal.clone().filter(|p| foreground_id.is_none_or(|fg| fg == id) && p.active())
    }

    fn attach_foreground_fence(&self, fence: &RevocationFence) {
        if let Some(fg_id) = fence.foreground_id() {
            let attached = self.foreground.lock().ok().is_some_and(|fg| match fg.active.as_ref() {
                Some((id, guard)) if id == fg_id => {
                    guard.attach_fence(fence);
                    true
                }
                _ => false,
            });
            if !attached {
                fence.revoke();
            }
        }
    }

    /// Where a drag starts and ends now. An element is looked up live: its position may be missing from the read, as for
    /// plain text rows, or out of date. Lists reuse a row's object for other content, so its text must not have changed.
    fn drag_ends(&self, ctx: &ActionContext<'_>) -> Result<[Option<End>; 2], ActionEffect> {
        let conn = self.connect_a11y().ok();
        let win = self.surface(ctx.snapshot.window_id).filter(|s| s.pid == ctx.lease.app.pid).and_then(|s| s.atspi);
        let live = |element: Option<&crate::ElementSummary>, read: Option<Point>| {
            let read = read.map(|at| End { at, area: None });
            let (Some(e), Some(conn), Some(win)) = (element, conn.as_ref(), win.as_ref()) else { return Ok(read) };
            let node = self.retained.lock().ok().and_then(|all| all.get(&ctx.snapshot.snapshot_id)?.elements.get(&e.element_id).cloned());
            let Some(node) = node else { return Ok(read) };
            let ours = atspi::bus_in_app(conn, win, ctx.lease.app.pid, &node.obj.bus) && atspi::in_window(conn, win, &node.obj);
            let name = atspi::name(conn, &node.obj).map(|n| plain_label(&n, 120)).unwrap_or_default();
            if !ours || name.trim() != node.label.trim() {
                return Err(ActionEffect::refused(RefusalCode::StaleElement, "this row or control changed since the last read; read again"));
            }
            Ok(atspi::extents(conn, &node.obj).and_then(|b| {
                let shown = b.intersection(&ctx.snapshot.window_bounds);
                Some(End { at: ctx.snapshot.window_bounds.contained_point(b.center())?, area: shown })
            }).or(read))
        };
        Ok([live(ctx.resolved_element, ctx.resolved_point)?, live(ctx.secondary_element, ctx.secondary_point)?])
    }

    /// Text sent to whatever holds focus must not land in a password or other secret field.
    fn refuse_focused_secret(&self, ctx: &ActionContext<'_>) -> Result<(), ActionEffect> {
        let pid = ctx.lease.app.pid;
        let Some(win) = self.surface(ctx.snapshot.window_id).filter(|s| s.pid == pid).and_then(|s| s.atspi) else {
            return Ok(());
        };
        let Ok(conn) = self.connect_a11y() else { return Ok(()) };
        let (last, secrets) = self.retained.lock().ok().and_then(|all| {
            let elements = &all.get(&ctx.snapshot.snapshot_id)?.elements;
            let last = ctx.snapshot.rendered.focused_id.and_then(|id| elements.get(&id)).map(|r| r.obj.clone());
            Some((last, elements.values().filter(|r| r.is_password).map(|r| r.obj.clone()).collect()))
        }).unwrap_or_else(|| (None, Vec::new()));
        input::refuse_focused_secret(&conn, &win, last.as_ref(), &secrets)
    }

    fn pinned_control(&self, ctx: &ActionContext<'_>) -> Result<(Connection, AtSpiRef), ActionEffect> {
        let pid = ctx.lease.app.pid;
        let surface = self.surface(ctx.snapshot.window_id).filter(|s| s.pid == pid);
        let (Some(control), Some(win)) = (self.retained_ref(ctx), surface.and_then(|s| s.atspi)) else {
            return Err(ActionEffect::refused(RefusalCode::SurfaceIdentityUnproven, "expected a snapshot-pinned AT-SPI2 element"));
        };
        let conn = self.connect_a11y().map_err(|_| {
            ActionEffect::refused(RefusalCode::BackgroundUnavailable, "AT-SPI2 D-Bus connection lost")
        })?;
        if !atspi::bus_in_app(&conn, &win, pid, &control.obj.bus) {
            return Err(ActionEffect::refused(RefusalCode::SurfaceIdentityUnproven, "element no longer belongs to the leased PID"));
        }
        let editable = matches!(ctx.kind, ActionKind::SelectText { .. })
            || (matches!(ctx.kind, ActionKind::SelectOption { .. }) && control.supports_editable);
        let fresh = self.resolve_semantic_ref(&conn, &win, pid, &control, ctx, editable)?;
        Ok((conn, fresh))
    }

    fn stateful(&self, ctx: &ActionContext<'_>, which: Stateful, desired: bool) -> ActionEffect {
        let (conn, r) = match self.pinned_control(ctx) {
            Ok(pair) => pair,
            Err(eff) => return eff,
        };
        if !r.supports_action {
            return ActionEffect::refused(RefusalCode::BackgroundUnavailable, "element exposes no AT-SPI2 Action");
        }
        let element_id = ctx.resolved_element.map_or(0, |e| e.element_id);
        input::set_state(&conn, &r.obj, element_id, which, desired, ctx.fence)
    }

    fn calc_action(ctx: &ActionContext<'_>, node: &AtSpiRef) -> bool {
        node.sheet_cell && ctx.lease.app.app_id == identity::LIBREOFFICE_APP_ID && match ctx.kind {
            ActionKind::SetValue { .. } => true,
            ActionKind::Click { target: ActionTarget::Element(_), button: MouseButton::Left, click_count: 1, modifiers }
                => modifiers.is_empty(),
            _ => false,
        }
    }

    fn background_hover(
        &self,
        ctx: &ActionContext<'_>,
        xid: Option<u64>,
        semantic: Option<(&Connection, &AtSpiRef)>,
        private_pointer: bool,
    ) -> ActionEffect {
        use crate::platform::hover;
        let bounds = ctx.snapshot.window_bounds;
        let help = semantic.and_then(|(conn, r)| atspi::description(conn, &r.obj));
        let point = semantic.and_then(|(conn, r)| atspi::extents(conn, &r.obj).map(|b| b.center()))
            .or(ctx.resolved_point).and_then(|p| bounds.contained_point(p));
        let Some(pt) = point else {
            return hover::unavailable("Hover has no verified in-window point", help.as_deref());
        };
        let named = semantic.filter(|(conn, r)| r.supports_action &&
            atspi::action_names(conn, &r.obj).iter().any(|n| n.eq_ignore_ascii_case("hover")));
        hover::verify(self, ctx, pt, help.as_deref(), || {
            ctx.fence.check()?;
            let effect = if let Some((conn, r)) = named {
                input::invoke_action(conn, &r.obj, Some("hover"), ctx.resolved_element.map_or(0, |e| e.element_id), false, ctx.fence)
            } else if private_pointer && self.is_owned_virtual_display() {
                self.xtest(ctx, xid, semantic)
            } else if let Some(w) = xid {
                if self.with_x(|c| c.post_motion(w, ctx.lease.app.pid, bounds, pt)) == Some(true) {
                    return Ok(());
                }
                return Err(hover::unavailable("Cannot send motion to the verified X11 window", help.as_deref()));
            } else {
                return Err(hover::unavailable("No AT-SPI hover action or verified X11 window. Shared pointer input requires foreground()", help.as_deref()));
            };
            match effect {
                ActionEffect::Unverifiable { .. } => Ok(()),
                ActionEffect::SuspectedNoop { .. } => Err(hover::unavailable("AT-SPI rejected hover", help.as_deref())),
                other => Err(other),
            }
        })
    }

    fn xtest(
        &self,
        ctx: &ActionContext<'_>,
        xid: Option<u64>,
        semantic: Option<(&Connection, &AtSpiRef)>,
    ) -> ActionEffect {
        let Some(xid) = xid else {
            return ActionEffect::refused(
                RefusalCode::SurfaceIdentityUnproven,
                "XTest input requires a proven X11 window",
            );
        };
        let targeted = matches!(
            ctx.kind,
            ActionKind::TypeText { target: Some(_), .. }
                | ActionKind::PressKey { target: Some(_), .. }
                | ActionKind::SetValue { .. }
        );
        let editable = matches!(ctx.kind, ActionKind::TypeText { .. } | ActionKind::SetValue { .. });
        let calc_cell = semantic.filter(|(_, node)| Self::calc_action(ctx, node));
        if calc_cell.is_some() && ctx.delivery_mode != DeliveryMode::Foreground {
            return ActionEffect::refused(RefusalCode::BackgroundUnavailable, "Calc cell actions require foreground()");
        }
        // Element without a cached in-window center: fall back to its live AT-SPI2 extents.
        let point = ctx.resolved_point.or_else(|| {
            let (conn, r) = semantic?;
            ctx.snapshot.window_bounds.contained_point(atspi::extents(conn, &r.obj)?.center())
        });
        let [point, secondary] = match ctx.kind {
            ActionKind::Drag { .. } => match self.drag_ends(ctx) {
                Ok(ends) => ends.map(|end| end.map(|e| e.at)),
                Err(eff) => return eff,
            },
            _ => [point, ctx.secondary_point],
        };
        let mut click_to_focus = false;
        if targeted && calc_cell.is_none() {
            let Some((conn, r)) = semantic else {
                return ActionEffect::refused(
                    RefusalCode::BackgroundUnavailable,
                    "element-targeted keyboard input needs an AT-SPI2 element to focus",
                );
            };
            if let Err(eff) = input::grab_focus(conn, &r.obj, editable, ctx.fence) {
                // Composite controls such as Chromium `<input type="time">` (`date editor`) delegate
                // keyboard focus to an inner spinbutton child so `GrabFocus` on the parent never sets
                // `STATE_FOCUSED` on the parent itself. When `live_guard` passed (only `GrabFocus`
                // failed with `BackgroundUnavailable`) and we have a verified in-window point, click
                // the element in XTest to focus it instead of aborting.
                if eff.refusal_code() == Some(RefusalCode::BackgroundUnavailable) && point.is_some() {
                    click_to_focus = true;
                } else {
                    return eff;
                }
            }
        }
        let window = self.surface(ctx.snapshot.window_id).and_then(|s| s.atspi);
        let field = semantic
            .filter(|(_, r)| editable && targeted && !r.sheet_cell)
            .zip(window.as_ref())
            .map(|((conn, r), win)| input::FieldFocus::of(conn, win, &r.obj));
        // A newline typed into a multi-line field is a line break, not Enter: chat text areas submit on Enter.
        let auto_newline;
        let kind = match ctx.kind {
            ActionKind::TypeText { text, target, newline_mode: NewlineMode::Auto } => {
                let multi_line = semantic.filter(|(_, node)| !node.sheet_cell)
                    .and_then(|(conn, node)| atspi::states(conn, &node.obj)).is_some_and(|st| st.has(state::MULTI_LINE));
                let newline_mode = if multi_line { NewlineMode::ShiftEnter } else { NewlineMode::Enter };
                auto_newline = ActionKind::TypeText { text: text.clone(), target: target.clone(), newline_mode };
                &auto_newline
            }
            other => other,
        };
        let pid = ctx.lease.app.pid;
        // What the field holds before keys land: typing at the caret replaces any selection.
        let (before, kept) = semantic.and_then(|(conn, r)| input::text_and_kept(conn, &r.obj)).unzip();
        let effect = self
            .with_x(|c| {
                let target = XTarget { conn: c, xid, pid, fence: ctx.fence, escape_gate: Some(&self.escape_gate), field };
                if let ActionKind::Input { events } = kind {
                    return input::batch(&target, ctx, events, |point| {
                        let fail = || ActionEffect::refused(RefusalCode::PasswordField, "no verified focused AT-SPI control");
                        let id = ctx.snapshot.rendered.focused_id.ok_or_else(fail)?;
                        let node = self.retained.lock().ok().and_then(|all| {
                            all.get(&ctx.snapshot.snapshot_id)?.elements.get(&id).cloned()
                        }).ok_or_else(fail)?;
                        let conn = self.connect_a11y().map_err(|_| fail())?;
                        if node.is_password || atspi::bus_pid(&conn, &node.obj.bus) != Some(pid) { return Err(fail()); }
                        if let Some((x, y)) = point {
                            let win = self.surface(ctx.snapshot.window_id).and_then(|s| s.atspi).ok_or_else(fail)?;
                            if atspi::bus_pid(&conn, &win.bus) != Some(pid) { return Err(fail()); }
                            self.retained_point_hit(&ctx.snapshot.snapshot_id, x, y)?;
                            input::verify_pointer_control(&conn, &win, x, y)?;
                        }
                        input::verify_focused_control(&conn, &node.obj)
                    });
                }
                input::dispatch_xtest(&target, kind, point, secondary, click_to_focus, calc_cell)
            })
            .unwrap_or_else(|| {
                ActionEffect::refused(RefusalCode::BackgroundUnavailable, "X11 display connection unavailable")
            });
        // Typed or set text in a known AT-SPI2 element is judged by reading the field back: a field left holding
        // anything else is a structured failure, never success.
        let Some((conn, r)) = semantic.filter(|_| matches!(effect, ActionEffect::Unverifiable { .. })) else {
            return effect;
        };
        let element_id = ctx.resolved_element.map_or(0, |e| e.element_id);
        let settle = Duration::from_millis(400);
        match kind {
            ActionKind::SetValue { value, .. } => {
                input::settle_text_readback(conn, &r.obj, element_id, &TextWant::Exact(value), before.as_deref(), settle)
            }
            // Enter and Tab are keys, not content: they may submit and clear the field or move focus, so such
            // text is only confirmed when it is found.
            ActionKind::TypeText { text, target: Some(_), newline_mode }
                if kept.is_some()
                    && !text.contains(['\t', '\r'])
                    && (*newline_mode == NewlineMode::ShiftEnter || !text.contains('\n')) =>
            {
                let want = TextWant::Inserted { kept: kept.unwrap_or(0), text };
                input::settle_text_readback(conn, &r.obj, element_id, &want, before.as_deref(), settle)
            }
            ActionKind::TypeText { text, target: Some(_), .. } => match input::read_text_if_supported(conn, &r.obj) {
                Some(observed) if observed.contains(text.as_str()) => {
                    ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
                        element_id,
                        observed_value: observed,
                        expected_value: None,
                    })
                }
                _ => effect,
            },
            _ => effect,
        }
    }

    fn foreground_paste(&self, ctx: &ActionContext<'_>, payload: &crate::PastePayload, has_target: bool) -> ActionEffect {
        let (format, text) = payload.parts();
        let verify_text = matches!(format, crate::ClipboardFormat::Text | crate::ClipboardFormat::Markdown);
        let pid = ctx.lease.app.pid;
        let surface = self.surface(ctx.snapshot.window_id).filter(|s| s.pid == pid);
        let Some(xid) = self.proven_xid(surface.as_ref(), pid) else {
            return ActionEffect::refused(
                RefusalCode::SurfaceIdentityUnproven,
                "foreground paste requires a proven X11 window",
            );
        };
        let a11y = self.connect_a11y().ok();
        let atspi_ref = self.retained_ref(ctx);
        if atspi_ref.as_ref().is_some_and(|r| r.is_password) {
            return ActionEffect::refused(RefusalCode::PasswordField, "AT-SPI2 password field cannot be automated");
        }
        let semantic = match (surface.as_ref().and_then(|s| s.atspi.as_ref()), a11y.as_ref(), atspi_ref.as_ref()) {
            (Some(win), Some(conn), Some(r)) if atspi::bus_in_app(conn, win, pid, &r.obj.bus) => {
                match self.resolve_semantic_ref(conn, win, pid, r, ctx, true) {
                    Ok(fresh) => Some((conn, fresh)),
                    Err(eff) => return eff,
                }
            }
            _ => None,
        };
        if !has_target && let Err(eff) = self.refuse_focused_secret(ctx) {
            return eff;
        }
        if has_target {
            let Some((conn, ref r)) = semantic else {
                return ActionEffect::refused(
                    RefusalCode::BackgroundUnavailable,
                    "element-targeted paste needs an AT-SPI2 element to focus",
                );
            };
            if let Err(eff) = input::grab_focus(conn, &r.obj, true, ctx.fence) {
                return eff;
            }
        }
        let (before, kept) = semantic
            .as_ref()
            .filter(|_| verify_text && has_target && !text.contains('\r'))
            .and_then(|(c, r)| input::text_and_kept(c, &r.obj))
            .unzip();
        let display = self.x_display.as_deref();
        let require_xvfb = self.started_as_xvfb;
        let outcome = self
            .with_x(|c| {
                let field = semantic.as_ref().filter(|_| has_target)
                    .zip(surface.as_ref().and_then(|s| s.atspi.as_ref()))
                    .map(|((conn, r), win)| input::FieldFocus::of(conn, win, &r.obj));
                input::paste_x11(c, display, require_xvfb, xid, pid, payload, ctx.fence, field)
            })
            .unwrap_or_else(|| input::PasteOutcome {
                effect: ActionEffect::refused(RefusalCode::BackgroundUnavailable, "X11 display connection unavailable"),
                restore_holder: None,
            });

        if let Some(replacement) = outcome.restore_holder
            && let Ok(mut slot) = self.clipboard_restore.lock()
            && let Some(mut old) = slot.replace(replacement)
        {
            old.stop();
        }

        // A pasted field is judged by reading it back, like typed text.
        if let (Some((conn, ref r)), ActionEffect::Unverifiable { .. }, Some(kept)) = (semantic, &outcome.effect, kept) {
            let want = TextWant::Inserted { kept, text };
            let element_id = ctx.resolved_element.map_or(0, |e| e.element_id);
            return input::settle_text_readback(conn, &r.obj, element_id, &want, before.as_deref(), Duration::from_millis(400));
        }
        outcome.effect
    }

    fn note_focus(&self, ctx: &ActionContext<'_>, window: u64, text: impl Into<String>) {
        if let Ok(mut n) = self.focus_notices.lock() {
            n.add(&ctx.lease.session_id, ctx.action_id, window, text.into());
        }
    }

    fn start_fence(&self, slot: &mut Option<FocusFence>, display: &str) {
        if slot.as_ref().is_none_or(|f| !f.alive()) {
            *slot = FocusFence::start(display, Arc::clone(&self.focus_notices));
        }
    }

    /// Arm the focus fence for this action's app, starting it on first use and restarting it if its thread died.
    /// Returns the arm it replaced, or None when there is no fence to arm.
    fn arm_focus_fence(&self, ctx: &ActionContext<'_>, prior_active: (u64, u32)) -> Option<Option<Arm>> {
        let display = self.x_display.as_deref()?;
        let stack = self.with_x(|c| c.stacking()).unwrap_or_default();
        let mut slot = self.focus_fence.lock().ok()?;
        let died = slot.as_ref().is_some_and(|f| !f.alive());
        self.start_fence(&mut slot, display);
        let Some(fence) = slot.as_ref() else {
            // Said once to each session, not on every action, until the guard starts.
            if self.focus_fence_failed.lock().is_ok_and(|mut told| told.insert(ctx.lease.session_id.clone())) {
                self.note_focus(ctx, 0, "the focus guard could not start, so a window the app opens may take the user's focus");
            }
            return None;
        };
        if died {
            self.note_focus(ctx, 0, "the focus guard had stopped; computah restarted it for this action");
        }
        if let Ok(mut told) = self.focus_fence_failed.lock() {
            told.clear();
        }
        Some(fence.arm(ctx.lease.app.pid, &ctx.lease.session_id, ctx.action_id, prior_active, stack))
    }

    fn closed_app(&self, app: &str) -> Option<([String; 2], identity::StartedAs)> {
        self.closed_apps.lock().ok()?.iter().rev().find(|(known, _)| known.iter().any(|k| k.eq_ignore_ascii_case(app))).cloned()
    }

    /// The same guard for an app that is only now starting, so its first window leaves the user's focus alone.
    fn arm_fence_for(&self, pid: u32, session: &str, action: &str, user: (u64, u32)) {
        let Some(display) = self.x_display.as_deref() else { return };
        let stack = self.with_x(|c| c.stacking()).unwrap_or_default();
        let Ok(mut slot) = self.focus_fence.lock() else { return };
        self.start_fence(&mut slot, display);
        if let Some(fence) = slot.as_ref() {
            fence.arm(pid, session, action, user, stack);
        }
    }

    fn restore_x11_focus_if_stolen(&self, ctx: &ActionContext<'_>, prior_active: Option<(u64, u32)>, check_delayed: bool) {
        let target_pid = ctx.lease.app.pid;
        let Some((prior_xid, prior_pid)) = prior_active.filter(|p| p.1 != target_pid) else {
            return;
        };
        let restore_once = || {
            let notice = self
                .with_x(|c| {
                    let thief = match c.active_client_window() {
                        Some((w, p)) if p == target_pid => w,
                        _ if c.focus_window_pid() == Some(target_pid) => c.focus_top_level().unwrap_or(0),
                        _ => return None,
                    };
                    let took = "the app took the keyboard focus during this background action";
                    if !c.viewable_by(prior_xid, prior_pid) {
                        return Some((thief, format!("{took}; window {prior_xid}, which had it, is gone")));
                    }
                    c.request_active(prior_xid);
                    if !c.has_wm() {
                        c.set_focus(prior_xid);
                    }
                    c.flush();
                    let deadline = Instant::now() + GIVE_BACK_TIME;
                    let back = loop {
                        thread::sleep(Duration::from_millis(5));
                        if c.active_client_window().is_some_and(|(a, _)| a == prior_xid)
                            && c.focus_window_pid() != Some(target_pid)
                        {
                            break true;
                        }
                        if Instant::now() >= deadline {
                            break false;
                        }
                    };
                    Some((
                        thief,
                        if back {
                            format!("{took}; computah gave it back to window {prior_xid}")
                        } else {
                            format!("{took}; computah asked to give it back to window {prior_xid}, but it had not moved")
                        },
                    ))
                })
                .flatten();
            if let Some((w, text)) = notice {
                self.note_focus(ctx, w, text);
            }
        };
        restore_once();
        let fence_live =
            self.focus_fence.lock().ok().is_some_and(|slot| slot.as_ref().is_some_and(FocusFence::alive));
        if check_delayed && !fence_live {
            thread::sleep(Duration::from_millis(25));
            restore_once();
        }
    }

    fn spawn_background(
        &self,
        bundle_id: &str,
        paths: &[String],
        open_mode: bool,
        deadline: Instant,
        shutting_down: &AtomicBool,
    ) -> Result<(), DriverError> {
        if shutting_down.load(Ordering::Acquire) {
            return Err(DriverError::refused(
                RefusalCode::LeaseRevoked,
                "helper is shutting down; cancelled background launch",
            ));
        }
        if Instant::now() >= deadline {
            return Err(DriverError::new(format!("launch deadline already elapsed for {bundle_id}")));
        }
        let launcher = resolve_launch_command(bundle_id, self.home_dir.as_deref());
        // Without a launcher, start an app the agent closed the way it had been started.
        let again = self.closed_app(bundle_id).filter(|_| launcher.is_err()).map(|(_, started)| started);
        let relaunch = again.as_ref().map(|started| (started.program.to_string_lossy().into_owned(), Vec::new()));
        let running = open_mode.then(|| self.list_apps().ok()).flatten().and_then(|apps| {
            apps.into_iter().filter(|a| crate::policy::blocked_app_info_reason(a).is_none()).find(|a| {
                let base = a.app_id.split('#').next().unwrap_or(&a.app_id);
                base.eq_ignore_ascii_case(bundle_id) || a.app_id.eq_ignore_ascii_case(bundle_id) || a.name.eq_ignore_ascii_case(bundle_id)
            })
        });
        let browser_args = running.as_ref().map_or_else(Vec::new, |app| identity::browser_args(app.pid));
        let (program, args) = match relaunch.map_or(launcher, Ok) {
            Ok(cmd) => cmd,
            Err(err) if !open_mode || err.refusal.is_some() => return Err(err),
            Err(err) => {
                let Some(path) = running.and_then(|a| a.bundle_path) else {
                    return Err(err);
                };
                let canonical = identity::resolve_and_verify_executable_in_dirs(&path, &[])?;
                (canonical.to_string_lossy().into_owned(), Vec::new())
            }
        };
        let user = self.with_x(|c| c.active_client_window()).flatten();
        let prev_active = user.filter(|_| open_mode);
        // Toolkits that check the desktop accessibility setting at startup must see it on.
        self.dbus.ensure_a11y_enabled();
        let mut cmd = Command::new(&program);
        if let Some(started) = &again {
            cmd.env_clear().envs(started.env.iter().cloned()).current_dir(&started.cwd).args(&started.args);
        }
        cmd.args(&args)
            .args(browser_args)
            .args(paths)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .env("ACCESSIBILITY_ENABLED", "1")
            .env("NO_AT_BRIDGE", "0")
            .env_remove("DESKTOP_STARTUP_ID");
        if let Some(display) = self.x_display.as_deref() {
            cmd.env("DISPLAY", display);
            if self.started_as_xvfb {
                // Keep GTK/Qt/Electron apps pinned inside Xvfb even when the host has an active
                // Wayland session (`trycua/cua#9339`).
                cmd.env_remove("WAYLAND_DISPLAY")
                    .env("GDK_BACKEND", "x11")
                    .env("QT_QPA_PLATFORM", "xcb")
                    .env("ELECTRON_OZONE_PLATFORM_HINT", "x11");
            }
        }
        let mut child = cmd
            .spawn()
            .map_err(|err| DriverError::new(format!("failed to launch {program} for {bundle_id}: {err}")))?;
        // Its first window must not take the user's focus or cover their window either.
        if let Some(user) = user.filter(|_| !self.is_owned_virtual_display()) {
            self.arm_fence_for(child.id(), "launch", bundle_id, user);
        }

        let probe_until = (Instant::now() + Duration::from_millis(60)).min(deadline);
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => break,
                Ok(Some(status)) => {
                    return Err(DriverError::new(format!("{program} exited immediately with status {status}")));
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
                    if Instant::now() >= probe_until {
                        // Detach a lightweight reaper so the running GUI app never becomes a zombie.
                        drop(thread::Builder::new().name("computah-reaper".to_string()).spawn(move || {
                            drop(child.wait());
                        }));
                        break;
                    }
                    thread::sleep(Duration::from_millis(15));
                }
                Err(err) => {
                    drop(child.kill());
                    drop(child.wait());
                    return Err(DriverError::new(format!("failed waiting for {program}: {err}")));
                }
            }
        }
        if let Some((prev_xid, prev_pid)) = prev_active {
            let until = (Instant::now() + Duration::from_millis(250)).min(deadline);
            while !shutting_down.load(Ordering::Acquire) {
                let done = self.with_x(|c| {
                    let stolen = c.active_client_window().is_some_and(|(_, p)| p != prev_pid)
                        || c.focus_window_pid().is_some_and(|p| p != prev_pid);
                    if !stolen {
                        return false;
                    }
                    if c.viewable_by(prev_xid, prev_pid) {
                        c.request_active(prev_xid);
                        if !c.has_wm() {
                            c.set_focus(prev_xid);
                        }
                        c.flush();
                    }
                    true
                });
                if done != Some(false) || Instant::now() >= until {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
        }
        Ok(())
    }
}

impl SurfaceDriver for LinuxDriver {
    fn platform_name(&self) -> &'static str {
        "linux"
    }

    fn minimum_os(&self) -> &'static str {
        "linux-dbus-atspi2"
    }

    fn supported_os(&self) -> bool {
        !matches!(self.backend, LinuxDisplayBackend::Unavailable) || self.dbus.has_a11y()
    }

    fn capabilities(&self) -> PlatformCapabilities {
        let (composite, xtest) = self.with_x(|c| (c.has_composite(), c.has_xtest())).unwrap_or_default();
        let owned_virtual = self.is_owned_virtual_display();
        let backend = self.effective_backend();
        let os_version = match &backend {
            LinuxDisplayBackend::Wayland { .. } => format!(
                "{:?} (portal RemoteDesktop={:?}, ScreenCast={:?})",
                backend, self.portals.remote_desktop_version, self.portals.screencast_version
            ),
            _ => format!("{backend:?}"),
        };
        PlatformCapabilities {
            platform: "linux".to_string(),
            os_version,
            background_semantic_ax: self.dbus.has_a11y(),
            background_input_routing: owned_virtual && xtest,
            foreground_input_lock: self.x_display.is_some(),
            occlusion_proof_capture: composite,
            human_activity_yield: false,
            binary_signature_pinning: false,
            self_disclaim_available: false,
            optional_spi_focus_preserve: false,
            optional_spi_window_location: false,
        }
    }

    fn permissions(&self) -> PermissionStatus {
        let live_xvfb = self.is_live_xvfb();
        PermissionStatus {
            accessibility_trusted: self.dbus.has_a11y(),
            screen_recording_trusted: self.with_x(|_| ()).is_some(),
            input_monitoring_trusted: false,
            screen_locked: self.screen_locked(live_xvfb),
            secure_input_active: false,
            responsible_self: true,
        }
    }

    fn session_security(&self) -> (bool, bool) {
        (self.screen_locked(self.is_live_xvfb()), false)
    }

    fn desktop(&self, apps: &[AppInfo], screenshot: bool, target: Option<(&crate::desktop::Item, &crate::RevocationFence)>) -> Result<crate::desktop::Desktop, DriverError> {
        desktop::observe(self, apps, screenshot, target)
    }

    fn list_displays(&self) -> Result<Vec<DisplayInfo>, DriverError> {
        let out: Vec<DisplayInfo> = {
            let monitors = self.with_x(|c| c.randr_monitors()).unwrap_or_default();
            if !monitors.is_empty() {
                let has_primary = monitors.iter().any(|(_, primary)| *primary);
                monitors
                    .into_iter()
                    .enumerate()
                    .map(|(idx, (bounds, primary))| DisplayInfo {
                        display_id: u32::try_from(idx + 1).unwrap_or(u32::MAX),
                        bounds,
                        visible_bounds: bounds,
                        scale: 1.0,
                        is_main: if has_primary { primary } else { idx == 0 },
                    })
                    .collect()
            } else if let Some(geom) = self.with_x(|c| c.geometry(c.root())).flatten()
                && geom.bounds.width > 0.0
                && geom.bounds.height > 0.0
            {
                vec![DisplayInfo {
                    display_id: 1,
                    bounds: geom.bounds,
                    visible_bounds: geom.bounds,
                    scale: 1.0,
                    is_main: true,
                }]
            } else {
                Vec::new()
            }
        };
        Ok(out)
    }

    fn read_clipboard(&self) -> Result<Vec<crate::ClipboardItem>, DriverError> {
        self.with_x(input::read_clipboard).flatten().ok_or_else(|| DriverError::new("X11 clipboard unavailable"))
    }

    fn list_apps(&self) -> Result<Vec<AppInfo>, DriverError> {
        let windows = self.collect_windows_checked(None)?;
        let active: HashSet<u32> = windows.iter().filter(|w| w.focused).map(|w| w.surface.pid).collect();
        let wm_class_by_pid = pick_primary_wm_class_by_pid(&windows);
        let mut seen = HashSet::new();
        let mut atspi_by_pid = HashMap::new();
        let mut apps = Vec::new();
        if let Ok(conn) = self.connect_a11y() {
            let mut candidates = Vec::new();
            for app in atspi::applications(&conn) {
                let Some(pid) = atspi::bus_pid(&conn, &app.bus).filter(|p| *p != 0) else { continue };
                let child_count = atspi::prop::<i32>(&conn, &app, "org.a11y.atspi.Accessible", "ChildCount")
                    .and_then(|c| usize::try_from(c).ok())
                    .unwrap_or_else(|| atspi::children(&conn, &app).len());
                candidates.push(AtSpiAppCandidate { pid, name: atspi::name(&conn, &app), child_count });
            }
            for merged in atspi::merge_atspi_apps_by_pid(candidates) {
                if seen.insert(merged.pid) {
                    if let Some(ref name) = merged.name {
                        atspi_by_pid.insert(merged.pid, name.clone());
                    }
                    apps.push(app_info(
                        merged.pid,
                        merged.name,
                        wm_class_by_pid.get(&merged.pid).cloned(),
                        active.contains(&merged.pid),
                    ));
                }
            }
        }
        for w in &windows {
            if seen.insert(w.surface.pid) {
                apps.push(app_info(
                    w.surface.pid,
                    None,
                    wm_class_by_pid.get(&w.surface.pid).cloned(),
                    active.contains(&w.surface.pid),
                ));
            }
        }
        let title_by_pid = primary_labels(&windows, |window| Some((&window.title, 0)));
        disambiguate_linux_apps_with_meta(&mut apps, &title_by_pid, &wm_class_by_pid, &atspi_by_pid);
        Ok(apps)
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
        let r = self
            .retained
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
        if r.is_password {
            return Err(DriverError::refused(RefusalCode::PasswordField, "cannot read text from a password field"));
        }
        // Live text, so a read after typing sees what was typed, with its newlines.
        let Some(text) = input::read_text_if_supported(&self.connect_a11y()?, &r.obj) else { return Ok(None) };
        let (sliced, total, truncated) = crate::engine::slice_chars_window(&text, from, max_chars);
        Ok(Some((sliced, Some(total), truncated)))
    }

    fn launched_app_aliases(&self, bundle_id: &str) -> Vec<String> {
        if let Some((known, _)) = self.closed_app(bundle_id) {
            return known.into();
        }
        resolve_launch_command(bundle_id, self.home_dir.as_deref())
            .ok()
            .and_then(|(program, _)| std::path::Path::new(&program).file_name()?.to_str().map(str::to_string))
            .filter(|bin| !bin.eq_ignore_ascii_case(bundle_id) && !["env", "sh", "bash", "flatpak", "snap"].contains(&bin.as_str()))
            .into_iter()
            .collect()
    }

    fn launch_app_background(&self, bundle_id: &str, deadline: Instant, shutting_down: &AtomicBool) -> Result<(), DriverError> {
        self.spawn_background(bundle_id, &[], false, deadline, shutting_down)
    }

    fn open_documents_background(
        &self,
        bundle_id: &str,
        paths: &[String],
        deadline: Instant,
        shutting_down: &AtomicBool,
    ) -> Result<(), DriverError> {
        self.spawn_background(bundle_id, paths, true, deadline, shutting_down)
    }

    fn list_windows(&self, filter_pid: Option<u32>) -> Result<Vec<WindowInfo>, DriverError> {
        Ok(self
            .collect_windows_checked(filter_pid)?
            .into_iter()
            .map(|w| WindowInfo {
                dialog: false,
                window_id: w.window_id,
                pid: w.surface.pid,
                title: w.title,
                bounds: w.bounds,
                focused: w.focused,
                selectable: w.viewable && w.bounds.width >= 32.0 && w.bounds.height >= 32.0,
                minimized: w.minimized,
                off_space: false,
                on_screen: w.viewable,
                layer: i32::from(w.is_modal || w.transient_for.is_some()),
            })
            .collect())
    }

    fn window_bounds(&self, pid: u32, window_id: u64) -> Result<Option<Rect>, DriverError> {
        let surface = self.surface(window_id).or_else(|| {
            self.collect_windows(Some(pid));
            self.surface(window_id)
        });
        let Some(surf) = surface.filter(|s| s.pid == pid) else { return Ok(None) };
        if let Some(xid) = surf.compositor_window_id {
            let result = self.with_x(|c| {
                if c.window_pid(xid) != Some(pid) {
                    if c.geometry(xid).is_none() {
                        c.remove_redirect(xid);
                    }
                    return None;
                }
                let bounds = c.geometry(xid).map(|g| g.bounds);
                if bounds.is_none() {
                    c.remove_redirect(xid);
                }
                bounds
            });
            return match result {
                Some(bounds) => Ok(bounds),
                None => Err(DriverError::new("X11 display connection unavailable")),
            };
        }
        let Some(obj) = surf.atspi else { return Ok(None) };
        let conn = self.connect_a11y()?;
        if atspi::bus_pid(&conn, &obj.bus) != Some(pid) {
            return Ok(None);
        }
        Ok(atspi::extents(&conn, &obj))
    }

    fn verify_app_identity(&self, app: &AppInfo) -> Result<(), RefusalCode> {
        let Some(expected) = &app.bundle_path else {
            return Err(RefusalCode::AppIdentityChanged);
        };
        match atspi::read_proc_exe(app.pid) {
            Some(current) if &current == expected => Ok(()),
            _ => Err(RefusalCode::AppIdentityChanged),
        }
    }

    fn human_interacted_since(&self, _pid: u32, _window_id: u64, _since_epoch_ms: u64) -> bool {
        false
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
        _max_chars: usize,
        snapshot_slot: &str,
    ) -> Result<AxTree, DriverError> {
        let (observe_epoch, was_cold) = self.element_id_store.lock()
            .map(|store| (store.epoch_for(pid), store.cold_web_pids.contains(&pid))).unwrap_or_default();
        let deadline = Instant::now() + if whole { WHOLE_DEADLINE } else { WALK_DEADLINE };
        let windows = self.collect_windows_checked(Some(pid))?;
        let observe_candidates: Vec<ObserveWindowCandidate> = windows
            .iter()
            .map(|w| ObserveWindowCandidate {
                window_id: w.window_id,
                compositor_window_id: w.surface.compositor_window_id,
                has_atspi: w.surface.atspi.is_some(),
                has_title: !w.title.is_empty(),
                bounds: w.bounds,
                focused: w.focused,
                minimized: w.minimized,
                viewable: w.viewable,
                transient_for: w.transient_for,
                is_modal: w.is_modal,
            })
            .collect();
        let target = pick_observe_window_index(&observe_candidates, window_id, explicit_window)
            .and_then(|idx| windows.get(idx))
            .cloned()
            .ok_or_else(|| {
                DriverError::refused(
                    RefusalCode::SurfaceIdentityUnproven,
                    "no verified window surface found for target PID",
                )
            })?;
        let a11y = self.connect_a11y().ok();
        let unproven = |what: String| DriverError::refused(RefusalCode::SurfaceIdentityUnproven, what);

        if surface == ObserveSurface::Window {
            let mut target = target;
            let chromium = atspi::read_proc_exe(pid).is_some_and(|e| identity::is_chromium_or_electron_exe(&e));
            // A real `FullyObscured` from the server can land after ours (the covering window mapped or
            // restacked late on a busy machine), so every wake cycle below repeats it.
            let visible_xid = target.surface.compositor_window_id.filter(|_| !target.minimized);
            let unobscure = |web: bool| {
                if web && let Some(xid) = visible_xid {
                    self.with_x(|c| c.send_unobscured(xid));
                }
            };
            unobscure(chromium);
            let unregistered = || a11y.as_ref().is_some_and(|conn| {
                !atspi::applications(conn).iter().any(|app| atspi::bus_pid(conn, &app.bus) == Some(pid))
            });
            let still_cold = chromium && target.surface.atspi.is_none() && was_cold && unregistered();
            if a11y.is_some() && target.surface.atspi.is_none() && chromium && !still_cold {
                let settle_end = deadline.min(Instant::now() + WEB_SETTLE_TIMEOUT);
                while Instant::now() < settle_end {
                    if let Some(matched) =
                        self.collect_windows_checked(Some(pid))?.into_iter().find(|record| record.has_tree_for(&target))
                    {
                        target = matched;
                        break;
                    }
                    let rem = settle_end.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        break;
                    }
                    thread::sleep(rem.min(Duration::from_millis(100)));
                }
            }
            let (Some(conn), Some(root)) = (a11y.as_ref(), target.surface.atspi.as_ref()) else {
                // Chromium/Electron decide at startup whether to join AT-SPI2, so one that started while desktop
                // accessibility was off has no tree until it restarts. That is still an empty tree, not an error, so
                // its screenshot works; the engine fails a tree-only read with the restart notice. An X11-only client
                // gets the same honest empty tree.
                let cold = still_cold || (chromium && unregistered());
                if cold && !was_cold && let Ok(mut store) = self.element_id_store.lock()
                    && store.epoch_for(pid) == observe_epoch
                {
                    store.cold_web_pids.insert(pid);
                }
                return Ok(AxTree {
                    root_kind: RootKind::Window,
                    window_id: target.window_id,
                    title: target.title.clone(),
                    bounds: target.bounds,
                    nodes: Vec::new(),
                    focused_id: None,
                    traversal_complete: !cold,
                    incomplete_reason: cold.then(|| NEEDS_RESTART_NOTICE.to_string()),
                });
            };
            if atspi::bus_pid(conn, &root.bus) != Some(pid) {
                return Err(unproven("AT-SPI2 window is no longer owned by the target PID".to_string()));
            }
            let app_obj = target.surface.atspi_app.clone().or_else(|| atspi::parent(conn, root));
            let is_web = chromium || atspi::is_lazy_web_engine(conn, app_obj.as_ref(), root, pid);
            if !chromium {
                unobscure(is_web);
            }
            // Trigger Chromium/Electron lazy renderer accessibility (`trycua/cua#4768`) before walk.
            atspi::wake_accessible_tree(conn, app_obj.as_ref(), root);
            let (mut tree, empty_docs) = self.walk_tree_inner(
                conn,
                (root, RootKind::Window),
                &target,
                target.title.clone(),
                (whole, deadline, true),
                (snapshot_slot, observe_epoch),
            );
            if atspi::tree_needs_web_settle(&tree.nodes, is_web) {
                let initial_win_kids = tree.nodes.first().map_or(0, |n| n.children.len());
                let woke = atspi::settle_woken_web_tree(
                    &|| unobscure(true),
                    conn,
                    app_obj.as_ref(),
                    root,
                    &empty_docs,
                    initial_win_kids,
                    WEB_SETTLE_TIMEOUT,
                );
                if woke {
                    let retry_deadline = Instant::now() + if whole { WHOLE_DEADLINE } else { WALK_DEADLINE };
                    let (fresh_tree, _) = self.walk_tree_inner(
                        conn,
                        (root, RootKind::Window),
                        &target,
                        target.title.clone(),
                        (whole, retry_deadline, false),
                        (snapshot_slot, observe_epoch),
                    );
                    if fresh_tree.nodes.len() >= tree.nodes.len() {
                        tree = fresh_tree;
                    }
                }
            }
            return Ok(tree);
        }

        let conn = a11y.ok_or_else(|| unproven(format!("observe surface {surface:?} requires the AT-SPI2 bus")))?;
        let (roles, required) = atspi::surface_roles(surface);
        let root_kind = if matches!(surface, ObserveSurface::Menubar | ObserveSurface::Menu) {
            RootKind::Menu
        } else {
            RootKind::Window
        };
        let target_xid = target.surface.compositor_window_id;
        let mut others: Vec<&WindowRecord> =
            windows.iter().filter(|w| w.window_id != target.window_id && w.surface.atspi.is_some()).collect();
        others.sort_by_key(|w| {
            let parent = w.surface.compositor_window_id.and_then(|x| self.with_x(|c| c.transient_for(x)).flatten());
            target_xid.is_none() || parent != target_xid
        });
        let mut search = vec![&target];
        if !explicit_window {
            search.extend(others);
        }
        for rec in search {
            let Some(win) = rec.surface.atspi.as_ref() else { continue };
            let Some(found) = atspi::find_descendant(&conn, win, roles, required, 12, deadline) else { continue };
            if atspi::bus_pid(&conn, &found.bus) != Some(pid) {
                return Err(unproven(format!("{surface:?} surface is not owned by the target PID")));
            }
            let title = atspi::name(&conn, &found).filter(|n| !n.trim().is_empty()).unwrap_or_else(|| {
                if surface == ObserveSurface::Menubar { "Menu Bar".to_string() } else { format!("{surface:?}") }
            });
            return Ok(self.walk_tree(
                &conn,
                (&found, root_kind),
                rec,
                title,
                (whole, deadline),
                (snapshot_slot, observe_epoch),
            ));
        }
        Err(unproven(format!("no {surface:?} surface could be proven for pid {pid}")))
    }

    fn capture_window(&self, pid: u32, window_id: u64, max_side: u32) -> Result<CapturedImage, DriverError> {
        Ok(self.capture_window_with_options(pid, window_id, max_side, 1.0, None)?.0)
    }

    fn capture_window_with_options(
        &self, pid: u32, window_id: u64, max_side: u32, _: f64, region: Option<Rect>,
    ) -> Result<crate::platform::png::WindowCapture, DriverError> {
        let live_xvfb = self.is_live_xvfb();
        if self.screen_locked(live_xvfb) {
            return Err(DriverError::refused(RefusalCode::ScreenLocked, "Linux desktop session is locked or unproven"));
        }
        if matches!(self.backend, LinuxDisplayBackend::Wayland { .. }) {
            if self.hyprland() { return self.capture_hypr(pid,window_id,max_side,region); }
            return self.capture_wayland(pid, window_id, max_side, region);
        }
        let surface = self.surface(window_id).or_else(|| {
            self.collect_windows(Some(pid));
            self.surface(window_id)
        });
        let xid = self.proven_xid(surface.as_ref(), pid);
        let identity = match xid {
            Some(xid) => {
                LinuxSurfaceIdentity::Verified { pid, window_id: xid, atspi_bus_name: None, atspi_object_path: None }
            }
            None => LinuxSurfaceIdentity::Unproven { reason: "no X11 window proven for this surface".to_string() },
        };
        let overlapped = xid
            .and_then(|x| self.with_x(|c| c.geometry(x).and_then(|g| c.occluders(x, g.bounds))).flatten())
            .is_none_or(|o| !o.is_empty());
        let backend = self.effective_backend();
        match plan_linux_capture(&backend, &identity, overlapped) {
            Err(code) => Err(DriverError::refused(
                code,
                "Linux window capture refused: surface identity is unproven (never fakes a cropped desktop capture)",
            )),
            Ok(LinuxCaptureMethod::WaylandScreenCastPortal { .. }) => {
                Err(capture::unproven(wayland::CONSENT_HINT))
            }
            Ok(LinuxCaptureMethod::HeadlessFramebuffer { compositor: VirtualCompositor::WestonHeadless, .. }) => {
                Err(DriverError::refused(
                    RefusalCode::BackgroundUnavailable,
                    "Weston headless capture needs a screencopy client, which is not attached",
                ))
            }
            Ok(LinuxCaptureMethod::X11XCompositeWindow { .. }
                | LinuxCaptureMethod::HeadlessFramebuffer { compositor: VirtualCompositor::Xvfb, .. }) => {
                let xid = xid.ok_or_else(|| DriverError::refused(RefusalCode::SurfaceIdentityUnproven, "no XID"))?;
                let grabbed = self
                    .with_x(|c| capture::grab_x11_pixels(c, xid, pid, live_xvfb))
                    .unwrap_or_else(|| Err(DriverError::new("X11 display connection unavailable")))?;
                capture::encode_region(
                    &grabbed.rgb,
                    (grabbed.width, grabbed.height),
                    grabbed.bounds,
                    window_id,
                    max_side,
                    grabbed.backend,
                    region,
                )
            }
        }
    }

    fn preflight_action(&self, ctx: &ActionContext<'_>) -> Result<(), DriverError> {
        let ActionKind::WindowOp { operation } = ctx.kind else { return Ok(()) };
        if self.hyprland() || self.plasma() {
            use crate::protocol::WindowOperation;
            if matches!(operation, WindowOperation::Maximize | WindowOperation::Restore) {
                return Ok(());
            }
            return Err(DriverError::refused(RefusalCode::UnsupportedPlatform, "this Wayland backend supports maximize and restore"));
        }
        if self.x_display.is_none() {
            return Err(DriverError::refused(
                RefusalCode::UnsupportedPlatform,
                "this backend has no verified window management; use a supported compositor or X11",
            ));
        }
        if self.proven_xid(self.surface(ctx.snapshot.window_id).as_ref(), ctx.lease.app.pid).is_none() {
            return Err(DriverError::refused(
                RefusalCode::SurfaceIdentityUnproven,
                "window operation target has no proven X11 window",
            ));
        }
        if ctx.delivery_mode == DeliveryMode::Background
            && super::window_control::x11_needs_foreground(operation, self.is_owned_virtual_display())
        {
            return Err(DriverError::refused(
                RefusalCode::BackgroundUnavailable,
                "raise/restore activates the window (focus steal); acquire foreground mode or use a private virtual display",
            ));
        }
        Ok(())
    }

    fn perform_action(&self, ctx: &ActionContext<'_>) -> ActionEffect {
        let pid = ctx.lease.app.pid;
        if ctx.delivery_mode == DeliveryMode::Foreground
            && let Ok(slot) = self.focus_fence.lock()
            && let Some(fence) = slot.as_ref()
        {
            fence.disarm(pid);
        }
        let prior_active = (ctx.delivery_mode == DeliveryMode::Background)
            .then(|| self.with_x(|c| c.active_client_window()).flatten())
            .flatten()
            .filter(|&(_, active_pid)| active_pid != pid);
        // Arm before the action, for windows the app opens while it runs; after it, re-arm for ones it opens later,
        // or put back the previous arm if the action was refused.
        let previous_arm = prior_active.filter(|_| !self.is_owned_virtual_display())
            .and_then(|prior| self.arm_focus_fence(ctx, prior));
        let eff = (|| -> ActionEffect {
        self.attach_foreground_fence(ctx.fence);
        if let Err(eff) = ctx.fence.check() {
            return eff;
        }
        let pid = ctx.lease.app.pid;
        if matches!(ctx.kind, ActionKind::WindowOp { operation: crate::protocol::WindowOperation::Quit | crate::protocol::WindowOperation::Close })
            && let Some(started) = identity::started_as(pid)
            && let Ok(mut apps) = self.closed_apps.lock()
        {
            let known = [ctx.lease.app.app_id.split('#').next().unwrap_or_default().to_string(), ctx.lease.app.name.clone()];
            apps.retain(|(other, _)| *other != known);
            apps.push((known, started));
            let extra = apps.len().saturating_sub(16);
            apps.drain(..extra);
        }
        // An app-modal dialog blocks the app's other windows, but AT-SPI actions there still run.
        if !matches!(ctx.kind, ActionKind::WindowOp { .. })
            && let Some(target) = self.proven_xid(self.surface(ctx.snapshot.window_id).as_ref(), pid)
            && let Some((modal, title)) = self.with_x(|c| c.app_modal_window(pid, target)).flatten()
        {
            return ActionEffect::refused(
                RefusalCode::CoveredTarget,
                format!(
                    "window {target} is blocked by app-modal window {modal} (\"{title}\"); call \
                     read({{ windowId: {modal} }}) to inspect or dismiss it"
                ),
            );
        }
        let allow_popup = ctx.delivery_mode == DeliveryMode::Foreground || self.is_owned_virtual_display();
        match ctx.kind {
            ActionKind::SetChecked { checked, .. } => return self.stateful(ctx, Stateful::Checked, *checked),
            ActionKind::SetExpanded { expanded, .. } => return self.stateful(ctx, Stateful::Expanded, *expanded),
            ActionKind::SelectText { text, prefix, suffix, mode, .. } => {
                let (conn, r) = match self.pinned_control(ctx) {
                    Ok(pair) => pair,
                    Err(eff) => return eff,
                };
                let element_id = ctx.resolved_element.map_or(0, |e| e.element_id);
                return input::select_text(
                    &conn,
                    &r.obj,
                    element_id,
                    text,
                    prefix.as_deref(),
                    suffix.as_deref(),
                    *mode,
                    ctx.fence,
                    || allow_popup || self.x_display.is_none() || self.with_x(|conn| conn.primary_is_free()) == Some(true),
                );
            }
            ActionKind::SelectOption { value, .. } => {
                let (conn, r) = match self.pinned_control(ctx) {
                    Ok(pair) => pair,
                    Err(eff) => return eff,
                };
                let element_id = ctx.resolved_element.map_or(0, |e| e.element_id);
                return input::select_option(
                    &conn,
                    &r.obj,
                    element_id,
                    value,
                    r.supports_editable,
                    r.supports_action,
                    allow_popup,
                    ctx.fence,
                );
            }
            ActionKind::Paste { .. } if ctx.delivery_mode == DeliveryMode::Background => {
                return ActionEffect::refused(
                    RefusalCode::BackgroundUnavailable,
                    "background paste is refused so the user's clipboard is never touched",
                );
            }
            ActionKind::Paste { text, target } => {
                return self.foreground_paste(ctx, text, target.is_some());
            }
            ActionKind::WindowOp { operation: op @ (crate::protocol::WindowOperation::Maximize | crate::protocol::WindowOperation::Restore) }
                if self.plasma() => return self.kwin_maximize(ctx, matches!(op, crate::protocol::WindowOperation::Maximize)),
            ActionKind::WindowOp { .. } if self.hyprland() => return self.dispatch_hypr(ctx),
            ActionKind::WindowOp { operation } => {
                let Some(xid) = self.proven_xid(self.surface(ctx.snapshot.window_id).as_ref(), pid) else {
                    return ActionEffect::refused(RefusalCode::SurfaceIdentityUnproven, "no proven X11 window");
                };
                return self
                    .with_x(|c| window::window_op(c, xid, pid, ctx.snapshot.window_id, operation, ctx.fence))
                    .unwrap_or_else(|| {
                        ActionEffect::refused(RefusalCode::BackgroundUnavailable, "X11 display connection unavailable")
                    });
            }
            _ => {}
        }

        let atspi_ref = self.retained_ref(ctx);
        let surface = self.surface(ctx.snapshot.window_id).filter(|s| s.pid == pid);
        let xid = self.proven_xid(surface.as_ref(), pid);
        let a11y = self.connect_a11y().ok();
        let is_editable_op = matches!(ctx.kind, ActionKind::SetValue { .. } | ActionKind::TypeText { .. });
        let mut resolved_ref = match (surface.as_ref().and_then(|s| s.atspi.as_ref()), a11y.as_ref(), atspi_ref.as_ref()) {
            (Some(win), Some(conn), Some(r)) if atspi::bus_in_app(conn, win, pid, &r.obj.bus) => {
                match self.resolve_semantic_ref(conn, win, pid, r, ctx, is_editable_op) {
                    Ok(fresh) => Some(fresh),
                    Err(eff) => return eff,
                }
            }
            _ => None,
        };
        let mut point_hit_name: Option<Option<String>> = None;
        // Background coordinate click (`click(x, y)`): hit-test the live AT-SPI2 tree (and
        // retained snapshot bounds) so plain left clicks on actionable web/GTK/Qt controls work
        // semantically in background mode with zero focus steal or pointer movement.
        if resolved_ref.is_none()
            && ctx.delivery_mode == DeliveryMode::Background
            && let ActionKind::Click { target: ActionTarget::Point { .. }, button: MouseButton::Left, click_count: 1, modifiers } = ctx.kind
            && modifiers.is_empty()
            && let (Some(conn), Some(win), Some((px, py))) =
                (a11y.as_ref(), surface.as_ref().and_then(|s| s.atspi.as_ref()), ctx.resolved_point)
            && atspi::bus_pid(conn, &win.bus) == Some(pid)
        {
            let snap_hit = match self.retained_point_hit(&ctx.snapshot.snapshot_id, px, py) {
                Ok(hit) => hit,
                Err(eff) => return eff,
            };
            let web_docs = self.retained_web_docs(&ctx.snapshot.snapshot_id, &win.bus);
            match input::resolve_background_point_target(
                conn,
                win,
                pid,
                (px, py),
                snap_hit.as_ref(),
                &web_docs,
                allow_popup,
            ) {
                Ok(Some(hit)) => {
                    point_hit_name = Some(atspi::name(conn, &hit.obj));
                    resolved_ref = Some(hit);
                }
                Ok(None) if matches!(self.backend, LinuxDisplayBackend::Wayland { .. }) => {
                    return ActionEffect::refused(RefusalCode::BackgroundUnavailable, wayland::CONSENT_HINT);
                }
                Ok(None) if !allow_headless_virtual_background_input(self.is_owned_virtual_display()) => {
                    return ActionEffect::refused(
                        RefusalCode::BackgroundUnavailable,
                        format!(
                            "nothing at ({px:.0}, {py:.0}) exposes an AT-SPI2 action, and a background click there \
                             would need real pointer input on a shared display; click an element from observe() \
                             instead, or call foreground() first"
                        ),
                    );
                }
                Ok(None) => {}
                Err(eff) => return eff,
            }
        }
        let semantic = match (a11y.as_ref(), resolved_ref.as_ref()) {
            (Some(conn), Some(r)) => Some((conn, r)),
            _ => None,
        };
        if let (ActionKind::TypeText { text, target: Some(_), .. }, Some((conn, r))) = (ctx.kind, semantic)
            && r.supports_editable
        {
            let element_id = ctx.resolved_element.map_or(0, |e| e.element_id);
            if let Some(effect) = input::try_insert_text(conn, &r.obj, element_id, text, ctx.fence) {
                return effect;
            }
        }
        if let (ActionKind::SetValue { value, .. }, Some((conn, r))) = (ctx.kind, semantic)
            && !r.supports_editable
            && !(r.sheet_cell && ctx.lease.app.app_id == identity::LIBREOFFICE_APP_ID)
        {
            let element_id = ctx.resolved_element.map_or(0, |e| e.element_id);
            if let Some(effect) = input::try_set_numeric_value(conn, &r.obj, element_id, value, ctx.fence) {
                return effect;
            }
        }
        if let (ActionKind::Scroll { direction, amount, .. }, DeliveryMode::Background) = (ctx.kind, ctx.delivery_mode)
            && let Some(conn) = a11y.as_ref()
            && let Some(win) = surface.as_ref().and_then(|s| s.atspi.as_ref())
            && atspi::bus_pid(conn, &win.bus) == Some(pid)
        {
            let is_element_target = semantic.is_some();
            let target_obj = semantic.map(|(_, r)| &r.obj).unwrap_or(win);
            let element_id = ctx.resolved_element.map_or(0, |e| e.element_id);
            let hints = if is_element_target {
                Vec::new()
            } else {
                self.retained_scroll_hints(&ctx.snapshot.snapshot_id, &win.bus, ctx.resolved_point)
            };
            if let Some(effect) = input::try_scroll_atspi(
                conn,
                target_obj,
                element_id,
                is_element_target,
                ctx.resolved_point,
                &hints,
                *direction,
                *amount,
                ctx.fence,
            ) {
                return effect;
            }
        }
        let wayland_input = matches!(self.backend, LinuxDisplayBackend::Wayland { .. }) && wayland::is_input(ctx.kind);
        let wayland_window = a11y.as_ref().zip(surface.as_ref().and_then(|s| s.atspi.as_ref()))
            .filter(|(conn, win)| wayland_input && derive_surface_id(pid, &win.bus, &win.path) == ctx.snapshot.window_id
                && atspi::bus_pid(conn, &win.bus) == Some(pid));
        let identity = if xid.is_some() || semantic.is_some() || wayland_window.is_some() {
            LinuxSurfaceIdentity::Verified {
                pid,
                window_id: xid.unwrap_or(ctx.snapshot.window_id),
                atspi_bus_name: semantic.map(|(_, r)| r.obj.bus.clone()),
                atspi_object_path: semantic.map(|(_, r)| r.obj.path.clone()),
            }
        } else {
            LinuxSurfaceIdentity::Unproven {
                reason: "window has neither a proven X11 XID nor a PID-verified AT-SPI2 element".to_string(),
            }
        };
        let sends_text = match ctx.kind {
            ActionKind::TypeText { target: None, .. } => true,
            ActionKind::PressKey { target: None, chord } => input::types_character(chord),
            _ => false,
        };
        if sends_text
            && (ctx.delivery_mode == DeliveryMode::Foreground || self.is_owned_virtual_display())
            && let Err(eff) = self.refuse_focused_secret(ctx)
        {
            return eff;
        }
        let backend = self.effective_backend();
        let plan = plan_linux_action(
            &backend,
            &identity,
            ctx.delivery_mode,
            ctx.kind,
            semantic.is_some_and(|(_, r)| r.supports_action),
            semantic.is_some_and(|(_, r)| r.supports_editable),
            resolved_ref.as_ref().or(atspi_ref.as_ref()).is_some_and(|r| r.is_password),
        );
        if let Err(eff) = ctx.fence.check() {
            return eff;
        }
        let element_id = ctx.resolved_element.map_or(0, |e| e.element_id);
        match (plan, semantic) {
            (LinuxDispatchPlan::BackgroundHover { private_pointer }, semantic) =>
                self.background_hover(ctx, xid, semantic, private_pointer),
            (LinuxDispatchPlan::AtSpiMenu { .. }, Some((conn, node))) => {
                let ActionKind::InvokeMenu { path, .. } = ctx.kind else {
                    return ActionEffect::refused(RefusalCode::InvalidAction, "unexpected AT-SPI menu plan");
                };
                input::invoke_menu(conn, &node.obj, path, ctx, allow_popup).unwrap_or_else(|e| e)
            }
            (LinuxDispatchPlan::HyprlandShortcut, _) => self.dispatch_hypr(ctx),
            (LinuxDispatchPlan::Refuse { code, reason }, _) => ActionEffect::refused(code, reason),
            (LinuxDispatchPlan::BackgroundAtSpiAction { .. }, Some((_, node))) if xid.is_some() && Self::calc_action(ctx, node) =>
                self.xtest(ctx, xid, semantic),
            (LinuxDispatchPlan::BackgroundAtSpiAction { action_name, .. }, Some((conn, node))) => {
                let obj = &node.obj;
                if matches!(node.role.as_str(), "push button" | "menu item")
                    && atspi::name(conn, obj).is_some_and(|name| input::opens_gtk_dialog(conn, &ctx.lease.app.app_id, obj, &name))
                {
                    if !allow_popup || action_name.is_some() {
                        return input::gtk_dialog_refused();
                    }
                    if !atspi::states(conn, obj).is_some_and(|states| states.has(state::SHOWING))
                        || !atspi::extents(conn, obj).is_some_and(|bounds| ctx.resolved_point.is_none_or(|(x, y)| bounds.contains(x, y)))
                    {
                        return ActionEffect::refused(RefusalCode::StaleElement,
                            "GTK dialog control is hidden or moved; use its keyboard shortcut in foreground mode");
                    }
                    if xid.is_some() {
                        return self.xtest(ctx, xid, semantic);
                    }
                }
                let eff = input::invoke_action(conn, obj, action_name.as_deref(), element_id, allow_popup, ctx.fence);
                match point_hit_name {
                    Some(before) => input::confirm_by_name_change(conn, obj, before, element_id, eff),
                    None => eff,
                }
            }
            (LinuxDispatchPlan::BackgroundAtSpiSetValue { bus_name, object_path }, Some((conn, _))) => match ctx.kind {
                ActionKind::SetValue { value, .. } => {
                    input::set_text(conn, &Obj::new(bus_name, object_path), element_id, value, ctx.fence)
                }
                _ => ActionEffect::refused(RefusalCode::InvalidAction, "SetTextContents is reserved for set_value"),
            },
            (
                LinuxDispatchPlan::AtSpiMenu { .. } | LinuxDispatchPlan::BackgroundAtSpiAction { .. } | LinuxDispatchPlan::BackgroundAtSpiSetValue { .. },
                None,
            ) => ActionEffect::refused(RefusalCode::SurfaceIdentityUnproven, "AT-SPI2 element identity was lost"),
            (LinuxDispatchPlan::HeadlessVirtualInput { compositor: VirtualCompositor::Xvfb, .. }, semantic) => {
                if ctx.delivery_mode == DeliveryMode::Background
                    && !allow_headless_virtual_background_input(self.is_owned_virtual_display())
                {
                    ActionEffect::refused(
                        RefusalCode::BackgroundUnavailable,
                        "XTest pointer/keyboard input in background mode is only permitted on a private Xvfb \
                         display (COMPUTAH_XVFB_PRIVATE=1); external/shared Xvfb displays require foreground() \
                         or an AT-SPI2 semantic target",
                    )
                } else {
                    self.xtest(ctx, xid, semantic)
                }
            }
            (LinuxDispatchPlan::BackgroundDrag, _) => {
                let Some(xid) = xid else {
                    return ActionEffect::refused(RefusalCode::SurfaceIdentityUnproven, "a background drag needs a proven X11 window");
                };
                let [from, to] = match self.drag_ends(ctx) {
                    Ok(ends) => ends,
                    Err(eff) => return eff,
                };
                self.with_x(|c| {
                    let target = XTarget { conn: c, xid, pid, fence: ctx.fence, escape_gate: None, field: None };
                    let (from, to) = match (from, to) {
                        (Some(from), Some(to)) => {
                            let over = c.occluders(xid, ctx.snapshot.window_bounds).unwrap_or_default();
                            let (from, to) = spare_pointer::clear_way(from, to, &over);
                            (Some(from), Some(to))
                        }
                        (from, to) => (from.map(|e| e.at), to.map(|e| e.at)),
                    };
                    input::background_drag(&target, from, to)
                }).unwrap_or_else(|| ActionEffect::refused(RefusalCode::BackgroundUnavailable, "X11 display connection unavailable"))
            }
            (LinuxDispatchPlan::X11VerifiedPointer { .. }, semantic) => self.xtest(ctx, xid, semantic),
            (LinuxDispatchPlan::WaylandRemoteDesktop, _) if wayland_input =>
                self.wayland_input(ctx, wayland_window, resolved_ref.as_ref()),
            (LinuxDispatchPlan::WaylandLibeiPortal { .. } | LinuxDispatchPlan::WaylandRemoteDesktop, _) =>
                ActionEffect::refused(RefusalCode::BackgroundUnavailable, wayland::CONSENT_HINT),
            (LinuxDispatchPlan::HeadlessVirtualInput { compositor: VirtualCompositor::WestonHeadless, .. }, _) => ActionEffect::refused(
                RefusalCode::BackgroundUnavailable,
                "no libei/RemoteDesktop virtual-input stream is attached to this Wayland session",
            ),
        }
        })();
        if ctx.delivery_mode == DeliveryMode::Background && prior_active.is_some() {
            let check_delayed = matches!(ctx.kind, ActionKind::InvokeMenu { .. } | ActionKind::Click { .. } | ActionKind::SelectOption { .. });
            self.restore_x11_focus_if_stolen(ctx, prior_active, check_delayed);
        }
        if let Some(previous) = previous_arm
            && let Ok(slot) = self.focus_fence.lock()
            && let Some(fence) = slot.as_ref()
        {
            if eff.refusal_code().is_some() {
                fence.restore(pid, previous);
            } else {
                fence.renew(pid, &ctx.lease.session_id, ctx.action_id);
            }
        }
        eff
    }

    fn take_focus_notices(&self, session_id: &str) -> Vec<(String, String)> {
        self.focus_notices.lock().map(|mut n| n.take(session_id)).unwrap_or_default()
    }

    fn foreground_wait(&self) -> Duration {
        self.foreground_lease_cfg.wait_duration()
    }

    fn enter_foreground(&self, foreground_id: &str, _reason: &str) -> Result<(), DriverError> {
        let backend = self.effective_backend();
        let supported = matches!(
            &backend,
            LinuxDisplayBackend::HeadlessVirtual { .. }
                | LinuxDisplayBackend::X11 { .. }
                | LinuxDisplayBackend::Wayland { has_remote_desktop_portal: true, has_screencast_portal: true, .. }
        );
        if !supported {
            return Err(DriverError::refused(
                RefusalCode::SurfaceIdentityUnproven,
                if matches!(backend, LinuxDisplayBackend::Wayland { .. }) { wayland::CONSENT_HINT }
                else { "Linux foreground control requires Xvfb, verified X11, or Wayland RemoteDesktop" },
            ));
        }
        let cross_agent = CrossAgentForegroundLease::acquire_with_config(&self.foreground_lease_cfg, foreground_id)?;
        let on_escape = self.escape_callback.lock().ok().and_then(|g| g.clone());
        let mut guard = LinuxForegroundGuard::engage(
            foreground_id,
            self.x_display.as_deref(),
            self.started_as_xvfb,
            Arc::clone(&self.escape_gate),
            Arc::clone(&self.escaped),
            on_escape,
            cross_agent,
        )?;
        if matches!(backend, LinuxDisplayBackend::Wayland { .. }) {
            if self.screen_locked(false) {
                return Err(DriverError::refused(RefusalCode::ScreenLocked, "Wayland lock state unknown or locked"));
            }
            let session = wayland::PortalSession::open(self.connect_a11y().ok().as_ref(), false).map_err(|err| {
                DriverError::refused(RefusalCode::PermissionDenied, format!("Wayland portal failed ({err}). {}", wayland::CONSENT_HINT))
            })?;
            if self.screen_locked(false) {
                return Err(DriverError::refused(RefusalCode::ScreenLocked, "Wayland locked during consent"));
            }
            guard.portal = Some(Arc::new(session));
        }
        let replaced = {
            let mut slot = self.foreground.lock().ok()
                .filter(|slot| !slot.retired.iter().any(|id| id == foreground_id))
                .ok_or_else(|| DriverError::refused(
                    RefusalCode::LeaseRevoked,
                    format!("foreground reservation {foreground_id} was already retired before lock install"),
                ))?;
            slot.active.replace((foreground_id.to_string(), guard))
        };
        drop(replaced);
        Ok(())
    }

    fn activate_foreground_app(&self, foreground_id: &str, pid: u32, window_id: Option<u64>) -> Result<(), &'static str> {
        let is_live = || {
            self.foreground
                .lock()
                .ok()
                .is_some_and(|slot| slot.active.as_ref().is_some_and(|(id, _)| id == foreground_id))
        };
        if !is_live() {
            return Ok(());
        }
        if let Ok(slot) = self.focus_fence.lock()
            && let Some(fence) = slot.as_ref()
        {
            fence.disarm(pid);
        }
        if matches!(self.backend, LinuxDisplayBackend::Wayland { .. }) {
            return (self.portal_session(Some(foreground_id)).is_some()
                && self.collect_windows(Some(pid)).iter().any(|w| w.focused && w.viewable && !w.minimized
                    && window_id.is_none_or(|id| w.window_id == id)))
                .then_some(()).ok_or("focus the target Wayland window and grant portal consent before foreground input");
        }
        if self.x_display.is_none() {
            return Ok(());
        }
        let selected = match window_id {
            Some(wid) => self.surface(wid).or_else(|| {
                self.collect_windows(Some(pid));
                self.surface(wid)
            }),
            None => self.collect_windows(Some(pid)).into_iter()
                .filter(|win| win.surface.compositor_window_id.is_some())
                .max_by_key(|win| (win.viewable && !win.minimized, win.focused))
                .map(|win| win.surface),
        };
        let target = self.proven_xid(selected.as_ref(), pid);
        // Counts only once the app holds the focus, in any of its top-levels (the WM may give it to a modal).
        self.with_x(|c| {
            let xid = if let Some((xid, geometry)) = target.and_then(|id| c.geometry(id).map(|geo| (id, geo))) {
                if !is_live() || c.window_pid(xid) != Some(pid) {
                    return Err(FOREGROUND_KEPT);
                }
                c.remember_foreground_focus(foreground_id, (xid, pid));
                if c.minimized(xid) || !geometry.viewable {
                    let _ = c.map(xid);
                }
                let top = c.top_level(xid).unwrap_or(xid);
                let _ = c.request_active(xid);
                let _ = c.raise(top);
                if !c.has_wm() {
                    let _ = c.set_focus(xid);
                }
                xid
            } else {
                let (active, owner) = c.active_client_window().ok_or(FOREGROUND_KEPT)?;
                if owner != pid || !c.focus_within(active) {
                    return Err(FOREGROUND_KEPT);
                }
                active
            };
            let now = || match (c.sync(), c.focus_top_level()) {
                _ if !is_live() || c.is_dead() => ForegroundNow::Other,
                (_, None) => ForegroundNow::Nobody,
                _ if c.focus_within(xid) || c.focus_window_pid() == Some(pid) => ForegroundNow::Target,
                _ => ForegroundNow::Other,
            };
            let deadline = Instant::now() + Duration::from_millis(500);
            loop {
                match foreground_held(14, Duration::from_millis(4), now) {
                    Some(held) => return held.then_some(()).ok_or(FOREGROUND_KEPT),
                    None if Instant::now() >= deadline => return Err(FOREGROUND_KEPT),
                    None => thread::sleep(Duration::from_millis(20)),
                }
            }
        })
        .unwrap_or(Err(FOREGROUND_KEPT))
    }

    fn leave_foreground(&self, foreground_id: &str) {
        let owned = self.foreground.lock().ok().and_then(|mut slot| slot.retire(foreground_id));
        if let Some(_guard) = owned
            && let Ok(mut conn) = self.x11.lock()
            && let Some(c) = conn.as_mut()
        {
            c.restore_foreground_focus(foreground_id);
        }
    }

    fn set_escape_callback(&self, callback: EscapeCallback) {
        if let Ok(mut guard) = self.escape_callback.lock() {
            *guard = Some(callback);
        }
    }

    fn on_app_unleased(&self, pid: u32) {
        if let Ok(mut store) = self.element_id_store.lock() {
            store.unlease(pid);
            if let Ok(mut snaps) = self.retained.lock() {
                snaps.retain(|_, snap| snap.pid != pid);
            }
        } else if let Ok(mut snaps) = self.retained.lock() {
            snaps.retain(|_, snap| snap.pid != pid);
        }
    }

    fn take_escape_triggered(&self) -> Option<String> {
        self.escaped.lock().ok().and_then(|mut latch| latch.take())
    }

    fn inherit_snapshot_handles(&self, from_slot: &str, to_slot: &str) {
        if let Ok(mut guard) = self.retained.lock() {
            let copied = guard.get(from_slot).map(|src| {
                let items: Vec<(u32, AtSpiRef)> = src.elements.iter().map(|(&id, el)| (id, el.clone())).collect();
                (src.pid, src.window_id, items)
            });
            if let Some((pid, window_id, items)) = copied
                && !items.is_empty()
            {
                let dst = guard.entry(to_slot.to_string()).or_insert_with(|| RetainedSnapshot {
                    pid,
                    window_id,
                    elements: HashMap::new(),
                });
                for (id, el) in items {
                    dst.elements.entry(id).or_insert(el);
                }
            }
        }
    }

    fn release_snapshot(&self, snapshot_slot: &str) {
        if let Ok(mut guard) = self.retained.lock() {
            guard.remove(snapshot_slot);
        }
    }
}

/// Fallback same-PID X11 window matcher when WM decorations shift geometry and titles differ by a
/// browser/app suffix (e.g. AT-SPI2 `"Copperfield Mail"` vs X11 `"Copperfield Mail - Chromium"`).
/// Fails closed (`None`) on short titles (< 4 chars) or ambiguous multiple matches.
fn match_x11_window_by_title_prefix(candidates: &[(u64, String, Rect)], title: &str) -> Option<u64> {
    let clean = title.trim().to_ascii_lowercase();
    if clean.len() < 4 {
        return None;
    }
    let mut hits = candidates.iter().filter(|(_, ct, _)| {
        let c = ct.trim().to_ascii_lowercase();
        c.len() >= 4 && (c.starts_with(&clean) || clean.starts_with(&c))
    });
    let first = hits.next()?;
    hits.next().is_none().then_some(first.0)
}

/// Select the primary `WM_CLASS` per PID across multiple X11 windows, preferring specific
/// component/application classes over suite wrappers (`libreoffice-startcenter`, `Soffice`) and
/// generic runtimes, then viewable non-minimized, focused, non-modal, larger windows.
fn pick_primary_wm_class_by_pid(windows: &[WindowRecord]) -> HashMap<u32, String> {
    primary_labels(windows, |window| {
        let class = window.wm_class.as_deref()?.trim();
        Some((class, identity::wm_class_specificity_rank(class)))
    })
}

fn primary_labels(windows: &[WindowRecord], label: fn(&WindowRecord) -> Option<(&str, u8)>) -> HashMap<u32, String> {
    type Rank = (u8, bool, bool, bool, u64);
    let mut best: HashMap<u32, (Rank, &str)> = HashMap::new();
    for w in windows {
        let Some((value, rank)) = label(w).filter(|(value, _)| !value.trim().is_empty()) else { continue };
        let area = (w.bounds.width.max(0.0) * w.bounds.height.max(0.0)).round() as u64;
        let key = (rank, w.viewable && !w.minimized, w.focused, !w.is_modal && w.transient_for.is_none(), area);
        if best.get(&w.surface.pid).is_none_or(|(prior, _)| key > *prior) {
            best.insert(w.surface.pid, (key, value));
        }
    }
    best.into_iter().map(|(pid, (_, value))| (pid, value.to_owned())).collect()
}

#[cfg(test)]
mod tests {
    use super::{LinuxWindowSurface, WindowRecord, pick_primary_wm_class_by_pid};
    use crate::protocol::Rect;

    fn win(pid: u32, wm_class: &str, viewable: bool, focused: bool, width: f64, height: f64) -> WindowRecord {
        WindowRecord {
            window_id: 1,
            title: String::new(),
            wm_class: Some(wm_class.to_string()),
            bounds: Rect { x: 0.0, y: 0.0, width, height },
            focused,
            minimized: false,
            viewable,
            transient_for: None,
            is_modal: false,
            surface: LinuxWindowSurface { pid, atspi_app: None, atspi: None, compositor_window_id: Some(1) },
        }
    }

    #[test]
    fn cold_dialog_never_borrows_a_sibling_tree() {
        let mut dialog = win(701, "editor", true, true, 400.0, 300.0);
        let mut main = win(701, "editor", true, false, 1200.0, 800.0);
        dialog.window_id = 2;
        dialog.surface.compositor_window_id = Some(2);
        main.surface.atspi = Some(super::Obj::new(":1.42", "/main"));
        assert!(!main.has_tree_for(&dialog));
        assert!(!dialog.has_tree_for(&dialog));
        let mut ready = dialog.clone();
        ready.surface.atspi = Some(super::Obj::new(":1.42", "/dialog"));
        assert!(ready.has_tree_for(&dialog));
    }

    #[test]
    fn visible_document_window_names_the_app_over_hidden_startcenter_and_helper_windows() {
        let windows = vec![
            win(701, "libreoffice-startcenter", false, false, 800.0, 600.0),
            win(701, "libreoffice-calc", true, true, 1200.0, 800.0),
            win(702, "libreoffice-startcenter", true, false, 900.0, 700.0),
            win(702, "libreoffice-calc", true, false, 600.0, 400.0),
            win(703, "Soffice", true, false, 100.0, 100.0),
            win(703, "libreoffice-writer", true, false, 1000.0, 700.0),
            // A viewable window beats an unmapped helper of the same specificity.
            win(801, "helper-window", false, false, 100.0, 100.0),
            win(801, "Chromium-browser", true, true, 1280.0, 800.0),
        ];
        let picked = pick_primary_wm_class_by_pid(&windows);
        for (pid, class) in [
            (701, "libreoffice-calc"),
            (702, "libreoffice-calc"),
            (703, "libreoffice-writer"),
            (801, "Chromium-browser"),
        ] {
            assert_eq!(picked.get(&pid).map(String::as_str), Some(class));
        }
    }

    #[test]
    fn title_prefix_fallback_matches_browser_suffixed_titles_and_rejects_ties() {
        let r = Rect { x: 0.0, y: 0.0, width: 800.0, height: 600.0 };
        let single = vec![(0x10, "Copperfield Mail - Chromium".to_string(), r)];
        assert_eq!(super::match_x11_window_by_title_prefix(&single, "Copperfield Mail"), Some(0x10));
        assert_eq!(super::match_x11_window_by_title_prefix(&single, "Ab"), None);
        let tie = vec![
            (0x10, "Mail - Inbox".to_string(), r),
            (0x20, "Mail - Sent".to_string(), r),
        ];
        assert_eq!(super::match_x11_window_by_title_prefix(&tie, "Mail"), None);
    }

    #[test]
    fn foreground_returns_to_exact_window_unless_user_switched() -> Result<(), String> {
        use super::{LinuxDriver, StartupEnv, SurfaceDriver, XConn, x11::test_xvfb::EphemeralXvfb};

        let Some(xvfb) = EphemeralXvfb::start(true) else { return Ok(()) };
        let mut env = StartupEnv::default();
        env.linux.display = Some(xvfb.display.clone());
        env.linux.xdg_session_type = Some("x11".into());
        let driver = LinuxDriver::new(&env);
        let c = XConn::open(&xvfb.display, true)?;
        let [prior, target, other] = [10, 100, 190].map(|x| c.create_colored_window(x, 10, 80, 80, 0));
        for (id, expected) in [("return", prior), ("switch", other)] {
            assert!(c.set_focus(prior));
            driver.enter_foreground(id, "test").map_err(|e| format!("{e:?}"))?;
            for _ in 0..2 {
                driver.activate_foreground_app(id, std::process::id(), Some(target))?;
                assert!(c.focus_within(target));
            }
            if expected == other {
                assert!(c.set_focus(other));
            }
            driver.leave_foreground(id);
            assert_eq!(c.focus_top_level(), Some(expected));
        }
        Ok(())
    }

    fn with_dummy_bg_ctx(pid: u32, f: impl FnOnce(&crate::driver::ActionContext<'_>)) {
        use crate::driver::{ActionContext, RevocationFence};
        use crate::lease::{LeaseRecord, SnapshotRecord};
        use crate::protocol::{ActionKind, ActionTarget, AppInfo, DeliveryMode, ElementTarget, MouseButton, ObserveSurface, RootKind};
        use crate::tree::RenderedTree;
        use std::collections::HashMap;
        let app = AppInfo { app_id: "t".into(), name: "T".into(), pid, bundle_path: None, code_identity: None, active: false, hidden: false };
        let lease = LeaseRecord { lease_id: "l1".into(), generation: 1, session_id: "s1".into(), app, window_id: Some(1), permission_fingerprint: String::new(), stop_generation: 0, delivery_mode: DeliveryMode::Background, created_at_ms: 0, last_keepalive_ms: 0 };
        let rendered = RenderedTree { markdown: String::new(), lines: Vec::new(), line_by_id: HashMap::new(), root_children: Vec::new(), focused_id: None, total_nodes: 0, shown_nodes: 0, truncated: false, traversal_complete: true };
        let snapshot = SnapshotRecord { snapshot_id: "s".into(), lease_id: "l1".into(), generation: 1, surface: ObserveSurface::Window, root_kind: RootKind::Window, window_id: 1, window_bounds: Rect { x: 0.0, y: 0.0, width: 100.0, height: 100.0 }, scale_x: 1.0, scale_y: 1.0, image_width: None, image_height: None, resized_after_capture: false, observed_at_ms: 0, elements: HashMap::new(), rendered };
        let (fence, kind) = (RevocationFence::new(), ActionKind::Click { target: ActionTarget::Element(ElementTarget { element_id: 1, element_token: String::new() }), button: MouseButton::Left, click_count: 1, modifiers: Vec::new() });
        let ctx = ActionContext { lease: &lease, snapshot: &snapshot, delivery_mode: DeliveryMode::Background, kind: &kind, resolved_element: None, resolved_point: None, secondary_element: None, secondary_point: None, fence: &fence, action_id: "a1" };
        f(&ctx);
    }

    /// The window manager answers 250 ms late. The next action must not start before the focus is back.
    #[test]
    fn a_stolen_focus_is_back_before_the_action_ends_also_with_a_slow_window_manager() -> Result<(), Box<dyn std::error::Error>> {
        use crate::platform::linux::x11::{XConn, test_xvfb::EphemeralXvfb};
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};
        use std::time::Duration;

        let Some(xvfb) = EphemeralXvfb::start(true) else { return Ok(()) };
        let mut env = crate::platform::StartupEnv::default();
        env.linux.display = Some(xvfb.display.clone());
        env.linux.xdg_session_type = Some("x11".to_string());
        let driver = super::LinuxDriver::new(&env);
        let mut user = Command::new("xev").env("DISPLAY", &xvfb.display).stdout(Stdio::piped()).spawn()?;
        // "Outer window is 0x200001, inner window is 0x200002". The pipe stays open, or xev would end.
        let mut lines = BufReader::new(user.stdout.take().ok_or("no output")?).lines();
        let line = lines.find_map(|l| l.ok().filter(|l| l.starts_with("Outer")));
        let window = line.as_deref().and_then(|l| l.split(['x', ',']).nth(1)).ok_or("xev named no window")?;
        let (window, user_pid) = (u64::from_str_radix(window, 16)?, user.id());
        let conn = XConn::open(&xvfb.display, true)?;
        for _ in 0..100 {
            if conn.viewable_by(window, user_pid) { break; }
            std::thread::sleep(Duration::from_millis(20));
        }
        let app = conn.create_colored_window(10, 10, 80, 80, 0x0011_2233);
        conn.set_focus(app);
        conn.set_active_window_prop(app);
        let display = xvfb.display.clone();
        let window_manager = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(250));
            if let Ok(conn) = XConn::open(&display, true) { conn.set_active_window_prop(window); }
        });
        with_dummy_bg_ctx(std::process::id(), |ctx| driver.restore_x11_focus_if_stolen(ctx, Some((window, user_pid)), false));
        let after = (conn.active_client_window(), conn.focus_window_pid());
        window_manager.join().map_err(|_| "window manager")?;
        user.kill()?;
        user.wait()?;
        assert_eq!(after, (Some((window, user_pid)), Some(user_pid)));
        Ok(())
    }

    #[test]
    fn restore_x11_focus_if_stolen_does_not_sleep_25ms_when_focus_fence_is_active() -> Result<(), String> {
        use crate::platform::StartupEnv;
        use crate::platform::linux::x11::{XConn, test_xvfb::EphemeralXvfb};
        use std::time::{Duration, Instant};

        let Some(xvfb) = EphemeralXvfb::start(true) else { return Ok(()) };
        let mut env = StartupEnv::default();
        env.linux.display = Some(xvfb.display.clone());
        env.linux.wayland_display = None;
        env.linux.xdg_session_type = Some("x11".to_string());
        let driver = super::LinuxDriver::new(&env);
        let setup_conn = XConn::open(&xvfb.display, true)?;
        let prior_w = setup_conn.create_colored_window(10, 10, 80, 80, 0x0011_2233);
        let prior_pid = std::process::id();
        setup_conn.set_active_window_prop(prior_w);
        let mut elapsed = Duration::ZERO;
        with_dummy_bg_ctx(prior_pid.wrapping_add(9999), |ctx| {
            let _prev = driver.arm_focus_fence(ctx, (prior_w, prior_pid));
            let started = Instant::now();
            for _ in 0..5 {
                driver.restore_x11_focus_if_stolen(ctx, Some((prior_w, prior_pid)), true);
            }
            elapsed = started.elapsed();
        });
        setup_conn.destroy_test_window(prior_w);
        assert!(elapsed < Duration::from_millis(100), "restore_x11_focus_if_stolen took {elapsed:?} over 5 calls (expected no 25ms sleep while FocusFence is active)");
        Ok(())
    }
}
