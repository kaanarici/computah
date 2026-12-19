//! Wayland RemoteDesktop + ScreenCast. A store contains only a single-use hint.
//! Only a successful Start response on the current connection grants input.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;

pub const CONSENT_HINT: &str = "Call foreground() and grant RemoteDesktop input and ScreenCast sharing consent in the Wayland desktop portal. If unavailable, enable xdg-desktop-portal and its desktop backend.";
pub const KEYBOARD: u32 = 1;
pub const POINTER: u32 = 2;

pub fn handle_token() -> io::Result<String> {
    let mut random = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut random)?;
    Ok(format!("computah_{:032x}", u128::from_ne_bytes(random)))
}

pub fn request_path(sender: &str, token: &str) -> Option<String> {
    let sender = sender.strip_prefix(':')?.replace('.', "_");
    let valid = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    (valid(&sender) && valid(token)).then(|| format!("/org/freedesktop/portal/desktop/request/{sender}/{token}"))
}

pub enum Selection { Devices, Sources }

#[derive(serde::Serialize)]
#[serde(untagged)]
pub enum OptionValue<'a> { Text(&'a str), Uint(u32) }

impl Selection {
    pub fn options<'a>(&self, token: &'a str, version: u32, restore: Option<&'a str>) -> HashMap<&'static str, OptionValue<'a>> {
        use OptionValue::{Text, Uint};
        let types = match self {
            Self::Devices => KEYBOARD | POINTER,
            Self::Sources => 1 | 2, // Monitor or window, one source.
        };
        let mut options = HashMap::from([("handle_token", Text(token)), ("types", Uint(types))]);
        // ScreenCast forbids persistence options on a combined RemoteDesktop session.
        if matches!(self, Self::Devices) && version >= 2 {
            options.insert("persist_mode", Uint(2));
            if let Some(saved) = restore {
                options.insert("restore_token", Text(saved));
            }
        }
        options
    }
}

pub fn check_response(status: u32) -> Result<(), &'static str> {
    match status {
        0 => Ok(()),
        1 => Err("portal consent cancelled"),
        _ => Err("portal request denied or failed"),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Consent { Pending, Granted(u32), Eis, Closed }

impl Consent {
    pub fn grant(&mut self, devices: u32) -> Result<(), &'static str> {
        if *self != Self::Pending || devices & (KEYBOARD | POINTER) == 0 {
            return Err("no active portal input grant");
        }
        *self = Self::Granted(devices);
        Ok(())
    }

    pub fn require(self, device: u32) -> Result<(), &'static str> {
        match self {
            Self::Granted(mask) if mask & device == device => Ok(()),
            Self::Eis => Err("EIS has exclusive control of portal input"),
            _ => Err(CONSENT_HINT),
        }
    }
}

pub struct TokenStore(pub PathBuf);

impl TokenStore {
    pub fn load(&self) -> io::Result<Option<String>> {
        let file = match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&self.0) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        let meta = file.metadata()?;
        if !meta.is_file() || meta.permissions().mode() & 0o077 != 0 || meta.len() > 4096 {
            return Err(io::Error::other("expected a private Wayland restore token file (0600)"));
        }
        let mut token = String::new();
        file.take(4097).read_to_string(&mut token)?;
        Ok((!token.is_empty() && token.len() <= 4096).then_some(token))
    }

    pub fn save(&self, token: &str) -> io::Result<()> {
        let dir = self.0.parent().ok_or_else(|| io::Error::other("invalid Wayland token path"))?;
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let tmp = dir.join(handle_token()?);
        let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        let result = file.write_all(token.as_bytes()).and_then(|()| fs::rename(&tmp, &self.0));
        if result.is_err() {
            drop(fs::remove_file(tmp));
        }
        result
    }
}

#[cfg(target_os = "linux")]
pub use native::PortalSession;

#[cfg(target_os = "linux")]
mod native {
    use super::*;
    use super::super::{atspi, derive_surface_id, state};
    use crate::protocol::Rect;
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::{Duration, Instant};
    use zbus::blocking::{Connection, MessageIterator, connection::Builder};
    use zbus::zvariant::{OwnedFd, OwnedObjectPath, OwnedValue, Value};
    use zbus::{Error, MatchRule, Message, Result};

    const DESKTOP: &str = "org.freedesktop.portal.Desktop";
    const PATH: &str = "/org/freedesktop/portal/desktop";
    const REMOTE: &str = "org.freedesktop.portal.RemoteDesktop";
    const CAST: &str = "org.freedesktop.portal.ScreenCast";
    const SESSION: &str = "org.freedesktop.portal.Session";
    const REQUEST: &str = "org.freedesktop.portal.Request";
    type Dict = HashMap<String, OwnedValue>;
    type Options<'a> = HashMap<&'static str, Value<'a>>;

    fn failure(reason: &str) -> Error { Error::Failure(reason.into()) }

    #[derive(Debug)]
    pub struct Stream {
        pub node_id: u32,
        pub size: Option<(i32, i32)>,
        pub position: Option<(i32, i32)>,
        pub source_type: Option<u32>,
    }

    impl Stream {
        fn parse((node_id, mut properties): (u32, Dict)) -> Result<Self> {
            Ok(Self {
                node_id,
                size: properties.remove("size").map(TryInto::try_into).transpose()?,
                position: properties.remove("position").map(TryInto::try_into).transpose()?,
                source_type: properties.remove("source_type").map(u32::try_from).transpose()?,
            })
        }
    }

    // GNOME's window stream has a monitor-sized buffer and no window ID. Bind only
    // a fresh, unambiguous choice in the portal backend's own accessibility tree.
    // A restored grant, focus alone, or matching dimensions cannot identify pixels.
    struct Window {
        conn: Connection,
        pid: u32,
        obj: Obj,
        title: String,
        bounds: Rect,
    }

    impl Window {
        fn focused(conn: &Connection) -> Option<Self> {
            let windows = atspi::app_windows_with_apps(conn, None);
            let mut active = windows.iter().filter(|(_, _, win)| {
                atspi::states(conn, win).is_some_and(|s| s.has(state::ACTIVE) && s.has(state::SHOWING))
            });
            let (pid, _, obj) = active.next()?;
            let title = atspi::name(conn, obj)?;
            if active.next().is_some() || title.is_empty() || windows.iter().any(|(_, _, other)| {
                other != obj && atspi::name(conn, other).as_ref() == Some(&title)
            }) {
                return None;
            }
            Some(Self { conn: conn.clone(), pid: *pid, obj: obj.clone(), title, bounds: atspi::extents(conn, obj)? })
        }

        fn matches(&self, pid: u32, id: u64) -> bool {
            let conn = &self.conn;
            let win = &self.obj;
            self.pid == pid && derive_surface_id(pid, &win.bus, &win.path) == id
                && atspi::bus_pid(conn, &win.bus) == Some(pid)
                && atspi::states(conn, win).is_some_and(|s| s.has(state::ACTIVE) && s.has(state::SHOWING)
                    && !s.has(state::DEFUNCT) && !s.has(state::ICONIFIED))
                && atspi::name(conn, win).as_ref() == Some(&self.title)
                && atspi::extents(conn, win) == Some(self.bounds)
        }
    }

    struct Chooser {
        backend: u32,
        target: Window,
        choice: Option<(Obj, Obj)>,
        selected: bool,
    }

    impl Chooser {
        fn new(bus: &Connection, conn: &Connection) -> Option<Self> {
            let backend = atspi::bus_pid(bus, "org.freedesktop.impl.portal.desktop.gnome")?;
            if !atspi::app_windows_with_apps(conn, Some(backend)).is_empty() { return None; }
            let target = Window::focused(conn)?;
            Some(Self { backend, target, choice: None, selected: false })
        }

        fn observe(&mut self) -> Option<()> {
            let conn = &self.target.conn;
            if self.choice.is_none() {
                let dialogs = atspi::app_windows_with_apps(conn, Some(self.backend));
                let [(_, _, dialog)] = dialogs.as_slice() else { return None };
                if !atspi::states(conn, dialog)?.has(state::ACTIVE) { return None; }
                let deadline = Instant::now() + Duration::from_millis(150);
                let item = atspi::find_descendant(conn, dialog, &["list item"],
                    &[state::SELECTABLE, state::SHOWING, state::SELECTED], 20, deadline)?;
                let list = atspi::parent(conn, &item)?;
                if list.bus != item.bus || atspi::bus_pid(conn, &item.bus) != Some(self.backend) { return None; }
                self.choice = Some((list, item));
            }
            let (list, item) = self.choice.as_ref()?;
            let states = atspi::states(conn, item)?;
            // The list disappears during dialog teardown, before Start replies.
            // Only a complete sample can establish a selection.
            let title = atspi::name(conn, item)?;
            let children = atspi::children(conn, list);
            if children.is_empty() { return None; }
            self.selected = states.has(state::SELECTED) && states.has(state::SHOWING)
                && children.as_slice() == std::slice::from_ref(item)
                && title == self.target.title;
            Some(())
        }
    }

    pub struct PortalSession {
        bus: Connection,
        owner: String,
        handle: OwnedObjectPath,
        version: u32,
        state: Arc<Mutex<Consent>>,
        streams: Vec<Stream>,
        pipewire: Mutex<Option<OwnedFd>>,
        window: Option<Window>,
    }

    impl Drop for PortalSession {
        fn drop(&mut self) {
            if self.active() {
                drop(self.bus.call_method(Some(self.owner.as_str()), &self.handle, Some(SESSION), "Close", &()));
            }
            // Dedicated connection. Closing it also aborts failed setup and wakes the signal reader.
            drop(self.bus.clone().close());
        }
    }

    impl PortalSession {
        pub fn start(store: Option<&TokenStore>) -> Result<Self> {
            Self::start_with_window(store, None)
        }

        pub(in crate::platform::linux) fn start_with_window(store: Option<&TokenStore>, a11y: Option<&Connection>) -> Result<Self> {
            let bus = Builder::session()?.method_timeout(Duration::from_secs(3)).build()?;
            let version = bus.call_method(Some(DESKTOP), PATH, Some("org.freedesktop.DBus.Properties"),
                "Get", &(REMOTE, "version"))?;
            let owner = version.header().sender().ok_or_else(|| failure("missing portal owner"))?.to_string();
            let version = u32::try_from(version.body().deserialize::<OwnedValue>()?)?;
            let sender = bus.unique_name().ok_or_else(|| failure("missing bus name"))?.as_str();
            let token = handle_token()?;
            let handle = OwnedObjectPath::try_from(format!("{PATH}/session/{}/{token}", sender[1..].replace('.', "_")))?;
            let state = Arc::new(Mutex::new(Consent::Pending));
            let mut session = Self { bus, owner, handle, version, state, streams: Vec::new(),
                pipewire: Mutex::new(None), window: None };
            let responses = session.subscribe()?;
            let deadline = Instant::now() + Duration::from_secs(45);
            let request = |mut chooser: Option<&mut Chooser>, send: &dyn Fn(&str) -> Result<Message>| -> Result<Dict> {
                let id = handle_token()?;
                let handle = send(&id)?.body().deserialize::<OwnedObjectPath>()?;
                let sender = session.bus.unique_name().ok_or_else(|| failure("missing bus name"))?;
                if request_path(sender.as_str(), &id).as_deref() != Some(handle.as_str()) {
                    return Err(failure("unexpected portal request handle"));
                }
                loop {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    let wait = if chooser.is_some() { remaining.min(Duration::from_millis(25)) } else { remaining };
                    let response = match responses.recv_timeout(wait) {
                        Ok(msg) => msg,
                        Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < deadline => {
                            if let Some(watch) = chooser.as_deref_mut() { let _ = watch.observe(); }
                            continue;
                        }
                        Err(_) => {
                            drop(session.bus.call_method(Some(session.owner.as_str()), &handle, Some(REQUEST), "Close", &()));
                            return Err(failure("portal consent timed out or closed"));
                        }
                    };
                    if response.header().path().map(|p| p.as_str()) == Some(handle.as_str()) {
                        let (status, results) = response.body().deserialize::<(u32, Dict)>()?;
                        check_response(status).map_err(failure)?;
                        return Ok(results);
                    }
                }
            };
            let mut created = request(None, &|id| {
                let opts = Options::from([("handle_token", Value::from(id)), ("session_handle_token", Value::from(token.as_str()))]);
                session.call(REMOTE, "CreateSession", &(opts,))
            })?;
            let handle = created.remove("session_handle").ok_or_else(|| failure("missing session handle"))?;
            // XDG originally specified an object path but actually returns a string.
            let path = <&str>::try_from(&handle).ok()
                .or_else(|| <&zbus::zvariant::ObjectPath>::try_from(&handle).ok().map(|p| p.as_str()));
            if path != Some(session.handle.as_str()) {
                return Err(failure("unexpected session handle"));
            }
            let store = store.filter(|_| version >= 2);
            let restore = store.map(TokenStore::load).transpose()?.flatten();
            for (interface, method, selection) in [
                (REMOTE, "SelectDevices", Selection::Devices), (CAST, "SelectSources", Selection::Sources)
            ] {
                request(None, &|id| {
                    let opts: Options<'_> = selection.options(id, version, restore.as_deref()).into_iter()
                        .map(|(k, v)| (k, match v {
                            OptionValue::Text(s) => Value::from(s),
                            OptionValue::Uint(u) => Value::from(u),
                        })).collect();
                    session.call(interface, method, &(&session.handle, opts))
                })?;
            }
            let mut chooser = a11y.and_then(|conn| Chooser::new(&session.bus, conn));
            let mut started = request(chooser.as_mut(), &|id| {
                let opts = Options::from([("handle_token", Value::from(id))]);
                session.call(REMOTE, "Start", &(&session.handle, "", opts))
            })?;
            let devices = started.remove("devices").ok_or_else(|| failure("missing device grant"))?;
            session.state.lock().map_err(|_| failure("portal state lost"))?.grant(u32::try_from(devices)?).map_err(failure)?;
            if let Some(store) = store {
                let new_token = started.remove("restore_token").map(String::try_from).transpose()?;
                if let Some(token) = new_token {
                    store.save(&token)?;
                } else if restore.is_some() {
                    store.save("")?;
                }
            }
            if let Some(streams) = started.remove("streams") {
                session.streams = Vec::<(u32, Dict)>::try_from(streams)?.into_iter().map(Stream::parse).collect::<Result<_>>()?;
                if !session.streams.is_empty() {
                    session.pipewire = Mutex::new(Some(session.fd(CAST, "OpenPipeWireRemote")?));
                    session.window = chooser.filter(|c| c.selected).map(|c| c.target);
                }
            }
            Ok(session)
        }

        // Register before CreateSession. The portal can emit Response before the call returns.
        // Pin the unique sender for both directions, including revocation via Session.Closed.
        fn subscribe(&self) -> Result<mpsc::Receiver<Message>> {
            let rule = MatchRule::builder().msg_type(zbus::message::Type::Signal)
                .sender(self.owner.as_str())?.path_namespace(PATH)?.build();
            let signals = MessageIterator::for_match_rule(rule, &self.bus, None)?;
            let (tx, rx) = mpsc::channel();
            let state = Arc::clone(&self.state);
            let path = self.handle.clone();
            std::thread::Builder::new().name("computah-portal".into()).spawn(move || {
                for message in signals.map_while(Result::ok) {
                    let header = message.header();
                    let interface = header.interface().map(|i| i.as_str());
                    let member = header.member().map(|m| m.as_str());
                    if interface == Some(SESSION) && member == Some("Closed")
                        && header.path().map(|p| p.as_str()) == Some(path.as_str()) {
                        break;
                    }
                    if interface == Some(REQUEST) && member == Some("Response") {
                        drop(tx.send(message));
                    }
                }
                if let Ok(mut grant) = state.lock() { *grant = Consent::Closed; }
            })?;
            Ok(rx)
        }

        fn call(&self, interface: &str, method: &str, body: &(impl serde::Serialize + zbus::zvariant::DynamicType)) -> Result<Message> {
            self.bus.call_method(Some(self.owner.as_str()), PATH, Some(interface), method, body)
        }

        fn fd(&self, interface: &str, method: &str) -> Result<OwnedFd> {
            self.call(interface, method, &(&self.handle, Options::new()))?.body().deserialize()
        }

        pub fn active(&self) -> bool {
            !self.bus.is_closed() && self.state.lock().is_ok_and(|s| matches!(*s, Consent::Granted(_) | Consent::Eis))
        }

        pub fn streams(&self) -> &[Stream] {
            if self.active() { &self.streams } else { &[] }
        }

        pub(in crate::platform::linux) fn window_bounds(&self, pid: u32, id: u64) -> Option<Rect> {
            let window = self.window.as_ref()?;
            (self.active() && window.matches(pid, id)).then_some(window.bounds)
        }

        // A PipeWire protocol connection cannot be reused or dup'ed for a new reader.
        pub(in crate::platform::linux) fn pipewire_fd(&self) -> Result<std::os::fd::OwnedFd> {
            if !self.active() { return Err(failure(CONSENT_HINT)); }
            let first = self.pipewire.lock().map_err(|_| failure("portal state lost"))?.take();
            Ok(first.map_or_else(|| self.fd(CAST, "OpenPipeWireRemote"), Ok)?.into())
        }

        /// A successful v2 handoff disables Notify* for the rest of this session.
        pub fn connect_to_eis(&mut self) -> Result<OwnedFd> {
            if self.version < 2 || !self.active() { return Err(failure("EIS requires RemoteDesktop v2 consent")); }
            let mut state = self.state.lock().map_err(|_| failure(CONSENT_HINT))?;
            if !matches!(*state, Consent::Granted(_)) { return Err(failure(CONSENT_HINT)); }
            let fd = self.fd(REMOTE, "ConnectToEIS")?;
            *state = Consent::Eis;
            Ok(fd)
        }

        pub(super) fn require(&self, devices: u32) -> Result<()> {
            self.state.lock().map_err(|_| failure(CONSENT_HINT))?.require(devices).map_err(failure)
        }

        fn notify(&self, device: u32, method: &str, args: &(impl serde::Serialize + zbus::zvariant::DynamicType)) -> Result<()> {
            self.require(device)?;
            self.call(REMOTE, method, args)?.body().deserialize()
        }

        pub fn keysym(&self, sym: i32, pressed: bool) -> Result<()> {
            self.notify(KEYBOARD, "NotifyKeyboardKeysym", &(&self.handle, Options::new(), sym, u32::from(pressed)))
        }

        pub fn button(&self, button: i32, pressed: bool) -> Result<()> {
            self.notify(POINTER, "NotifyPointerButton", &(&self.handle, Options::new(), button, u32::from(pressed)))
        }

        pub fn scroll(&self, axis: u32, steps: i32) -> Result<()> {
            self.notify(POINTER, "NotifyPointerAxisDiscrete", &(&self.handle, Options::new(), axis, steps))
        }

        pub(super) fn project(&self, x: f64, y: f64) -> Result<(u32, f64, f64)> {
            let [Stream { node_id, source_type: Some(1), position: Some((left, top)), size: Some((w, h)) }] = self.streams() else {
                return Err(failure("select a monitor with known position and size; a window stream cannot prove target identity"));
            };
            let (x, y) = (x - f64::from(*left), y - f64::from(*top));
            if !(0.0..f64::from(*w)).contains(&x) || !(0.0..f64::from(*h)).contains(&y) {
                return Err(failure("point outside selected Wayland monitor"));
            }
            Ok((*node_id, x, y))
        }

        pub fn motion(&self, x: f64, y: f64) -> Result<()> {
            let (node, x, y) = self.project(x, y)?;
            self.notify(POINTER, "NotifyPointerMotionAbsolute", &(&self.handle, Options::new(), node, x, y))
        }
    }

    // Independent transport check. A selected stream alone cannot prove the leased window.
    #[test]
    #[ignore = "requires the disposable GNOME session in tests/e2e/wayland"]
    fn live_portal_transport() -> std::result::Result<(), Box<dyn std::error::Error>> {
        use std::os::fd::OwnedFd as StdFd;
        use std::process::{Command, Stdio};

        use crate::platform::linux::{LinuxDriver, SurfaceDriver};
        let mut driver = LinuxDriver::new(&StartupEnv::capture());
        driver.portal_store = None;
        let target = driver.collect_windows(None).into_iter()
            .find(|w| w.focused && w.title == "ComputahFixture").ok_or("no focused GTK fixture")?;
        let pid = target.surface.pid;
        let id = target.window_id;
        driver.enter_foreground("transport", "window test").map_err(|e| e.message)?;
        let mut slot = driver.foreground.lock().map_err(|_| "lost foreground")?;
        let session = slot.active.as_mut().and_then(|(_, guard)| guard.portal.as_mut())
            .and_then(Arc::get_mut).ok_or("missing portal session")?;
        let [stream] = session.streams() else { return Err("expected one ScreenCast stream".into()) };
        println!("ScreenCast {stream:?}");
        assert_eq!(stream.source_type, Some(2));
        let path = format!("path={}", stream.node_id);
        let fd = session.pipewire_fd()?;
        let status = Command::new("gst-launch-1.0")
            .args(["-q", "pipewiresrc", "fd=0", &path, "num-buffers=1", "!", "videoconvert",
                "!", "pngenc", "!", "filesink", "location=window.png"])
            .stdin(fd).status()?;
        assert!(status.success(), "ScreenCast frame reader: {status}");
        let eis = StdFd::from(session.connect_to_eis()?);
        let status = Command::new("./send-key").stdin(eis).status()?;
        assert!(status.success(), "libei sender: {status}");
        drop(slot);
        let capture = |window| driver.capture_window(pid, window, 1440);
        let image = capture(id).map_err(|e| e.message)?;
        assert_eq!(image.captured_bounds, target.bounds);
        assert_eq!((image.width, image.height), (target.bounds.width as u32, target.bounds.height as u32));
        // Decode the driver's PNG independently. The transport probe above can
        // still succeed if capture returns an empty or channel-swapped image.
        let mut check = Command::new("/usr/bin/python3").args(["-c", r#"
import base64, io, sys
from PIL import Image
png = base64.b64decode(sys.stdin.buffer.read(), validate=True)
im = Image.open(io.BytesIO(png)).convert("RGB")
green = sum(1 for r,g,b in im.getdata() if abs(r-33)+abs(g-196)+abs(b-123) < 10)
assert green > 50000, f"Got {green} green pixels in driver PNG"
print(f"Driver PNG {im.size} contains {green} green pixels")
"#]).stdin(Stdio::piped()).spawn()?;
        let encoded = image.data_url.strip_prefix("data:image/png;base64,").ok_or("missing PNG")?;
        check.stdin.take().ok_or("missing stdin")?.write_all(encoded.as_bytes())?;
        assert!(check.wait()?.success());
        let wrong = capture(id ^ 1).err().ok_or("returned pixels for a different window")?;
        assert_eq!(wrong.refusal, Some(RefusalCode::SurfaceIdentityUnproven));
        let again = capture(id).map_err(|e| e.message)?;
        assert_eq!(again.window_id, id);
        println!("Window crop {}x{}; same PID, wrong window refused; repeated capture passed", image.width, image.height);
        Ok(())
    }
}

#[cfg(target_os = "linux")]
use super::{ActionContext, ActionEffect, ActionKind, AtSpiRef, Connection, DeliveryMode, LinuxDriver,
    MouseButton, NewlineMode, Obj, RefusalCode, StartupEnv, atspi, input, state};

#[cfg(target_os = "linux")]
impl TokenStore {
    #[allow(clippy::disallowed_methods, reason = "Linux driver startup boundary for the portal path override")]
    pub(super) fn at_startup(env: &StartupEnv) -> Option<Self> {
        if let Some(path) = std::env::var_os("COMPUTAH_WAYLAND_TOKEN_PATH").filter(|s| !s.is_empty()) {
            return Some(Self(path.into()));
        }
        let root = env.xdg_state_home.clone().filter(|p| p.is_absolute())
            .or_else(|| env.home_dir.as_ref().map(|p| p.join(".local/state")))?;
        Some(Self(root.join("computah/wayland-portal-token")))
    }
}

#[cfg(target_os = "linux")]
pub(super) fn is_input(kind: &ActionKind) -> bool {
    matches!(kind, ActionKind::Click { .. } | ActionKind::Hover { .. } | ActionKind::Drag { .. }
        | ActionKind::Scroll { .. } | ActionKind::PressKey { .. } | ActionKind::TypeText { .. })
}

#[cfg(target_os = "linux")]
impl LinuxDriver {
    pub(super) fn wayland_input(&self, ctx: &ActionContext<'_>, window: Option<(&Connection, &Obj)>,
        element: Option<&AtSpiRef>) -> ActionEffect {
        let Some(session) = ctx.fence.foreground_id().and_then(|id| self.portal_session(Some(id)))
            .filter(|_| ctx.delivery_mode == DeliveryMode::Foreground) else {
            return ActionEffect::refused(RefusalCode::BackgroundUnavailable, CONSENT_HINT);
        };
        let unproven = || ActionEffect::refused(RefusalCode::SurfaceIdentityUnproven,
            "focus the leased Wayland window and observe it again; portal consent does not identify a window");
        let Some((conn, win)) = window else { return unproven() };
        let keyboard = matches!(ctx.kind, ActionKind::PressKey { .. } | ActionKind::TypeText { .. });
        let devices = match ctx.kind {
            ActionKind::Click { modifiers, .. } if !modifiers.is_empty() => POINTER | KEYBOARD,
            _ if keyboard => KEYBOARD,
            _ => POINTER,
        };
        if session.require(devices).is_err() {
            return ActionEffect::refused(RefusalCode::PermissionDenied, CONSENT_HINT);
        }
        if (ctx.resolved_element.is_some() && element.is_none()) || ctx.secondary_element.is_some() {
            return unproven();
        }
        let check = || {
            if atspi::bus_pid(conn, &win.bus) != Some(ctx.lease.app.pid)
                || !atspi::states(conn, win).is_some_and(|s| s.has(state::ACTIVE) && s.has(state::SHOWING)
                    && !s.has(state::ICONIFIED) && !s.has(state::DEFUNCT))
                || atspi::extents(conn, win) != Some(ctx.snapshot.window_bounds)
                || (keyboard && element.is_some_and(|r| !atspi::states(conn, &r.obj).is_some_and(|s| s.has(state::FOCUSED)))) {
                return Err(unproven());
            }
            ctx.fence.check()
        };
        let invalid = |reason: String| ActionEffect::refused(RefusalCode::InvalidAction, reason);
        let uncertain = |e: zbus::Error| ActionEffect::Unverifiable {
            reason: format!("Wayland input interrupted ({e}). {CONSENT_HINT}"), delivery_uncertain: true,
        };
        // Release held keys/buttons even when a subsequent post is fenced out.
        let with_keys = |keys: &[u64], action: &dyn Fn() -> Result<(), ActionEffect>| {
            let mut held = Vec::new();
            let mut result = (|| {
                for &key in keys {
                    check()?;
                    held.push(key);
                    session.keysym(key as i32, true).map_err(uncertain)?;
                }
                action()
            })();
            for key in held.into_iter().rev() {
                result = result.and(session.keysym(key as i32, false).map_err(uncertain));
            }
            result
        };
        let validate_point = |point: Option<(f64, f64)>| {
            let Some((x, y)) = point.filter(|&(x,y)| ctx.snapshot.window_bounds.contains(x,y)) else {
                return Err(unproven());
            };
            self.retained_point_hit(&ctx.snapshot.snapshot_id, &win.bus, x, y)?;
            session.project(x, y).map_err(|e| ActionEffect::refused(RefusalCode::SurfaceIdentityUnproven, e.to_string()))?;
            Ok((x,y))
        };
        let move_to = |point| {
            let (x,y) = validate_point(point)?;
            check()?;
            session.motion(x, y).map_err(uncertain)
        };
        let button = |code, drag| {
            check()?;
            let result = session.button(code, true).map_err(uncertain)
                .and_then(|()| if drag { move_to(ctx.secondary_point) } else { Ok(()) });
            result.and(session.button(code, false).map_err(uncertain))
        };
        let result = (|| match ctx.kind {
            ActionKind::PressKey { chord, .. } => {
                let (mut keys, sym) = input::chord_keysyms(chord).map_err(invalid)?;
                keys.push(sym);
                with_keys(&keys, &|| Ok(()))
            }
            ActionKind::TypeText { text, newline_mode, .. } => {
                if text.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')) {
                    return Err(invalid("unsupported control character".into()));
                }
                for (count, ch) in text.replace("\r\n", "\n").chars().enumerate() {
                    let sym = input::char_keysym(ch);
                    let keys = [0xffe1, sym];
                    let shift = ch == '\n' && *newline_mode == NewlineMode::ShiftEnter;
                    if let Err(e) = with_keys(&keys[usize::from(!shift)..], &|| Ok(())) {
                        return Err(ActionEffect::partial(count as u32, format!("Wayland typing stopped: {e:?}")).unwrap_or(e));
                    }
                }
                Ok(())
            }
            ActionKind::Click { button: mouse, click_count, modifiers, .. } => {
                let code = match mouse { MouseButton::Left => 0x110, MouseButton::Right => 0x111, MouseButton::Middle => 0x112 };
                let mods = if modifiers.is_empty() { Vec::new() } else {
                    input::chord_keysyms(&format!("{}+a", modifiers.join("+"))).map_err(invalid)?.0
                };
                move_to(ctx.resolved_point)?;
                with_keys(&mods, &|| {
                    for _ in 0..*click_count { button(code, false)?; }
                    Ok(())
                })
            }
            ActionKind::Hover { .. } => move_to(ctx.resolved_point),
            ActionKind::Drag { .. } => {
                validate_point(ctx.secondary_point)?;
                move_to(ctx.resolved_point)?;
                button(0x110, true)
            }
            ActionKind::Scroll { direction, amount, .. } if amount.is_finite() => {
                use crate::ScrollDirection::*;
                let axis = u32::from(matches!(direction, Left | Right));
                let sign = if matches!(direction, Left | Up) { -1 } else { 1 };
                move_to(ctx.resolved_point)?;
                check()?;
                session.scroll(axis, sign * amount.abs().round().clamp(1.0, 50.0) as i32).map_err(uncertain)
            }
            _ => Err(invalid("unsupported Wayland input".into())),
        })();
        match result {
            Ok(()) => ActionEffect::unverifiable("Wayland RemoteDesktop accepted input; recipient effect unknown"),
            Err(e) => e,
        }
    }
}
