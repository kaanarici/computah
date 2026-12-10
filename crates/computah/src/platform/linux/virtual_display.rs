//! Session-owned private Linux virtual displays (`Xvfb :N` + `openbox` if installed + isolated
//! D-Bus session) with guaranteed RAII teardown and explicit ownership tracking so `computah`
//! strictly separates private agent displays from external/shared Xvfb displays.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use super::identity::{TRUSTED_BIN_DIRS, local_display_number};
use super::x11::XConn;
use crate::driver::DriverError;
use crate::protocol::{DisplayInfo, Rect};

const MIN_WIDTH: u32 = 640;
const MAX_WIDTH: u32 = 3840;
const MIN_HEIGHT: u32 = 480;
const MAX_HEIGHT: u32 = 2160;
const MIN_DISPLAY_NUM: u32 = 100;
const MAX_DISPLAY_NUM: u32 = 299;
const VIRTUAL_DISPLAY_ID_OFFSET: u32 = 1000;
const XVFB_READY_TIMEOUT: Duration = Duration::from_secs(5);
const DBUS_READY_TIMEOUT: Duration = Duration::from_millis(1500);
const WM_READY_TIMEOUT: Duration = Duration::from_millis(600);
const CHILD_TERM_WAIT: Duration = Duration::from_millis(350);

/// Process-wide set of X11 display numbers currently owned by live `VirtualDisplayRegistry` instances.
fn process_owned_display_nums() -> &'static Mutex<HashSet<u32>> {
    static OWNED: OnceLock<Mutex<HashSet<u32>>> = OnceLock::new();
    OWNED.get_or_init(|| Mutex::new(HashSet::new()))
}

/// True when `display` (e.g. `":100"`, `":100.0"`, `"unix:100"`) matches a live virtual display
/// spawned and currently owned by `computah` in this process.
#[must_use]
pub fn is_process_owned_display(display: &str) -> bool {
    let Some(num) = local_display_number(display) else {
        return false;
    };
    process_owned_display_nums().lock().ok().is_some_and(|g| g.contains(&num))
}

/// Clamp requested virtual display dimensions to safe Xvfb framebuffer bounds.
#[must_use]
pub fn clamp_virtual_display_size(width: u32, height: u32) -> (u32, u32) {
    (width.clamp(MIN_WIDTH, MAX_WIDTH), height.clamp(MIN_HEIGHT, MAX_HEIGHT))
}

fn find_trusted_binary(name: &str) -> Option<PathBuf> {
    TRUSTED_BIN_DIRS
        .iter()
        .map(|dir| Path::new(dir).join(name))
        .find(|p| p.is_file())
}

fn display_socket_path(num: u32) -> PathBuf {
    PathBuf::from(format!("/tmp/.X11-unix/X{num}"))
}

fn display_lock_path(num: u32) -> PathBuf {
    PathBuf::from(format!("/tmp/.X{num}-lock"))
}

fn pick_free_display_num(occupied: &HashSet<u32>) -> Option<u32> {
    let global = process_owned_display_nums().lock().ok();
    for num in MIN_DISPLAY_NUM..=MAX_DISPLAY_NUM {
        if occupied.contains(&num) || global.as_ref().is_some_and(|g| g.contains(&num)) {
            continue;
        }
        if display_socket_path(num).exists() || display_lock_path(num).exists() {
            continue;
        }
        return Some(num);
    }
    None
}

#[allow(unsafe_code, reason = "POSIX SIGTERM has no safe std::process::Child wrapper")]
fn send_sigterm(pid: u32) {
    if let Ok(raw_pid) = libc::pid_t::try_from(pid)
        && raw_pid > 0
    {
        // SAFETY: `raw_pid` is a live child process owned by this struct and not yet reaped.
        let _ = unsafe { libc::kill(raw_pid, libc::SIGTERM) };
    }
}

/// Gracefully terminate `child` (`SIGTERM` -> bounded poll -> `SIGKILL` -> `wait`) so it never
/// leaves a zombie process behind.
fn stop_and_reap(child: &mut Child) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    send_sigterm(child.id());
    let deadline = Instant::now() + CHILD_TERM_WAIT;
    while Instant::now() < deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    drop(child.kill());
    drop(child.wait());
}

/// Spawn an isolated session D-Bus daemon (preferring `dbus-daemon --session --print-address=1`,
/// falling back to `dbus-run-session -- /bin/cat`) so apps in the private virtual display get an
/// isolated session & AT-SPI2 bus.
fn spawn_isolated_dbus(display: &str) -> (Option<Child>, Option<ChildStdin>, Option<String>) {
    if let Some(dbus_daemon) = find_trusted_binary("dbus-daemon") {
        let mut cmd = Command::new(&dbus_daemon);
        cmd.args(["--session", "--print-address=1", "--nofork"])
            .env("DISPLAY", display)
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env_remove("AT_SPI_BUS_ADDRESS")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Ok(mut child) = cmd.spawn() {
            let addr = child.stdout.take().and_then(|stdout| {
                let (tx, rx) = mpsc::sync_channel(1);
                drop(thread::Builder::new().name("computah-vdisp-dbus".to_string()).spawn(move || {
                    let mut reader = BufReader::new(stdout);
                    let mut line = String::new();
                    let res = reader.read_line(&mut line).ok().map(|_| line.trim().to_string());
                    drop(tx.send(res));
                }));
                rx.recv_timeout(DBUS_READY_TIMEOUT).ok().flatten().filter(|s| !s.is_empty())
            });
            if addr.is_some() {
                return (Some(child), None, addr);
            }
            stop_and_reap(&mut child);
        }
    }

    if let Some(dbus_run) = find_trusted_binary("dbus-run-session")
        && let Some(cat_bin) = find_trusted_binary("cat")
    {
        let mut cmd = Command::new(&dbus_run);
        cmd.arg("--")
            .arg(&cat_bin)
            .env("DISPLAY", display)
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env_remove("AT_SPI_BUS_ADDRESS")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Ok(mut child) = cmd.spawn() {
            let stdin = child.stdin.take();
            return (Some(child), stdin, None);
        }
    }

    (None, None, None)
}

fn spawn_openbox(display: &str, dbus_address: Option<&str>) -> Option<Child> {
    let openbox = find_trusted_binary("openbox")?;
    let mut cmd = Command::new(&openbox);
    cmd.env("DISPLAY", display)
        .env_remove("WAYLAND_DISPLAY")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(addr) = dbus_address {
        cmd.env("DBUS_SESSION_BUS_ADDRESS", addr);
    }
    let child = cmd.spawn().ok()?;
    let deadline = Instant::now() + WM_READY_TIMEOUT;
    while Instant::now() < deadline {
        if XConn::open(display, true).is_ok_and(|c| c.has_wm()) {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    Some(child)
}

struct OwnedVirtualDisplay {
    display_id: u32,
    display_num: u32,
    display: String,
    dbus_address: Option<String>,
    bounds: Rect,
    scale: f64,
    wm: Option<Child>,
    dbus_keepalive: Option<ChildStdin>,
    dbus_session: Option<Child>,
    xvfb: Option<Child>,
}

impl OwnedVirtualDisplay {
    fn info(&self) -> DisplayInfo {
        DisplayInfo {
            display_id: self.display_id,
            bounds: self.bounds,
            visible_bounds: self.bounds,
            scale: self.scale,
            is_main: false,
        }
    }

    fn teardown(&mut self) {
        self.dbus_keepalive = None;
        if let Some(mut wm) = self.wm.take() {
            stop_and_reap(&mut wm);
        }
        if let Some(mut dbus) = self.dbus_session.take() {
            stop_and_reap(&mut dbus);
        }
        if let Some(mut xvfb) = self.xvfb.take() {
            stop_and_reap(&mut xvfb);
        }
        if let Ok(mut global) = process_owned_display_nums().lock() {
            global.remove(&self.display_num);
        }
        drop(std::fs::remove_file(display_lock_path(self.display_num)));
        drop(std::fs::remove_file(display_socket_path(self.display_num)));
    }
}

impl Drop for OwnedVirtualDisplay {
    fn drop(&mut self) {
        self.teardown();
    }
}

/// Thread-safe registry of session-owned Linux private virtual displays (`Xvfb` + `openbox` +
/// isolated D-Bus session).
#[derive(Default)]
pub(super) struct VirtualDisplayRegistry {
    displays: Mutex<HashMap<u32, OwnedVirtualDisplay>>,
}

impl VirtualDisplayRegistry {
    pub(super) fn create(
        &self,
        width: u32,
        height: u32,
        hi_dpi: bool,
        _name: Option<&str>,
    ) -> Result<DisplayInfo, DriverError> {
        let (w, h) = clamp_virtual_display_size(width, height);
        let xvfb_bin = find_trusted_binary("Xvfb").ok_or_else(|| {
            DriverError::new("Xvfb binary not found in trusted directories; install xvfb for Linux virtual displays")
        })?;

        let display_num = {
            let guard = self.displays.lock().map_err(|_| DriverError::new("virtual display registry lock poisoned"))?;
            let occupied: HashSet<u32> = guard.values().map(|d| d.display_num).collect();
            let chosen = pick_free_display_num(&occupied)
                .ok_or_else(|| DriverError::new("no free X11 display number available in :100..=:299"))?;
            if let Ok(mut global) = process_owned_display_nums().lock() {
                global.insert(chosen);
            }
            chosen
        };

        let release_reservation = |num: u32| {
            if let Ok(mut global) = process_owned_display_nums().lock() {
                global.remove(&num);
            }
        };

        let display = format!(":{display_num}");
        let screen_spec = format!("{w}x{h}x24");
        let mut xvfb = match Command::new(&xvfb_bin)
            .args([
                &display,
                "-screen",
                "0",
                &screen_spec,
                "-nolisten",
                "tcp",
                "+extension",
                "Composite",
                "+extension",
                "XTEST",
                "+extension",
                "RANDR",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(err) => {
                release_reservation(display_num);
                return Err(DriverError::new(format!("failed to spawn Xvfb on {display}: {err}")));
            }
        };

        let sock = display_socket_path(display_num);
        let deadline = Instant::now() + XVFB_READY_TIMEOUT;
        let mut ready = false;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = xvfb.try_wait() {
                release_reservation(display_num);
                return Err(DriverError::new(format!("Xvfb on {display} exited immediately with status {status}")));
            }
            if sock.exists() && XConn::open(&display, true).is_ok_and(|c| c.peer_is_xvfb()) {
                ready = true;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        if !ready {
            stop_and_reap(&mut xvfb);
            drop(std::fs::remove_file(display_lock_path(display_num)));
            drop(std::fs::remove_file(&sock));
            release_reservation(display_num);
            return Err(DriverError::new(format!("Xvfb on {display} did not become ready within 5s")));
        }

        let (dbus_session, dbus_keepalive, dbus_address) = spawn_isolated_dbus(&display);
        let wm = spawn_openbox(&display, dbus_address.as_deref());
        let display_id = VIRTUAL_DISPLAY_ID_OFFSET + display_num;
        let owned = OwnedVirtualDisplay {
            display_id,
            display_num,
            display,
            dbus_address,
            bounds: Rect { x: 0.0, y: 0.0, width: f64::from(w), height: f64::from(h) },
            scale: if hi_dpi { 2.0 } else { 1.0 },
            wm,
            dbus_keepalive,
            dbus_session,
            xvfb: Some(xvfb),
        };
        let info = owned.info();
        if let Ok(mut guard) = self.displays.lock() {
            guard.insert(display_id, owned);
        }
        Ok(info)
    }

    pub(super) fn remove(&self, display_id: u32) -> bool {
        let removed = self.displays.lock().ok().and_then(|mut g| g.remove(&display_id));
        if let Some(mut disp) = removed {
            disp.teardown();
            true
        } else {
            false
        }
    }

    pub(super) fn remove_all(&self) {
        let all: Vec<OwnedVirtualDisplay> =
            self.displays.lock().ok().map(|mut g| g.drain().map(|(_, v)| v).collect()).unwrap_or_default();
        for mut disp in all {
            disp.teardown();
        }
    }

    pub(super) fn owns_display(&self, display: &str) -> bool {
        let Some(num) = local_display_number(display) else {
            return false;
        };
        self.displays.lock().ok().is_some_and(|g| g.values().any(|d| d.display_num == num))
    }

    pub(super) fn list_infos(&self) -> Vec<DisplayInfo> {
        let Ok(guard) = self.displays.lock() else {
            return Vec::new();
        };
        let mut out: Vec<DisplayInfo> = guard.values().map(OwnedVirtualDisplay::info).collect();
        out.sort_by_key(|d| d.display_id);
        out
    }

    pub(super) fn display_env(&self, display_id: u32) -> Option<(String, Option<String>)> {
        let guard = self.displays.lock().ok()?;
        let d = guard.get(&display_id)?;
        Some((d.display.clone(), d.dbus_address.clone()))
    }
}

impl Drop for VirtualDisplayRegistry {
    fn drop(&mut self) {
        self.remove_all();
    }
}
