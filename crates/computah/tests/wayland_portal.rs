//! Portable tests use the same request and consent code as the Linux transport.
#![cfg(unix)]

#[cfg(not(target_os = "linux"))]
#[path = "../src/platform/linux/wayland.rs"]
mod wayland;
#[cfg(target_os = "linux")]
use computah::platform::linux::wayland;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use wayland::{Consent, KEYBOARD, POINTER, Selection, TokenStore, handle_token, request_path};

#[test]
fn request_paths_are_scoped_to_the_callers_unique_bus_name() -> std::io::Result<()> {
    let token = handle_token()?;
    assert_ne!(token, handle_token()?);
    assert_eq!(request_path(":1.42", &token).as_deref(),
        Some(format!("/org/freedesktop/portal/desktop/request/1_42/{token}").as_str()));
    for (name, token) in [("1.42", "x"), (":1.42", "x/y"), (":1.42", "x-y"), (":", "x"), (":1.42", "")] {
        assert_eq!(request_path(name, token), None);
    }
    Ok(())
}

#[test]
fn combined_session_persistence_belongs_to_remote_desktop_v2_only() {
    use serde_json::json;
    let options = |selection: Selection, version| json!(selection.options("abc", version, Some("saved")));
    let base = json!({"handle_token":"abc", "types":3});
    assert_eq!(options(Selection::Devices, 1), base);
    assert_eq!(options(Selection::Sources, 6), base);
    assert_eq!(options(Selection::Devices, 2),
        json!({"handle_token":"abc", "types":3, "persist_mode":2, "restore_token":"saved"}));
    assert_eq!(json!(Selection::Devices.options("xyz", 2, None)),
        json!({"handle_token":"xyz", "types":3, "persist_mode":2}));
}

#[test]
fn consent_requires_success_and_actual_grants_and_cannot_reopen() {
    let mut state = Consent::Pending;
    assert!(state.require(POINTER).is_err());
    assert!(state.grant(0).is_err());
    state.grant(KEYBOARD).unwrap_or_else(|e| panic!("{e}"));
    assert!(state.require(KEYBOARD).is_ok());
    assert!(state.require(POINTER).is_err());
    assert!(state.grant(POINTER).is_err());
    state = Consent::Eis;
    assert!(state.require(KEYBOARD).is_err());
    state = Consent::Closed;
    assert!(state.grant(3).is_err());
    assert!(state.require(KEYBOARD).is_err());
    assert!(wayland::check_response(0).is_ok());
    assert!(wayland::check_response(1).is_err());
    assert!(wayland::check_response(2).is_err());
    assert!(wayland::check_response(99).is_err());
    for word in ["foreground()", "RemoteDesktop", "ScreenCast", "consent"] {
        assert!(wayland::CONSENT_HINT.contains(word));
    }
}

#[test]
fn restore_tokens_rotate_privately_and_never_follow_links() -> std::io::Result<()> {
    let dir = std::env::temp_dir().join(handle_token()?);
    let store = TokenStore(dir.join("state/token"));
    assert!(store.load()?.is_none());
    store.save("first")?;
    assert_eq!(store.load()?.as_deref(), Some("first"));
    store.save("second")?;
    assert_eq!(store.load()?.as_deref(), Some("second"));
    assert_eq!(fs::metadata(&store.0)?.permissions().mode() & 0o777, 0o600);
    fs::set_permissions(&store.0, fs::Permissions::from_mode(0o644))?;
    assert!(store.load().is_err());
    let link = TokenStore(dir.join("link"));
    std::os::unix::fs::symlink(&store.0, &link.0)?;
    assert!(link.load().is_err());
    link.save("different")?;
    assert_eq!(fs::read_to_string(&store.0)?, "second");
    fs::remove_dir_all(dir)
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use computah::platform::linux::LinuxDriver;
    use computah::{StartupEnv, SurfaceDriver, RefusalCode};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, atomic::{AtomicU32, Ordering::SeqCst}};
    use zbus::{Connection, fdo, message::Header, zvariant::{OwnedFd, OwnedObjectPath, OwnedValue, Value}};

    const ROOT: &str = "/org/freedesktop/portal/desktop";
    type Options = HashMap<String, OwnedValue>;
    type Results<'a> = HashMap<&'a str, Value<'a>>;

    #[derive(Default)]
    struct Trace {
        calls: Mutex<Vec<String>>,
        session: Mutex<String>,
        status: AtomicU32,
        version: AtomicU32,
        grants: AtomicU32,
    }

    impl Trace {
        fn log(&self, session: &OwnedObjectPath, entry: impl Into<String>) {
            assert_eq!(self.session.lock().as_deref().map(String::as_str).ok(), Some(session.as_str()));
            self.calls.lock().unwrap_or_else(|e| panic!("{e}")).push(entry.into());
        }

        fn take(&self) -> Vec<String> {
            std::mem::take(&mut *self.calls.lock().unwrap_or_else(|e| panic!("{e}")))
        }
    }

    // Form the paths independently of the client, and race the method reply on purpose.
    fn path(h: &Header<'_>, kind: &str, options: &Options, key: &str) -> zbus::Result<OwnedObjectPath> {
        let sender = h.sender().ok_or(fdo::Error::Failed("no sender".into()))?.as_str();
        let token = <&str>::try_from(&options[key])?;
        Ok(format!("{ROOT}/{kind}/{}/{token}", sender[1..].replace('.', "_")).try_into()?)
    }

    async fn respond(c: &Connection, h: Header<'_>, opts: Options, status: u32, results: Results<'_>) -> fdo::Result<OwnedObjectPath> {
        let request = path(&h, "request", &opts, "handle_token")?;
        c.emit_signal(h.sender().cloned(), format!("{ROOT}/request/other/stale").as_str(),
            "org.freedesktop.portal.Request", "Response", &(1u32, Results::new())).await?;
        c.emit_signal(h.sender().cloned(), &request, "org.freedesktop.portal.Request", "Response", &(status, results)).await?;
        Ok(request)
    }

    fn fd() -> fdo::Result<OwnedFd> {
        Ok(std::os::fd::OwnedFd::from(fs::File::open("/dev/null").map_err(zbus::Error::from)?).into())
    }

    struct Remote(Arc<Trace>);

    #[zbus::interface(name = "org.freedesktop.portal.RemoteDesktop")]
    impl Remote {
        #[zbus(property, name = "version")]
        fn version(&self) -> u32 { self.0.version.load(SeqCst) }

        async fn create_session(&self, opts: Options, #[zbus(connection)] c: &Connection, #[zbus(header)] h: Header<'_>) -> fdo::Result<OwnedObjectPath> {
            let session = path(&h, "session", &opts, "session_handle_token")?;
            *self.0.session.lock().unwrap_or_else(|e| panic!("{e}")) = session.to_string();
            self.0.log(&session, "create");
            respond(c, h, opts, 0, HashMap::from([("session_handle", Value::from(session.as_str()))])).await
        }

        async fn select_devices(&self, session: OwnedObjectPath, opts: Options, #[zbus(connection)] c: &Connection,
            #[zbus(header)] h: Header<'_>) -> fdo::Result<OwnedObjectPath> {
            assert_eq!(u32::try_from(&opts["types"]).map_err(zbus::Error::from)?, 3);
            let persist = opts.get("persist_mode").map(u32::try_from).transpose().map_err(zbus::Error::from)?;
            assert_eq!(persist, (self.version() >= 2).then_some(2));
            let saved = opts.get("restore_token").map(<&str>::try_from).transpose().map_err(zbus::Error::from)?;
            self.0.log(&session, format!("devices:{}", saved.unwrap_or("-")));
            respond(c, h, opts, 0, HashMap::new()).await
        }

        async fn start(&self, session: OwnedObjectPath, parent: String, opts: Options,
            #[zbus(connection)] c: &Connection, #[zbus(header)] h: Header<'_>) -> fdo::Result<OwnedObjectPath> {
            assert_eq!(parent, "");
            self.0.log(&session, "start");
            let metadata = HashMap::from([("size", Value::from((1920i32, 1080i32))),
                ("position", Value::from((-100i32, 0i32))), ("source_type", Value::from(1u32))]);
            let mut values = HashMap::from([("devices", Value::from(self.0.grants.load(SeqCst))),
                ("streams", Value::from(vec![(71u32, metadata)]))]);
            if self.version() >= 2 { values.insert("restore_token", Value::from("renewed")); }
            respond(c, h, opts, self.0.status.load(SeqCst), values).await
        }

        fn notify_pointer_motion_absolute(&self, session: OwnedObjectPath, _opts: Options, stream: u32, x: f64, y: f64) {
            self.0.log(&session, format!("move:{stream}:{x}:{y}"));
        }

        fn notify_pointer_button(&self, session: OwnedObjectPath, _opts: Options, button: i32, state: u32) {
            self.0.log(&session, format!("button:{button}:{state}"));
        }

        fn notify_pointer_axis_discrete(&self, session: OwnedObjectPath, _opts: Options, axis: u32, steps: i32) {
            self.0.log(&session, format!("scroll:{axis}:{steps}"));
        }

        fn notify_keyboard_keysym(&self, session: OwnedObjectPath, _opts: Options, sym: i32, state: u32) {
            self.0.log(&session, format!("key:{sym}:{state}"));
        }

        #[zbus(name = "ConnectToEIS")]
        fn connect_to_eis(&self, session: OwnedObjectPath, _opts: Options) -> fdo::Result<OwnedFd> {
            self.0.log(&session, "eis");
            fd()
        }
    }

    struct Cast(Arc<Trace>);

    #[zbus::interface(name = "org.freedesktop.portal.ScreenCast")]
    impl Cast {
        #[zbus(property, name = "version")]
        fn version(&self) -> u32 { 5 }

        async fn select_sources(&self, session: OwnedObjectPath, opts: Options, #[zbus(connection)] c: &Connection,
            #[zbus(header)] h: Header<'_>) -> fdo::Result<OwnedObjectPath> {
            assert_eq!(u32::try_from(&opts["types"]).map_err(zbus::Error::from)?, 3);
            assert!(!opts.contains_key("persist_mode") && !opts.contains_key("restore_token"));
            self.0.log(&session, "sources");
            respond(c, h, opts, 0, HashMap::new()).await
        }

        fn open_pipe_wire_remote(&self, session: OwnedObjectPath, _opts: Options) -> fdo::Result<OwnedFd> {
            self.0.log(&session, "pipewire");
            fd()
        }
    }

    struct ScreenSaver;
    #[zbus::interface(name = "org.freedesktop.ScreenSaver")]
    impl ScreenSaver {
        fn get_active(&self) -> bool { false }
    }

    struct Accessible(&'static str, Option<&'static str>);
    #[zbus::interface(name = "org.a11y.atspi.Accessible")]
    impl Accessible {
        #[zbus(property)]
        fn name(&self) -> &str { self.0 }
        fn get_role_name(&self) -> &str { if self.1.is_none() { "entry" } else { "frame" } }
        fn get_role(&self) -> u32 { if self.1.is_none() { 79 } else { 23 } }
        fn get_state(&self) -> Vec<u32> { vec![(1<<1) | (1<<7) | (1<<8) | (1<<12) | (1<<25) | (1<<30), 0] }
        fn get_interfaces(&self) -> Vec<&str> {
            if self.1.is_none() { vec!["org.a11y.atspi.Action", "org.a11y.atspi.Text", "org.a11y.atspi.EditableText"] }
            else { vec!["org.a11y.atspi.Component"] }
        }
        fn get_children(&self, #[zbus(connection)] c: &Connection) -> zbus::fdo::Result<Vec<(String, OwnedObjectPath)>> {
            let Some(child) = self.1 else { return Ok(vec![]) };
            let name = c.unique_name().ok_or_else(|| fdo::Error::Failed("missing bus name".into()))?;
            Ok(vec![(name.to_string(), child.try_into().map_err(zbus::Error::from)?)])
        }
    }

    struct Component(Arc<AtomicU32>);
    #[zbus::interface(name = "org.a11y.atspi.Component")]
    impl Component {
        fn get_extents(&self, _coord: u32) -> (i32, i32, i32, i32) { (self.0.load(SeqCst) as i32, 0, 800, 600) }
    }

    struct Action(Arc<AtomicU32>);
    #[zbus::interface(name = "org.a11y.atspi.Action")]
    impl Action {
        fn do_action(&self, index: i32) -> bool { self.0.fetch_add(1, SeqCst); index == 0 }
        fn get_actions(&self) -> Vec<(&str, &str, &str)> { vec![("click", "", "")] }
    }

    struct Text(Arc<Mutex<String>>);
    #[zbus::interface(name = "org.a11y.atspi.Text")]
    impl Text {
        fn get_text(&self, _start: i32, _end: i32) -> String { self.0.lock().unwrap_or_else(|e| panic!("{e}")).clone() }
    }

    struct Editable(Arc<Mutex<String>>);
    #[zbus::interface(name = "org.a11y.atspi.EditableText")]
    impl Editable {
        fn set_text_contents(&self, text: String) -> bool {
            *self.0.lock().unwrap_or_else(|e| panic!("{e}")) = text;
            true
        }
    }

    type Test = Result<(), Box<dyn std::error::Error>>;

    #[test]
    #[allow(clippy::disallowed_methods, reason = "isolate the child test's session bus without global environment mutation")]
    fn private_portal() -> Test {
        let Some(dir) = std::env::var_os("COMPUTAH_PRIVATE_PORTAL_TEST_DIR") else {
            let dir = std::env::temp_dir().join(handle_token()?);
            fs::create_dir(&dir)?;
            let status = std::process::Command::new("dbus-run-session").arg("--")
                .arg(std::env::current_exe()?).args(["--exact", "linux::private_portal", "--nocapture"])
                .env("COMPUTAH_PRIVATE_PORTAL_TEST_DIR", &dir)
                .env("COMPUTAH_WAYLAND_TOKEN_PATH", dir.join("token")).status()?;
            fs::remove_dir_all(dir)?;
            assert!(status.success());
            return Ok(());
        };
        let store = TokenStore(std::path::PathBuf::from(dir).join("token"));
        let trace = Arc::new(Trace::default());
        trace.version.store(2, SeqCst);
        trace.grants.store(3, SeqCst);
        let clicks = Arc::new(AtomicU32::default());
        let offset = Arc::new(AtomicU32::default());
        let value = Arc::new(Mutex::new(String::new()));
        let bus = zbus::blocking::connection::Builder::session()?
            .name("org.freedesktop.ScreenSaver")?.serve_at("/org/freedesktop/ScreenSaver", ScreenSaver)?
            .name("org.a11y.atspi.Registry")?
            .serve_at("/org/a11y/atspi/accessible/root", Accessible("Desktop", Some("/app")))?
            .serve_at("/app", Accessible("Example", Some("/window")))?
            .serve_at("/window", Accessible("Window", Some("/field")))?.serve_at("/window", Component(offset.clone()))?
            .serve_at("/field", Accessible("Field", None))?.serve_at("/field", Action(clicks.clone()))?
            .serve_at("/field", Text(value.clone()))?.serve_at("/field", Editable(value.clone()))?
            .serve_at(ROOT, Remote(trace.clone()))?.serve_at(ROOT, Cast(trace.clone()))?
            .name("org.freedesktop.portal.Desktop")?.build()?;
        let env = StartupEnv {
            foreground_lock_path: Some(store.0.with_extension("lock")),
            linux: computah::platform::planner::LinuxEnvSnapshot {
                wayland_display: Some("wayland-0".into()), xdg_session_type: Some("wayland".into()),
                at_spi_bus_address: Some(std::env::var("DBUS_SESSION_BUS_ADDRESS")?), ..Default::default()
            }, ..Default::default()
        };
        let driver = LinuxDriver::new(&env);
        use computah::{ActionContext, ActionEffect, ActionKind, ActionTarget, AppInfo, DeliveryMode,
            ElementTarget, LeaseRecord, MouseButton, ObserveSurface, RevocationFence, SnapshotRecord};
        let pid = std::process::id();
        let tree = driver.observe_tree(pid, None, false, 2048, "snap").map_err(|e| e.message)?;
        let field = computah::summarize_elements(&tree).into_iter().find(|e| e.label == "Field").ok_or("field missing")?;
        let target = ElementTarget { element_id: field.element_id, element_token: field.element_token.clone() };
        let snapshot = SnapshotRecord {
            snapshot_id: "snap".into(), lease_id: "lease".into(), generation: 1, surface: ObserveSurface::Window,
            root_kind: tree.root_kind, window_id: tree.window_id, window_bounds: tree.bounds, scale_x: 1.0, scale_y: 1.0,
            image_width: None, image_height: None, resized_after_capture: false, observed_at_ms: 0,
            elements: HashMap::from([(field.element_id, field.clone())]), rendered: computah::render_tree(&tree, 2048),
        };
        let lease = LeaseRecord {
            lease_id: "lease".into(), generation: 1, session_id: "test".into(), window_id: Some(tree.window_id),
            app: AppInfo { app_id: "example".into(), name: "Example".into(), pid, bundle_path: None, code_identity: None,
                active: true, hidden: false }, permission_fingerprint: String::new(), stop_generation: 0,
            delivery_mode: DeliveryMode::Background, created_at_ms: 0, last_keepalive_ms: 0,
        };
        let run = |kind, semantic: bool, fg: Option<&str>| driver.perform_action(&ActionContext {
            lease: &lease, snapshot: &snapshot, delivery_mode: if fg.is_some() { DeliveryMode::Foreground } else { DeliveryMode::Background },
            kind: &kind, resolved_element: semantic.then_some(&field), resolved_point: Some((40.0, 55.0)),
            secondary_element: None, secondary_point: None,
            fence: &fg.map(RevocationFence::for_foreground).unwrap_or_default(), action_id: "test",
        });
        let click = |target| ActionKind::Click { target, button: MouseButton::Left, click_count: 1, modifiers: vec![] };
        let key = || ActionKind::PressKey { chord: "a".into(), target: None };
        assert!(matches!(run(click(ActionTarget::Element(target.clone())), true, None), ActionEffect::Unverifiable { .. }));
        assert_eq!(clicks.load(SeqCst), 1);
        assert!(run(ActionKind::SetValue { target, value: "updated".into() }, true, None).is_confirmed());
        assert_eq!(*value.lock().map_err(|_| "value lost")?, "updated");
        assert!(matches!(run(key(), false, None), ActionEffect::Refused { reason, .. } if reason.contains("consent")));
        let before = driver.capture_window(pid, tree.window_id, 128).err().ok_or("unexpected pixels")?;
        assert_eq!(before.refusal, Some(RefusalCode::SurfaceIdentityUnproven));
        assert!(before.message.contains("consent"));
        assert!(trace.take().is_empty());
        driver.enter_foreground("fg1", "portal test").map_err(|e| e.message)?;
        driver.activate_foreground_app("fg1", pid, Some(tree.window_id))?;
        offset.store(100, SeqCst);
        assert_eq!(run(key(), false, Some("fg1")).refusal_code(), Some(RefusalCode::SurfaceIdentityUnproven));
        offset.store(0, SeqCst);
        let physical = click(ActionTarget::Point { x: 40.0, y: 55.0 });
        let effect = run(physical, false, Some("fg1"));
        assert!(matches!(effect, ActionEffect::Unverifiable { delivery_uncertain: false, .. }), "{effect:?}");
        assert!(matches!(run(key(), false, Some("fg1")), ActionEffect::Unverifiable { delivery_uncertain: false, .. }));
        let drag = ActionKind::Drag {
            from: ActionTarget::Point { x: 40.0, y: 55.0 }, to: ActionTarget::Point { x: 5000.0, y: 0.0 },
        };
        assert!(run(drag, false, Some("fg1")).refusal_code().is_some());
        assert!(run(key(), false, None).refusal_code().is_some());
        assert_eq!(run(key(), false, Some("wrong")).refusal_code(), Some(RefusalCode::LeaseRevoked));
        let capture = driver.capture_window(pid, tree.window_id, 128).err().ok_or("unexpected pixels")?;
        assert!(capture.message.contains("71") && capture.message.contains("no frame consumer"), "{capture:?}");
        driver.leave_foreground("fg1");
        assert_eq!(trace.take(), ["create", "devices:-", "sources", "start", "pipewire", "move:71:140:55",
            "button:272:1", "button:272:0", "key:97:1", "key:97:0"]);
        assert_eq!(store.load()?.as_deref(), Some("renewed"));
        assert!(driver.capture_window(pid, tree.window_id, 128).is_err_and(|e| e.message.contains("consent")));

        let mut session = wayland::PortalSession::start(Some(&store))?;
        assert_eq!(session.streams()[0].size, Some((1920, 1080)));
        assert!(session.motion(1820.0, 0.0).is_err());
        session.motion(5.0, 12.0)?;
        session.button(272, true)?;
        session.button(272, false)?;
        session.scroll(0, -3)?;
        session.keysym(97, true)?;
        session.keysym(97, false)?;
        let _eis = session.connect_to_eis()?;
        assert!(session.button(272, true).is_err());
        assert!(session.connect_to_eis().is_err());
        assert_eq!(trace.take(), ["create", "devices:renewed", "sources", "start", "pipewire",
            "move:71:105:12", "button:272:1", "button:272:0", "scroll:0:-3", "key:97:1", "key:97:0", "eis"]);
        drop(session);

        trace.status.store(1, SeqCst);
        assert!(wayland::PortalSession::start(Some(&store)).is_err());
        assert_eq!(trace.take(), ["create", "devices:renewed", "sources", "start"]);
        trace.status.store(0, SeqCst);
        trace.version.store(1, SeqCst);
        trace.grants.store(KEYBOARD, SeqCst);
        let mut restricted = wayland::PortalSession::start(Some(&store))?;
        assert!(restricted.button(272, true).is_err());
        assert!(restricted.connect_to_eis().is_err());
        restricted.keysym(97, true)?;
        restricted.keysym(97, false)?;
        let path = trace.session.lock().map_err(|_| "session lost")?.clone();
        bus.emit_signal(None::<&str>, path.as_str(), "org.freedesktop.portal.Session", "Closed", &(Results::new(),))?;
        let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while restricted.active() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!restricted.active() && restricted.streams().is_empty());
        assert!(restricted.keysym(97, true).is_err());
        assert_eq!(trace.take(), ["create", "devices:-", "sources", "start", "pipewire", "key:97:1", "key:97:0"]);
        Ok(())
    }
}

// The GNOME transport test requires a window stream. Probe EIS independently
// on desktops that only grant a monitor in a combined session.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires the disposable Wayland session and send-key helper"]
fn live_eis_transport() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::fd::OwnedFd;
    use std::process::Command;

    let mut session = wayland::PortalSession::start(None)?;
    println!("Combined session streams: {:?}", session.streams());
    let fd = OwnedFd::from(session.connect_to_eis()?);
    let status = Command::new("./send-key").stdin(fd).status()?;
    assert!(status.success(), "libei sender: {status}");
    Ok(())
}
