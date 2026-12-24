//! AT-SPI2 over cached `zbus::blocking` connections: bounded accessors, live state sets,
//! `org.a11y.atspi.Cache.GetItems` batching with automatic fallback, cycle-safe deadline-enforced
//! tree walk, persistent per-window element ID tables, and surface search.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::ErrorKind;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use zbus::blocking::Connection;
use zbus::zvariant::{DynamicType, OwnedObjectPath, OwnedValue, Type};

use crate::policy::{is_password_node, is_sensitive_field_label, is_text_input_role, plain_label};
use crate::protocol::{ObserveSurface, Rect};
use crate::tree::{AxFlags, AxNode};

/// Method timeout for session/system D-Bus queries (lock screen, desktop portals, bus discovery).
pub(super) const SESSION_DBUS_TIMEOUT: Duration = Duration::from_millis(150);
/// Method timeout for AT-SPI2 accessibility bus calls.
pub(super) const ATSPI_DBUS_TIMEOUT: Duration = Duration::from_millis(800);
/// Cooldown after a failed bus connect so headless containers never thrash on missing sockets.
const CONNECT_RETRY_BACKOFF: Duration = Duration::from_secs(5);
/// Maximum number of `Cache.GetItems` entries indexed before falling back to bounded live walking.
pub const MAX_CACHE_ITEMS: usize = 4_096;
/// Upper bound on raw serialized `Cache.GetItems` reply body bytes before skipping cache indexing.
const MAX_CACHE_BODY_BYTES: usize = 2 * 1024 * 1024;
/// `ATSPI_ROLE_PASSWORD_TEXT` numeric ordinal from `atspi-constants.h`.
pub const ROLE_PASSWORD_TEXT: u32 = 40;

const REGISTRY_BUS: &str = "org.a11y.atspi.Registry";
pub(super) const ROOT_PATH: &str = "/org/a11y/atspi/accessible/root";
const CACHE_PATH: &str = "/org/a11y/atspi/cache";
const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const CACHE_IFACE: &str = "org.a11y.atspi.Cache";
const NULL_PATH: &str = "/org/a11y/atspi/null";
const MAX_NODES: usize = 1_500;
const MAX_DEPTH: usize = 48;
const MAX_CHILDREN: usize = 256;
const MAX_SEARCH_NODES: usize = 600;
pub const MAX_PERSISTENT_IDS_PER_WINDOW: usize = 1_500;
pub const HARD_MAX_PERSISTENT_IDS_PER_WINDOW: usize = MAX_PERSISTENT_IDS_PER_WINDOW * 2;

/// `AtspiStateType` bit positions from at-spi2-core `atspi-constants.h` (`GetState` packs them into `au`).
pub mod state {
    pub const ACTIVE: u32 = 1;
    pub const CHECKED: u32 = 4;
    pub const DEFUNCT: u32 = 6;
    pub const EDITABLE: u32 = 7;
    pub const ENABLED: u32 = 8;
    pub const EXPANDABLE: u32 = 9;
    pub const EXPANDED: u32 = 10;
    pub const FOCUSABLE: u32 = 11;
    pub const FOCUSED: u32 = 12;
    pub const HORIZONTAL: u32 = 14;
    pub const ICONIFIED: u32 = 15;
    pub const MODAL: u32 = 16;
    pub const MULTI_LINE: u32 = 17;
    pub const SELECTABLE: u32 = 22;
    pub const SELECTED: u32 = 23;
    pub const SENSITIVE: u32 = 24;
    pub const SHOWING: u32 = 25;
    pub const STALE: u32 = 27;
    pub const TRANSIENT: u32 = 28;
    pub const VERTICAL: u32 = 29;
    pub const VISIBLE: u32 = 30;
    pub const MANAGES_DESCENDANTS: u32 = 31;
    pub const INDETERMINATE: u32 = 32;
    pub const CHECKABLE: u32 = 41;
    pub const READ_ONLY: u32 = 43;
}

/// Decide whether setting `org.a11y.Status.ScreenReaderEnabled = true` is allowed for this session.
///
/// Always keeps `org.a11y.Status.IsEnabled = true` separately, and NEVER flips
/// `ScreenReaderEnabled = true` on non-headless real desktop sessions (avoiding launching Orca on
/// GNOME, `trycua/cua#7600`) unless explicitly opted in via `COMPUTAH_LINUX_SCREEN_READER=1`.
#[must_use]
pub fn should_enable_screen_reader_for_session(
    is_headless_virtual: bool,
    xdg_current_desktop: Option<&str>,
    explicit_opt_in: bool,
) -> bool {
    if explicit_opt_in {
        return true;
    }
    if !is_headless_virtual {
        return false;
    }
    crate::platform::planner::should_enable_linux_screen_reader(xdg_current_desktop, false)
}

/// Decoded 64-bit AT-SPI2 state set.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StateSet(pub u64);

impl StateSet {
    #[must_use]
    pub fn from_words(words: &[u32]) -> Self {
        let lo = words.first().copied().map_or(0, u64::from);
        let hi = words.get(1).copied().map_or(0, u64::from);
        Self(lo | (hi << 32))
    }

    #[must_use]
    pub fn has(self, bit: u32) -> bool {
        bit < 64 && self.0 & (1 << bit) != 0
    }

    /// Tri-state checked value: `None` when mixed/indeterminate or when the node is not checkable.
    #[must_use]
    pub fn checked(self, role: &str) -> Option<bool> {
        if self.has(state::INDETERMINATE) || !(self.has(state::CHECKABLE) || is_checkable_role(role)) {
            return None;
        }
        Some(self.has(state::CHECKED))
    }

    #[must_use]
    pub fn expanded(self) -> Option<bool> {
        self.has(state::EXPANDABLE).then_some(self.has(state::EXPANDED))
    }
}

/// AT-SPI2 role names whose primary action toggles a checked state.
#[must_use]
pub fn is_checkable_role(role: &str) -> bool {
    matches!(
        role.trim().to_ascii_lowercase().as_str(),
        "check box" | "check menu item" | "radio button" | "radio menu item" | "toggle button" | "switch"
    )
}

/// One AT-SPI2 accessible object `(bus name, object path)`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Obj {
    pub bus: String,
    pub path: String,
}

impl Obj {
    pub(super) fn new(bus: impl Into<String>, path: impl Into<String>) -> Self {
        Self { bus: bus.into(), path: path.into() }
    }
}

/// Snapshot-retained handle to one walked node.
#[derive(Clone, Debug)]
pub(super) struct AtSpiRef {
    pub obj: Obj,
    pub role: String,
    pub label: String,
    pub bounds: Option<Rect>,
    pub is_password: bool,
    pub sheet_cell: bool,
    pub supports_action: bool,
    pub supports_editable: bool,
}

/// True when a `zbus::Error` represents an ordinary reply timeout (which must NOT evict a healthy
/// D-Bus connection, though callers like screen-lock checks must still treat it as unverified).
pub(super) fn is_timeout_error(err: &zbus::Error) -> bool {
    match err {
        zbus::Error::InputOutput(io) => io.kind() == ErrorKind::TimedOut,
        zbus::Error::MethodError(name, _, _) => {
            matches!(name.as_str(), "org.freedesktop.DBus.Error.NoReply" | "org.freedesktop.DBus.Error.Timeout")
        }
        _ => false,
    }
}

/// True when a `zbus::Error` indicates the underlying D-Bus transport/connection actually broke
/// (distinct from an ordinary reply timeout or remote method error) and should be evicted.
pub(super) fn is_transport_error(err: &zbus::Error) -> bool {
    match err {
        zbus::Error::InputOutput(io) => io.kind() != ErrorKind::TimedOut,
        zbus::Error::Handshake(_) | zbus::Error::ExcessData => true,
        _ => false,
    }
}

/// Incremented whenever any AT-SPI2 D-Bus call hits a transport disconnect so cached connections
/// and discovered AT-SPI2 bus addresses are evicted and rediscovered lazily.
static A11Y_TRANSPORT_ERR_SEQ: AtomicU64 = AtomicU64::new(0);

/// Short cooldown for AT-SPI2 peers whose D-Bus endpoints time out repeatedly (e.g. apps that
/// registered an ATK bridge without activating renderer accessibility), preventing 8×800 ms stalls.
const UNRESPONSIVE_BUS_COOLDOWN: Duration = Duration::from_secs(5);
const MAX_TRACKED_UNRESPONSIVE_BUSES: usize = 128;

#[derive(Default)]
struct BusHealth {
    consecutive_timeouts: u8,
    cooldown_until: Option<Instant>,
}

fn unresponsive_buses() -> &'static Mutex<HashMap<String, BusHealth>> {
    static MAP: OnceLock<Mutex<HashMap<String, BusHealth>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn is_system_bus_peer(bus: &str) -> bool {
    bus == REGISTRY_BUS || bus == "org.freedesktop.DBus" || bus == "org.a11y.Bus"
}

fn bus_in_cooldown(bus: &str) -> bool {
    if is_system_bus_peer(bus) {
        return false;
    }
    let Ok(guard) = unresponsive_buses().lock() else { return false };
    guard.get(bus).and_then(|h| h.cooldown_until).is_some_and(|until| Instant::now() < until)
}

fn note_bus_ok(bus: &str) {
    if is_system_bus_peer(bus) {
        return;
    }
    if let Ok(mut guard) = unresponsive_buses().lock() {
        guard.remove(bus);
    }
}

fn note_bus_timeout(bus: &str, path: &str, method: &str) {
    if is_system_bus_peer(bus) || method == "GetItems" {
        return;
    }
    if let Ok(mut guard) = unresponsive_buses().lock() {
        let now = Instant::now();
        if guard.len() >= MAX_TRACKED_UNRESPONSIVE_BUSES {
            guard.retain(|_, h| h.cooldown_until.is_some_and(|u| u > now));
        }
        let entry = guard.entry(bus.to_string()).or_default();
        entry.consecutive_timeouts = entry.consecutive_timeouts.saturating_add(1);
        let root_children_stall = path == ROOT_PATH && method == "GetChildren";
        if root_children_stall || entry.consecutive_timeouts >= 2 {
            entry.cooldown_until = Some(now + UNRESPONSIVE_BUS_COOLDOWN);
        }
    }
}

#[derive(Default)]
struct CachedBusSlot {
    conn: Option<Connection>,
    last_failed: Option<Instant>,
    err_seq: u64,
    generation: u64,
}

/// Persistent cached `zbus::blocking::Connection` pool (session, system, and AT-SPI2) with strict
/// explicit `method_timeout`, lock-free deadline-bounded connect/auth, and lazy reconnect + address
/// rediscovery on actual transport disconnects.
pub(super) struct DbusPool {
    session: Mutex<CachedBusSlot>,
    session_connecting: Arc<AtomicBool>,
    system: Mutex<CachedBusSlot>,
    system_connecting: Arc<AtomicBool>,
    env_a11y_address: Option<String>,
    allow_screen_reader: bool,
    a11y_status_confirmed: AtomicBool,
    last_a11y_status_attempt: Mutex<Option<Instant>>,
    flipped_a11y_props: Mutex<Vec<&'static str>>,
    a11y_address: Mutex<Option<String>>,
    a11y_addr_err_seq: AtomicU64,
    a11y: Mutex<CachedBusSlot>,
    a11y_connecting: Arc<AtomicBool>,
}

/// Run a synchronous D-Bus connect/auth closure on a bounded helper thread so a stalled/wedged bus
/// socket can never block the caller past `timeout` or hold a pool mutex across I/O.
fn connect_with_timeout(
    in_flight: &Arc<AtomicBool>,
    timeout: Duration,
    connect: impl FnOnce() -> Result<Connection, String> + Send + 'static,
) -> Result<Connection, String> {
    if timeout.is_zero() {
        return Err("D-Bus connect deadline already elapsed".to_string());
    }
    if in_flight.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err() {
        return Err("D-Bus connection attempt already in flight on a stalled bus".to_string());
    }
    let flag = Arc::clone(in_flight);
    let (tx, rx) = mpsc::sync_channel(1);
    let spawned = thread::Builder::new().name("computah-dbus-conn".to_string()).spawn(move || {
        let res = connect();
        flag.store(false, Ordering::Release);
        drop(tx.send(res));
    });
    if let Err(err) = spawned {
        in_flight.store(false, Ordering::Release);
        return Err(format!("failed to spawn D-Bus connect helper: {err}"));
    }
    match rx.recv_timeout(timeout) {
        Ok(res) => res,
        Err(mpsc::RecvTimeoutError::Timeout) => Err(format!("D-Bus connect/auth timed out after {timeout:?}")),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err("D-Bus connect helper exited unexpectedly".to_string()),
    }
}

/// Public helper for unit-testing bounded D-Bus connect/auth deadlines against a stalled socket.
pub fn probe_dbus_address_bounded(addr: &str, timeout: Duration) -> Result<(), String> {
    let owned = addr.to_string();
    let flag = Arc::new(AtomicBool::new(false));
    connect_with_timeout(&flag, timeout, move || {
        zbus::blocking::connection::Builder::address(owned.as_str())
            .map_err(|err| format!("invalid D-Bus address: {err}"))?
            .method_timeout(timeout)
            .build()
            .map_err(|err| format!("failed to connect to D-Bus: {err}"))
    })
    .map(|_| ())
}

impl DbusPool {
    pub(super) fn new(initial_a11y_address: Option<String>, allow_screen_reader: bool) -> Self {
        let env_addr = initial_a11y_address.filter(|s| !s.trim().is_empty());
        Self {
            session: Mutex::new(CachedBusSlot::default()),
            session_connecting: Arc::new(AtomicBool::new(false)),
            system: Mutex::new(CachedBusSlot::default()),
            system_connecting: Arc::new(AtomicBool::new(false)),
            env_a11y_address: env_addr.clone(),
            allow_screen_reader,
            a11y_status_confirmed: AtomicBool::new(false),
            last_a11y_status_attempt: Mutex::new(None),
            flipped_a11y_props: Mutex::new(Vec::new()),
            a11y_address: Mutex::new(env_addr),
            a11y_addr_err_seq: AtomicU64::new(A11Y_TRANSPORT_ERR_SEQ.load(Ordering::Acquire)),
            a11y: Mutex::new(CachedBusSlot::default()),
            a11y_connecting: Arc::new(AtomicBool::new(false)),
        }
    }

    fn get_or_connect(
        slot: &Mutex<CachedBusSlot>,
        in_flight: &Arc<AtomicBool>,
        current_err_seq: u64,
        connect_timeout: Duration,
        connect: impl FnOnce() -> Result<Connection, String> + Send + 'static,
    ) -> Result<Connection, String> {
        let start_gen = {
            let mut guard = slot.lock().map_err(|_| "D-Bus connection cache lock poisoned".to_string())?;
            if guard.conn.is_some() && guard.err_seq != current_err_seq {
                guard.conn = None;
                guard.last_failed = None;
                guard.generation = guard.generation.wrapping_add(1);
            }
            if let Some(conn) = &guard.conn {
                return Ok(conn.clone());
            }
            if let Some(failed_at) = guard.last_failed
                && failed_at.elapsed() < CONNECT_RETRY_BACKOFF
            {
                return Err("D-Bus connection recently failed; backing off".to_string());
            }
            guard.generation
        };

        // Never hold `slot` mutex across synchronous connect/auth I/O.
        let outcome = connect_with_timeout(in_flight, connect_timeout, connect);

        let mut guard = slot.lock().map_err(|_| "D-Bus connection cache lock poisoned".to_string())?;
        match outcome {
            Ok(conn) => {
                if guard.generation == start_gen && guard.conn.is_none() {
                    guard.last_failed = None;
                    guard.err_seq = current_err_seq;
                    guard.conn = Some(conn.clone());
                }
                Ok(conn)
            }
            Err(err) => {
                if guard.generation == start_gen {
                    guard.last_failed = Some(Instant::now());
                }
                Err(err)
            }
        }
    }

    fn invalidate(slot: &Mutex<CachedBusSlot>) {
        if let Ok(mut guard) = slot.lock() {
            guard.conn = None;
            guard.last_failed = None;
            guard.generation = guard.generation.wrapping_add(1);
        }
    }

    pub(super) fn session_within(&self, timeout: Duration) -> Result<Connection, String> {
        Self::get_or_connect(&self.session, &self.session_connecting, 0, timeout, || {
            zbus::blocking::connection::Builder::session()
                .map_err(|err| format!("failed to build session D-Bus connection: {err}"))?
                .max_queued(16)
                .method_timeout(SESSION_DBUS_TIMEOUT)
                .build()
                .map_err(|err| format!("failed to connect to session D-Bus: {err}"))
        })
    }

    pub(super) fn session(&self) -> Result<Connection, String> {
        self.session_within(SESSION_DBUS_TIMEOUT)
    }

    pub(super) fn system_within(&self, timeout: Duration) -> Result<Connection, String> {
        Self::get_or_connect(&self.system, &self.system_connecting, 0, timeout, || {
            zbus::blocking::connection::Builder::system()
                .map_err(|err| format!("failed to build system D-Bus connection: {err}"))?
                .max_queued(16)
                .method_timeout(SESSION_DBUS_TIMEOUT)
                .build()
                .map_err(|err| format!("failed to connect to system D-Bus: {err}"))
        })
    }

    pub(super) fn invalidate_session(&self) {
        Self::invalidate(&self.session);
    }

    pub(super) fn invalidate_system(&self) {
        Self::invalidate(&self.system);
    }

    fn sync_a11y_disconnect_state(&self) -> u64 {
        let seq = A11Y_TRANSPORT_ERR_SEQ.load(Ordering::Acquire);
        if self.a11y_addr_err_seq.swap(seq, Ordering::AcqRel) != seq {
            // Actual AT-SPI2 transport disconnect: clear cached address so a restarted bus is rediscovered.
            if let Ok(mut guard) = self.a11y_address.lock() {
                *guard = None;
            }
        }
        seq
    }

    /// Lazily enable `org.a11y.Status.IsEnabled` (and `ScreenReaderEnabled` only on desktops where
    /// doing so does not auto-launch Orca) on first AT-SPI2 use. `IsEnabled` stays on: the bus launcher
    /// stores it as the `toolkit-accessibility` setting, and Chromium/Electron read that only at startup,
    /// so turning it back off would leave every app started later with no accessibility tree at all.
    /// A flipped `ScreenReaderEnabled` is recorded so `restore_a11y_status()` reverts it on exit.
    /// Retries cleanly after a short backoff if cold D-Bus activation timed out on the first call.
    pub(super) fn ensure_a11y_enabled(&self) {
        if self.a11y_status_confirmed.load(Ordering::Acquire) {
            return;
        }
        {
            let Ok(mut last) = self.last_a11y_status_attempt.lock() else { return };
            if last.is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
                return;
            }
            *last = Some(Instant::now());
        }
        let Ok(session) = self.session_within(ATSPI_DBUS_TIMEOUT) else {
            return;
        };
        let props: &[&'static str] =
            if self.allow_screen_reader { &["IsEnabled", "ScreenReaderEnabled"] } else { &["IsEnabled"] };
        let mut all_ok = true;
        for &prop_name in props {
            let mut prop_ok = false;
            for attempt in 0..2 {
                let get_res = session.call_method(
                    Some("org.a11y.Bus"),
                    "/org/a11y/bus",
                    Some("org.freedesktop.DBus.Properties"),
                    "Get",
                    &("org.a11y.Status", prop_name),
                );
                let already_enabled = match get_res {
                    Ok(reply) => reply
                        .body()
                        .deserialize::<zbus::zvariant::OwnedValue>()
                        .ok()
                        .and_then(|val| bool::try_from(val).ok())
                        .unwrap_or(false),
                    Err(err) if is_transport_error(&err) => {
                        self.invalidate_session();
                        return;
                    }
                    Err(err) if is_timeout_error(&err) && attempt == 0 => {
                        thread::sleep(Duration::from_millis(80));
                        continue;
                    }
                    Err(_) => false,
                };
                if already_enabled {
                    prop_ok = true;
                    break;
                }
                match session.call_method(
                    Some("org.a11y.Bus"),
                    "/org/a11y/bus",
                    Some("org.freedesktop.DBus.Properties"),
                    "Set",
                    &("org.a11y.Status", prop_name, zbus::zvariant::Value::Bool(true)),
                ) {
                    Ok(_) => {
                        if prop_name != "IsEnabled"
                            && let Ok(mut guard) = self.flipped_a11y_props.lock()
                            && !guard.contains(&prop_name)
                        {
                            guard.push(prop_name);
                        }
                        prop_ok = true;
                        break;
                    }
                    Err(err) if is_transport_error(&err) => {
                        self.invalidate_session();
                        return;
                    }
                    Err(err) if is_timeout_error(&err) && attempt == 0 => {
                        thread::sleep(Duration::from_millis(80));
                    }
                    Err(_) => break,
                }
            }
            if !prop_ok {
                all_ok = false;
            }
        }
        if all_ok {
            self.a11y_status_confirmed.store(true, Ordering::Release);
        }
    }

    /// Restore any `org.a11y.Status` properties that this driver flipped from `false` to `true`.
    pub(super) fn restore_a11y_status(&self) {
        let props: Vec<&'static str> =
            self.flipped_a11y_props.lock().ok().map(|mut g| std::mem::take(&mut *g)).unwrap_or_default();
        if props.is_empty() {
            return;
        }
        let Ok(session) = self.session() else {
            return;
        };
        for prop_name in props {
            drop(session.call_method(
                Some("org.a11y.Bus"),
                "/org/a11y/bus",
                Some("org.freedesktop.DBus.Properties"),
                "Set",
                &("org.a11y.Status", prop_name, zbus::zvariant::Value::Bool(false)),
            ));
        }
    }

    /// Resolve and cache the AT-SPI2 bus address via the cached session bus if not already set.
    /// Pure read-only lookup (does not mutate `org.a11y.Status` during startup or `doctor`).
    pub(super) fn a11y_address(&self) -> Option<String> {
        let _ = self.sync_a11y_disconnect_state();
        if let Ok(guard) = self.a11y_address.lock()
            && let Some(addr) = &*guard
        {
            return Some(addr.clone());
        }
        let discovered = self.session().ok().and_then(|session| {
            match session.call_method(Some("org.a11y.Bus"), "/org/a11y/bus", Some("org.a11y.Bus"), "GetAddress", &()) {
                Ok(reply) => reply.body().deserialize::<String>().ok().filter(|s| !s.trim().is_empty()),
                Err(err) => {
                    if is_transport_error(&err) {
                        self.invalidate_session();
                    }
                    None
                }
            }
        });
        let chosen = discovered.or_else(|| self.env_a11y_address.clone())?;
        if let Ok(mut guard) = self.a11y_address.lock() {
            *guard = Some(chosen.clone());
        }
        Some(chosen)
    }

    pub(super) fn has_a11y(&self) -> bool {
        self.a11y_address().is_some()
    }

    pub(super) fn a11y(&self) -> Result<Connection, String> {
        self.ensure_a11y_enabled();
        let seq = self.sync_a11y_disconnect_state();
        let addr = self.a11y_address().ok_or_else(|| "AT-SPI2 accessibility bus is unavailable".to_string())?;
        let addr_owned = addr.clone();
        let res = Self::get_or_connect(&self.a11y, &self.a11y_connecting, seq, ATSPI_DBUS_TIMEOUT, move || {
            zbus::blocking::connection::Builder::address(addr_owned.as_str())
                .map_err(|err| format!("invalid AT-SPI2 bus address: {err}"))?
                // Keep internal broadcast queue tiny and never register signal match rules so
                // persistent AT-SPI connections never accumulate undrained signal backlogs
                // (`trycua/cua#4894`).
                .max_queued(16)
                .method_timeout(ATSPI_DBUS_TIMEOUT)
                .build()
                .map_err(|err| format!("failed to connect to AT-SPI2 D-Bus: {err}"))
        });
        if res.is_err()
            && let Ok(mut guard) = self.a11y_address.lock()
            && guard.as_deref() == Some(addr.as_str())
        {
            // Failed to connect to this cached address: allow rediscovery on the next retry.
            *guard = None;
        }
        res
    }
}

pub(super) fn call<R: Type + serde::de::DeserializeOwned>(
    conn: &Connection,
    o: &Obj,
    iface: &str,
    method: &str,
    body: &(impl serde::Serialize + DynamicType),
) -> Option<R> {
    if bus_in_cooldown(&o.bus) {
        return None;
    }
    match conn.call_method(Some(o.bus.as_str()), o.path.as_str(), Some(iface), method, body) {
        Ok(msg) => {
            note_bus_ok(&o.bus);
            msg.body().deserialize::<R>().ok()
        }
        Err(err) => {
            if is_transport_error(&err) {
                A11Y_TRANSPORT_ERR_SEQ.fetch_add(1, Ordering::Release);
            } else if is_timeout_error(&err) {
                note_bus_timeout(&o.bus, &o.path, method);
            }
            None
        }
    }
}

pub(super) fn prop<R: TryFrom<OwnedValue>>(conn: &Connection, o: &Obj, iface: &str, name: &str) -> Option<R> {
    let value: OwnedValue = call(conn, o, "org.freedesktop.DBus.Properties", "Get", &(iface, name))?;
    R::try_from(value).ok()
}

/// Unix PID owning a D-Bus connection (identity is the bus daemon's word, not the app's).
pub(super) fn bus_pid(conn: &Connection, bus: &str) -> Option<u32> {
    type BusPidMap = HashMap<(String, String), (u32, Instant)>;
    static CACHE: OnceLock<Mutex<BusPidMap>> = OnceLock::new();
    let key = bus.starts_with(':').then(|| {
        (conn.unique_name().map_or_else(String::new, |n| n.as_str().to_string()), bus.to_string())
    });
    if let Some(ref k) = key
        && let Ok(c) = CACHE.get_or_init(Mutex::default).lock()
        && let Some(&(pid, at)) = c.get(k)
        && at.elapsed() < Duration::from_millis(500)
    {
        return Some(pid);
    }
    let pid: Option<u32> = call(conn, &Obj::new("org.freedesktop.DBus", "/org/freedesktop/DBus"), "org.freedesktop.DBus", "GetConnectionUnixProcessID", &(bus,));
    if let (Some(k), Some(p)) = (key, pid)
        && let Ok(mut c) = CACHE.get_or_init(Mutex::default).lock()
    {
        if c.len() >= 256 {
            c.clear();
        }
        c.insert(k, (p, Instant::now()));
    }
    pid
}

/// Whether `pid` is `ancestor` or was started by it, read from the kernel's parent links.
fn descends_from(pid: u32, ancestor: u32) -> bool {
    let mut cur = pid;
    for _ in 0..32 {
        if cur == ancestor {
            return true;
        }
        if cur <= 1 {
            return false;
        }
        let Some(parent) = fs::read_to_string(format!("/proc/{cur}/stat")).ok().and_then(|s| parent_pid(&s)) else {
            return false;
        };
        cur = parent;
    }
    false
}

/// Fourth field of `/proc/<pid>/stat`. The second is the process name, which may itself hold spaces and parentheses.
fn parent_pid(stat: &str) -> Option<u32> {
    stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()
}

/// Whether `bus` speaks for the app owning `win`: its own connection, or that of a helper process it started.
/// `WebKitGTK` renders each page in such a helper. A helper's elements still need `in_window` before any input.
pub(super) fn bus_in_app(conn: &Connection, win: &Obj, pid: u32, bus: &str) -> bool {
    bus_pid(conn, &win.bus) == Some(pid)
        && (bus == win.bus || bus_pid(conn, bus).is_some_and(|owner| owner != 0 && descends_from(owner, pid)))
}

/// Whether `o` really sits inside `win`. On the window's own connection the walk already proved it. An element on
/// another connection only claims its parents, so where the chain crosses connections the outer side must also list
/// the inner one as its child, and the chain must end at this window.
pub(super) fn in_window(conn: &Connection, win: &Obj, o: &Obj) -> bool {
    o.bus == win.bus || chain_reaches(win, o, |n| parent(conn, n), |outer, inner| {
        // A page is listed under the name it registered but calls itself by its connection's own name.
        children(conn, outer).iter().any(|kid| {
            kid.path == inner.path && (kid.bus == inner.bus || same_connection(conn, &kid.bus, &inner.bus))
        })
    })
}

fn same_connection(conn: &Connection, a: &str, b: &str) -> bool {
    let owner = |name: &str| -> Option<String> {
        call(conn, &Obj::new("org.freedesktop.DBus", "/org/freedesktop/DBus"), "org.freedesktop.DBus", "GetNameOwner", &(name,))
    };
    owner(a).is_some_and(|name| owner(b).as_ref() == Some(&name))
}

fn chain_reaches(
    win: &Obj, o: &Obj, parent: impl Fn(&Obj) -> Option<Obj>, lists: impl Fn(&Obj, &Obj) -> bool,
) -> bool {
    let mut cur = o.clone();
    for _ in 0..128 {
        if cur == *win {
            return true;
        }
        let Some(up) = parent(&cur) else { return false };
        if up.bus != cur.bus && !lists(&up, &cur) {
            return false;
        }
        cur = up;
    }
    false
}

pub(super) fn read_proc_exe(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    fs::read_link(format!("/proc/{pid}/exe")).ok().and_then(|p| p.to_str().map(ToString::to_string))
}

pub(super) fn applications(conn: &Connection) -> Vec<Obj> {
    children(conn, &Obj::new(REGISTRY_BUS, ROOT_PATH))
}

pub(super) fn children(conn: &Connection, o: &Obj) -> Vec<Obj> {
    children_bounded(conn, o).0
}

/// Compute bounded `(row, col)` coordinates to probe in a large `MANAGES_DESCENDANTS` table:
/// prioritizes selected rows/columns first, then fills up to `max_cells` from the top-left viewport.
#[must_use]
pub fn select_table_probe_coords(
    n_rows: i32,
    n_cols: i32,
    selected_rows: &[i32],
    selected_cols: &[i32],
    max_cells: usize,
) -> Vec<(i32, i32)> {
    if n_rows <= 0 || n_cols <= 0 || max_cells == 0 {
        return Vec::new();
    }
    let mut coords = Vec::with_capacity(max_cells.min(64));
    let mut seen: HashSet<(i32, i32)> = HashSet::new();
    let push_coord = |coords: &mut Vec<(i32, i32)>, seen: &mut HashSet<(i32, i32)>, r: i32, c: i32| {
        if coords.len() < max_cells && r >= 0 && r < n_rows && c >= 0 && c < n_cols && seen.insert((r, c)) {
            coords.push((r, c));
        }
    };
    let cols_for_selected: Vec<i32> = if !selected_cols.is_empty() {
        selected_cols.iter().copied().filter(|&c| c >= 0 && c < n_cols).take(8).collect()
    } else {
        (0..n_cols.min(8)).collect()
    };
    for &r in selected_rows.iter().take(16) {
        for &c in &cols_for_selected {
            push_coord(&mut coords, &mut seen, r, c);
        }
    }
    if coords.len() < max_cells {
        let top_rows = n_rows.min(8);
        let top_cols = n_cols.min(8);
        for r in 0..top_rows {
            for c in 0..top_cols {
                push_coord(&mut coords, &mut seen, r, c);
            }
        }
    }
    coords
}

/// Compute an inset `rows x cols` grid of screen sample points inside `bounds` for probing visible
/// cells in a `MANAGES_DESCENDANTS` viewport via `Component.GetAccessibleAtPoint`.
#[must_use]
pub fn viewport_sample_points(bounds: Rect, rows: usize, cols: usize) -> Vec<(i32, i32)> {
    if rows == 0
        || cols == 0
        || !bounds.x.is_finite()
        || !bounds.y.is_finite()
        || !bounds.width.is_finite()
        || !bounds.height.is_finite()
        || bounds.width < 8.0
        || bounds.height < 8.0
    {
        return Vec::new();
    }
    let mut pts = Vec::with_capacity(rows.saturating_mul(cols));
    for r in 0..rows {
        let fy = (r as f64 + 0.5) / (rows as f64);
        let y = (bounds.y + bounds.height * fy).round() as i32;
        for c in 0..cols {
            let fx = (c as f64 + 0.5) / (cols as f64);
            let x = (bounds.x + bounds.width * fx).round() as i32;
            pts.push((x, y));
        }
    }
    pts
}

fn record_managed_child(
    out: &mut Vec<Obj>,
    seen: &mut HashSet<(String, String)>,
    self_key: &(String, String),
    max: usize,
    bus: String,
    path: OwnedObjectPath,
) {
    let path_str = path.as_str();
    if out.len() < max && !bus.is_empty() && !path_str.is_empty() && path_str != NULL_PATH {
        let key = (bus, path_str.to_string());
        if key != *self_key && seen.insert(key.clone()) {
            out.push(Obj::new(key.0, key.1));
        }
    }
}

/// Safe bounded child fetch for `ATSPI_STATE_MANAGES_DESCENDANTS` virtual containers (e.g.
/// LibreOffice Calc's 17-billion-cell spreadsheet or huge GTK treeviews): NEVER calls `GetChildren`
/// (which forces the toolkit's GUI thread to materialize every virtual cell at once and hangs it).
/// Small virtual containers (`<= 64` children) are read via `GetChildAtIndex`; larger virtual
/// containers (`> 64` children) read selected and visible viewport cells via `Table`, `Selection`,
/// and `Component.GetAccessibleAtPoint` (strictly bounded by `64` cells and `deadline`).
pub(super) fn managed_children_bounded(
    conn: &Connection,
    o: &Obj,
    ifaces: &[String],
    deadline: Instant,
) -> (Vec<Obj>, bool) {
    const MAX_MANAGED_CHILDREN: usize = 64;
    let Some(count) = prop::<i32>(conn, o, ACCESSIBLE, "ChildCount") else {
        return (Vec::new(), false);
    };
    if count <= 0 {
        return (Vec::new(), false);
    }
    let self_key = (o.bus.clone(), o.path.clone());
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut out = Vec::new();

    if count as usize <= MAX_MANAGED_CHILDREN {
        for idx in 0..count {
            if Instant::now() >= deadline {
                return (out, true);
            }
            if let Some((bus, path)) = call::<(String, OwnedObjectPath)>(conn, o, ACCESSIBLE, "GetChildAtIndex", &(idx,)) {
                record_managed_child(&mut out, &mut seen, &self_key, MAX_MANAGED_CHILDREN, bus, path);
            }
        }
        return (out, false);
    }

    let has = |suffix: &str| ifaces.iter().any(|i| i.ends_with(suffix));

    let n_sel = if has(".Selection") && Instant::now() < deadline {
        prop::<i32>(conn, o, "org.a11y.atspi.Selection", "NSelectedChildren").unwrap_or(0).clamp(0, 16)
    } else {
        0
    };

    // 1. Table interface: selected rows/columns + bounded top-left cells via `Table.GetAccessibleAt`.
    if has(".Table") && Instant::now() < deadline && out.len() < MAX_MANAGED_CHILDREN {
        let n_rows = prop::<i32>(conn, o, "org.a11y.atspi.Table", "NRows").unwrap_or(0);
        let n_cols = prop::<i32>(conn, o, "org.a11y.atspi.Table", "NColumns").unwrap_or(0);
        let sel_rows = call::<Vec<i32>>(conn, o, "org.a11y.atspi.Table", "GetSelectedRows", &()).unwrap_or_default();
        let sel_cols =
            call::<Vec<i32>>(conn, o, "org.a11y.atspi.Table", "GetSelectedColumns", &()).unwrap_or_default();
        let probes = MAX_MANAGED_CHILDREN - n_sel as usize;
        for (row, col) in select_table_probe_coords(n_rows, n_cols, &sel_rows, &sel_cols, probes) {
            if out.len() >= MAX_MANAGED_CHILDREN || Instant::now() >= deadline {
                break;
            }
            if let Some((bus, path)) =
                call::<(String, OwnedObjectPath)>(conn, o, "org.a11y.atspi.Table", "GetAccessibleAt", &(row, col))
            {
                record_managed_child(&mut out, &mut seen, &self_key, MAX_MANAGED_CHILDREN, bus, path);
            }
        }
    }

    // 2. Selection interface: bounded selected children (`Selection.GetSelectedChild`).
    for idx in 0..n_sel {
        if out.len() >= MAX_MANAGED_CHILDREN || Instant::now() >= deadline {
            break;
        }
        if let Some((bus, path)) =
            call::<(String, OwnedObjectPath)>(conn, o, "org.a11y.atspi.Selection", "GetSelectedChild", &(idx,))
        {
            record_managed_child(&mut out, &mut seen, &self_key, MAX_MANAGED_CHILDREN, bus, path);
        }
    }

    // 3. Component viewport probing: sample visible cells via `Component.GetAccessibleAtPoint`.
    if has(".Component")
        && Instant::now() < deadline
        && out.len() < MAX_MANAGED_CHILDREN
        && let Some(bounds) = extents(conn, o)
    {
        for (sx, sy) in viewport_sample_points(bounds, 8, 4) {
            if out.len() >= MAX_MANAGED_CHILDREN || Instant::now() >= deadline {
                break;
            }
            if let Some((bus, path)) = call::<(String, OwnedObjectPath)>(
                conn,
                o,
                "org.a11y.atspi.Component",
                "GetAccessibleAtPoint",
                &(sx, sy, 0u32),
            ) {
                record_managed_child(&mut out, &mut seen, &self_key, MAX_MANAGED_CHILDREN, bus, path);
            }
        }
    }

    // 4. Bounded fallback when Table/Selection/Component yielded nothing (never calls GetChildren).
    if out.is_empty() && Instant::now() < deadline {
        for idx in 0..count.min(16) {
            if Instant::now() >= deadline {
                break;
            }
            if let Some((bus, path)) = call::<(String, OwnedObjectPath)>(conn, o, ACCESSIBLE, "GetChildAtIndex", &(idx,)) {
                record_managed_child(&mut out, &mut seen, &self_key, MAX_MANAGED_CHILDREN, bus, path);
            }
        }
    }

    (out, true)
}

/// Returns up to `MAX_CHILDREN` children plus `clipped == true` if the remote list exceeded `MAX_CHILDREN`.
pub(super) fn children_bounded(conn: &Connection, o: &Obj) -> (Vec<Obj>, bool) {
    let kids: Vec<(String, OwnedObjectPath)> = call(conn, o, ACCESSIBLE, "GetChildren", &()).unwrap_or_default();
    let clipped = kids.len() > MAX_CHILDREN;
    let bounded = kids.into_iter().take(MAX_CHILDREN).map(|(bus, path)| Obj::new(bus, path.as_str())).collect();
    (bounded, clipped)
}

pub(super) fn description(conn: &Connection, o: &Obj) -> Option<String> {
    prop(conn, o, ACCESSIBLE, "Description")
}

pub(super) fn name(conn: &Connection, o: &Obj) -> Option<String> {
    prop(conn, o, ACCESSIBLE, "Name")
}

pub(super) fn parent(conn: &Connection, o: &Obj) -> Option<Obj> {
    let (bus, path): (String, OwnedObjectPath) = prop(conn, o, ACCESSIBLE, "Parent")?;
    let path_str = path.as_str();
    if bus.is_empty() || path_str.is_empty() || path_str == NULL_PATH {
        return None;
    }
    Some(Obj::new(bus, path_str))
}

/// Live numeric `AtspiRole` from `GetRole` (`None` when unreachable or failed).
pub(super) fn role_id(conn: &Connection, o: &Obj) -> Option<u32> {
    call::<u32>(conn, o, ACCESSIBLE, "GetRole", &())
}

/// Live role name from `GetRoleName` (`None` when unreachable or failed).
pub(super) fn try_role_name(conn: &Connection, o: &Obj) -> Option<String> {
    call::<String>(conn, o, ACCESSIBLE, "GetRoleName", &())
}

/// Live verified `(numeric_role_id, role_name)` requiring `GetRole` to succeed (never defaults to `"unknown"`).
pub(super) fn live_role(conn: &Connection, o: &Obj) -> Option<(u32, String)> {
    let id = role_id(conn, o)?;
    let name = atspi_role_name(id).map(ToString::to_string).or_else(|| try_role_name(conn, o))?;
    Some((id, name))
}

pub(super) fn role_name(conn: &Connection, o: &Obj) -> String {
    try_role_name(conn, o).unwrap_or_else(|| "unknown".to_string())
}

pub(super) fn interfaces(conn: &Connection, o: &Obj) -> Vec<String> {
    call(conn, o, ACCESSIBLE, "GetInterfaces", &()).unwrap_or_default()
}

pub(super) fn states(conn: &Connection, o: &Obj) -> Option<StateSet> {
    call::<Vec<u32>>(conn, o, ACCESSIBLE, "GetState", &()).map(|w| StateSet::from_words(&w))
}

/// Reject ATK/AT-SPI2 unmapped sentinel coordinates (`i32::MIN` / `-2147483648`) and non-positive
/// sizes so hidden GTK3 menu items and 0x0 chrome stubs never leak bogus bounds into snapshots.
#[must_use]
pub fn sanitize_atspi_extents(x: i32, y: i32, w: i32, h: i32) -> Option<Rect> {
    const MAX_COORD: i32 = 1_000_000;
    if w <= 0 || h <= 0 || !(-MAX_COORD..=MAX_COORD).contains(&x) || !(-MAX_COORD..=MAX_COORD).contains(&y) {
        return None;
    }
    Some(Rect { x: f64::from(x), y: f64::from(y), width: f64::from(w), height: f64::from(h) })
}

pub(super) fn extents(conn: &Connection, o: &Obj) -> Option<Rect> {
    // coord_type 0 = ATSPI_COORD_TYPE_SCREEN
    let (x, y, w, h): (i32, i32, i32, i32) = call(conn, o, "org.a11y.atspi.Component", "GetExtents", &(0u32,))?;
    sanitize_atspi_extents(x, y, w, h)
}

pub(super) fn action_names(conn: &Connection, o: &Obj) -> Vec<String> {
    // The GTK3 bridge on Ubuntu 22.04 can abort the target process while
    // encoding GetActions. Read names by index instead, keeping blank slots
    // so the chosen index still addresses the same action in DoAction.
    let n = prop::<i32>(conn, o, "org.a11y.atspi.Action", "NActions").unwrap_or(0).clamp(0, 16);
    (0..n)
        .map(|i| call::<String>(conn, o, "org.a11y.atspi.Action", "GetName", &(i,)).unwrap_or_default())
        .collect()
}

/// Read `org.a11y.atspi.Accessible.GetAttributes` (also triggers lazy Chromium/Electron renderer a11y).
pub(super) fn attributes(conn: &Connection, o: &Obj) -> Option<HashMap<String, String>> {
    call(conn, o, ACCESSIBLE, "GetAttributes", &())
}

/// X11 window ID hint some toolkits publish in `GetAttributes` (verified against X11 before use).
pub(super) fn window_id_hint(conn: &Connection, o: &Obj) -> Option<u64> {
    let attrs = attributes(conn, o)?;
    ["x11-window-id", "window-id"].iter().find_map(|key| {
        let raw = attrs.get(*key)?.trim();
        raw.strip_prefix("0x")
            .or_else(|| raw.strip_prefix("0X"))
            .map_or_else(|| raw.parse::<u64>().ok(), |hex| u64::from_str_radix(hex, 16).ok())
            .filter(|id| *id != 0)
    })
}

/// One AT-SPI2 application object candidate prior to PID-level merging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtSpiAppCandidate {
    pub pid: u32,
    pub name: Option<String>,
    pub child_count: usize,
}

/// Merge multiple AT-SPI2 application objects sharing one PID (e.g. Qt or Chromium apps registering
/// an empty placeholder application object before the populated one, `trycua/cua#2678`), preferring
/// the populated object with children and a specific non-empty name while preserving PID order.
#[must_use]
pub fn merge_atspi_apps_by_pid(candidates: Vec<AtSpiAppCandidate>) -> Vec<AtSpiAppCandidate> {
    let score = |c: &AtSpiAppCandidate| {
        let clean = c.name.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let has_specific_name = clean.is_some_and(|n| !super::identity::is_generic_runtime(n));
        (c.child_count > 0, c.child_count, has_specific_name, clean.is_some())
    };
    let mut order: Vec<u32> = Vec::new();
    let mut best_by_pid: HashMap<u32, AtSpiAppCandidate> = HashMap::new();
    for cand in candidates {
        if cand.pid == 0 {
            continue;
        }
        match best_by_pid.get_mut(&cand.pid) {
            None => {
                order.push(cand.pid);
                best_by_pid.insert(cand.pid, cand);
            }
            Some(existing) => {
                let total_children = existing.child_count.saturating_add(cand.child_count);
                if score(&cand) > score(existing) {
                    let mut chosen = cand;
                    chosen.child_count = total_children;
                    *existing = chosen;
                } else {
                    existing.child_count = total_children;
                    if existing.name.as_deref().map(str::trim).is_none_or(str::is_empty)
                        && cand.name.as_deref().map(str::trim).is_some_and(|s| !s.is_empty())
                    {
                        existing.name = cand.name;
                    }
                }
            }
        }
    }
    order.into_iter().filter_map(|pid| best_by_pid.remove(&pid)).collect()
}

/// Trigger Chromium/Electron lazy renderer accessibility by sending `Accessible.GetAttributes` on
/// the application and frame nodes (`trycua/cua#4768`).
pub(super) fn wake_accessible_tree(conn: &Connection, app: Option<&Obj>, win: &Obj) {
    if let Some(app_obj) = app {
        let _ = attributes(conn, app_obj);
    }
    let _ = attributes(conn, win);
}

/// True when the AT-SPI2 app/window or process executable looks like Chromium, Electron, CEF,
/// Gecko, or WebKit whose web document tree may populate lazily after `GetAttributes`.
pub(super) fn is_lazy_web_engine(conn: &Connection, app: Option<&Obj>, win: &Obj, pid: u32) -> bool {
    let contains_engine = |s: &str| {
        let lower = s.to_ascii_lowercase();
        ["chromium", "chrome", "electron", "cef", "gecko", "webkit"].iter().any(|k| lower.contains(k))
    };
    if let Some(app_obj) = app {
        if prop::<String>(conn, app_obj, "org.a11y.atspi.Application", "ToolkitName")
            .is_some_and(|t| contains_engine(&t))
        {
            return true;
        }
        if attributes(conn, app_obj).is_some_and(|m| m.values().any(|v| contains_engine(v))) {
            return true;
        }
    }
    if attributes(conn, win).is_some_and(|m| m.values().any(|v| contains_engine(v))) {
        return true;
    }
    read_proc_exe(pid).is_some_and(|exe| super::identity::is_chromium_or_electron_exe(&exe))
}

/// True when a walked AT-SPI2 tree indicates a web frame or `document web` that has not yet
/// populated its renderer accessibility children and merits a bounded settle poll.
#[must_use]
pub fn tree_needs_web_settle(nodes: &[AxNode], is_web_engine: bool) -> bool {
    let has_any_web_doc = nodes.iter().any(|n| matches!(n.role.as_str(), "document web" | "document frame"));
    let has_empty_web_doc = nodes
        .iter()
        .any(|n| matches!(n.role.as_str(), "document web" | "document frame") && n.children.is_empty());
    has_empty_web_doc || (is_web_engine && (nodes.len() <= 2 || !has_any_web_doc))
}

/// Collect the live AT-SPI2 `Obj` handles of any empty `document web` / `document frame` nodes.
pub(super) fn empty_web_doc_objs(nodes: &[AxNode], refs: &HashMap<u32, AtSpiRef>) -> Vec<Obj> {
    nodes
        .iter()
        .filter(|n| matches!(n.role.as_str(), "document web" | "document frame") && n.children.is_empty())
        .filter_map(|n| refs.get(&n.id).map(|r| r.obj.clone()))
        .collect()
}

/// Bounded settle poll (up to `max_wait`, typically 1500 ms) after waking a Chromium/Electron
/// accessibility tree via `Accessible.GetAttributes`, returning `true` as soon as children or a
/// `document web`/`document frame` appear.
pub(super) fn settle_woken_web_tree(
    rewake: &dyn Fn(),
    conn: &Connection,
    app: Option<&Obj>,
    win: &Obj,
    doc_objs: &[Obj],
    initial_win_children: usize,
    max_wait: Duration,
) -> bool {
    let deadline = Instant::now() + max_wait;
    let mut attempt = 0u32;
    let mut saw_doc = false;
    while Instant::now() < deadline {
        if attempt.is_multiple_of(3) {
            rewake();
            wake_accessible_tree(conn, app, win);
            for doc in doc_objs {
                let _ = attributes(conn, doc);
            }
            if doc_objs.is_empty() {
                for kid in children_bounded(conn, win).0.into_iter().take(8) {
                    let _ = attributes(conn, &kid);
                }
            }
        }
        attempt = attempt.saturating_add(1);
        if !doc_objs.is_empty() {
            for doc in doc_objs {
                let count = prop::<i32>(conn, doc, ACCESSIBLE, "ChildCount").unwrap_or(0);
                if count > 0 || !children_bounded(conn, doc).0.is_empty() {
                    return true;
                }
            }
        } else {
            let kids = children_bounded(conn, win).0;
            if kids.len() > initial_win_children {
                return true;
            }
            if let Some(doc) = find_descendant(conn, win, &["document web", "document frame"], &[], 14, deadline) {
                saw_doc = true;
                let _ = attributes(conn, &doc);
                let count = prop::<i32>(conn, &doc, ACCESSIBLE, "ChildCount").unwrap_or(0);
                if count > 0 || !children_bounded(conn, &doc).0.is_empty() {
                    return true;
                }
            }
            if initial_win_children == 0 {
                for kid in &kids {
                    if prop::<i32>(conn, kid, ACCESSIBLE, "ChildCount").unwrap_or(0) > 0 {
                        return true;
                    }
                }
            }
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        thread::sleep(rem.min(Duration::from_millis(100)));
    }
    saw_doc
}

/// Top-level AT-SPI2 windows across ALL application objects owned by `pid` (or any PID), preserving
/// each window's parent application object and deduplicating shared `(bus, path)` window references.
pub(super) fn app_windows_with_apps(conn: &Connection, pid: Option<u32>) -> Vec<(u32, Obj, Obj)> {
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut out = Vec::new();
    for app in applications(conn) {
        let Some(owner) = bus_pid(conn, &app.bus).filter(|p| *p != 0) else { continue };
        if pid.is_some_and(|want| want != owner) {
            continue;
        }
        let mut kids = children(conn, &app);
        if kids.is_empty() && pid.is_some() {
            // Wake lazy app object (e.g. Chromium/Electron or secondary Qt app object) and give
            // Chromium/Electron a bounded window to attach its top-level AT-SPI2 frame before
            // falling back to an X11-only surface (`atspi: None`).
            let _ = attributes(conn, &app);
            kids = children(conn, &app);
            if kids.is_empty() && read_proc_exe(owner).is_some_and(|e| super::identity::is_chromium_or_electron_exe(&e))
            {
                let deadline = Instant::now() + Duration::from_millis(600);
                let mut nudge = 0u32;
                while kids.is_empty() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(50));
                    nudge = nudge.saturating_add(1);
                    if nudge == 4 {
                        let _ = attributes(conn, &app);
                    }
                    kids = children(conn, &app);
                }
            }
        }
        for w in kids {
            if seen.insert((w.bus.clone(), w.path.clone())) {
                out.push((owner, app.clone(), w));
            }
        }
    }
    out
}

/// Breadth-first search below `root` for the first node whose role is in `roles` and whose state set
/// carries every bit in `required` (cycle-safe, bounded by node budget and per-call deadline).
pub(super) fn find_descendant(
    conn: &Connection,
    root: &Obj,
    roles: &[&str],
    required: &[u32],
    max_depth: usize,
    deadline: Instant,
) -> Option<Obj> {
    let mut queue = VecDeque::from([(root.clone(), 0usize)]);
    let mut visited: HashSet<(String, String)> = HashSet::new();
    let mut budget = MAX_SEARCH_NODES;
    while let Some((node, depth)) = queue.pop_front() {
        if budget == 0 || Instant::now() >= deadline {
            return None;
        }
        if !visited.insert((node.bus.clone(), node.path.clone())) {
            continue;
        }
        budget -= 1;
        let role = role_name(conn, &node);
        if Instant::now() >= deadline {
            return None;
        }
        let role_ok = roles.is_empty() || roles.contains(&role.as_str());
        let state_ok = if !role_ok || required.is_empty() {
            role_ok
        } else {
            states(conn, &node).is_some_and(|s| required.iter().all(|bit| s.has(*bit)))
        };
        if role_ok && state_ok {
            return Some(node);
        }
        if depth < max_depth && Instant::now() < deadline {
            for child in children(conn, &node) {
                if !visited.contains(&(child.bus.clone(), child.path.clone())) {
                    queue.push_back((child, depth + 1));
                }
            }
        }
    }
    None
}

/// Roles and required states identifying each non-window observe surface.
#[must_use]
pub fn surface_roles(surface: ObserveSurface) -> (&'static [&'static str], &'static [u32]) {
    match surface {
        ObserveSurface::Window => (&[], &[]),
        ObserveSurface::Focused => (&[], &[state::FOCUSED]),
        ObserveSurface::Menubar => (&["menu bar"], &[]),
        ObserveSurface::Menu => (&["menu", "popup menu"], &[state::SHOWING, state::VISIBLE]),
        ObserveSurface::Sheet => (&["dialog", "file chooser", "color chooser", "font chooser"], &[state::SHOWING]),
        ObserveSurface::Popover => (&["popover", "popup menu"], &[state::SHOWING, state::VISIBLE]),
        ObserveSurface::Alert => (&["alert", "dialog"], &[state::SHOWING]),
    }
}

// ---------------------------------------------------------------------------------------------
// Persistent per-window element ID table (matches macOS WindowElementIdTable semantics)
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ElementKey {
    AtSpi { bus: String, path: String },
    Structural { parent_id: Option<u32>, role: String, index_in_parent: usize },
}

#[derive(Debug, Clone, Copy)]
struct IdTableEntry {
    id: u32,
    last_seen: u64,
}

/// Persistent cross-read element identity table per `(pid, window_id)` keyed by stable AT-SPI2
/// `(bus_name, object_path)` with structural `(parent_id, role, index_in_parent)` fallback.
/// Prunes stale entries above 1,500 on complete window walks and LRU-evicts past 3,000 entries
/// while protecting live walk IDs and retained snapshot IDs.
pub struct WindowElementIdTable {
    next_id: u32,
    access_seq: u64,
    by_key: HashMap<ElementKey, IdTableEntry>,
}

impl Default for WindowElementIdTable {
    fn default() -> Self {
        Self { next_id: 1, access_seq: 0, by_key: HashMap::new() }
    }
}

impl WindowElementIdTable {
    #[must_use]
    pub fn len(&self) -> usize {
        self.by_key.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_key.is_empty()
    }

    fn key_for(bus: &str, path: &str, parent_id: Option<u32>, role: &str, index_in_parent: usize) -> ElementKey {
        if !bus.is_empty() && !path.is_empty() && path != NULL_PATH {
            ElementKey::AtSpi { bus: bus.to_string(), path: path.to_string() }
        } else {
            ElementKey::Structural { parent_id, role: role.to_string(), index_in_parent }
        }
    }

    /// Return a stable element ID for this node, guaranteeing uniqueness within `used_in_walk`.
    pub fn id_for(
        &mut self,
        bus: &str,
        path: &str,
        parent_id: Option<u32>,
        role: &str,
        index_in_parent: usize,
        used_in_walk: &mut HashSet<u32>,
    ) -> u32 {
        let key = Self::key_for(bus, path, parent_id, role, index_in_parent);
        if let Some(entry) = self.by_key.get_mut(&key)
            && used_in_walk.insert(entry.id)
        {
            self.access_seq = self.access_seq.saturating_add(1);
            entry.last_seen = self.access_seq;
            return entry.id;
        }
        let mut id = self.next_id;
        while id == 0 || !used_in_walk.insert(id) {
            id = id.wrapping_add(1).max(1);
        }
        self.next_id = id.wrapping_add(1).max(1);
        self.access_seq = self.access_seq.saturating_add(1);
        self.by_key.entry(key).or_insert(IdTableEntry { id, last_seen: self.access_seq });
        id
    }

    /// Prune stale entries after a walk while protecting `live_ids` and `retained_ids`.
    pub fn prune_after_walk(
        &mut self,
        live_ids: &HashSet<u32>,
        retained_ids: &HashSet<u32>,
        complete_window_walk: bool,
    ) {
        if complete_window_walk && self.by_key.len() > MAX_PERSISTENT_IDS_PER_WINDOW {
            self.by_key.retain(|_, entry| live_ids.contains(&entry.id) || retained_ids.contains(&entry.id));
        }
        if self.by_key.len() > HARD_MAX_PERSISTENT_IDS_PER_WINDOW {
            self.evict_lru_to_cap(HARD_MAX_PERSISTENT_IDS_PER_WINDOW, live_ids, retained_ids);
        }
    }

    fn evict_lru_to_cap(&mut self, max_entries: usize, live_ids: &HashSet<u32>, retained_ids: &HashSet<u32>) {
        if self.by_key.len() <= max_entries {
            return;
        }
        let mut excess = self.by_key.len() - max_entries;
        let mut evict_ids = HashSet::with_capacity(excess);

        let mut unreferenced: Vec<(u64, u32)> = self
            .by_key
            .values()
            .filter(|e| !live_ids.contains(&e.id) && !retained_ids.contains(&e.id))
            .map(|e| (e.last_seen, e.id))
            .collect();
        unreferenced.sort_unstable_by_key(|&(last_seen, id)| (last_seen, id));
        for &(_, id) in unreferenced.iter().take(excess) {
            evict_ids.insert(id);
        }
        excess = excess.saturating_sub(evict_ids.len());

        if excess > 0 {
            let mut old_retained: Vec<(u64, u32)> = self
                .by_key
                .values()
                .filter(|e| !live_ids.contains(&e.id) && retained_ids.contains(&e.id))
                .map(|e| (e.last_seen, e.id))
                .collect();
            old_retained.sort_unstable_by_key(|&(last_seen, id)| (last_seen, id));
            for &(_, id) in old_retained.iter().take(excess) {
                evict_ids.insert(id);
            }
        }
        if !evict_ids.is_empty() {
            self.by_key.retain(|_, entry| !evict_ids.contains(&entry.id));
        }
    }
}

/// Per-PID unlease-epoch guarded store for `WindowElementIdTable`s so an in-flight `observe` walk
/// can never resurrect a table after `on_app_unleased(pid)` has fired.
#[derive(Default)]
pub struct WindowElementIdStore {
    unlease_epochs: HashMap<u32, u64>,
    pub(super) cold_web_pids: HashSet<u32>,
    tables: HashMap<(u32, u64), WindowElementIdTable>,
}

impl WindowElementIdStore {
    /// Current unlease epoch for `pid` (captured at the start of `observe`).
    #[must_use]
    pub fn epoch_for(&self, pid: u32) -> u64 {
        self.unlease_epochs.get(&pid).copied().unwrap_or(0)
    }

    /// Take the existing table for `(pid, window_id)` if `pid` has not been unleased since `expected_epoch`.
    pub fn take_if_epoch(&mut self, pid: u32, window_id: u64, expected_epoch: u64) -> WindowElementIdTable {
        if self.epoch_for(pid) != expected_epoch {
            return WindowElementIdTable::default();
        }
        self.tables.remove(&(pid, window_id)).unwrap_or_default()
    }

    /// Re-insert `table` ONLY if `pid`'s unlease epoch still matches `expected_epoch`.
    /// Returns `true` when published, `false` if discarded due to a concurrent unlease.
    pub fn publish_if_epoch(
        &mut self,
        pid: u32,
        window_id: u64,
        expected_epoch: u64,
        table: WindowElementIdTable,
    ) -> bool {
        if self.epoch_for(pid) != expected_epoch {
            return false;
        }
        self.tables.insert((pid, window_id), table);
        true
    }

    /// Bump `pid`'s unlease epoch and drop all cached window tables for `pid`.
    pub fn unlease(&mut self, pid: u32) -> u64 {
        let epoch = self.unlease_epochs.entry(pid).and_modify(|e| *e = e.wrapping_add(1)).or_insert(1);
        let new_epoch = *epoch;
        self.cold_web_pids.remove(&pid);
        self.tables.retain(|&(p, _), _| p != pid);
        new_epoch
    }

    #[must_use]
    pub fn contains(&self, pid: u32, window_id: u64) -> bool {
        self.tables.contains_key(&(pid, window_id))
    }
}

// ---------------------------------------------------------------------------------------------
// AT-SPI2 org.a11y.atspi.Cache.GetItems batching (respects ATSPI_NO_CACHE)
// ---------------------------------------------------------------------------------------------

type RawCacheItem = (
    (String, OwnedObjectPath),
    (String, OwnedObjectPath),
    (String, OwnedObjectPath),
    i32,
    i32,
    Vec<String>,
    String,
    u32,
    String,
    Vec<u32>,
);

struct CachedNode {
    interfaces: Vec<String>,
    name: String,
    role_id: u32,
    states: StateSet,
    child_count: i32,
}

#[derive(Default)]
struct AtSpiCache {
    nodes: HashMap<(String, String), CachedNode>,
    children_by_parent: HashMap<(String, String), Vec<(i32, Obj)>>,
}

/// Matches upstream `libatspi` (`atspi-misc.c`): caching is disabled whenever `ATSPI_NO_CACHE` is
/// present in the environment with ANY value other than `"0"` (including `""` or `"false"`).
#[must_use]
pub fn is_atspi_cache_disabled_env(val: Option<&[u8]>) -> bool {
    matches!(val, Some(v) if v != b"0")
}

/// True when `ATSPI_NO_CACHE` disables AT-SPI2 caching in `/proc/self/environ`.
fn atspi_cache_disabled() -> bool {
    static DISABLED: OnceLock<bool> = OnceLock::new();
    *DISABLED.get_or_init(|| {
        let Ok(raw) = fs::read("/proc/self/environ") else { return false };
        let val = raw.split(|&b| b == 0).find_map(|entry| entry.strip_prefix(b"ATSPI_NO_CACHE="));
        is_atspi_cache_disabled_env(val)
    })
}

/// Filter out AT-SPI2 `Text.GetText` payloads consisting solely of U+FFFC object-replacement
/// placeholders (emitted by Chromium/Electron on composite `combo box` / `date editor` nodes).
#[must_use]
pub(super) fn clean_atspi_text_value(raw: String) -> Option<String> {
    if raw.is_empty() || raw.chars().all(|c| c == '\u{fffc}' || c.is_whitespace()) {
        None
    } else {
        Some(raw)
    }
}

/// Chromium's AT-SPI2 text for a multi-line field whose value ends in a newline carries one newline more than the
/// field holds: a textarea holding "a\n" reads "a\n\n" (Electron 45, checked against the DOM value). Drops it, so
/// reads and set/type read-backs see the field's real text. True when it dropped one.
pub(super) fn drop_chromium_phantom_newline(conn: &Connection, o: &Obj, text: &mut String) -> bool {
    text.ends_with('\n')
        && strip_phantom_newline(
            text,
            states(conn, o).is_some_and(|s| s.has(state::MULTI_LINE)) && is_chromium_bus(conn, &o.bus),
        )
}

fn strip_phantom_newline(text: &mut String, chromium_multi_line: bool) -> bool {
    chromium_multi_line && text.ends_with('\n') && text.pop().is_some()
}

fn is_chromium_bus(conn: &Connection, bus: &str) -> bool {
    static SEEN: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    let seen = SEEN.get_or_init(Mutex::default);
    if let Some(&known) = seen.lock().ok().as_ref().and_then(|m| m.get(bus)) {
        return known;
    }
    let Some(name) = prop::<String>(conn, &Obj::new(bus, ROOT_PATH), "org.a11y.atspi.Application", "ToolkitName") else {
        return false;
    };
    let chromium = name.eq_ignore_ascii_case("chromium");
    if let Ok(mut m) = seen.lock() {
        m.insert(bus.to_string(), chromium);
    }
    chromium
}

/// Read the active selected option's label on a `combo box` implementing `org.a11y.atspi.Selection`
/// (e.g. GTK3 `GtkComboBox` / `GtkComboBoxText`, where options lack `STATE_SELECTED` and the combo
/// itself has no `Text` interface).
fn selected_combo_value(conn: &Connection, o: &Obj) -> Option<String> {
    let (bus, path) = call::<(String, OwnedObjectPath)>(conn, o, "org.a11y.atspi.Selection", "GetSelectedChild", &(0i32,))?;
    let p = path.as_str();
    if bus.is_empty() || p.is_empty() || p == NULL_PATH {
        return None;
    }
    let child = Obj::new(bus, p);
    name(conn, &child).map(|s| plain_label(&s, 120)).filter(|s| !s.is_empty())
}

/// Compute the bounded `end_offset` for `org.a11y.atspi.Text.GetText(0, end)`:
/// - `Some(c)` with `c <= 0`: empty field — skip `GetText` entirely (`None`).
/// - `Some(c)` with `c > 0`: clamp to `c.min(4096)` so Qt6's AT-SPI2 bridge (which returns `""`
///   when `end > CharacterCount`) returns the full text.
/// - `None`: `CharacterCount` unavailable — fall back to `-1` (end of buffer).
#[must_use]
pub fn atspi_text_read_end(char_count: Option<i32>) -> Option<i32> {
    match char_count {
        Some(c) if c <= 0 => None,
        Some(c) => Some(c.min(4096)),
        None => Some(-1),
    }
}

/// Stable `AtspiRole` numeric IDs from `atspi-constants.h` (ATK/AT-SPI2 ABI).
/// Unmapped IDs cleanly fall back to live `GetRoleName`.
#[must_use]
pub fn atspi_role_name(role_id: u32) -> Option<&'static str> {
    let role = match role_id {
        2 => "alert",
        6 => "canvas",
        7 => "check box",
        8 => "check menu item",
        9 => "color chooser",
        10 => "column header",
        11 => "combo box",
        16 => "dialog",
        18 => "drawing area",
        19 => "file chooser",
        20 => "filler",
        22 => "font chooser",
        23 => "frame",
        27 => "image",
        29 => "label",
        30 => "layered pane",
        31 => "list",
        32 => "list item",
        33 => "menu",
        34 => "menu bar",
        35 => "menu item",
        37 => "page tab",
        38 => "page tab list",
        39 => "panel",
        40 => "password text",
        41 => "popup menu",
        42 => "progress bar",
        43 => "push button",
        44 => "radio button",
        45 => "radio menu item",
        47 => "root pane",
        48 => "scroll bar",
        49 => "scroll pane",
        50 => "separator",
        51 => "slider",
        52 => "spin button",
        53 => "split pane",
        54 => "status bar",
        55 => "table",
        56 => "table cell",
        60 => "terminal",
        61 => "text",
        62 => "toggle button",
        63 => "tool bar",
        64 => "tool tip",
        65 => "tree",
        66 => "tree table",
        68 => "viewport",
        69 => "window",
        74 => "paragraph",
        75 => "application",
        79 => "entry",
        81 => "heading",
        82 => "document frame",
        86 => "section",
        87 => "link",
        89 => "table row",
        90 => "tree item",
        93 => "document web",
        97 => "grouping",
        106 => "static",
        115 => "landmark",
        _ => return None,
    };
    Some(role)
}

fn fetch_cache_items(conn: &Connection, bus: &str) -> AtSpiCache {
    if bus.is_empty() || atspi_cache_disabled() {
        return AtSpiCache::default();
    }
    let reply = match conn.call_method(Some(bus), CACHE_PATH, Some(CACHE_IFACE), "GetItems", &()) {
        Ok(msg) => msg,
        Err(err) => {
            if is_transport_error(&err) {
                A11Y_TRANSPORT_ERR_SEQ.fetch_add(1, Ordering::Release);
            }
            return AtSpiCache::default();
        }
    };
    // Guard against huge Cache.GetItems payloads (e.g. 50k-node apps) before deserializing/indexing.
    if reply.data().len() > MAX_CACHE_BODY_BYTES {
        return AtSpiCache::default();
    }
    let Ok(items) = reply.body().deserialize::<Vec<RawCacheItem>>() else {
        return AtSpiCache::default();
    };
    if items.len() > MAX_CACHE_ITEMS {
        return AtSpiCache::default();
    }
    let mut cache = AtSpiCache {
        nodes: HashMap::with_capacity(items.len().min(MAX_NODES * 2)),
        children_by_parent: HashMap::new(),
    };
    for (acc, _app, parent, index_in_parent, child_count, interfaces, name, role_id, _desc, state_words) in items {
        let key = (acc.0.clone(), acc.1.as_str().to_string());
        let parent_key = (parent.0, parent.1.as_str().to_string());
        if !parent_key.0.is_empty() && !parent_key.1.is_empty() && parent_key.1 != NULL_PATH {
            cache
                .children_by_parent
                .entry(parent_key)
                .or_default()
                .push((index_in_parent, Obj::new(acc.0, acc.1.as_str())));
        }
        cache.nodes.insert(
            key,
            CachedNode { interfaces, name, role_id, states: StateSet::from_words(&state_words), child_count },
        );
    }
    for kids in cache.children_by_parent.values_mut() {
        kids.sort_by_key(|(idx, _)| *idx);
    }
    cache
}

/// Roles that represent selectable items inside a parent container exposing `Selection`.
#[must_use]
pub(super) fn is_selectable_item_role(role: &str) -> bool {
    matches!(
        role,
        "menu item"
            | "check menu item"
            | "radio menu item"
            | "list item"
            | "page tab"
            | "tree item"
            | "table row"
            | "table cell"
    )
}

/// Pure predicate deciding whether `Walk` should fetch `Component.GetExtents` for a node:
/// always fetches when `include_geometry` (`whole == true`) is set, for interactive roles, and for
/// labeled actionable content nodes (`static`, `section`, `paragraph`, `heading`, `table row`,
/// `label`, `panel` exposing `.Action` — e.g. React/Electron delegated click rows) while skipping
/// outer window/document chrome containers during fast walks.
#[must_use]
pub fn should_read_node_extents(include_geometry: bool, role: &str, supports_action: bool, label: &str) -> bool {
    include_geometry || match role {
        "frame" | "root pane" | "layered pane" | "document web" | "document frame" | "scroll pane"
        | "viewport" | "filler" | "menu bar" | "tool bar" | "status bar" | "separator" | "split pane"
        | "splitter" => false,
        "panel" | "section" | "paragraph" | "group" | "grouping" | "landmark" | "table" | "table row"
        | "list" | "page tab list" | "static" | "label" | "heading" => supports_action && !label.trim().is_empty(),
        _ => true,
    }
}

/// Roles that can meaningfully expose secondary AT-SPI2 actions beyond default click/activate.
fn should_read_secondary_actions(role: &str) -> bool {
    matches!(
        role,
        "combo box"
            | "menu button"
            | "spin button"
            | "slider"
            | "table row"
            | "table cell"
            | "tree item"
            | "list item"
            | "toggle button"
            | "disclosure triangle"
    )
}

/// Mutable state threaded through one bounded, cycle-safe walk.
pub(super) struct Walk<'a> {
    pub conn: &'a Connection,
    pub deadline: Instant,
    id_table: &'a mut WindowElementIdTable,
    skip_menubar_children: bool,
    include_geometry: bool,
    cache: AtSpiCache,
    visited: HashSet<(String, String)>,
    pub used_ids: HashSet<u32>,
    pub nodes: Vec<AxNode>,
    pub refs: HashMap<u32, AtSpiRef>,
    pub complete: bool,
}

impl<'a> Walk<'a> {
    pub(super) fn new(
        conn: &'a Connection,
        root_bus: &str,
        deadline: Instant,
        id_table: &'a mut WindowElementIdTable,
        skip_menubar_children: bool,
        include_geometry: bool,
        use_cache: bool,
    ) -> Self {
        let cache = if use_cache && Instant::now() < deadline {
            fetch_cache_items(conn, root_bus)
        } else {
            AtSpiCache::default()
        };
        Self {
            conn,
            deadline,
            id_table,
            skip_menubar_children,
            include_geometry,
            cache,
            visited: HashSet::new(),
            used_ids: HashSet::new(),
            nodes: Vec::new(),
            refs: HashMap::new(),
            complete: true,
        }
    }

    fn budget_exhausted(&mut self) -> bool {
        if Instant::now() >= self.deadline {
            self.complete = false;
            true
        } else {
            false
        }
    }

    /// Depth-first pre-order walk from `o`, reading role, label, live states, extents, and actions.
    /// Enforces cycle detection via `visited` and checks `deadline` before every D-Bus call.
    pub(super) fn visit(
        &mut self,
        o: &Obj,
        parent_id: Option<u32>,
        depth: usize,
        index_in_parent: usize,
    ) -> Option<u32> {
        let mut out = Vec::with_capacity(1);
        self.visit_into(o, parent_id, depth, 0, index_in_parent, false, false, false, &mut out);
        out.into_iter().next()
    }

    #[allow(clippy::too_many_arguments, reason = "internal recursive AT-SPI2 walker state")]
    fn visit_into(
        &mut self,
        o: &Obj,
        parent_id: Option<u32>,
        depth: usize,
        raw_depth: usize,
        index_in_parent: usize,
        in_web_doc: bool,
        in_sheet: bool,
        parent_has_selection: bool,
        out_ids: &mut Vec<u32>,
    ) {
        if self.nodes.len() >= MAX_NODES || depth > MAX_DEPTH || raw_depth > MAX_DEPTH * 2 || self.budget_exhausted() {
            self.complete = false;
            return;
        }
        let key = (o.bus.clone(), o.path.clone());
        if !self.visited.insert(key.clone()) {
            return;
        }

        let conn = self.conn;
        let cached = self
            .cache
            .nodes
            .get(&key)
            .filter(|c| !c.states.has(state::STALE) && !c.states.has(state::TRANSIENT))
            .map(|c| (c.role_id, c.name.clone(), c.interfaces.clone(), c.states));

        let mut role = if let Some(mapped) = cached.as_ref().and_then(|(role_id, ..)| atspi_role_name(*role_id)) {
            mapped.to_string()
        } else {
            if self.budget_exhausted() {
                return;
            }
            role_name(conn, o)
        };

        let label = if let Some((_, cached_name, _, _)) = cached.as_ref() {
            plain_label(cached_name, 120)
        } else {
            if self.budget_exhausted() {
                return;
            }
            name(conn, o).map(|s| plain_label(&s, 120)).unwrap_or_default()
        };

        let ifaces = if let Some((_, _, cached_ifaces, _)) = cached.as_ref() {
            cached_ifaces.clone()
        } else {
            if self.budget_exhausted() {
                return;
            }
            interfaces(conn, o)
        };

        let has = |suffix: &str| ifaces.iter().any(|i| i.ends_with(suffix));
        let self_has_selection = has(".Selection");
        let (has_action_iface, supports_editable) = (has(".Action"), has(".EditableText"));

        let st = if let Some((_, _, _, cached_states)) = cached {
            cached_states
        } else {
            if self.budget_exhausted() {
                return;
            }
            states(conn, o).unwrap_or_default()
        };
        let supports_action = has_action_iface
            || (parent_has_selection && (st.has(state::SELECTABLE) || is_selectable_item_role(&role)));

        let mut is_password = is_password_node(&role, false);
        let sheet_cell = in_sheet && role == "table cell";
        let value_bearing = supports_editable || is_text_input_role(&role) || (sheet_cell && has(".Text"));
        let sensitive = value_bearing && is_sensitive_field_label(&label);

        let non_stateful_leaf = !is_password
            && !sensitive
            && !value_bearing
            && !supports_editable
            && !st.has(state::FOCUSED)
            && !st.has(state::SELECTED)
            && st.checked(&role).is_none()
            && st.expanded().is_none();
        let plain_flags = non_stateful_leaf && !supports_action;
        // Chromium exposes a bubbling `Action` (`clickAncestor`) on `static` text leaves inside
        // links/buttons; if the parent already has the exact same label and is interactive (or the
        // text leaf itself is non-actionable), skip the duplicate leaf.
        let dup_parent_text = in_web_doc
            && non_stateful_leaf
            && matches!(role.as_str(), "static" | "label")
            && !label.is_empty()
            && parent_id.is_some_and(|pid| {
                let parent_matches = self
                    .nodes
                    .iter()
                    .rev()
                    .find(|n| n.id == pid)
                    .is_some_and(|p| p.label.trim() == label.trim());
                parent_matches && (!supports_action || self.refs.get(&pid).is_some_and(|r| r.supports_action))
            });
        let layout_only = plain_flags && label.is_empty() && match role.as_str() {
            "panel" | "filler" => in_web_doc || (!self.include_geometry && parent_id.is_some()
                && !self_has_selection && !has(".Text") && !has(".Value")
                && !st.has(state::FOCUSABLE) && !st.has(state::SELECTABLE) && !st.has(state::MANAGES_DESCENDANTS)
                && (st.has(state::ENABLED) || st.has(state::SENSITIVE))),
            "section" | "group" | "grouping" | "paragraph" | "table" | "table row" | "table cell" | "list" => in_web_doc,
            _ => false,
        };
        let emitted = if layout_only || dup_parent_text {
            None
        } else {
            // Never trust a cached `GetItems` role to authorize `GetText` on an editable/text-input
            // field (GTK3 can toggle entry visibility after `GetItems`): verify live numeric `GetRole`.
            let mut live_role_verified_non_password = false;
            if !is_password && !sensitive && value_bearing && has(".Text") {
                if self.budget_exhausted() {
                    return;
                }
                match live_role(conn, o) {
                    Some((id, live_name)) if id == ROLE_PASSWORD_TEXT || is_password_node(&live_name, false) => {
                        is_password = true;
                        role = live_name;
                    }
                    Some((_, live_name)) => {
                        role = live_name;
                        live_role_verified_non_password = true;
                    }
                    None => {
                        // Fail closed: cannot verify live role, so do not read text.
                        live_role_verified_non_password = false;
                    }
                }
            }

            let bounds = if has(".Component") && should_read_node_extents(self.include_geometry, &role, supports_action, &label) {
                if self.budget_exhausted() {
                    return;
                }
                extents(conn, o)
            } else {
                None
            };

            let secondary_actions = if has_action_iface && !is_password && should_read_secondary_actions(&role) {
                if self.budget_exhausted() {
                    return;
                }
                action_names(conn, o)
            } else {
                Vec::new()
            };

            let (mut value, mut value_total_chars) =
                if !is_password && !sensitive && value_bearing && has(".Text") && live_role_verified_non_password {
                    if self.budget_exhausted() {
                        return;
                    }
                    // Read `CharacterCount` first: Qt6's AT-SPI2 bridge returns `""` when
                    // `GetText(0, end)` passes `end > CharacterCount`, and empty fields (`0`)
                    // skip the `GetText` round-trip altogether.
                    let char_count = prop::<i32>(conn, o, "org.a11y.atspi.Text", "CharacterCount");
                    match atspi_text_read_end(char_count) {
                        None => (None, None),
                        Some(-1) => {
                            if self.budget_exhausted() {
                                return;
                            }
                            match call::<String>(conn, o, "org.a11y.atspi.Text", "GetText", &(0i32, -1i32))
                                .and_then(clean_atspi_text_value)
                            {
                                Some(text) => {
                                    let total = text.chars().count();
                                    let clamped =
                                        if total > 4096 { text.chars().take(4096).collect() } else { text };
                                    (Some(clamped), Some(total))
                                }
                                None => (None, None),
                            }
                        }
                        Some(end) => {
                            if self.budget_exhausted() {
                                return;
                            }
                            let raw = call::<String>(conn, o, "org.a11y.atspi.Text", "GetText", &(0i32, end))
                                .filter(|s| !s.is_empty())
                                .or_else(|| {
                                    // Surrogate-pair boundary at 4096 in UTF-16 toolkits (Qt6).
                                    if end == 4096 && Instant::now() < self.deadline {
                                        call::<String>(conn, o, "org.a11y.atspi.Text", "GetText", &(0i32, 4095i32))
                                    } else {
                                        None
                                    }
                                })
                                .and_then(clean_atspi_text_value);
                            match raw {
                                Some(text) => {
                                    let total = char_count
                                        .and_then(|c| usize::try_from(c).ok())
                                        .unwrap_or_else(|| text.chars().count());
                                    (Some(text), Some(total))
                                }
                                None => (None, None),
                            }
                        }
                    }
                } else {
                    (None, None)
                };
            if let (Some(v), Some(total)) = (value.as_mut(), value_total_chars.as_mut())
                && *total == v.chars().count()
                && drop_chromium_phantom_newline(conn, o, v)
            {
                *total -= 1;
            }
            if value.is_none()
                && !is_password
                && !sensitive
                && role == "combo box"
                && has(".Selection")
                && !self.budget_exhausted()
            {
                value = selected_combo_value(conn, o);
            }

            let id = self.id_table.id_for(&o.bus, &o.path, parent_id, &role, index_in_parent, &mut self.used_ids);
            let idx = self.nodes.len();
            // Chromium text fields expose no EditableText; set_value replaces their text with select-all and typing.
            let is_editable_live = value_bearing && st.has(state::EDITABLE) && !st.has(state::READ_ONLY);
            self.nodes.push(AxNode {
                id,
                parent_id,
                depth,
                flags: AxFlags {
                    enabled: st.has(state::ENABLED) || st.has(state::SENSITIVE),
                    focused: st.has(state::FOCUSED),
                    selected: st.has(state::SELECTED),
                    settable: is_editable_live && !is_password && !sensitive,
                    checked: st.checked(&role),
                    secure: is_password,
                    sensitive,
                    expanded: st.expanded(),
                    ..AxFlags::default()
                },
                role: role.clone(),
                label: label.clone(),
                value,
                value_total_chars,
                bounds,
                shortcut: None,
                secondary_actions,
                children: Vec::new(),
            });
            self.refs.insert(
                id,
                AtSpiRef {
                    obj: o.clone(),
                    role: role.clone(),
                    label,
                    bounds,
                    is_password,
                    sheet_cell,
                    supports_action,
                    supports_editable,
                },
            );
            out_ids.push(id);
            Some((id, idx))
        };

        // On window-surface walks, skip descending into closed menu-bar subtrees (LibreOffice and
        // GTK apps embed hundreds of hidden submenu items under `menu bar` that burn D-Bus time and
        // node budget; agents can still inspect them explicitly via `surface: "menubar"`).
        if self.skip_menubar_children && role == "menu bar" {
            return;
        }

        let (kids, clipped) = if st.has(state::MANAGES_DESCENDANTS) {
            if self.budget_exhausted() {
                (Vec::new(), false)
            } else {
                managed_children_bounded(conn, o, &ifaces, self.deadline)
            }
        } else if let Some(c) = self
            .cache
            .nodes
            .get(&key)
            .filter(|c| !c.states.has(state::STALE) && !c.states.has(state::TRANSIENT))
            && c.child_count >= 0
        {
            let expected = c.child_count as usize;
            if expected == 0 && !matches!(role.as_str(), "document web" | "document frame") {
                (Vec::new(), false)
            } else if expected > 0
                && let Some(cached_kids) = self.cache.children_by_parent.get(&key)
                && cached_kids.len() == expected
            {
                let clipped = cached_kids.len() > MAX_CHILDREN;
                (cached_kids.iter().take(MAX_CHILDREN).map(|(_, child)| child.clone()).collect(), clipped)
            } else if self.budget_exhausted() {
                (Vec::new(), false)
            } else {
                children_bounded(conn, o)
            }
        } else if self.budget_exhausted() {
            (Vec::new(), false)
        } else {
            children_bounded(conn, o)
        };
        if clipped {
            self.complete = false;
        }

        let (next_parent, next_depth) = match emitted {
            Some((id, _)) => (Some(id), depth + 1),
            None => (parent_id, depth),
        };
        let child_in_web = in_web_doc || matches!(role.as_str(), "document web" | "document frame");
        let mut child_ids = Vec::new();
        for (child_idx, child) in kids.into_iter().enumerate() {
            if self.nodes.len() >= MAX_NODES || self.budget_exhausted() {
                self.complete = false;
                break;
            }
            self.visit_into(
                &child,
                next_parent,
                next_depth,
                raw_depth + 1,
                child_idx,
                child_in_web,
                role == "document spreadsheet" || (in_sheet && role == "table"),
                self_has_selection,
                if emitted.is_some() { &mut child_ids } else { out_ids },
            );
        }
        if let Some((_, idx)) = emitted
            && let Some(node) = self.nodes.get_mut(idx)
        {
            node.children = child_ids;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Obj, atspi_text_read_end, chain_reaches, clean_atspi_text_value, descends_from, parent_pid, sanitize_atspi_extents, should_read_node_extents,
        strip_phantom_newline, tree_needs_web_settle,
    };
    use crate::protocol::Rect;
    use crate::tree::{AxFlags, AxNode};

    #[test]
    fn chromium_multi_line_text_drops_only_its_one_extra_trailing_newline() {
        let strip = |t: &str, chromium: bool| {
            let mut t = t.to_string();
            let dropped = strip_phantom_newline(&mut t, chromium);
            (t, dropped)
        };
        assert_eq!(strip("trailing\n\n", true), ("trailing\n".into(), true));
        assert_eq!(strip("a\n\n\n", true), ("a\n\n".into(), true));
        assert_eq!(strip("\n\n", true), ("\n".into(), true));
        assert_eq!(strip("a\nb", true), ("a\nb".into(), false));
        assert_eq!(strip("", true), (String::new(), false));
        // GTK and other toolkits report the field's text as it is.
        assert_eq!(strip("trailing\n", false), ("trailing\n".into(), false));
    }

    #[test]
    fn embedded_elements_need_the_window_to_vouch_for_them() {
        let (win, socket) = (Obj::new(":1.0", "/win"), Obj::new(":1.0", "/socket"));
        let (page, field) = (Obj::new(":1.2", "/page"), Obj::new(":1.2", "/field"));
        let parent = |n: &Obj| match n.path.as_str() {
            "/field" => Some(page.clone()),
            "/page" => Some(socket.clone()),
            "/socket" => Some(win.clone()),
            _ => None,
        };
        assert!(chain_reaches(&win, &field, parent, |outer, inner| *outer == socket && *inner == page));
        // A process can claim any parent. Without the window listing it back, it is not in the window.
        assert!(!chain_reaches(&win, &field, parent, |_, _| false));
        // Embedded in a different window of the same app.
        assert!(!chain_reaches(&Obj::new(":1.0", "/other"), &field, parent, |_, _| true));
        // Parent links that loop never reach the window.
        assert!(!chain_reaches(&win, &field, |_| Some(field.clone()), |_, _| true));
    }

    #[test]
    fn parent_pid_survives_process_names_with_parentheses() {
        assert_eq!(parent_pid("76 (Web) 1 (x) S 32 1 1 0"), Some(32));
        assert_eq!(parent_pid("garbage"), None);
        assert!(descends_from(std::process::id(), std::process::id()));
        assert!(!descends_from(1, std::process::id()));
    }

    #[test]
    fn atspi_text_read_end_clamps_to_character_count_for_qt6_and_skips_empty() {
        assert_eq!(atspi_text_read_end(Some(0)), None);
        assert_eq!(atspi_text_read_end(Some(-5)), None);
        assert_eq!(atspi_text_read_end(Some(39)), Some(39));
        assert_eq!(atspi_text_read_end(Some(4096)), Some(4096));
        assert_eq!(atspi_text_read_end(Some(10_000)), Some(4096));
        assert_eq!(atspi_text_read_end(None), Some(-1));
    }

    #[test]
    fn clean_atspi_text_value_strips_object_replacement_only_placeholders() {
        assert_eq!(clean_atspi_text_value(String::new()), None);
        assert_eq!(clean_atspi_text_value("\u{fffc}".into()), None);
        assert_eq!(clean_atspi_text_value("\u{fffc} \u{fffc}".into()), None);
        assert_eq!(clean_atspi_text_value("hello".into()), Some("hello".into()));
    }

    #[test]
    fn sanitize_atspi_extents_drops_atk_unmapped_sentinels_and_non_positive_sizes() {
        assert_eq!(sanitize_atspi_extents(i32::MIN, i32::MIN, 1, 1), None);
        assert_eq!(sanitize_atspi_extents(40, 40, 0, 0), None);
        assert_eq!(sanitize_atspi_extents(40, 40, -10, 20), None);
        assert_eq!(
            sanitize_atspi_extents(40, 60, 200, 32),
            Some(Rect { x: 40.0, y: 60.0, width: 200.0, height: 32.0 })
        );
    }

    #[test]
    fn should_read_node_extents_includes_labeled_actionable_web_content_in_fast_walks() {
        assert!(should_read_node_extents(false, "push button", true, "Save"));
        assert!(should_read_node_extents(false, "static", true, "Invoice #42"));
        assert!(should_read_node_extents(false, "section", true, "Inbox"));
        assert!(should_read_node_extents(false, "table row", true, "Row 1"));
        assert!(!should_read_node_extents(false, "static", false, "Plain text"));
        assert!(!should_read_node_extents(false, "section", true, ""));
        assert!(!should_read_node_extents(false, "document web", true, "Inbox"));
        assert!(should_read_node_extents(true, "document web", true, "Inbox"));
    }

    #[test]
    fn tree_needs_web_settle_waits_for_document_web_content() {
        let mk = |id: u32, role: &str, children: Vec<u32>| AxNode {
            id,
            parent_id: None,
            depth: 0,
            flags: AxFlags::default(),
            role: role.into(),
            label: String::new(),
            value: None,
            value_total_chars: None,
            bounds: None,
            shortcut: None,
            secondary_actions: Vec::new(),
            children,
        };
        let chrome_only = vec![
            mk(1, "frame", vec![2]),
            mk(2, "panel", vec![3, 4]),
            mk(3, "tool bar", vec![]),
            mk(4, "filler", vec![]),
        ];
        assert!(tree_needs_web_settle(&chrome_only, true));
        assert!(!tree_needs_web_settle(&chrome_only, false));
        let empty_doc = vec![mk(1, "frame", vec![2]), mk(2, "document web", vec![])];
        assert!(tree_needs_web_settle(&empty_doc, false));
        let populated_doc = vec![mk(1, "frame", vec![2]), mk(2, "document web", vec![3]), mk(3, "push button", vec![])];
        assert!(!tree_needs_web_settle(&populated_doc, true));
        let root_only = vec![mk(1, "frame", vec![])];
        assert!(tree_needs_web_settle(&root_only, true));
        assert!(!tree_needs_web_settle(&root_only, false));
    }
}
