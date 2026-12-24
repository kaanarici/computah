//! Safe X11 connection over the runtime-loaded Xlib ABI (`xlib.rs`): RAII-owned `Display*`, pixmaps,
//! and `XImage`s; EWMH client enumeration; XComposite redirection; XTest posts; keymap edits.
//!
//! The libraries are `dlopen`ed on first use, so the crate builds with zero X11 headers and degrades to
//! explicit refusals when a library or server extension is missing. One `XConn` is only ever used under
//! the driver's mutex, and protocol errors are recorded by a process-wide trap instead of `exit()`.

#![allow(unsafe_code, reason = "isolated Xlib FFI boundary; every unsafe block documents its invariant")]

#[cfg(test)]
use std::cell::Cell;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, c_char, c_int, c_long, c_short, c_uchar, c_uint, c_ulong, c_void};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr::{self, NonNull};
use std::sync::{Arc, Condvar, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::capture::{PixelFormat, decode_zpixmap_rgb};
use super::xlib::*;
use crate::protocol::Rect;

const MAX_REDIRECTED_WINDOWS: usize = 256;
const PID_CACHE_TTL: Duration = Duration::from_millis(500);
const MAX_PID_CACHE_ENTRIES: usize = 256;

/// Create a non-blocking, close-on-exec `(read_end, write_end)` wake pipe for bounded thread shutdown.
pub(crate) fn new_wake_pipe() -> Option<(OwnedFd, OwnedFd)> {
    let mut fds = [-1 as c_int; 2];
    // SAFETY: `fds` is a valid 2-element stack array; `pipe2` initializes both descriptors on success.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
        return None;
    }
    // SAFETY: both fds were just created by `pipe2` and are owned uniquely by these `OwnedFd`s.
    unsafe { Some((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))) }
}

/// Write a single wake byte to a non-blocking wake pipe (best-effort, never blocks).
pub(crate) fn signal_wake_pipe(write_fd: &OwnedFd) {
    let byte: u8 = 1;
    // SAFETY: `write_fd` is a valid non-blocking pipe write end and `byte` is 1 readable byte.
    let _ = unsafe { libc::write(write_fd.as_raw_fd(), (&raw const byte).cast(), 1) };
}

pub(crate) struct DoneSignal(pub Arc<(Mutex<bool>, Condvar)>);

impl Drop for DoneSignal {
    fn drop(&mut self) {
        if let Ok(mut g) = self.0.0.lock() {
            *g = true;
            self.0.1.notify_all();
        }
    }
}

pub(crate) fn stop_wake_thread(
    stop: &AtomicBool,
    wake_write: &mut Option<OwnedFd>,
    done: &(Mutex<bool>, Condvar),
    thread: &mut Option<JoinHandle<()>>,
    timeout: Duration,
) {
    stop.store(true, Ordering::Release);
    if let Some(fd) = wake_write.take() {
        signal_wake_pipe(&fd);
    }
    if let Some(handle) = thread.take()
        && handle.thread().id() != thread::current().id()
    {
        let finished = done
            .0
            .lock()
            .ok()
            .and_then(|g| done.1.wait_timeout_while(g, timeout, |d| !*d).ok().map(|(g, _)| *g))
            .unwrap_or(false);
        if finished {
            drop(handle.join());
        }
    }
}

/// What the focus fence needs from one X event.
pub(crate) enum FenceEvent {
    /// A top-level window was created (not override-redirect).
    Created(Window),
    /// A property of the window changed, or it was reparented.
    Touched(Window),
    Mapped(Window),
    Gone(Window),
    ActiveChanged,
    /// A click, modified shortcut or root keyboard grab, not ordinary typing.
    UserInput,
    Other,
}

/// Outcome of waiting on the X11 socket and an optional shutdown wake pipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaitOutcome {
    Readable,
    Woken,
    Timeout,
    Dead,
}

/// X11 selection lifecycle event decoded for clipboard backup/serve/restore.
#[derive(Debug, Clone, Copy)]
pub(crate) enum SelectionEvent {
    Notify { requestor: Window, selection: Atom, target: Atom, property: Atom },
    Request { owner: Window, requestor: Window, selection: Atom, target: Atom, property: Atom, time: c_ulong },
    Clear { window: Window, selection: Atom },
}

/// Pure inside-geometry snapshot of one window in root coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Geometry {
    pub bounds: Rect,
    pub viewable: bool,
    pub border: i32,
    pub override_redirect: bool,
    pub input_only: bool,
}

/// Managed top-level client window with EWMH metadata.
#[derive(Debug, Clone)]
pub(crate) struct ClientWindow {
    pub xid: u64,
    pub pid: Option<u32>,
    pub title: String,
    pub wm_class: Option<String>,
    pub geometry: Geometry,
    pub frame_extents: Option<(i32, i32, i32, i32)>,
    pub minimized: bool,
    pub focused: bool,
    pub transient_for: Option<u64>,
    pub modal: bool,
}

/// A window we composite-redirected ourselves: backing-pixmap size and whether repaint has been proven.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Redirect {
    pub size: (i32, i32),
    pub dirty: bool,
    pub proven: bool,
}

#[derive(Default, Clone, Copy)]
struct Atoms {
    client_list: Atom,
    wm_pid: Atom,
    wm_name: Atom,
    utf8: Atom,
    wm_state: Atom,
    net_state: Atom,
    net_hidden: Atom,
    net_modal: Atom,
    skip_taskbar: Atom,
    window_type: Atom,
    dialog: Atom,
    active: Atom,
    stacking: Atom,
    wm_check: Atom,
    frame_extents: Atom,
    cm_selection: Atom,
}

/// Keep XIDs on the connection that observed them. A replacement display can reuse both IDs.
struct ForegroundFocus {
    id: String,
    prior: (Window, u32),
    target: (Window, u32),
}

/// Owned Xlib `Display*` (closed on drop when still live) plus probed extension support and per-display I/O error latch.
pub(crate) struct XConn {
    libs: &'static XLibs,
    dpy: NonNull<XDisplay>,
    io_failed: Arc<AtomicBool>,
    io_exit_user_data: *mut c_void,
    root: Window,
    screen: c_int,
    atoms: Atoms,
    peer_is_xvfb: bool,
    composite: bool,
    xtest: bool,
    xres: bool,
    xi_opcode: Option<c_int>,
    damage_event_base: Option<c_int>,
    allow_wm_pid_fallback: bool,
    redirected: HashMap<Window, Redirect>,
    /// Clients this connection hid; WMs drop withdrawn windows from `_NET_CLIENT_LIST`.
    hidden: HashMap<Window, Rect>,
    foreground_focus: Option<ForegroundFocus>,
    pid_cache: RefCell<HashMap<Window, (u32, Instant)>>,
    #[cfg(test)]
    pid_queries: Cell<u64>,
}

// SAFETY: the Display is only used through borrows taken under the driver's `Mutex<XConn>` (or owned by
// one dedicated thread), so it is never touched by two threads at once, `XInitThreads` runs before the
// first `XOpenDisplay`, and `io_exit_user_data` points to an `Arc<AtomicBool>` reclaimed in `Drop`.
unsafe impl Send for XConn {}

impl Drop for XConn {
    fn drop(&mut self) {
        if !self.is_dead() {
            // SAFETY: `dpy` came from `XOpenDisplay`, is still live (socket healthy and `io_failed` false),
            // and is closed exactly once here while `io_exit_user_data` keeps its `Arc<AtomicBool>` alive.
            // When the connection is already dead, we intentionally skip `XCloseDisplay` because libX11
            // performs blocking I/O on teardown that can hang or NULL-deref on libX11 < 1.8.14 / exit pre-1.7.
            unsafe { (self.libs.x.close_display)(self.dpy.as_ptr()) };
        }
        unregister_display_errors(self.dpy.as_ptr());
        if !self.io_exit_user_data.is_null() {
            // SAFETY: `io_exit_user_data` was created by `Arc::into_raw` in `XConn::open` and `dpy`
            // will never be touched again (either closed above or abandoned after latching dead).
            unsafe { drop(Arc::from_raw(self.io_exit_user_data.cast::<AtomicBool>())) };
            self.io_exit_user_data = ptr::null_mut();
        }
    }
}

/// `XFree`s an Xlib-allocated buffer exactly once.
struct XFreeGuard<'a>(&'a XApi, *mut c_void);

impl Drop for XFreeGuard<'_> {
    fn drop(&mut self) {
        if !self.1.is_null() {
            // SAFETY: the pointer was allocated by Xlib for this caller and is freed exactly once.
            unsafe { (self.0.free)(self.1) };
        }
    }
}

/// Owns a composite window pixmap (`XCompositeNameWindowPixmap`) and frees it on drop.
pub(crate) struct PixmapGuard<'a> {
    conn: &'a XConn,
    pub pixmap: u64,
}

impl Drop for PixmapGuard<'_> {
    fn drop(&mut self) {
        if !self.conn.is_dead() {
            // SAFETY: `pixmap` was named by this live connection and is freed exactly once.
            unsafe { (self.conn.libs.x.free_pixmap)(self.conn.d(), self.pixmap) };
        }
    }
}

/// Owns a temporary `XCompositeRedirectWindow(..., Automatic)` for an ephemeral overlay window
/// (tooltip/popover/dialog on uncomposited WMs) and unredirects it safely on drop.
pub(crate) struct TempOverlayRedirectGuard<'a> {
    conn: &'a XConn,
    window: Window,
    should_unredirect: bool,
}

impl Drop for TempOverlayRedirectGuard<'_> {
    fn drop(&mut self) {
        if self.should_unredirect
            && !self.conn.is_dead()
            && let Some(comp) = self.conn.libs.composite.as_ref().filter(|_| self.conn.composite)
        {
            let _ = self.conn.trapped(|| {
                // SAFETY: `window` was temporarily redirected by this guard on this live Display;
                // BadWindow/BadAccess if the popup already unmapped is trapped cleanly.
                unsafe { (comp.unredirect_window)(self.conn.d(), self.window, COMPOSITE_REDIRECT_AUTOMATIC) };
            });
        }
    }
}

/// Owns an `XImage` and destroys it through its own `destroy_image` hook on drop.
struct ImageGuard(NonNull<XImage>);

impl Drop for ImageGuard {
    fn drop(&mut self) {
        // SAFETY: the image came from `XGetImage`; its `destroy_image` hook frees struct + data exactly once.
        unsafe {
            if let Some(destroy) = self.0.as_ref().funcs.destroy_image {
                destroy(self.0.as_ptr());
            }
        }
    }
}

pub(crate) struct ServerFreeze<'a>(&'a XConn);

impl Drop for ServerFreeze<'_> {
    fn drop(&mut self) {
        if !self.0.is_dead() {
            // SAFETY: live Display; pairs with the grab in `freeze`.
            unsafe { (self.0.x().ungrab_server)(self.0.d()) };
            self.0.flush();
        }
    }
}

impl XConn {
    /// Open `display`, install the per-display I/O exit handler, intern EWMH atoms, and probe extensions.
    pub(crate) fn open(display: &str, allow_wm_pid_fallback: bool) -> Result<Self, String> {
        let libs = libs()?;
        let name = CString::new(display).map_err(|_| "DISPLAY contains an interior NUL".to_string())?;
        // SAFETY: `name` is a valid C string; `XOpenDisplay` returns null on failure.
        let raw = unsafe { (libs.x.open_display)(name.as_ptr()) };
        let dpy = NonNull::new(raw).ok_or_else(|| format!("XOpenDisplay({display}) failed"))?;
        register_display_errors(raw);
        let io_failed = Arc::new(AtomicBool::new(false));
        let io_exit_user_data = if let Some(set_exit) = libs.set_io_error_exit_handler {
            let ptr = Arc::into_raw(Arc::clone(&io_failed)).cast_mut().cast::<c_void>();
            // SAFETY: `raw` is a newly opened Display, `record_x_io_exit` never unwinds or calls Xlib,
            // and `ptr` stays alive until after `XCloseDisplay` in `XConn::drop`.
            unsafe { set_exit(raw, Some(record_x_io_exit), ptr) };
            ptr
        } else {
            ptr::null_mut()
        };
        let mut conn = Self {
            libs,
            dpy,
            io_failed,
            io_exit_user_data,
            root: 0,
            screen: 0,
            atoms: Atoms::default(),
            peer_is_xvfb: false,
            composite: false,
            xtest: false,
            xres: false,
            xi_opcode: None,
            damage_event_base: None,
            allow_wm_pid_fallback: false,
            redirected: HashMap::new(),
            hidden: HashMap::new(),
            foreground_focus: None,
            pid_cache: RefCell::new(HashMap::new()),
            #[cfg(test)]
            pid_queries: Cell::new(0),
        };
        // Verify the actual connected peer on this live X11 socket via kernel `SO_PEERCRED`.
        conn.peer_is_xvfb = super::identity::is_xvfb_fd(conn.fd());
        conn.allow_wm_pid_fallback = allow_wm_pid_fallback && conn.peer_is_xvfb;
        // SAFETY: `raw` is a live Display owned by `conn`.
        conn.root = unsafe { (libs.x.default_root_window)(raw) };
        // SAFETY: as above.
        conn.screen = unsafe { (libs.x.default_screen)(raw) };
        conn.atoms = Atoms {
            client_list: conn.intern("_NET_CLIENT_LIST"),
            wm_pid: conn.intern("_NET_WM_PID"),
            wm_name: conn.intern("_NET_WM_NAME"),
            utf8: conn.intern("UTF8_STRING"),
            wm_state: conn.intern("WM_STATE"),
            net_state: conn.intern("_NET_WM_STATE"),
            net_hidden: conn.intern("_NET_WM_STATE_HIDDEN"),
            net_modal: conn.intern("_NET_WM_STATE_MODAL"),
            skip_taskbar: conn.intern("_NET_WM_STATE_SKIP_TASKBAR"),
            window_type: conn.intern("_NET_WM_WINDOW_TYPE"),
            dialog: conn.intern("_NET_WM_WINDOW_TYPE_DIALOG"),
            active: conn.intern("_NET_ACTIVE_WINDOW"),
            wm_check: conn.intern("_NET_SUPPORTING_WM_CHECK"),
            frame_extents: conn.intern("_NET_FRAME_EXTENTS"),
            cm_selection: conn.intern(&format!("_NET_WM_CM_S{}", conn.screen)),
            stacking: conn.intern("_NET_CLIENT_LIST_STACKING"),
        };
        if conn.is_dead() {
            return Err(format!("X11 display {display} disconnected during startup"));
        }
        conn.xtest = !conn.is_dead() && libs.xtest.as_ref().is_some_and(|t| {
            let (mut a, mut b, mut c, mut d) = (0, 0, 0, 0);
            // SAFETY: out-params are live locals; the Display is live.
            unsafe { (t.query_extension)(raw, &mut a, &mut b, &mut c, &mut d) != 0 }
        });
        conn.composite = !conn.is_dead() && libs.composite.as_ref().is_some_and(|comp| {
            let (mut ev, mut err, mut major, mut minor) = (0, 0, 0, 4);
            // SAFETY: out-params are live locals; NameWindowPixmap needs Composite >= 0.2.
            (unsafe { (comp.query_extension)(raw, &mut ev, &mut err) } != 0)
                && !conn.is_dead()
                && unsafe { (comp.query_version)(raw, &mut major, &mut minor) } != 0
                && (major, minor) >= (0, 2)
        });
        conn.xres = !conn.is_dead() && libs.xres.as_ref().is_some_and(|res| {
            let (mut ev, mut err, mut major, mut minor) = (0, 0, 0, 0);
            // SAFETY: out-params are live locals; XResQueryClientIds requires XRes >= 1.2.
            (unsafe { (res.query_extension)(raw, &mut ev, &mut err) } != 0)
                && !conn.is_dead()
                && unsafe { (res.query_version)(raw, &mut major, &mut minor) } != 0
                && (major, minor) >= (1, 2)
        });
        conn.xi_opcode = (!conn.is_dead()).then_some(libs.xi2.as_ref()).flatten().and_then(|xi| {
            let (mut opcode, mut ev, mut err, mut major, mut minor) = (0, 0, 0, 2, 0);
            // SAFETY: literal C string and live out-params; the Display is live.
            let present = unsafe { (libs.x.query_extension)(raw, c"XInputExtension".as_ptr(), &mut opcode, &mut ev, &mut err) != 0 };
            // SAFETY: out-params are live locals; XIQueryVersion returns 0 (`Success`) for XI2.
            let ok = present && !conn.is_dead() && unsafe { (xi.query_version)(raw, &mut major, &mut minor) == 0 };
            (ok && !conn.is_dead() && major >= 2).then_some(opcode)
        });
        conn.damage_event_base = (!conn.is_dead()).then_some(libs.damage.as_ref()).flatten().and_then(|dmg| {
            let (mut ev, mut err) = (0, 0);
            // SAFETY: out-params are live locals; the Display is live.
            (unsafe { (dmg.query_extension)(raw, &mut ev, &mut err) != 0 }).then_some(ev)
        });
        if conn.is_dead() {
            return Err(format!("X11 display {display} disconnected during extension probe"));
        }
        Ok(conn)
    }

    fn d(&self) -> *mut XDisplay {
        self.dpy.as_ptr()
    }

    fn x(&self) -> &'static XApi {
        &self.libs.x
    }

    /// True if `XSetIOErrorExitHandler` or the socket health probe already latched a fatal I/O error.
    pub(crate) fn io_failed(&self) -> bool {
        self.io_failed.load(Ordering::Acquire)
    }

    /// True only when kernel `SO_PEERCRED` on this live connection proved the server is `Xvfb`.
    pub(crate) fn peer_is_xvfb(&self) -> bool {
        self.peer_is_xvfb
    }

    /// Underlying X11 connection file descriptor.
    pub(crate) fn fd(&self) -> c_int {
        // SAFETY: `dpy` is owned by `self` and live until `Drop`.
        unsafe { (self.x().connection_number)(self.d()) }
    }

    fn probe_socket_eof(&self, fd: c_int) -> bool {
        let mut byte: u8 = 0;
        // SAFETY: non-destructive peek of 1 byte on the live socket fd to detect clean server EOF or reset.
        let n = unsafe { libc::recv(fd, (&raw mut byte).cast(), 1, libc::MSG_PEEK | libc::MSG_DONTWAIT) };
        if n == 0 {
            self.io_failed.store(true, Ordering::Release);
            return true;
        }
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if !matches!(err.raw_os_error(), Some(libc::EAGAIN | libc::EINTR)) {
                self.io_failed.store(true, Ordering::Release);
                return true;
            }
        }
        false
    }

    /// True when this X11 connection has failed or its socket is closed/errored (`POLLHUP`/`POLLERR`/EOF).
    pub(crate) fn is_dead(&self) -> bool {
        if self.io_failed.load(Ordering::Acquire) {
            return true;
        }
        let fd = self.fd();
        if fd < 0 {
            self.io_failed.store(true, Ordering::Release);
            return true;
        }
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN | libc::POLLRDHUP, revents: 0 };
        // SAFETY: `pfd` is a valid stack `pollfd` with non-blocking timeout 0.
        let rc = unsafe { libc::poll(&raw mut pfd, 1, 0) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EINTR) {
                self.io_failed.store(true, Ordering::Release);
                return true;
            }
        } else if rc > 0 {
            if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL | libc::POLLRDHUP) != 0 {
                self.io_failed.store(true, Ordering::Release);
                return true;
            }
            if pfd.revents & libc::POLLIN != 0 && self.probe_socket_eof(fd) {
                return true;
            }
        }
        false
    }

    /// Wait up to `timeout_ms` for the X11 socket to become readable, returning `false` on timeout or disconnect.
    pub(crate) fn wait_readable(&self, timeout_ms: c_int) -> bool {
        matches!(self.wait_readable_or_wake(-1, timeout_ms), WaitOutcome::Readable)
    }

    /// Wait up to `timeout_ms` for the X11 socket to become readable or `wake_fd` (when `>= 0`) to fire.
    pub(crate) fn wait_readable_or_wake(&self, wake_fd: c_int, timeout_ms: c_int) -> WaitOutcome {
        if self.is_dead() {
            return WaitOutcome::Dead;
        }
        let fd = self.fd();
        let mut pfds = [
            libc::pollfd { fd, events: libc::POLLIN | libc::POLLRDHUP, revents: 0 },
            libc::pollfd { fd: wake_fd, events: libc::POLLIN, revents: 0 },
        ];
        let nfds: libc::nfds_t = if wake_fd >= 0 { 2 } else { 1 };
        // SAFETY: `pfds` holds `nfds` initialized `pollfd` entries.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), nfds, timeout_ms) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                return WaitOutcome::Timeout;
            }
            self.io_failed.store(true, Ordering::Release);
            return WaitOutcome::Dead;
        }
        if rc == 0 {
            return WaitOutcome::Timeout;
        }
        if wake_fd >= 0 && pfds[1].revents != 0 {
            return WaitOutcome::Woken;
        }
        if pfds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL | libc::POLLRDHUP) != 0 {
            self.io_failed.store(true, Ordering::Release);
            return WaitOutcome::Dead;
        }
        if pfds[0].revents & libc::POLLIN != 0 {
            if self.probe_socket_eof(fd) {
                return WaitOutcome::Dead;
            }
            return WaitOutcome::Readable;
        }
        WaitOutcome::Timeout
    }

    pub(crate) fn root(&self) -> u64 {
        self.root
    }

    pub(crate) fn has_composite(&self) -> bool {
        self.composite
    }

    pub(crate) fn has_xtest(&self) -> bool {
        self.xtest
    }

    pub(crate) fn intern_atom(&self, name: &str) -> Atom {
        self.intern(name)
    }

    fn intern(&self, name: &str) -> Atom {
        if self.is_dead() {
            return 0;
        }
        let Ok(c) = CString::new(name) else { return 0 };
        // SAFETY: valid C string and live Display.
        unsafe { (self.x().intern_atom)(self.d(), c.as_ptr(), 0) }
    }

    pub(crate) fn atom_name(&self, atom: Atom) -> Option<String> {
        if atom == 0 || self.is_dead() {
            return None;
        }
        // SAFETY: live Display; `XGetAtomName` returns null or an XFree-owned NUL-terminated string.
        let raw = unsafe { (self.x().get_atom_name)(self.d(), atom) };
        let _free = XFreeGuard(self.x(), raw.cast());
        if raw.is_null() {
            return None;
        }
        // SAFETY: `raw` is non-null and NUL-terminated until `_free` drops.
        Some(unsafe { CStr::from_ptr(raw) }.to_string_lossy().into_owned())
    }

    pub(crate) fn sync(&self) {
        if self.is_dead() {
            return;
        }
        // SAFETY: live Display.
        unsafe { (self.x().sync)(self.d(), 0) };
    }

    pub(crate) fn flush(&self) {
        if self.is_dead() {
            return;
        }
        // SAFETY: live Display.
        unsafe { (self.x().flush)(self.d()) };
    }

    /// Run `post`, round-trip, and report whether the server raised no protocol or I/O error meanwhile.
    fn trapped(&self, post: impl FnOnce()) -> bool {
        if self.is_dead() {
            return false;
        }
        let before = display_error_seq(self.d());
        post();
        self.sync();
        !self.io_failed() && display_error_seq(self.d()) == before
    }

    /// Read a window property completely in chunks up to `max_bytes`, checking `bytes_after` on every
    /// chunk and failing closed (`Err(())`) if the property exceeds `max_bytes` so callers never silently
    /// truncate large properties (such as >256 KiB clipboard backups).
    pub(crate) fn read_property_bounded(
        &self,
        w: Window,
        prop: Atom,
        req_type: Atom,
        max_bytes: usize,
    ) -> Result<Option<(Atom, c_int, Vec<u8>)>, ()> {
        let mut out = Vec::new();
        let mut long_offset: c_long = 0;
        let mut expected: Option<(Atom, c_int)> = None;
        loop {
            if self.is_dead() {
                return Ok(None);
            }
            let (mut actual_type, mut format, mut nitems, mut after) = (0, 0, 0, 0);
            let mut data: *mut c_uchar = ptr::null_mut();
            // SAFETY: every out-param points to a live local; the Display is live.
            let status = unsafe {
                (self.x().get_window_property)(
                    self.d(),
                    w,
                    prop,
                    long_offset,
                    MAX_PROPERTY_LONGS,
                    0,
                    req_type,
                    &mut actual_type,
                    &mut format,
                    &mut nitems,
                    &mut after,
                    &mut data,
                )
            };
            let _free = XFreeGuard(self.x(), data.cast());
            if self.io_failed() || status != 0 || data.is_null() || actual_type == 0 {
                return Ok(None);
            }
            if let Some((exp_ty, exp_fmt)) = expected {
                if actual_type != exp_ty || format != exp_fmt {
                    return Err(());
                }
            } else {
                expected = Some((actual_type, format));
            }
            let (item_buf, item_wire) = match format {
                8 => (1usize, 1usize),
                16 => (size_of::<c_short>(), 2usize),
                32 => (size_of::<c_long>(), 4usize),
                _ => return Ok(None),
            };
            let Ok(count) = usize::try_from(nitems) else { return Err(()) };
            let Some(buf_len) = count.checked_mul(item_buf) else { return Err(()) };
            let Some(wire_len) = count.checked_mul(item_wire) else { return Err(()) };
            let Some(new_total) = out.len().checked_add(buf_len) else { return Err(()) };
            if new_total > max_bytes {
                return Err(());
            }
            let Ok(after_bytes) = usize::try_from(after) else { return Err(()) };
            // On 64-bit platforms format-32 items occupy 8 bytes in memory per 4 wire bytes;
            // fail closed if even the remaining wire bytes would exceed `max_bytes`.
            if after_bytes > max_bytes.saturating_sub(new_total) {
                return Err(());
            }
            if buf_len > 0 {
                // SAFETY: Xlib returned `nitems` items of `item_buf` bytes each (format-32 items are C longs).
                out.extend_from_slice(unsafe { std::slice::from_raw_parts(data, buf_len) });
            }
            if after == 0 {
                return Ok(Some((actual_type, format, out)));
            }
            if count == 0 || wire_len % 4 != 0 {
                return Err(());
            }
            let Ok(delta_longs) = c_long::try_from(wire_len / 4) else { return Err(()) };
            let Some(next_offset) = long_offset.checked_add(delta_longs) else { return Err(()) };
            long_offset = next_offset;
        }
    }

    pub(crate) fn read_property(&self, w: Window, prop: Atom, req_type: Atom) -> Option<(Atom, c_int, Vec<u8>)> {
        self.read_property_bounded(w, prop, req_type, 256 * 1024).ok().flatten()
    }

    fn property(&self, w: Window, prop: Atom, req_type: Atom) -> Option<(c_int, Vec<u8>)> {
        let (_, format, bytes) = self.read_property(w, prop, req_type)?;
        Some((format, bytes))
    }

    fn longs(&self, w: Window, prop: Atom, req_type: Atom) -> Vec<u64> {
        match self.property(w, prop, req_type) {
            Some((32, bytes)) => {
                bytes.as_chunks::<{ size_of::<c_ulong>() }>().0.iter().map(|a| c_ulong::from_ne_bytes(*a)).collect()
            }
            _ => Vec::new(),
        }
    }

    fn text(&self, w: Window, prop: Atom, req_type: Atom) -> Option<String> {
        match self.property(w, prop, req_type) {
            Some((8, bytes)) => Some(String::from_utf8_lossy(&bytes).trim_end_matches('\0').to_string()),
            _ => None,
        }
    }

    fn evict_pid(&self, w: Window) {
        self.pid_cache.borrow_mut().remove(&w);
    }

    fn attributes(&self, w: Window) -> Option<XWindowAttributes> {
        if self.is_dead() {
            return None;
        }
        // SAFETY: all-zero bytes are a valid `XWindowAttributes` (integers and nullable raw pointers).
        let mut attrs: XWindowAttributes = unsafe { std::mem::zeroed() };
        // SAFETY: `attrs` is a live out-param; BadWindow is trapped and reported as status 0.
        let ok = unsafe { (self.x().get_window_attributes)(self.d(), w, &mut attrs) } != 0;
        if !ok {
            self.evict_pid(w);
        }
        (!self.io_failed() && ok).then_some(attrs)
    }

    /// Inside geometry of `w` in root coordinates plus map/override/input-only state.
    pub(crate) fn geometry(&self, w: u64) -> Option<Geometry> {
        let a = self.attributes(w)?;
        if self.is_dead() {
            return None;
        }
        let (mut rx, mut ry, mut child) = (0, 0, 0);
        // SAFETY: out-params are live locals; the Display is live.
        let ok =
            unsafe { (self.x().translate_coordinates)(self.d(), w, self.root, 0, 0, &mut rx, &mut ry, &mut child) };
        (!self.io_failed() && ok != 0).then(|| Geometry {
            bounds: Rect { x: f64::from(rx), y: f64::from(ry), width: f64::from(a.width), height: f64::from(a.height) },
            viewable: a.map_state == IS_VIEWABLE,
            border: a.border_width,
            override_redirect: a.override_redirect != 0,
            input_only: a.class != INPUT_OUTPUT,
        })
    }

    /// `(red, green, blue)` masks of a TrueColor/DirectColor window visual.
    fn visual_masks(&self, w: Window) -> Option<(u64, u64, u64)> {
        let a = self.attributes(w)?;
        // SAFETY: Xlib's `visual` pointer stays valid for the Display's lifetime (or is null).
        let v = unsafe { a.visual.as_ref() }?;
        matches!(v.class, TRUE_COLOR | DIRECT_COLOR).then_some((v.red_mask, v.green_mask, v.blue_mask))
    }

    fn tree(&self, w: Window) -> Option<(Window, Vec<Window>)> {
        if self.is_dead() {
            return None;
        }
        let (mut root, mut parent, mut count) = (0, 0, 0);
        let mut children: *mut Window = ptr::null_mut();
        // SAFETY: out-params are live locals; the Display is live.
        let ok = unsafe { (self.x().query_tree)(self.d(), w, &mut root, &mut parent, &mut children, &mut count) };
        let _free = XFreeGuard(self.x(), children.cast());
        if self.io_failed() || ok == 0 {
            return None;
        }
        let kids = if children.is_null() {
            Vec::new()
        } else {
            // SAFETY: Xlib returned `count` window IDs at `children` (bottom-to-top stacking order).
            unsafe { std::slice::from_raw_parts(children, usize::try_from(count).ok()?) }.to_vec()
        };
        Some((parent, kids))
    }

    /// Root child containing `w` (the WM frame, or the window itself without a reparenting WM).
    pub(crate) fn top_level(&self, w: u64) -> Option<u64> {
        let mut cur = w;
        for _ in 0..64 {
            let (parent, _) = self.tree(cur)?;
            if parent == self.root || parent == 0 {
                return Some(cur);
            }
            cur = parent;
        }
        None
    }

    /// Server-verified owning client PID via `XResQueryClientIds` (`XRES_CLIENT_ID_PID_MASK`).
    /// Never trusts client-spoofable `_NET_WM_PID` on real desktops; falls back to `_NET_WM_PID`
    /// only on verified headless Xvfb servers when `libXRes` is absent or cannot resolve a PID.
    pub(crate) fn window_pid(&self, w: u64) -> Option<u32> {
        if self.is_dead() {
            return None;
        }
        let now = Instant::now();
        if let Some(&(pid, at)) = self.pid_cache.borrow().get(&w)
            && now.duration_since(at) < PID_CACHE_TTL
        {
            return Some(pid);
        }
        #[cfg(test)]
        self.pid_queries.set(self.pid_queries.get() + 1);
        let pid = if self.xres
            && let Some(pid) = self.libs.xres.as_ref().and_then(|res| query_xres_pid(self.d(), self.x(), res, w))
        {
            Some(pid)
        } else if self.allow_wm_pid_fallback {
            self.longs(w, self.atoms.wm_pid, XA_CARDINAL).first().and_then(|p| u32::try_from(*p).ok()).filter(|p| *p > 0)
        } else {
            None
        };
        if let Some(pid) = pid {
            let mut cache = self.pid_cache.borrow_mut();
            if cache.len() >= MAX_PID_CACHE_ENTRIES && !cache.contains_key(&w) {
                cache.retain(|_, (_, at)| now.duration_since(*at) < PID_CACHE_TTL);
                if cache.len() >= MAX_PID_CACHE_ENTRIES {
                    cache.clear();
                }
            }
            cache.insert(w, (pid, now));
        } else {
            self.evict_pid(w);
        }
        pid
    }

    pub(crate) fn title(&self, w: u64) -> String {
        self.text(w, self.atoms.wm_name, self.atoms.utf8)
            .or_else(|| self.text(w, XA_WM_NAME, ANY_PROPERTY_TYPE))
            .unwrap_or_default()
    }

    /// ICCCM `WM_CLASS` application class (`res_class`, preferring specific `res_name` when `res_class`
    /// is a generic runtime or multi-component suite wrapper such as `Soffice`).
    pub(crate) fn wm_class(&self, w: u64) -> Option<String> {
        let (8, bytes) = self.property(w, XA_WM_CLASS, XA_STRING)? else { return None };
        let mut parts = bytes
            .split(|&b| b == 0)
            .map(|slice| String::from_utf8_lossy(slice).trim().to_string())
            .filter(|s| !s.is_empty());
        let instance = parts.next();
        let class = parts.next();
        choose_wm_class_name(instance, class)
    }

    pub(crate) fn transient_for(&self, w: u64) -> Option<u64> {
        self.longs(w, XA_WM_TRANSIENT_FOR, XA_WINDOW).first().copied().filter(|t| *t != 0)
    }

    pub(crate) fn is_modal(&self, w: u64) -> bool {
        self.longs(w, self.atoms.net_state, XA_ATOM).contains(&self.atoms.net_modal)
    }

    fn blocks_app(&self, window: u64, pid: u32) -> bool {
        let states = self.longs(window, self.atoms.net_state, XA_ATOM);
        states.contains(&self.atoms.net_modal)
            || (states.contains(&self.atoms.skip_taskbar)
                && self.longs(window, self.atoms.window_type, XA_ATOM).first() == Some(&self.atoms.dialog)
                && self.transient_for(window).is_none()
                && super::atspi::read_proc_exe(pid).is_some_and(|exe| {
                    std::path::Path::new(&exe).parent().is_some_and(|dir| {
                        let resources = dir.join("resources");
                        ["app.asar", "app", "default_app.asar"].iter().any(|name| resources.join(name).exists())
                    })
                }))
    }

    pub(crate) fn app_modal_window(&self, pid: u32, exclude: u64) -> Option<(u64, String)> {
        let candidates: Vec<u64> = self
            .client_ids()
            .into_iter()
            .filter(|&w| w != exclude && self.window_pid(w) == Some(pid))
            .filter(|&w| self.blocks_app(w, pid) && !self.minimized(w))
            .filter(|&w| self.geometry(w).is_some_and(|g| g.viewable))
            .collect();
        if candidates.is_empty() {
            return None;
        }
        if candidates.len() == 1 {
            let w = candidates[0];
            return Some((w, self.title(w)));
        }
        let (_, stack) = self.tree(self.root)?;
        candidates
            .into_iter()
            .filter_map(|w| {
                let top = self.top_level(w)?;
                Some((stack.iter().position(|&s| s == top)?, w))
            })
            .max()
            .map(|(_, w)| (w, self.title(w)))
    }

    /// True when `client_xid` is a same-PID managed modal or `WM_TRANSIENT_FOR` dialog associated
    /// with `base_w` (following transient chains up to 4 hops, including ICCCM group-transient
    /// modal dialogs whose `WM_TRANSIENT_FOR` points to the root window).
    fn is_same_pid_transient_dialog(&self, client_xid: u64, base_w: u64, base_top: u64, pid: u32) -> bool {
        if client_xid == base_w || self.window_pid(client_xid) != Some(pid) {
            return false;
        }
        if self.is_modal(client_xid) {
            return true;
        }
        let mut cur = client_xid;
        for _ in 0..4 {
            let Some(owner) = self.transient_for(cur) else {
                return false;
            };
            if owner == base_w || owner == base_top {
                return true;
            }
            if owner == self.root {
                return self.is_modal(client_xid);
            }
            if owner == cur || self.window_pid(owner) != Some(pid) {
                return false;
            }
            cur = owner;
        }
        false
    }

    pub(crate) fn minimized(&self, w: u64) -> bool {
        self.longs(w, self.atoms.wm_state, self.atoms.wm_state).first() == Some(&ICONIC_STATE)
            || self.longs(w, self.atoms.net_state, XA_ATOM).contains(&self.atoms.net_hidden)
    }

    /// True when an EWMH window manager advertises itself via `_NET_SUPPORTING_WM_CHECK`.
    pub(crate) fn has_wm(&self) -> bool {
        let Some(&check) = self.longs(self.root, self.atoms.wm_check, XA_WINDOW).first() else { return false };
        self.longs(check, self.atoms.wm_check, XA_WINDOW).first() == Some(&check)
    }

    /// Name the running window manager gives itself, None when there is none.
    pub(crate) fn window_manager(&self) -> Option<String> {
        self.has_wm().then(|| {
            let check = self.longs(self.root, self.atoms.wm_check, XA_WINDOW).first().copied().unwrap_or_default();
            self.title(check)
        })
    }

    /// Whether this server can add a pointer whose input is separate from the user's.
    pub(crate) fn spare_pointers(&self) -> bool {
        self.xi_opcode.is_some() && self.xtest().is_some()
    }

    fn xi(&self) -> Option<&'static XInput2Api> {
        self.libs.xi2.as_ref().filter(|_| self.xi_opcode.is_some() && !self.is_dead())
    }

    pub(super) fn xi_devices<T>(&self, which: c_int, map: impl Fn(&XIDeviceInfo, &str) -> T) -> Vec<T> {
        let Some(xi) = self.xi() else { return Vec::new() };
        let mut count = 0;
        // SAFETY: live Display; the array of `count` entries is only read here and freed below.
        let list = unsafe { (xi.query_device)(self.d(), which, &mut count) };
        if list.is_null() {
            return Vec::new();
        }
        let out = (0..usize::try_from(count).unwrap_or(0)).map(|i| {
            // SAFETY: `i` is inside the returned array; names are NUL-terminated or null.
            let info = unsafe { &*list.add(i) };
            let name = if info.name.is_null() { String::new() } else {
                // SAFETY: non-null C string owned by the array.
                unsafe { CStr::from_ptr(info.name) }.to_string_lossy().into_owned()
            };
            map(info, &name)
        }).collect();
        // SAFETY: allocated by XIQueryDevice and not used again.
        unsafe { (xi.free_device_info)(list) };
        out
    }

    pub(super) fn xi_change(&self, change: &mut XIHierarchyChange) -> bool {
        // SAFETY: live Display and one initialised change whose name outlives the call.
        self.xi().is_some_and(|xi| self.trapped(|| unsafe { (xi.change_hierarchy)(self.d(), change, 1); }))
    }

    /// Give keyboard `id` an invisible window of ours as its focus. Its keys then reach a program that grabbed them from
    /// the desktop, as a drag does with Escape, and otherwise nobody. Destroy the window with `destroy_helper_window_raw`.
    pub(super) fn xi_focus_own(&self, id: c_int) -> Option<Window> {
        let xi = self.xi()?;
        let window = self.create_helper_window_raw()?;
        let mut attributes = XSetWindowAttributes { override_redirect: 1, ..XSetWindowAttributes::default() };
        // SAFETY: live Display and our own window, unmanaged by the window manager; only the masked field is read.
        let ok = self.trapped(|| unsafe {
            (self.x().change_window_attributes)(self.d(), window, CW_OVERRIDE_REDIRECT, &mut attributes);
            (self.x().map_window)(self.d(), window);
            (xi.set_focus)(self.d(), id, window, 0);
        });
        if !ok {
            self.destroy_helper_window_raw(window);
        }
        ok.then_some(window)
    }

    pub(super) fn xi_focus_nothing(&self, id: c_int) {
        if let Some(xi) = self.xi() {
            // SAFETY: live Display; `None` (0) is a valid focus.
            self.trapped(|| unsafe { (xi.set_focus)(self.d(), id, 0, 0); });
        }
    }

    pub(super) fn xi_warp(&self, id: c_int, x: i32, y: i32) -> bool {
        // SAFETY: live Display; a pointer that went away is trapped.
        self.xi().is_some_and(|xi| self.trapped(|| unsafe {
            (xi.warp_pointer)(self.d(), id, 0, self.root, 0.0, 0.0, 0, 0, f64::from(x), f64::from(y));
        }))
    }

    /// Whether pointer `id` is exactly at `at`.
    pub(super) fn xi_at(&self, id: c_int, at: (i32, i32)) -> bool {
        let Some(xi) = self.xi() else { return false };
        let (mut root, mut child, mut rx, mut ry, mut wx, mut wy) = (0, 0, 0.0, 0.0, 0.0, 0.0);
        let mut buttons = XIButtonState { mask_len: 0, mask: std::ptr::null_mut() };
        let (mut mods, mut group) = ([0; 4], [0; 4]);
        let mut same = 0;
        // SAFETY: out-params are live locals; the Display is live.
        let ok = self.trapped(|| unsafe {
            same = (xi.query_pointer)(self.d(), id, self.root, &mut root, &mut child, &mut rx, &mut ry, &mut wx, &mut wy, &mut buttons, &mut mods, &mut group);
        });
        if !buttons.mask.is_null() {
            // SAFETY: allocated by XIQueryPointer and not used again.
            unsafe { (self.x().free)(buttons.mask.cast()) };
        }
        ok && same != 0 && (rx as i32, ry as i32) == at
    }

    /// Open device `id` for test input. Null when it is gone. Close with `xi_close`.
    pub(super) fn xi_open(&self, id: c_int) -> *mut XDevice {
        let Some(xi) = self.xi() else { return std::ptr::null_mut() };
        let mut device = std::ptr::null_mut();
        // SAFETY: live Display; a missing device is trapped and yields null.
        self.trapped(|| unsafe { device = (xi.open_device)(self.d(), c_ulong::from(id.unsigned_abs())); });
        device
    }

    pub(super) fn xi_close(&self, device: *mut XDevice) {
        if let Some(xi) = self.xi().filter(|_| !device.is_null()) {
            // SAFETY: opened by `xi_open` on this Display and not used again.
            self.trapped(|| unsafe { (xi.close_device)(self.d(), device); });
        }
    }

    pub(super) fn xi_button(&self, device: *mut XDevice, press: bool) -> bool {
        // SAFETY: `device` was opened on this live Display; no axes are passed.
        !device.is_null() && self.xtest().is_some_and(|t| self.trapped(|| unsafe {
            (t.fake_device_button)(self.d(), device, 1, c_int::from(press), std::ptr::null_mut(), 0, 0);
        }))
    }

    pub(super) fn xi_key(&self, device: *mut XDevice, code: c_uint, press: bool) -> bool {
        // SAFETY: `device` was opened on this live Display; no axes are passed.
        !device.is_null() && self.xtest().is_some_and(|t| self.trapped(|| unsafe {
            (t.fake_device_key)(self.d(), device, code, c_int::from(press), std::ptr::null_mut(), 0, 0);
        }))
    }

    /// Root child under the pointer (0 when none), root coordinates and key-button mask.
    fn query_pointer(&self) -> Option<(Window, i32, i32, c_uint)> {
        if self.is_dead() {
            return None;
        }
        let (mut root, mut child, mut rx, mut ry, mut wx, mut wy, mut mask) = (0, 0, 0, 0, 0, 0, 0);
        // SAFETY: out-params are live locals; the Display is live.
        let ok = unsafe {
            (self.x().query_pointer)(self.d(), self.root, &mut root, &mut child, &mut rx, &mut ry, &mut wx, &mut wy, &mut mask)
        };
        (!self.io_failed() && ok != 0).then_some((child, rx, ry, mask))
    }

    fn pointer_root_child(&self) -> Option<Window> {
        self.query_pointer().map(|(child, ..)| child).filter(|c| *c != 0)
    }

    pub(crate) fn pointer_position(&self) -> Option<(i32, i32)> {
        self.query_pointer().map(|(_, x, y, _)| (x, y))
    }

    /// Viewable override-redirect `_NET_WM_WINDOW_TYPE_TOOLTIP` windows owned by `pid`.
    pub(crate) fn same_pid_tooltips(&self, pid: u32) -> Vec<Window> {
        let (kind, tooltip) = (self.intern("_NET_WM_WINDOW_TYPE"), self.intern("_NET_WM_WINDOW_TYPE_TOOLTIP"));
        let Some((_, stack)) = self.tree(self.root) else { return Vec::new() };
        stack
            .into_iter()
            .filter(|&c| {
                self.attributes(c).is_some_and(|a| a.map_state == IS_VIEWABLE && a.override_redirect != 0)
                    && self.longs(c, kind, XA_ATOM).contains(&tooltip)
                    && self.window_pid(c) == Some(pid)
            })
            .collect()
    }

    fn raw_input_focus(&self) -> Option<Window> {
        if self.is_dead() {
            return None;
        }
        let (mut focus, mut revert) = (0, 0);
        // SAFETY: out-params are live locals; the Display is live.
        unsafe { (self.x().get_input_focus)(self.d(), &mut focus, &mut revert) };
        (!self.io_failed() && focus != 0).then_some(focus)
    }

    pub(crate) fn focus_top_level(&self) -> Option<Window> {
        match self.raw_input_focus()? {
            POINTER_ROOT => self.pointer_root_child(),
            f if f == self.root => self.pointer_root_child(),
            f => self.top_level(f),
        }
    }

    /// True when the keyboard focus lives inside the top-level that contains `w`.
    pub(crate) fn focus_within(&self, w: u64) -> bool {
        self.top_level(w).is_some_and(|top| self.focus_top_level() == Some(top))
    }

    /// PID owning the current X11 keyboard focus top-level, if verifiable via `_NET_WM_PID`.
    pub(crate) fn focus_window_pid(&self) -> Option<u32> {
        self.focus_top_level().and_then(|top| self.window_pid(top))
    }

    /// True when keyboard focus is inside `target_xid`, a same-PID window, or a PID-less transient
    /// or override-redirect popup while `_NET_ACTIVE_WINDOW` is `(target_xid, target_pid)`.
    pub(crate) fn focus_is_owned_or_transient_popup(&self, target_xid: u64, target_pid: u32) -> bool {
        let Some(raw) = self.raw_input_focus() else { return false };
        let is_real = raw != POINTER_ROOT && raw != self.root;
        let top = if is_real { self.top_level(raw) } else { self.pointer_root_child() };
        let target_top = self.top_level(target_xid);
        if top.is_some() && target_top == top {
            return true;
        }
        if self.active_client_window() != Some((target_xid, target_pid)) {
            return false;
        }
        let Some(top) = top else { return false };
        let transient_owner_pid = is_real
            .then(|| self.transient_for(raw).or_else(|| self.transient_for(top)))
            .flatten()
            .and_then(|o| if o == target_xid || Some(o) == target_top { Some(target_pid) } else { self.window_pid(o) });
        focus_is_owned_by_target(
            FocusOwnership {
                focus_within_target: false,
                active_matches_target: true,
                focus_pid: is_real.then(|| self.window_pid(raw)).flatten(),
                focus_top_pid: self.window_pid(top),
                focus_transient_owner_pid: transient_owner_pid,
                focus_top_override_redirect: is_real && self.attributes(top).is_some_and(|a| a.override_redirect != 0),
            },
            target_pid,
        )
    }

    /// Currently active EWMH client window `(xid, pid)` via `_NET_ACTIVE_WINDOW` (falling back to
    /// `focus_top_level`), returning `None` if no managed client with a verified PID is active.
    pub(crate) fn active_client_window(&self) -> Option<(u64, u32)> {
        if self.is_dead() {
            return None;
        }
        let xid = self
            .longs(self.root, self.atoms.active, XA_WINDOW)
            .first()
            .copied()
            .filter(|&w| w != 0 && w != self.root)
            .or_else(|| self.focus_top_level())?;
        let pid = self.window_pid(xid)?;
        Some((xid, pid))
    }

    pub(super) fn viewable_by(&self, w: Window, pid: u32) -> bool {
        self.window_pid(w) == Some(pid) && self.geometry(w).is_some_and(|g| g.viewable)
    }

    pub(super) fn remember_foreground_focus(&mut self, id: &str, target: (Window, u32)) {
        // Renewing a reservation may change its target, but must not replace the user's window.
        if let Some(saved) = self.foreground_focus.as_mut().filter(|s| s.id == id) {
            saved.target = target;
            return;
        }
        self.foreground_focus = self.active_client_window()
            .filter(|&(w, _)| self.focus_within(w))
            .map(|prior| ForegroundFocus { id: id.to_owned(), prior, target });
    }

    pub(super) fn restore_foreground_focus(&mut self, id: &str) {
        let Some(saved) = self.foreground_focus.take_if(|s| s.id == id) else { return };
        let ForegroundFocus { prior: (prior, pid), target, .. } = saved;
        if (prior, pid) == target { return; }
        // Recheck both owners even for leases shorter than the PID cache lifetime. Yield to a user switch.
        self.evict_pid(prior);
        self.evict_pid(target.0);
        if !self.viewable_by(prior, pid) || self.active_client_window() != Some(target) || !self.focus_within(target.0) {
            return;
        }
        if !self.has_wm() {
            self.set_focus(prior);
        } else if self.request_active(prior) {
            // Let the WM process the request before the next agent can acquire the lock.
            let deadline = Instant::now() + Duration::from_millis(100);
            while Instant::now() < deadline && !self.focus_within(prior) {
                thread::sleep(Duration::from_millis(4));
            }
        }
    }

    fn client_ids(&self) -> Vec<Window> {
        let mut listed = self.longs(self.root, self.atoms.client_list, XA_WINDOW);
        if !listed.is_empty() {
            let hidden: Vec<Window> =
                self.hidden.keys().copied().filter(|w| !listed.contains(w) && self.attributes(*w).is_some()).collect();
            listed.extend(hidden);
            return listed;
        }
        let Some((_, kids)) = self.tree(self.root) else { return Vec::new() };
        let mut out = Vec::new();
        for kid in kids {
            if self.property(kid, self.atoms.wm_state, ANY_PROPERTY_TYPE).is_some() || self.window_pid(kid).is_some() {
                out.push(kid);
            } else if let Some((_, inner)) = self.tree(kid) {
                out.extend(
                    inner.into_iter().filter(|c| self.property(*c, self.atoms.wm_state, ANY_PROPERTY_TYPE).is_some()),
                );
            }
        }
        out
    }

    /// Remember `w`'s client bounds when this connection hides it, so a later show can find and restore it.
    pub(crate) fn note_hidden(&mut self, w: Window, bounds: Rect) {
        self.hidden.insert(w, bounds);
    }

    pub(crate) fn take_hidden(&mut self, w: Window) -> Option<Rect> {
        self.hidden.remove(&w)
    }

    /// Managed client windows (`_NET_CLIENT_LIST`, or root children carrying `WM_STATE`/`_NET_WM_PID`),
    /// pruning closed windows from the composite redirect cache along the way.
    pub(crate) fn clients(&mut self, filter_pid: Option<u32>) -> Vec<ClientWindow> {
        if self.is_dead() {
            return Vec::new();
        }
        self.refresh_redirects();
        let gone: Vec<Window> = self.hidden.keys().copied().filter(|w| self.attributes(*w).is_none()).collect();
        for w in gone {
            self.hidden.remove(&w);
        }
        let focus_top = self.focus_top_level();
        let ids = self.client_ids();
        let clients: Vec<ClientWindow> = ids
            .iter()
            .copied()
            .filter_map(|xid| {
                let pid = self.window_pid(xid);
                if filter_pid.is_some_and(|want| pid != Some(want)) {
                    return None;
                }
                let geometry = self.geometry(xid)?;
                if geometry.override_redirect || geometry.input_only {
                    return None;
                }
                Some(ClientWindow {
                    xid,
                    pid,
                    title: self.title(xid),
                    wm_class: self.wm_class(xid),
                    geometry,
                    frame_extents: self.frame_extents(xid),
                    minimized: self.minimized(xid),
                    focused: focus_top.is_some() && self.top_level(xid) == focus_top,
                    transient_for: self.transient_for(xid),
                    modal: self.is_modal(xid),
                })
            })
            .collect();
        if !self.redirected.is_empty() && !self.io_failed() {
            let live: HashSet<Window> = ids.into_iter().collect();
            self.prune_redirected(&live);
        }
        clients
    }

    /// Whether window `w` itself is what a drag at this root point meets. Once `carrying`, the app's own drag icon rides
    /// under the pointer and hides whatever is there, so look at the window below it instead.
    pub(crate) fn drag_meets(&self, w: u64, pid: u32, (x, y): (i32, i32), carrying: bool) -> bool {
        let Some(top) = self.top_level(w) else { return false };
        let Some((_, windows)) = self.tree(self.root) else { return false };
        let at_point = windows.into_iter().rev().filter_map(|c| {
            let a = self.attributes(c).filter(|a| a.map_state == IS_VIEWABLE && a.class == INPUT_OUTPUT)?;
            let g = self.geometry(c)?;
            let edge = f64::from(2 * a.border_width);
            let b = Rect { width: g.bounds.width + edge, height: g.bounds.height + edge, ..g.bounds };
            b.contains(f64::from(x), f64::from(y)).then_some((c, a.override_redirect != 0))
        });
        let mut below = at_point.skip_while(|&(c, popup)| carrying && c != top && popup && self.window_pid(c) == Some(pid));
        below.next().is_some_and(|(c, _)| c == top)
    }

    /// Viewable InputOutput root children stacked above `w`'s top-level that intersect `rect`.
    pub(crate) fn occluders(&self, w: u64, rect: Rect) -> Option<Vec<Rect>> {
        let top = self.top_level(w)?;
        let (_, stack) = self.tree(self.root)?;
        let idx = stack.iter().position(|c| *c == top)?;
        let above = stack.get(idx + 1..).unwrap_or_default();
        Some(
            above
                .iter()
                .filter_map(|c| self.attributes(*c))
                .filter(|a| a.map_state == IS_VIEWABLE && a.class == INPUT_OUTPUT)
                .filter_map(|a| {
                    let outer = Rect {
                        x: f64::from(a.x),
                        y: f64::from(a.y),
                        width: f64::from(a.width + 2 * a.border_width),
                        height: f64::from(a.height + 2 * a.border_width),
                    };
                    outer.intersection(&rect)
                })
                .collect(),
        )
    }

    /// Viewable InputOutput overlays owned by `pid` stacked above `w`'s top-level in back-to-front
    /// painter's order that intersect `rect`: includes both `override_redirect` popups (tooltips,
    /// dropdowns, context menus) and same-PID managed `WM_TRANSIENT_FOR` / modal dialogs.
    pub(crate) fn same_pid_overlays(&self, w: u64, pid: u32, rect: Rect) -> Vec<(u64, Rect)> {
        let Some(top) = self.top_level(w) else {
            return Vec::new();
        };
        let Some((_, stack)) = self.tree(self.root) else {
            return Vec::new();
        };
        let Some(idx) = stack.iter().position(|c| *c == top) else {
            return Vec::new();
        };
        let mut managed_by_top: HashMap<Window, Window> = HashMap::new();
        for client_xid in self.client_ids() {
            if self.is_same_pid_transient_dialog(client_xid, w, top, pid)
                && let Some(client_top) = self.top_level(client_xid)
            {
                managed_by_top.insert(client_top, client_xid);
            }
        }
        stack
            .get(idx + 1..)
            .unwrap_or_default()
            .iter()
            .filter_map(|&c| {
                let a = self.attributes(c)?;
                if a.map_state != IS_VIEWABLE || a.class != INPUT_OUTPUT {
                    return None;
                }
                if a.override_redirect != 0 {
                    if a.width <= 0 || a.height <= 0 || self.window_pid(c) != Some(pid) {
                        return None;
                    }
                    let bounds = Rect {
                        x: f64::from(a.x),
                        y: f64::from(a.y),
                        width: f64::from(a.width),
                        height: f64::from(a.height),
                    };
                    return bounds.intersects(&rect).then_some((c, bounds));
                }
                let &client_xid = managed_by_top.get(&c)?;
                let geo = self.geometry(client_xid)?;
                if !geo.viewable || geo.input_only || geo.bounds.width <= 0.0 || geo.bounds.height <= 0.0 {
                    return None;
                }
                geo.bounds.intersects(&rect).then_some((client_xid, geo.bounds))
            })
            .collect()
    }

    /// True when `w`'s top-level is the topmost non-override-redirect viewable root child.
    pub(crate) fn is_topmost(&self, w: u64) -> bool {
        let (Some(top), Some((_, stack))) = (self.top_level(w), self.tree(self.root)) else { return false };
        let Some(idx) = stack.iter().position(|c| *c == top) else { return false };
        stack
            .get(idx + 1..)
            .unwrap_or_default()
            .iter()
            .filter_map(|c| self.attributes(*c))
            .all(|a| a.map_state != IS_VIEWABLE || a.class != INPUT_OUTPUT || a.override_redirect != 0)
    }

    /// Hit-test: the root child receiving pointer input at `(x, y)` is `w`'s top-level, a same-PID
    /// `override_redirect` popup (menu, tooltip), or a same-PID managed `WM_TRANSIENT_FOR`/modal
    /// dialog stacked above `w`.
    pub(crate) fn point_hits(&self, w: u64, pid: u32, x: i32, y: i32) -> bool {
        if self.is_dead() {
            return false;
        }
        let (mut dx, mut dy, mut child) = (0, 0, 0);
        // SAFETY: out-params are live locals; the Display is live.
        let ok = unsafe {
            (self.x().translate_coordinates)(self.d(), self.root, self.root, x, y, &mut dx, &mut dy, &mut child)
        };
        if self.io_failed() || ok == 0 || child == 0 {
            return false;
        }
        let Some(top) = self.top_level(w) else {
            return false;
        };
        if top == child {
            return true;
        }
        if self.attributes(child).is_some_and(|a| a.override_redirect != 0) && self.window_pid(child) == Some(pid) {
            return true;
        }
        self.client_ids().into_iter().any(|client_xid| {
            self.top_level(client_xid) == Some(child)
                && self.is_same_pid_transient_dialog(client_xid, w, top, pid)
                && self.geometry(client_xid).is_some_and(|g| g.viewable && !g.input_only)
        })
    }

    pub(super) fn destroyed(&self, w: Window) -> bool {
        self.attributes(w).is_none() && !self.is_dead()
    }

    pub(super) fn request_close(&self, w: Window, pid: u32) -> bool {
        // Only send the app's advertised, vetoable protocol. A WM-level close
        // may forcibly disconnect clients which don't implement WM_DELETE_WINDOW.
        let protocols = self.intern_atom("WM_PROTOCOLS");
        let delete = self.intern_atom("WM_DELETE_WINDOW");
        self.evict_pid(w);
        self.window_pid(w) == Some(pid)
            && self.longs(w, protocols, XA_ATOM).contains(&delete)
            && self.client_message(w, protocols, [delete as c_long, 0, 0, 0, 0], true)
    }

    /// Hear the answers to `caught_up` on the root window until the guard drops.
    pub(super) fn hear_answers(&self) -> Answers<'_> {
        self.select_input(self.root, SUBSTRUCTURE_NOTIFY_MASK);
        self.sync();
        Answers { c: self }
    }

    fn drain(&self, mut each: impl FnMut(&XEvent)) {
        // SAFETY: live Display and a live 192-byte buffer.
        while !self.is_dead() && unsafe { (self.x().pending)(self.d()) } > 0 {
            let mut event = XEvent { words: [0; 24] };
            // SAFETY: as above; one event is queued.
            unsafe { (self.x().next_event)(self.d(), &mut event) };
            each(&event);
        }
    }
}

/// While this lives, the connection receives what clients send to the root window.
pub(super) struct Answers<'a> {
    c: &'a XConn,
}

impl Drop for Answers<'_> {
    fn drop(&mut self) {
        self.c.select_input(self.c.root, 0);
        self.c.sync();
        self.c.drain(|_| {});
    }
}

impl Answers<'_> {
    /// Whether the client of `w` has read every event sent to it so far. It answers `_NET_WM_PING` in turn, from the
    /// queue its input arrives on. `None` when it does not speak that protocol.
    pub(super) fn caught_up(&self, w: Window, by: Instant) -> Option<bool> {
        static TOKEN: AtomicU32 = AtomicU32::new(0x436f_6d70);
        let c = self.c;
        let (protocols, ping) = (c.intern_atom("WM_PROTOCOLS"), c.intern_atom("_NET_WM_PING"));
        if !c.longs(w, protocols, XA_ATOM).contains(&ping) {
            return None;
        }
        let token = c_long::from(TOKEN.fetch_add(1, Ordering::Relaxed));
        if !c.client_message(w, protocols, [ping as c_long, token, w as c_long, 0, 0], true) {
            return Some(false);
        }
        c.flush();
        let mut answered = false;
        loop {
            c.drain(|event| {
                // SAFETY: the buffer is 8-aligned, starts with the event type and is larger than a client message.
                let msg = unsafe { &*event.words.as_ptr().cast::<XClientMessageEvent>() };
                answered |= msg.kind == CLIENT_MESSAGE && msg.message_type == protocols && msg.data[..2] == [ping as c_long, token];
            });
            let left = by.saturating_duration_since(Instant::now());
            if answered || left.is_zero() || c.is_dead() {
                return Some(answered);
            }
            c.wait_readable(c_int::try_from(left.as_millis()).unwrap_or(c_int::MAX).clamp(1, 50));
        }
    }
}

impl XConn {
    fn maximize_atoms(&self) -> [Atom; 2] {
        [self.intern_atom("_NET_WM_STATE_MAXIMIZED_HORZ"), self.intern_atom("_NET_WM_STATE_MAXIMIZED_VERT")]
    }

    pub(super) fn request_maximize(&self, w: Window) -> bool {
        let [x, y] = self.maximize_atoms();
        self.client_message(w, self.atoms.net_state, [1, x as c_long, y as c_long, 2, 0], false)
    }

    pub(super) fn maximized(&self, w: Window) -> bool {
        let state = self.longs(w, self.atoms.net_state, XA_ATOM);
        self.maximize_atoms().iter().all(|a| state.contains(a))
    }

    /// Address the client directly. No propagation, XTest or pointer warp on a shared display.
    pub(super) fn post_motion(&self, w: Window, pid: u32, bounds: Rect, pt: (f64, f64)) -> bool {
        if !self.viewable_by(w, pid) || self.geometry(w).is_none_or(|g| g.bounds != bounds)
            || bounds.contained_point(pt).is_none()
        {
            return false;
        }
        const MOTION_NOTIFY: c_int = 6;
        const POINTER_MOTION_MASK: c_long = 1 << 6;
        let motion = XMotionEvent {
            kind: MOTION_NOTIFY, serial: 0, send_event: 1, display: self.d(), window: w,
            root: self.root, subwindow: 0, time: 0,
            x: (pt.0 - bounds.x).floor() as i32, y: (pt.1 - bounds.y).floor() as i32,
            x_root: pt.0.floor() as i32, y_root: pt.1.floor() as i32,
            state: 0, is_hint: 0, same_screen: 1,
        };
        let mut event = XEvent { words: [0; 24] };
        // SAFETY: XMotionEvent is a member of the XEvent union, aligned to a C long.
        unsafe { ptr::write(event.words.as_mut_ptr().cast::<XMotionEvent>(), motion) };
        let mut sent = 0;
        self.trapped(|| {
            // SAFETY: initialized MotionNotify on the verified client and live display.
            sent = unsafe { (self.x().send_event)(self.d(), w, 0, POINTER_MOTION_MASK, &mut event) };
        }) && sent != 0
    }

    fn client_message(&self, w: Window, message_type: Atom, data: [c_long; 5], direct: bool) -> bool {
        let msg = XClientMessageEvent {
            kind: CLIENT_MESSAGE,
            serial: 0,
            send_event: 1,
            display: self.d(),
            window: w,
            message_type,
            format: 32,
            data,
        };
        let mut event = XEvent { words: [0; 24] };
        // SAFETY: `XEvent` is 8-aligned and 192 bytes, larger than `XClientMessageEvent` (96 bytes).
        unsafe { ptr::write(event.words.as_mut_ptr().cast::<XClientMessageEvent>(), msg) };
        let (dest, mask) = if direct { (w, 0) } else { (self.root, SUBSTRUCTURE_MASKS) };
        let mut sent = 0;
        self.trapped(|| {
            // SAFETY: `event` is a fully initialized ClientMessage; the Display is live.
            sent = unsafe { (self.x().send_event)(self.d(), dest, 0, mask, &mut event) };
        }) && sent != 0
    }

    /// EWMH `_NET_ACTIVE_WINDOW` request (source indication 2 = pager/automation).
    pub(crate) fn request_active(&self, w: u64) -> bool {
        self.client_message(w, self.atoms.active, [2, 0, 0, 0, 0], false)
    }

    pub(crate) fn raise(&self, w: u64) -> bool {
        // SAFETY: live Display; BadWindow is trapped.
        self.trapped(|| unsafe {
            (self.x().raise_window)(self.d(), w);
        })
    }

    /// Ask the window manager to stack `w` just below `sibling`, another top-level client. Not a sibling in the X
    /// tree (each sits in its frame), so `XReconfigureWMWindow` sends the request to the window manager (ICCCM 4.1.5).
    pub(crate) fn stack_below(&self, w: u64, sibling: u64) -> bool {
        let mut changes = XWindowChanges { sibling, stack_mode: STACK_BELOW, ..XWindowChanges::default() };
        // SAFETY: live Display; `changes` is a live XWindowChanges; BadWindow is trapped.
        self.trapped(|| unsafe {
            (self.x().reconfigure_wm_window)(self.d(), w, self.screen, CW_SIBLING | CW_STACK_MODE, &mut changes);
        })
    }

    /// The window manager's stacking order of its client windows, bottom to top (`_NET_CLIENT_LIST_STACKING`).
    pub(crate) fn stacking(&self) -> Vec<u64> {
        self.longs(self.root, self.atoms.stacking, XA_WINDOW)
    }

    pub(crate) fn map(&self, w: u64) -> bool {
        // SAFETY: live Display; BadWindow is trapped.
        self.trapped(|| unsafe {
            (self.x().map_window)(self.d(), w);
        })
    }

    pub(crate) fn unmap(&self, w: u64) -> bool {
        // SAFETY: live Display; BadWindow is trapped.
        self.trapped(|| unsafe {
            (self.x().unmap_window)(self.d(), w);
        })
    }

    pub(crate) fn iconify(&self, w: u64) -> bool {
        let mut status = 0;
        // SAFETY: live Display; `XIconifyWindow` sends ICCCM `WM_CHANGE_STATE` to the root window.
        let clean = self.trapped(|| status = unsafe { (self.x().iconify_window)(self.d(), w, self.screen) });
        clean && status != 0
    }

    pub(crate) fn move_resize(&self, w: u64, x: i32, y: i32, width: u32, height: u32) -> bool {
        // SAFETY: live Display; BadWindow/BadValue are trapped.
        self.trapped(|| unsafe {
            (self.x().move_resize_window)(self.d(), w, x, y, width, height);
        })
    }

    /// Reads full EWMH `_NET_FRAME_EXTENTS` (`left, right, top, bottom`) when all 4 edges are valid.
    pub(crate) fn frame_extents(&self, w: u64) -> Option<(i32, i32, i32, i32)> {
        let vals = self.longs(w, self.atoms.frame_extents, XA_CARDINAL);
        if vals.len() >= 4 {
            let left = i32::try_from(vals[0]).ok()?;
            let right = i32::try_from(vals[1]).ok()?;
            let top = i32::try_from(vals[2]).ok()?;
            let bottom = i32::try_from(vals[3]).ok()?;
            if left >= 0 && right >= 0 && top >= 0 && bottom >= 0 {
                return Some((left, right, top, bottom));
            }
        }
        None
    }

    /// Reads EWMH `_NET_FRAME_EXTENTS` (`[left, right, top, bottom]`) and returns `(left, top)`
    /// for reparenting window managers whose titlebar/border shifts client root coordinates.
    pub(crate) fn frame_extents_origin(&self, w: u64) -> Option<(i32, i32)> {
        let (left, _, top, _) = self.frame_extents(w)?;
        Some((left, top))
    }

    pub(crate) fn set_focus(&self, w: u64) -> bool {
        // SAFETY: live Display; BadMatch for unviewable windows is trapped.
        self.trapped(|| unsafe {
            (self.x().set_input_focus)(self.d(), w, REVERT_TO_PARENT, 0);
        })
    }

    /// Whether the keyboard focus is outside `pid`'s windows (None when that can't be read). When it is and `restamp`,
    /// also re-set it where it is, stamped with the server's current time, unless a pointer button or key is held: the
    /// server then refuses any focus change stamped earlier, such as a window manager focusing a newly mapped window
    /// with the time of the last event it read. The focus does not move and no focus event is sent. The server is
    /// grabbed from the read to the set, so no other client can move the focus in between.
    pub(crate) fn focus_outside(&self, pid: u32, restamp: bool) -> Option<bool> {
        if self.is_dead() {
            return None;
        }
        // SAFETY: live Display; the grab is released below on every path.
        unsafe { (self.x().grab_server)(self.d()) };
        let (mut focus, mut revert) = (0, 0);
        // SAFETY: out-params are live locals; the Display is live.
        unsafe { (self.x().get_input_focus)(self.d(), &mut focus, &mut revert) };
        let outside = (!self.io_failed()).then(|| focus <= POINTER_ROOT || self.window_pid(focus) != Some(pid));
        if outside == Some(true) && restamp && self.modifiers().is_some_and(|m| m & (BUTTONS | SHORTCUT_MODIFIERS) == 0) {
            // SAFETY: live Display; BadWindow/BadMatch from a focus window that just went away is trapped.
            self.trapped(|| unsafe {
                (self.x().set_input_focus)(self.d(), focus, revert, 0);
            });
        }
        // SAFETY: live Display; releases the grab taken above.
        unsafe { (self.x().ungrab_server)(self.d()) };
        self.flush();
        outside
    }

    /// The pointer buttons and modifiers held now (the X key-button mask), None when it can't be read.
    fn modifiers(&self) -> Option<c_uint> {
        self.query_pointer().map(|(.., mask)| mask)
    }

    pub(crate) fn select_input(&self, w: u64, mask: c_long) -> bool {
        // SAFETY: live Display; BadWindow is trapped.
        self.trapped(|| unsafe {
            (self.x().select_input)(self.d(), w, mask);
        })
    }

    /// The next queued event, if any, as what the focus fence needs from it.
    pub(crate) fn next_fence_event(&self) -> Option<FenceEvent> {
        // SAFETY: live Display.
        if self.is_dead() || unsafe { (self.x().pending)(self.d()) } <= 0 {
            return None;
        }
        let mut event = XEvent { words: [0; 24] };
        // SAFETY: `event` is a live 192-byte buffer; the Display is live.
        unsafe { (self.x().next_event)(self.d(), &mut event) };
        if self.io_failed() {
            return None;
        }
        // SAFETY: the buffer is 8-aligned, 192 bytes, and starts with the `c_int` event type; each struct read below
        // is the Xlib layout of that type and fits in the buffer.
        Some(unsafe {
            let words = event.words.as_ptr();
            let input = |matched| if matched { FenceEvent::UserInput } else { FenceEvent::Other };
            match *words.cast::<c_int>() {
                CREATE_NOTIFY => {
                    let ev = &*words.cast::<XCreateWindowEvent>();
                    if ev.override_redirect == 0 && ev.parent == self.root {
                        FenceEvent::Created(ev.window)
                    } else {
                        FenceEvent::Other
                    }
                }
                PROPERTY_NOTIFY => {
                    let ev = &*words.cast::<XPropertyEvent>();
                    if ev.window == self.root && ev.atom == self.atoms.active {
                        FenceEvent::ActiveChanged
                    } else {
                        FenceEvent::Touched(ev.window)
                    }
                }
                REPARENT_NOTIFY => FenceEvent::Touched((*words.cast::<XStructureEvent>()).window),
                MAP_NOTIFY => FenceEvent::Mapped((*words.cast::<XStructureEvent>()).window),
                DESTROY_NOTIFY => {
                    let w = (*words.cast::<XStructureEvent>()).window;
                    self.evict_pid(w);
                    FenceEvent::Gone(w)
                }
                FOCUS_IN => {
                    let ev = &*words.cast::<XFocusChangeEvent>();
                    input(ev.send_event == 0 && ev.window == self.root && ev.mode == NOTIFY_GRAB)
                }
                GENERIC_EVENT => {
                    // Xlib frees the cookie data of a generic event nobody claimed at the next event read.
                    let cookie = &*words.cast::<XGenericEventCookie>();
                    let shortcut = || self.modifiers().is_none_or(|m| m & SHORTCUT_MODIFIERS != 0);
                    input(Some(cookie.extension) == self.xi_opcode
                        && (cookie.evtype == XI_RAW_BUTTON_PRESS || (cookie.evtype == XI_RAW_KEY_PRESS && shortcut())))
                }
                _ => FenceEvent::Other,
            }
        })
    }

    fn xtest(&self) -> Option<&'static XTestApi> {
        (!self.is_dead()).then(|| self.libs.xtest.as_ref().filter(|_| self.xtest)).flatten()
    }

    pub(crate) fn fake_motion(&self, x: i32, y: i32) -> bool {
        // SAFETY: live Display; screen -1 targets the pointer's current screen.
        self.xtest().is_some_and(|t| unsafe { (t.fake_motion)(self.d(), -1, x, y, 0) } != 0 && !self.io_failed())
    }

    pub(crate) fn fake_button(&self, button: u32, press: bool) -> bool {
        // SAFETY: live Display; button numbers are validated by the caller (1..=7).
        self.xtest().is_some_and(
            |t| unsafe { (t.fake_button)(self.d(), button, c_int::from(press), 0) } != 0 && !self.io_failed(),
        )
    }

    /// Hold off every other X client until the guard drops, so the keyboard focus read inside it still stands when a key
    /// sent inside it lands. Only quick requests on this connection belong inside.
    pub(crate) fn freeze(&self) -> ServerFreeze<'_> {
        if !self.is_dead() {
            // SAFETY: live Display; released on drop, or by the server if this connection dies.
            unsafe { (self.x().grab_server)(self.d()) };
        }
        ServerFreeze(self)
    }

    pub(crate) fn fake_key(&self, keycode: u8, press: bool) -> bool {
        self.xtest().is_some_and(|t| {
            // SAFETY: live Display; keycodes come from the server's own keyboard mapping.
            let ok = unsafe { (t.fake_key)(self.d(), c_uint::from(keycode), c_int::from(press), 0) } != 0;
            ok && !self.io_failed()
        })
    }

    pub(crate) fn keycode(&self, keysym: u64) -> u8 {
        if self.is_dead() {
            return 0;
        }
        // SAFETY: live Display.
        let code = unsafe { (self.x().keysym_to_keycode)(self.d(), keysym) };
        if self.io_failed() { 0 } else { code }
    }

    /// Keysyms bound to `keycode` (index 0 = plain, index 1 = shifted).
    pub(crate) fn keysyms_of(&self, keycode: u8) -> Vec<u64> {
        if self.is_dead() {
            return Vec::new();
        }
        let mut per = 0;
        // SAFETY: live Display; `per` is a live out-param.
        let syms = unsafe { (self.x().get_keyboard_mapping)(self.d(), keycode, 1, &mut per) };
        let _free = XFreeGuard(self.x(), syms.cast());
        if self.io_failed() {
            return Vec::new();
        }
        match usize::try_from(per) {
            // SAFETY: Xlib returned `per` keysyms for exactly one keycode.
            Ok(n) if !syms.is_null() => unsafe { std::slice::from_raw_parts(syms, n) }.to_vec(),
            _ => Vec::new(),
        }
    }

    /// Currently active XKB layout group (0..=3), falling back to 0 if XKB is unavailable.
    pub(crate) fn xkb_active_group(&self) -> u8 {
        if self.is_dead() {
            return 0;
        }
        let Some(get_state) = self.libs.xkb_get_state else {
            return 0;
        };
        // SAFETY: all-zero bytes are valid for `XkbStateRec` (integers only).
        let mut state: XkbStateRec = unsafe { std::mem::zeroed() };
        // SAFETY: live Display and valid stack `XkbStateRec`.
        let status = unsafe { get_state(self.d(), XKB_USE_CORE_KBD, &mut state) };
        if self.io_failed() || status != 0 { 0 } else { state.group }
    }

    /// True when XKB reports Caps Lock (`LockMask`, bit 1) active on the core keyboard.
    pub(crate) fn xkb_caps_lock_active(&self) -> bool {
        const LOCK_MASK: u8 = 1 << 1;
        if self.is_dead() {
            return false;
        }
        let Some(get_state) = self.libs.xkb_get_state else {
            return false;
        };
        // SAFETY: all-zero bytes are valid for `XkbStateRec` (integers only).
        let mut state: XkbStateRec = unsafe { std::mem::zeroed() };
        // SAFETY: live Display and valid stack `XkbStateRec`.
        let status = unsafe { get_state(self.d(), XKB_USE_CORE_KBD, &mut state) };
        !self.io_failed() && status == 0 && (state.locked_mods & LOCK_MASK) != 0
    }

    /// Enumerate active monitors via RandR 1.5 `XRRGetMonitors` when available.
    /// Returns `(x, y, width, height, is_primary)` tuples, or an empty `Vec` if unavailable.
    pub(crate) fn randr_monitors(&self) -> Vec<(Rect, bool)> {
        if self.is_dead() {
            return Vec::new();
        }
        let Some(rr) = self.libs.xrandr.as_ref() else {
            return Vec::new();
        };
        let (mut ev, mut err, mut major, mut minor) = (0, 0, 0, 0);
        // SAFETY: live Display and valid stack out-params.
        let present = unsafe { (rr.query_extension)(self.d(), &mut ev, &mut err) } != 0;
        if !present || self.is_dead() {
            return Vec::new();
        }
        // SAFETY: live Display and valid stack out-params; XRRGetMonitors requires RandR >= 1.5.
        let ok = unsafe { (rr.query_version)(self.d(), &mut major, &mut minor) } != 0;
        if !ok || self.is_dead() || (major, minor) < (1, 5) {
            return Vec::new();
        }
        let mut count: c_int = 0;
        // SAFETY: live Display and root window; `get_active = 1` returns only active monitors.
        let ptr = unsafe { (rr.get_monitors)(self.d(), self.root, 1, &mut count) };
        if ptr.is_null() {
            return Vec::new();
        }
        let mut out = Vec::new();
        if count > 0 {
            // SAFETY: `XRRGetMonitors` returned non-null for `count` contiguous `XRRMonitorInfo` structs.
            let slice = unsafe { std::slice::from_raw_parts(ptr, count as usize) };
            for m in slice {
                if m.width > 0 && m.height > 0 {
                    out.push((
                        Rect {
                            x: f64::from(m.x),
                            y: f64::from(m.y),
                            width: f64::from(m.width),
                            height: f64::from(m.height),
                        },
                        m.primary != 0,
                    ));
                }
            }
        }
        // SAFETY: `ptr` was allocated by `XRRGetMonitors`.
        unsafe { (rr.free_monitors)(ptr) };
        out
    }

    /// XKB keysym at `(keycode, group, level)` (`None` if `XkbKeycodeToKeysym` is unavailable).
    pub(crate) fn xkb_keysym(&self, keycode: u8, group: u8, level: u8) -> Option<u64> {
        if keycode == 0 || self.is_dead() {
            return None;
        }
        let lookup = self.libs.xkb_keycode_to_keysym?;
        // SAFETY: live Display and valid keycode/group/level.
        let sym = unsafe { lookup(self.d(), keycode, c_int::from(group), c_int::from(level)) };
        (!self.io_failed()).then_some(sym)
    }

    /// Inclusive `(min, max)` hardware keycode range of the display.
    pub(crate) fn keycode_range(&self) -> Option<(u8, u8)> {
        if self.is_dead() {
            return None;
        }
        let (mut min, mut max) = (0, 0);
        // SAFETY: out-params are live locals; the Display is live.
        unsafe { (self.x().display_keycodes)(self.d(), &mut min, &mut max) };
        if self.io_failed() || min > max {
            return None;
        }
        let lo = u8::try_from(min.max(8)).ok()?;
        let hi = u8::try_from(max.min(255)).ok()?;
        (lo <= hi).then_some((lo, hi))
    }

    /// A keycode with no keysyms bound, usable for temporary Unicode remapping.
    pub(crate) fn spare_keycode(&self) -> Option<u8> {
        let (min, max) = self.keycode_range()?;
        (min..=max).rev().find(|code| self.keysyms_of(*code).iter().all(|s| *s == 0))
    }

    pub(crate) fn set_keysyms(&self, keycode: u8, syms: &[u64]) -> bool {
        if syms.is_empty() || self.is_dead() {
            return false;
        }
        let mut owned = syms.to_vec();
        let Ok(per) = c_int::try_from(owned.len()) else { return false };
        // SAFETY: `owned` holds `per` keysyms for one keycode; the Display is live.
        self.trapped(|| unsafe {
            (self.x().change_keyboard_mapping)(self.d(), c_int::from(keycode), per, owned.as_mut_ptr(), 1);
        })
    }

    /// Non-grabbing XInput2 `XI_RawKeyPress` subscription on the root window (observes key presses
    /// without consuming or intercepting them from target applications).
    pub(crate) fn select_raw_key_press(&self) -> bool {
        self.select_raw(&[XI_RAW_KEY_PRESS])
    }

    /// Non-grabbing XInput2 raw key and button press subscription on the root window.
    pub(crate) fn select_raw_user_input(&self) -> bool {
        self.select_raw(&[XI_RAW_KEY_PRESS, XI_RAW_BUTTON_PRESS])
    }

    fn select_raw(&self, events: &[c_int]) -> bool {
        if self.is_dead() || self.xi_opcode.is_none() {
            return false;
        }
        let Some(xi) = self.libs.xi2.as_ref() else {
            return false;
        };
        let mut mask_bytes = [0u8; 4];
        for &e in events {
            mask_bytes[(e >> 3) as usize] |= 1u8 << (e & 7);
        }
        let mut mask = XIEventMask {
            deviceid: XI_ALL_MASTER_DEVICES,
            mask_len: c_int::try_from(mask_bytes.len()).unwrap_or(4),
            mask: mask_bytes.as_mut_ptr(),
        };
        self.trapped(|| {
            // SAFETY: `mask` points to a live 4-byte bitmask of raw event types; Display is live.
            unsafe { (xi.select_events)(self.d(), self.root, &mut mask, 1) };
        })
    }

    /// Drain pending events on a dedicated Escape-monitor connection and return every `XI_RawKeyPress` keycode.
    pub(crate) fn poll_raw_key_presses(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let Some(xi_opcode) = self.xi_opcode else {
            return out;
        };
        if self.is_dead() {
            return out;
        }
        for _ in 0..256 {
            if self.is_dead() {
                break;
            }
            // SAFETY: live Display.
            if unsafe { (self.x().pending)(self.d()) } <= 0 || self.io_failed() {
                break;
            }
            let mut event = XEvent { words: [0; 24] };
            // SAFETY: `event` is a live 192-byte buffer; the Display is live.
            unsafe { (self.x().next_event)(self.d(), &mut event) };
            if self.io_failed() {
                break;
            }
            // SAFETY: `XEvent` is 8-aligned and starts with `c_int` event type.
            let kind = unsafe { *event.words.as_ptr().cast::<c_int>() };
            if kind == GENERIC_EVENT {
                // SAFETY: `XGenericEventCookie` fits within `XEvent` at offset 0.
                let cookie = unsafe { &mut *event.words.as_mut_ptr().cast::<XGenericEventCookie>() };
                if cookie.extension == xi_opcode && cookie.evtype == XI_RAW_KEY_PRESS {
                    // SAFETY: `cookie` is a `GenericEvent` just dequeued from this live Display.
                    let loaded = unsafe { (self.x().get_event_data)(self.d(), cookie) } != 0;
                    if loaded {
                        if !cookie.data.is_null() {
                            // SAFETY: `XGetEventData` populated `cookie.data` with an `XIRawEvent` for `XI_RawKeyPress`.
                            let raw = unsafe { &*(cookie.data.cast::<XIRawEventHeader>()) };
                            if let Ok(kc) = u8::try_from(raw.detail)
                                && kc != 0
                            {
                                out.push(kc);
                            }
                        }
                        // SAFETY: balances the successful `XGetEventData` call above.
                        unsafe { (self.x().free_event_data)(self.d(), cookie) };
                    }
                }
            }
        }
        out
    }

    /// True if `keycode` is currently held down according to `XQueryKeymap`.
    pub(crate) fn key_is_pressed(&self, keycode: u8) -> bool {
        if keycode == 0 || self.is_dead() {
            return false;
        }
        let mut keys = [0 as c_char; 32];
        // SAFETY: `keys` is a 32-byte buffer as required by `XQueryKeymap`; the Display is live.
        unsafe { (self.x().query_keymap)(self.d(), keys.as_mut_ptr()) };
        if self.io_failed() {
            return false;
        }
        let byte = keys[usize::from(keycode / 8)].to_ne_bytes()[0];
        (byte & (1u8 << (keycode % 8))) != 0
    }

    // -----------------------------------------------------------------------------------------
    // Clipboard / ICCCM Selection helpers
    // -----------------------------------------------------------------------------------------

    /// Create an unmapped 1x1 helper window on the root screen (caller must call `destroy_helper_window`).
    pub(crate) fn create_helper_window_raw(&self) -> Option<Window> {
        if self.is_dead() {
            return None;
        }
        let mut win: Window = 0;
        let clean = self.trapped(|| {
            // SAFETY: live Display and valid root window.
            win = unsafe { (self.x().create_simple_window)(self.d(), self.root, -10, -10, 1, 1, 0, 0, 0) };
        });
        (clean && win != 0).then_some(win)
    }

    pub(crate) fn destroy_helper_window_raw(&self, win: Window) {
        if win == 0 || self.is_dead() {
            return;
        }
        // SAFETY: `win` was created by `create_helper_window_raw` on this live connection.
        unsafe { (self.x().destroy_window)(self.d(), win) };
        self.flush();
    }

    pub(crate) fn primary_is_free(&self) -> bool {
        const XA_PRIMARY: Atom = 1;
        self.selection_owner(XA_PRIMARY) == 0 && !self.is_dead() && !self.io_failed()
    }

    pub(crate) fn selection_owner(&self, selection: Atom) -> Window {
        if selection == 0 || self.is_dead() {
            return 0;
        }
        // SAFETY: live Display.
        let owner = unsafe { (self.x().get_selection_owner)(self.d(), selection) };
        if self.io_failed() { 0 } else { owner }
    }

    pub(crate) fn set_selection_owner(&self, selection: Atom, owner: Window) -> bool {
        if selection == 0 || self.is_dead() {
            return false;
        }
        self.trapped(|| {
            // SAFETY: live Display; `CurrentTime` is 0.
            unsafe { (self.x().set_selection_owner)(self.d(), selection, owner, 0) };
        })
    }

    pub(crate) fn convert_selection(&self, selection: Atom, target: Atom, property: Atom, requestor: Window) -> bool {
        if selection == 0 || target == 0 || property == 0 || requestor == 0 || self.is_dead() {
            return false;
        }
        self.trapped(|| {
            // SAFETY: live Display; `CurrentTime` is 0.
            unsafe { (self.x().convert_selection)(self.d(), selection, target, property, requestor, 0) };
        })
    }

    pub(crate) fn set_property_bytes(&self, w: Window, prop: Atom, ty: Atom, bytes: &[u8]) -> bool {
        if w == 0 || prop == 0 || ty == 0 || self.is_dead() {
            return false;
        }
        let Ok(len) = c_int::try_from(bytes.len()) else { return false };
        self.trapped(|| {
            // SAFETY: `bytes` points to `len` readable bytes; format 8 treats data as `c_uchar`.
            unsafe { (self.x().change_property)(self.d(), w, prop, ty, 8, PROP_MODE_REPLACE, bytes.as_ptr(), len) };
        })
    }

    pub(crate) fn set_property_atoms(&self, w: Window, prop: Atom, atoms: &[Atom]) -> bool {
        if w == 0 || prop == 0 || self.is_dead() {
            return false;
        }
        let Ok(len) = c_int::try_from(atoms.len()) else { return false };
        self.trapped(|| {
            // SAFETY: `atoms` holds `len` `c_ulong` (`Atom`) values; Xlib format-32 expects `c_long`/`c_ulong`.
            unsafe {
                (self.x().change_property)(
                    self.d(),
                    w,
                    prop,
                    XA_ATOM,
                    32,
                    PROP_MODE_REPLACE,
                    atoms.as_ptr().cast(),
                    len,
                );
            }
        })
    }

    pub(crate) fn delete_property(&self, w: Window, prop: Atom) {
        if w == 0 || prop == 0 || self.is_dead() {
            return;
        }
        let _ = self.trapped(|| {
            // SAFETY: live Display.
            unsafe { (self.x().delete_property)(self.d(), w, prop) };
        });
    }

    pub(crate) fn send_selection_notify(
        &self,
        requestor: Window,
        selection: Atom,
        target: Atom,
        property: Atom,
        time: c_ulong,
    ) -> bool {
        if requestor == 0 || self.is_dead() {
            return false;
        }
        let notify = XSelectionEvent {
            kind: SELECTION_NOTIFY,
            serial: 0,
            send_event: 1,
            display: self.d(),
            requestor,
            selection,
            target,
            property,
            time,
        };
        let mut event = XEvent { words: [0; 24] };
        // SAFETY: `XEvent` is 8-aligned and 192 bytes, larger than `XSelectionEvent`.
        unsafe { ptr::write(event.words.as_mut_ptr().cast::<XSelectionEvent>(), notify) };
        self.trapped(|| {
            // SAFETY: `event` is a fully initialized SelectionNotify; the Display is live.
            unsafe { (self.x().send_event)(self.d(), requestor, 0, 0, &mut event) };
        })
    }

    /// Wait up to `timeout` for the next selection event (optionally waking early on `wake_fd`),
    /// still updating redirected-window bookkeeping.
    pub(crate) fn poll_selection_event_with_wake(
        &mut self,
        timeout: Duration,
        wake_fd: c_int,
    ) -> Option<SelectionEvent> {
        let deadline = Instant::now() + timeout;
        loop {
            if self.is_dead() {
                return None;
            }
            // SAFETY: live Display.
            while unsafe { (self.x().pending)(self.d()) } > 0 {
                if self.is_dead() {
                    return None;
                }
                let mut event = XEvent { words: [0; 24] };
                // SAFETY: `event` is a live 192-byte buffer; the Display is live.
                unsafe { (self.x().next_event)(self.d(), &mut event) };
                if self.io_failed() {
                    return None;
                }
                // SAFETY: `event` starts with `c_int` event type.
                let kind = unsafe { *event.words.as_ptr().cast::<c_int>() };
                match kind {
                    SELECTION_NOTIFY => {
                        // SAFETY: `XSelectionEvent` fits in `XEvent`.
                        let ev = unsafe { &*event.words.as_ptr().cast::<XSelectionEvent>() };
                        return Some(SelectionEvent::Notify {
                            requestor: ev.requestor,
                            selection: ev.selection,
                            target: ev.target,
                            property: ev.property,
                        });
                    }
                    SELECTION_REQUEST => {
                        // SAFETY: `XSelectionRequestEvent` fits in `XEvent`.
                        let ev = unsafe { &*event.words.as_ptr().cast::<XSelectionRequestEvent>() };
                        return Some(SelectionEvent::Request {
                            owner: ev.owner,
                            requestor: ev.requestor,
                            selection: ev.selection,
                            target: ev.target,
                            property: ev.property,
                            time: ev.time,
                        });
                    }
                    SELECTION_CLEAR => {
                        // SAFETY: `XSelectionClearEvent` fits in `XEvent`.
                        let ev = unsafe { &*event.words.as_ptr().cast::<XSelectionClearEvent>() };
                        return Some(SelectionEvent::Clear { window: ev.window, selection: ev.selection });
                    }
                    _ => {
                        let _ = self.process_event(&event, None);
                    }
                }
            }
            let remaining = deadline.checked_duration_since(Instant::now())?;
            let wait_ms = c_int::try_from(remaining.as_millis().min(20)).unwrap_or(20).max(1);
            if matches!(self.wait_readable_or_wake(wake_fd, wait_ms), WaitOutcome::Woken | WaitOutcome::Dead) {
                return None;
            }
        }
    }

    pub(crate) fn poll_selection_event(&mut self, timeout: Duration) -> Option<SelectionEvent> {
        self.poll_selection_event_with_wake(timeout, -1)
    }

    pub(crate) fn redirect_state(&self, w: u64) -> Option<Redirect> {
        self.redirected.get(&w).copied()
    }

    pub(crate) fn set_redirect_state(&mut self, w: u64, state: Redirect) {
        self.redirected.insert(w, state);
    }

    /// Remove a destroyed or disappeared window from the composite redirect map.
    pub(crate) fn remove_redirect(&mut self, w: u64) {
        self.redirected.remove(&w);
    }

    /// Prune closed/destroyed windows from `redirected` so the map never grows unboundedly.
    pub(crate) fn prune_redirected(&mut self, live_xids: &HashSet<Window>) {
        if self.redirected.is_empty() || self.is_dead() {
            return;
        }
        let stale: Vec<Window> = self
            .redirected
            .keys()
            .copied()
            .filter(|w| !live_xids.contains(w) && self.attributes(*w).is_none())
            .collect();
        for w in stale {
            self.redirected.remove(&w);
        }
    }

    /// Redirect `w` offscreen (`CompositeRedirectAutomatic`) for this connection's lifetime and watch it for
    /// map/resize/destroy, all of which affect the backing pixmap lifecycle.
    pub(crate) fn redirect(&mut self, w: u64, size: (i32, i32)) -> bool {
        if self.is_dead() {
            return false;
        }
        let Some(comp) = self.libs.composite.as_ref().filter(|_| self.composite) else { return false };
        if self.redirected.len() >= MAX_REDIRECTED_WINDOWS {
            self.refresh_redirects();
            let dead: Vec<Window> = self.redirected.keys().copied().filter(|&k| self.attributes(k).is_none()).collect();
            for k in dead {
                self.redirected.remove(&k);
            }
        }
        let ok = self.trapped(|| {
            // SAFETY: live Display; BadAccess/BadWindow are trapped.
            unsafe { (comp.redirect_window)(self.d(), w, COMPOSITE_REDIRECT_AUTOMATIC) };
            // SAFETY: live Display; selecting StructureNotify on another client's window is permitted.
            unsafe { (self.x().select_input)(self.d(), w, STRUCTURE_NOTIFY_MASK) };
        });
        if ok {
            self.redirected.insert(w, Redirect { size, dirty: false, proven: false });
        } else if last_x_error() == BAD_WINDOW {
            self.redirected.remove(&w);
        }
        ok
    }

    fn process_event(&mut self, event: &XEvent, watch_damage_window: Option<Window>) -> bool {
        // SAFETY: the 192-byte buffer is 8-aligned and starts with `c_int` event type.
        let kind = unsafe { *event.words.as_ptr().cast::<c_int>() };
        if let (Some(base), Some(target)) = (self.damage_event_base, watch_damage_window)
            && kind == base
        {
            // SAFETY: XDamageNotifyEvent fits in the 192-byte aligned XEvent buffer.
            let dmg = unsafe { &*event.words.as_ptr().cast::<XDamageNotifyEvent>() };
            if dmg.drawable == target {
                return true;
            }
        }
        // SAFETY: the buffer is 8-aligned and larger than the shared structure-event prefix.
        let ev = unsafe { &*event.words.as_ptr().cast::<XStructureEvent>() };
        if ev.kind == DESTROY_NOTIFY {
            self.redirected.remove(&ev.window);
            return false;
        }
        if let Some(r) = self.redirected.get_mut(&ev.window) {
            let resized = ev.kind == CONFIGURE_NOTIFY && (ev.width, ev.height) != r.size;
            if ev.kind == MAP_NOTIFY || resized {
                r.dirty = true;
                r.proven = false;
                if resized {
                    r.size = (ev.width, ev.height);
                }
            }
        }
        false
    }

    /// Drain queued events and mark redirected windows whose backing pixmap was reallocated or destroyed.
    pub(crate) fn refresh_redirects(&mut self) {
        if self.is_dead() {
            return;
        }
        for _ in 0..4096 {
            if self.is_dead() {
                break;
            }
            // SAFETY: live Display.
            if unsafe { (self.x().pending)(self.d()) } <= 0 || self.io_failed() {
                break;
            }
            let mut event = XEvent { words: [0; 24] };
            // SAFETY: `event` is a live 192-byte buffer; the Display is live.
            unsafe { (self.x().next_event)(self.d(), &mut event) };
            if self.io_failed() {
                break;
            }
            let _ = self.process_event(&event, None);
        }
    }

    /// True when an EWMH compositing manager (`_NET_WM_CM_S<screen>`) already holds a live offscreen
    /// backing pixmap for `w`'s top-level window (so `w` has been composited offscreen without any
    /// occluder pixel contamination before our own `XCompositeRedirectWindow`).
    pub(crate) fn is_already_composited(&self, w: u64) -> bool {
        if self.is_dead() || !self.composite || self.selection_owner(self.atoms.cm_selection) == 0 {
            return false;
        }
        self.top_level(w).and_then(|top| self.window_pixmap(top)).is_some()
    }

    /// Tell a covered Chromium/Electron window it is visible again: their X11 occlusion tracking hides a
    /// fully obscured window's renderer, which then builds no accessibility tree. A synthetic
    /// `VisibilityNotify(Unobscured)` changes no stacking, focus or pointer.
    pub(crate) fn send_unobscured(&self, w: u64) {
        let vis = XVisibilityEvent {
            kind: VISIBILITY_NOTIFY,
            serial: 0,
            send_event: 1,
            display: self.d(),
            window: w,
            state: VISIBILITY_UNOBSCURED,
        };
        let mut ev = XEvent { words: [0; 24] };
        // SAFETY: `XEvent` is 8-aligned and 192 bytes, larger than `XVisibilityEvent`.
        unsafe { ptr::write(ev.words.as_mut_ptr().cast::<XVisibilityEvent>(), vis) };
        let _ = self.trapped(|| {
            // SAFETY: `ev` is a fully initialized XVisibilityEvent; the Display is live.
            unsafe { (self.x().send_event)(self.d(), w, 0, VISIBILITY_CHANGE_MASK, &mut ev) };
        });
        self.flush();
    }

    fn send_synthetic_expose(&self, w: u64, width: c_int, height: c_int) {
        // Send a synthetic Expose covering the full window (and viewable direct child subwindows for
        // multi-subwindow toolkits) without server-side XClearArea writes.
        let mut expose_targets: Vec<(u64, c_int, c_int)> = vec![(w, width.max(1), height.max(1))];
        if let Some((_, kids)) = self.tree(w) {
            for kid in kids.into_iter().take(8) {
                if let Some(ka) = self.attributes(kid)
                    && ka.map_state == IS_VIEWABLE
                    && ka.class == INPUT_OUTPUT
                {
                    expose_targets.push((kid, ka.width.max(1), ka.height.max(1)));
                }
            }
        }
        for (target_win, tw, th) in expose_targets {
            let exp = XExposeEvent {
                kind: EXPOSE,
                serial: 0,
                send_event: 1,
                display: self.d(),
                window: target_win,
                x: 0,
                y: 0,
                width: tw,
                height: th,
                count: 0,
            };
            let mut expose_ev = XEvent { words: [0; 24] };
            // SAFETY: `XEvent` is 8-aligned and 192 bytes, larger than `XExposeEvent`.
            unsafe { ptr::write(expose_ev.words.as_mut_ptr().cast::<XExposeEvent>(), exp) };
            let _ = self.trapped(|| {
                // SAFETY: `expose_ev` is a fully initialized XExposeEvent; the Display is live.
                unsafe { (self.x().send_event)(self.d(), target_win, 0, EXPOSURE_MASK, &mut expose_ev) };
            });
        }
        self.flush();
    }

    fn wait_for_damage(
        &mut self,
        w: u64,
        damage: XId,
        send_expose_after: Option<Duration>,
        width: c_int,
        height: c_int,
        timeout: Duration,
    ) -> bool {
        let Some(dmg_api) = self.libs.damage.as_ref().filter(|_| self.damage_event_base.is_some()) else {
            return false;
        };
        let start = Instant::now();
        let deadline = start + timeout;
        let expose_at = send_expose_after.map(|d| start + d);
        let mut expose_sent = expose_at.is_none();
        if expose_at == Some(start) {
            self.send_synthetic_expose(w, width, height);
            expose_sent = true;
        }
        let mut damaged = false;
        while !damaged && !self.is_dead() && Instant::now() < deadline {
            if !expose_sent && expose_at.is_some_and(|at| Instant::now() >= at) {
                self.send_synthetic_expose(w, width, height);
                expose_sent = true;
            }
            // SAFETY: live Display.
            while unsafe { (self.x().pending)(self.d()) } > 0 {
                if self.is_dead() {
                    break;
                }
                let mut event = XEvent { words: [0; 24] };
                // SAFETY: `event` is a live 192-byte buffer; the Display is live.
                unsafe { (self.x().next_event)(self.d(), &mut event) };
                if self.io_failed() {
                    break;
                }
                if self.process_event(&event, Some(w)) {
                    damaged = true;
                    break;
                }
            }
            if !damaged && !self.io_failed() {
                let _ = self.wait_readable(10);
            }
        }
        if damaged && !self.is_dead() {
            // Give multi-pass toolkit painters (GTK/Cairo) a brief window to finish flushing the frame.
            let settle = Instant::now() + Duration::from_millis(40);
            while Instant::now() < settle && !self.is_dead() {
                let _ = self.wait_readable(10);
                self.refresh_redirects();
            }
        }
        let _ = self.trapped(|| {
            // SAFETY: `damage` was created on this live Display and destroyed once here.
            unsafe { (dmg_api.destroy)(self.d(), damage) };
        });
        damaged
    }

    /// Atomically redirect `w` offscreen and arm `XDamage` in a single unflushed X11 request batch
    /// before `XSync`, capturing the client's real server-`Expose` repaint (e.g. GTK3/LibreOffice
    /// which repaints in ~10 ms upon redirection and ignores synthetic `send_event == 1` `Expose`).
    /// Returns `Err(())` if redirection itself was rejected by the X server, or `Ok(repainted)`.
    pub(crate) fn redirect_and_prove_repaint(&mut self, w: u64, size: (i32, i32), timeout: Duration) -> Result<bool, ()> {
        if self.is_dead() {
            return Err(());
        }
        let Some(comp) = self.libs.composite.as_ref().filter(|_| self.composite) else { return Err(()) };
        if self.redirected.len() >= MAX_REDIRECTED_WINDOWS {
            self.refresh_redirects();
            let dead: Vec<Window> = self.redirected.keys().copied().filter(|&k| self.attributes(k).is_none()).collect();
            for k in dead {
                self.redirected.remove(&k);
            }
        }
        let dmg_api = self.libs.damage.as_ref().filter(|_| self.damage_event_base.is_some());
        let mut damage: XId = 0;
        let ok = self.trapped(|| {
            // SAFETY: live Display; BadAccess/BadWindow are trapped.
            unsafe { (comp.redirect_window)(self.d(), w, COMPOSITE_REDIRECT_AUTOMATIC) };
            // SAFETY: live Display; selecting StructureNotify on another client's window is permitted.
            unsafe { (self.x().select_input)(self.d(), w, STRUCTURE_NOTIFY_MASK) };
            if let Some(dmg) = dmg_api {
                // SAFETY: live Display; pipelined immediately after redirect BEFORE XSync so the
                // client's real server-Expose repaint cannot beat XDamageCreate.
                damage = unsafe { (dmg.create)(self.d(), w, XDAMAGE_REPORT_RAW_RECTANGLES) };
                if damage != 0 {
                    // SAFETY: `damage` was just created on this live Display; `0` = None region.
                    unsafe { (dmg.subtract)(self.d(), damage, 0, 0) };
                }
            }
        });
        if !ok {
            if last_x_error() == BAD_WINDOW {
                self.redirected.remove(&w);
            }
            return Err(());
        }
        self.redirected.insert(w, Redirect { size, dirty: false, proven: false });
        if damage == 0 {
            return Ok(false);
        }
        // Drain queued events after XSync while counting DamageNotify events for `w`:
        // XDamageCreate emits at most 1 initial event; a 2nd event already proves a live client paint!
        let mut initial_damage_seen = 0usize;
        for _ in 0..4096 {
            if self.is_dead() {
                break;
            }
            // SAFETY: live Display.
            if unsafe { (self.x().pending)(self.d()) } <= 0 || self.io_failed() {
                break;
            }
            let mut event = XEvent { words: [0; 24] };
            // SAFETY: `event` is a live 192-byte buffer; the Display is live.
            unsafe { (self.x().next_event)(self.d(), &mut event) };
            if self.io_failed() {
                break;
            }
            if self.process_event(&event, Some(w)) {
                initial_damage_seen += 1;
            }
        }
        if initial_damage_seen >= 2 {
            // Client already repainted before XSync returned; settle briefly and destroy `damage`.
            if !self.is_dead() {
                let settle = Instant::now() + Duration::from_millis(40);
                while Instant::now() < settle && !self.is_dead() {
                    let _ = self.wait_readable(10);
                    self.refresh_redirects();
                }
            }
            if let Some(dmg) = dmg_api {
                let _ = self.trapped(|| {
                    // SAFETY: `damage` was created on this live Display and destroyed once here.
                    unsafe { (dmg.destroy)(self.d(), damage) };
                });
            }
            return Ok(true);
        }
        Ok(self.wait_for_damage(w, damage, Some(Duration::from_millis(150)), size.0, size.1, timeout))
    }

    /// Trigger a client repaint (synthetic `Expose`) and wait up to `timeout` for XDamage to confirm
    /// the client actually painted into `w`'s backing pixmap (subtracting the initial non-empty damage
    /// created by `XDamageCreate` first so stale pre-redirect pixels never false-trigger).
    pub(crate) fn prove_repaint(&mut self, w: u64, timeout: Duration) -> bool {
        if self.is_dead() {
            return false;
        }
        let Some(dmg_api) = self.libs.damage.as_ref().filter(|_| self.damage_event_base.is_some()) else {
            return false;
        };
        let Some(attrs) = self.attributes(w) else {
            self.redirected.remove(&w);
            return false;
        };
        let mut damage: XId = 0;
        let created = self.trapped(|| {
            // SAFETY: live Display; BadDrawable/BadMatch are trapped.
            damage = unsafe { (dmg_api.create)(self.d(), w, XDAMAGE_REPORT_NON_EMPTY) };
        });
        if !created || damage == 0 {
            if last_x_error() == BAD_WINDOW {
                self.redirected.remove(&w);
            }
            return false;
        }
        // Clear initial non-empty damage from XDamageCreate and drain its initial event BEFORE Expose.
        let _ = self.trapped(|| {
            // SAFETY: `damage` is a live XDamage handle on this Display; `0` = None region.
            unsafe { (dmg_api.subtract)(self.d(), damage, 0, 0) };
        });
        self.refresh_redirects();
        self.wait_for_damage(w, damage, Some(Duration::ZERO), attrs.width, attrs.height, timeout)
    }

    /// Temporarily redirect an overlay window (`XCompositeRedirectWindow(..., RedirectAutomatic)`)
    /// so `window_pixmap` succeeds even on uncomposited WMs (e.g. `xfwm4 --compositor=off`).
    /// Unredirects cleanly on drop when this connection did not already track a redirect for `w`.
    pub(crate) fn redirect_overlay_temp(&self, w: u64) -> Option<TempOverlayRedirectGuard<'_>> {
        if self.is_dead() {
            return None;
        }
        let comp = self.libs.composite.as_ref().filter(|_| self.composite)?;
        let should_unredirect = !self.redirected.contains_key(&w);
        let ok = self.trapped(|| {
            // SAFETY: live Display; BadWindow/BadAccess are trapped.
            unsafe { (comp.redirect_window)(self.d(), w, COMPOSITE_REDIRECT_AUTOMATIC) };
        });
        ok.then_some(TempOverlayRedirectGuard { conn: self, window: w, should_unredirect })
    }

    /// Name the composite backing pixmap of `w` (fails with BadMatch when `w` is not redirected).
    pub(crate) fn window_pixmap(&self, w: u64) -> Option<PixmapGuard<'_>> {
        if self.is_dead() {
            return None;
        }
        let comp = self.libs.composite.as_ref().filter(|_| self.composite)?;
        let mut pixmap = 0;
        // SAFETY: live Display; BadMatch is trapped and the bogus XID is then never used.
        let clean = self.trapped(|| pixmap = unsafe { (comp.name_window_pixmap)(self.d(), w) });
        (clean && pixmap != 0).then_some(PixmapGuard { conn: self, pixmap })
    }

    /// Read `width x height` pixels at `(x, y)` of `drawable` as RGB8, decoding with `visual_of`'s masks
    /// when the image carries none (pixmaps have no visual).
    pub(crate) fn read_rgb(
        &self,
        drawable: u64,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        visual_of: u64,
    ) -> Result<Vec<u8>, String> {
        if self.is_dead() {
            return Err("X11 display connection lost".to_string());
        }
        // SAFETY: live Display; out-of-bounds requests return null (BadMatch, trapped).
        let raw = unsafe { (self.x().get_image)(self.d(), drawable, x, y, width, height, ALL_PLANES, Z_PIXMAP) };
        if self.io_failed() {
            return Err("X11 display connection lost during XGetImage".to_string());
        }
        let image =
            ImageGuard(NonNull::new(raw).ok_or_else(|| format!("XGetImage failed (X error {})", last_x_error()))?);
        // SAFETY: `image` owns a live XImage returned by XGetImage.
        let img = unsafe { image.0.as_ref() };
        let masks = if img.red_mask != 0 { Some((img.red_mask, img.green_mask, img.blue_mask)) } else { None };
        let (red, green, blue) =
            masks.or_else(|| self.visual_masks(visual_of)).ok_or("window visual is not TrueColor")?;
        let (w, h, stride) = (
            usize::try_from(img.width).map_err(|_| "negative image width")?,
            usize::try_from(img.height).map_err(|_| "negative image height")?,
            usize::try_from(img.bytes_per_line).map_err(|_| "negative stride")?,
        );
        if img.format != Z_PIXMAP || img.data.is_null() {
            return Err("XGetImage returned a non-ZPixmap image".to_string());
        }
        let format = PixelFormat {
            bits_per_pixel: u32::try_from(img.bits_per_pixel).unwrap_or(0),
            bytes_per_line: stride,
            msb_first: img.byte_order == MSB_FIRST,
            red_mask: red,
            green_mask: green,
            blue_mask: blue,
        };
        // SAFETY: a ZPixmap XImage owns `bytes_per_line * height` bytes at `data` until destroyed.
        let data = unsafe { std::slice::from_raw_parts(img.data.cast::<u8>(), stride.saturating_mul(h)) };
        decode_zpixmap_rgb(data, w, h, &format).ok_or_else(|| format!("unsupported pixel layout {format:?}"))
    }
}

/// Prefer `res_name` over `res_class` when `res_class` is less specific (a generic runtime,
/// multi-app suite wrapper `soffice`/`soffice.bin`, or `libreoffice-startcenter`), or when
/// `res_name` is a hyphenated component of `res_class` (e.g. `("libreoffice-calc", "libreoffice")`).
pub(super) fn choose_wm_class_name(instance: Option<String>, class: Option<String>) -> Option<String> {
    let rank = |s: &str| {
        if super::identity::is_generic_runtime(s) {
            0u8
        } else {
            match s.to_ascii_lowercase().as_str() {
                "soffice" | "soffice.bin" | "vclsalframe" | "vclsalframe.documentwindow" => 1,
                "libreoffice-startcenter" | "libreoffice" => 2,
                _ => 3,
            }
        }
    };
    match (class, instance) {
        (Some(c), Some(i))
            if rank(&i) > rank(&c)
                || (rank(&i) >= 3 && i.to_ascii_lowercase().starts_with(&format!("{}-", c.to_ascii_lowercase()))) =>
        {
            Some(i)
        }
        (Some(c), _) => Some(c),
        (None, i) => i,
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FocusOwnership {
    pub(crate) focus_within_target: bool,
    pub(crate) active_matches_target: bool,
    pub(crate) focus_pid: Option<u32>,
    pub(crate) focus_top_pid: Option<u32>,
    pub(crate) focus_transient_owner_pid: Option<u32>,
    pub(crate) focus_top_override_redirect: bool,
}

/// Pure focus-ownership predicate rejecting any foreign PID while allowing same-PID windows and
/// PID-less transient or override-redirect popups while the target window is active.
pub(crate) fn focus_is_owned_by_target(info: FocusOwnership, target_pid: u32) -> bool {
    if info.focus_within_target {
        return true;
    }
    if !info.active_matches_target {
        return false;
    }
    match info.focus_pid.or(info.focus_top_pid) {
        Some(p) => p == target_pid,
        None => {
            info.focus_transient_owner_pid.is_none_or(|p| p == target_pid)
                && (info.focus_transient_owner_pid == Some(target_pid) || info.focus_top_override_redirect)
        }
    }
}

#[cfg(test)]
pub(super) mod test_xvfb {
    use std::io::{BufRead, BufReader};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::process::{Child, Command, Stdio};

    pub(in crate::platform::linux) struct EphemeralXvfb {
        child: Child,
        pub display: String,
    }

    impl EphemeralXvfb {
        pub(in crate::platform::linux) fn start(composite: bool) -> Option<Self> {
            let mut fds = [-1 as libc::c_int; 2];
            // SAFETY: valid 2-element array for pipe().
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 { return None; }
            // SAFETY: pipe() returned two valid owned fds.
            let (read_end, write_end) = unsafe { (std::fs::File::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
            let ext = if composite { "+extension" } else { "-extension" };
            let child = Command::new("Xvfb")
                .args(["-displayfd", &write_end.as_raw_fd().to_string(), "-screen", "0", "640x480x24", "-ac", "-nolisten", "tcp", ext, "Composite"])
                .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
                .spawn().ok()?;
            drop(write_end);
            let mut buf = String::new();
            BufReader::new(read_end).read_line(&mut buf).ok()?;
            let num = buf.trim();
            (!num.is_empty()).then(|| Self { child, display: format!(":{num}") })
        }
    }

    impl Drop for EphemeralXvfb {
        fn drop(&mut self) {
            drop(self.child.kill());
            drop(self.child.wait());
        }
    }
}

#[cfg(test)]
impl XConn {
    pub(super) fn create_colored_window(&self, x: i32, y: i32, w: u32, h: u32, rgb: u32) -> Window {
        // SAFETY: live Display and root window.
        let win = unsafe { (self.x().create_simple_window)(self.d(), self.root, x, y, w, h, 0, 0, rgb as c_ulong) };
        // SAFETY: live Display and valid window.
        unsafe { (self.x().map_window)(self.d(), win) };
        self.sync();
        win
    }

    pub(super) fn destroy_test_window(&self, w: Window) {
        // SAFETY: live Display.
        unsafe { (self.x().destroy_window)(self.d(), w) };
        self.sync();
    }

    pub(super) fn set_active_window_prop(&self, w: Window) {
        let bytes = w.to_ne_bytes();
        // SAFETY: live Display and valid 32-bit XA_WINDOW property value.
        unsafe { (self.x().change_property)(self.d(), self.root, self.atoms.active, XA_WINDOW, 32, PROP_MODE_REPLACE, bytes.as_ptr(), 1) };
        self.sync();
    }

    pub(super) fn pid_query_count(&self) -> u64 { self.pid_queries.get() }
}

#[cfg(test)]
mod tests {
    use super::test_xvfb::EphemeralXvfb;
    use super::{FocusOwnership, XConn, focus_is_owned_by_target};
    use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
    use std::thread;

    #[test]
    fn focus_ownership_allows_same_pid_and_pidless_popups_but_rejects_foreign_pids() {
        let active = FocusOwnership { active_matches_target: true, ..FocusOwnership::default() };
        assert!(focus_is_owned_by_target(FocusOwnership { focus_within_target: true, ..FocusOwnership::default() }, 42));
        assert!(focus_is_owned_by_target(FocusOwnership { focus_top_pid: Some(42), ..active }, 42));
        assert!(focus_is_owned_by_target(FocusOwnership { focus_pid: Some(42), focus_top_pid: Some(999), ..active }, 42));
        assert!(focus_is_owned_by_target(FocusOwnership { focus_top_override_redirect: true, ..active }, 42));
        assert!(focus_is_owned_by_target(FocusOwnership { focus_transient_owner_pid: Some(42), ..active }, 42));
        assert!(!focus_is_owned_by_target(FocusOwnership { focus_top_override_redirect: true, ..FocusOwnership::default() }, 42));
        assert!(!focus_is_owned_by_target(active, 42));
        assert!(!focus_is_owned_by_target(FocusOwnership { focus_top_pid: Some(77), focus_top_override_redirect: true, ..active }, 42));
        assert!(!focus_is_owned_by_target(FocusOwnership { focus_pid: Some(77), focus_transient_owner_pid: Some(42), ..active }, 42));
        assert!(!focus_is_owned_by_target(FocusOwnership { focus_transient_owner_pid: Some(77), focus_top_override_redirect: true, ..active }, 42));
    }

    #[test]
    fn concurrent_bad_window_errors_on_other_xconn_do_not_poison_trapped_calls() -> Result<(), String> {
        let Some(xvfb) = EphemeralXvfb::start(true) else { return Ok(()) };
        let (conn1, conn2) = (XConn::open(&xvfb.display, true)?, XConn::open(&xvfb.display, true)?);
        let live_w = conn1.create_colored_window(10, 10, 60, 60, 0x00ff_0000);
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = Arc::clone(&stop);
        let flood = thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                // SAFETY: intentionally sends an invalid window XID on conn2 to trigger BadWindow.
                let _ = conn2.trapped(|| unsafe { (conn2.x().select_input)(conn2.d(), 0x7fff_ffff, 0); });
            }
        });
        // SAFETY: valid live window on conn1.
        let false_failures = (0..300).filter(|_| !conn1.trapped(|| unsafe { (conn1.x().select_input)(conn1.d(), live_w, 0); })).count();
        stop.store(true, Ordering::Relaxed);
        flood.join().map_err(|_| "flood thread panicked".to_string())?;
        conn1.destroy_test_window(live_w);
        assert_eq!(false_failures, 0, "conn2 BadWindow flood poisoned conn1.trapped() {false_failures} times");
        Ok(())
    }

    #[test]
    fn window_pid_caches_repeated_lookups_and_evicts_destroyed_windows() -> Result<(), String> {
        let Some(xvfb) = EphemeralXvfb::start(true) else { return Ok(()) };
        let conn = XConn::open(&xvfb.display, true)?;
        let w = conn.create_colored_window(10, 10, 60, 60, 0x0000_ff00);
        for _ in 0..25 { assert_eq!(conn.window_pid(w), Some(std::process::id())); }
        assert_eq!(conn.pid_query_count(), 1, "expected cached window_pid to query X server once");
        conn.destroy_test_window(w);
        assert!(conn.geometry(w).is_none());
        let _ = conn.window_pid(w);
        assert!(conn.pid_query_count() >= 2, "expected window_pid to re-query after window eviction");
        Ok(())
    }
}
