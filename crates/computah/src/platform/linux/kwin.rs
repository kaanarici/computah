//! Plasma 5's combined portal grants a monitor without a position. A single
//! output and an unobstructed, uniquely identified KWin client are required.
//! Never interpolate app-controlled strings into compositor scripts.
use super::wayland::handle_token;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::mpsc;
use std::time::Duration;
use zbus::blocking::Connection;

const SCRIPTING: &str = "org.kde.kwin.Scripting";
const QUERY: &str = r#"
function inspect() {
    const c = workspace.activeClient;
    if (workspace.numScreens !== 1 || !c || !c.normalWindow || !c.active ||
        c.minimized || c.hidden || c.deleted || c.move || c.resize || c.opacity !== 1 ||
        (!c.onAllDesktops && c.desktop !== workspace.currentDesktop)) return null;
    const r = c.bufferGeometry;
    const s = workspace.clientArea(KWin.FullScreenArea, c);
    if (s.x !== 0 || s.y !== 0 || c.skipTaskbar || c.skipSwitcher) return null;
    for (const other of workspace.clientList()) {
        if (other === c) continue;
        // Plasma's desktop and panels are excluded by the chooser model.
        if (!(other.skipTaskbar || other.skipSwitcher)) return null;
        const o = other.frameGeometry;
        if (!other.desktopWindow && o.x < r.x+r.width && o.y < r.y+r.height &&
            o.x+o.width > r.x && o.y+o.height > r.y) return null;
    }
    const area = workspace.clientArea(KWin.MaximizeArea, c);
    const frame = c.frameGeometry;
    const maximized = frame.x === area.x && frame.y === area.y &&
                      frame.width === area.width && frame.height === area.height;
    return {maximized:maximized, id:String(c.internalId), pid:c.pid, title:c.caption,
            rect:[r.x,r.y,r.width,r.height], size:[s.width,s.height],
            cursor:[workspace.cursorPos.x,workspace.cursorPos.y]};
}
"#;

#[derive(Clone, serde::Deserialize)]
pub(super) struct Client {
    id: String,
    maximized: bool,
    pub pid: u32,
    pub title: String,
    pub rect: (i32, i32, i32, i32),
    pub size: (i32, i32),
    pub cursor: (i32, i32),
}

impl Client {
    pub fn matches(&self, other: &Self) -> bool {
        self.id == other.id
            && self.pid == other.pid
            && self.title == other.title
            && self.rect == other.rect
            && self.size == other.size
    }
}

struct Reply {
    owner: String,
    tx: mpsc::SyncSender<String>,
}

#[zbus::interface(name = "org.computah.Window")]
impl Reply {
    fn report(&self, json: String, #[zbus(header)] header: zbus::message::Header<'_>) {
        if header.sender().is_some_and(|s| s.as_str() == self.owner) {
            drop(self.tx.try_send(json));
        }
    }
}

pub(super) fn owner(bus: &Connection) -> Option<String> {
    bus.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "GetNameOwner",
        &("org.kde.KWin",),
    )
    .ok()?
    .body()
    .deserialize()
    .ok()
}

// Keep listening through the chooser. Even a transient second candidate
// invalidates the selection. KDE omits its own windows from the picker.
pub(super) struct Watch<'a> {
    bus: &'a Connection,
    owner: &'a str,
    token: String,
    rx: mpsc::Receiver<String>,
    pub client: Client,
}

impl Drop for Watch<'_> {
    fn drop(&mut self) {
        cleanup(self.bus, self.owner, &self.token);
    }
}

fn cleanup(bus: &Connection, owner: &str, token: &str) {
    drop(bus.call_method(Some(owner), "/Scripting", Some(SCRIPTING), "unloadScript", &(token,)));
    drop(bus.object_server().remove::<Reply, _>(format!("/{token}").as_str()));
}

impl Watch<'_> {
    pub fn selected(&self) -> bool {
        self.rx.try_recv().as_deref() == Ok("chooser") && matches!(self.rx.try_recv(), Err(mpsc::TryRecvError::Empty))
    }
}

pub(super) fn watch<'a>(bus: &'a Connection, owner: &'a str, backend: u32) -> Option<Watch<'a>> {
    run_script(bus, owner, backend, "", None)
}

fn run_script<'a>(
    bus: &'a Connection,
    owner: &'a str,
    backend: u32,
    action: &str,
    fence: Option<&crate::driver::RevocationFence>,
) -> Option<Watch<'a>> {
    let token = handle_token().ok()?;
    let path = format!("/{token}");
    let source = std::env::temp_dir().join(format!("{token}.js"));
    let name = bus.unique_name()?;
    let (tx, rx) = mpsc::sync_channel(4);
    let reply = Reply { owner: owner.to_owned(), tx };
    let mut file = OpenOptions::new().create_new(true).write(true).mode(0o600).open(&source).ok()?;
    let run = || {
        if !bus.object_server().at(path.as_str(), reply).ok()? {
            return None;
        }
        writeln!(
            file,
            r#"{QUERY}
function report(value) {{ callDBus("{name}", "{path}", "org.computah.Window", "Report", value); }}
workspace.clientAdded.connect(function(w) {{ report(w.pid === {backend} ? "chooser" : "changed"); }});
const current = inspect();
{action}
report(JSON.stringify(current));"#
        )
        .ok()?;
        let index: i32 = bus
            .call_method(Some(owner), "/Scripting", Some(SCRIPTING), "loadScript", &(source.to_str()?, &token))
            .ok()?
            .body()
            .deserialize()
            .ok()?;
        if index < 0 || fence.is_some_and(|f| f.check().is_err()) {
            return None;
        }
        bus.call_method(Some(owner), format!("/{index}").as_str(), Some("org.kde.kwin.Script"), "run", &()).ok()?;
        let json = rx.recv_timeout(Duration::from_millis(500)).ok()?;
        let client: Client = serde_json::from_str(&json).ok()?;
        (client.id.len() == 38
            && client.id.bytes().all(|b| b.is_ascii_hexdigit() || b"{}-".contains(&b))
            && client.id != "{00000000-0000-0000-0000-000000000000}")
            .then_some(client)
    };
    let result = run();
    drop(fs::remove_file(source));
    let Some(client) = result else {
        cleanup(bus, owner, &token);
        return None;
    };
    Some(Watch { bus, owner, token, rx, client })
}

impl super::LinuxDriver {
    pub(super) fn plasma(&self) -> bool {
        matches!(&self.backend, super::LinuxDisplayBackend::Wayland { desktop, .. }
            if desktop.split(':').any(|d| d.eq_ignore_ascii_case("KDE")))
    }

    pub(super) fn kwin_maximize(&self, ctx: &super::ActionContext<'_>, maximize: bool) -> super::ActionEffect {
        use super::{ActionEffect, ReadbackEvidence, RefusalCode};
        let pid = ctx.lease.app.pid;
        let id = ctx.snapshot.window_id;
        let unproven = || {
            ActionEffect::refused(
                RefusalCode::SurfaceIdentityUnproven,
                "KWin needs a sole, active native window with matching AT-SPI title and geometry",
            )
        };
        let Ok(bus) = self.dbus.session() else { return unproven() };
        let Some(owner) = owner(&bus) else { return unproven() };
        let find = || {
            let client = watch(&bus, &owner, 0)?.client.clone();
            let windows = self.collect_windows(Some(pid));
            let [w] = windows.as_slice() else { return None };
            (client.pid == pid
                && client.title == w.title
                && !w.title.is_empty()
                && w.window_id == id
                && w.focused
                && w.viewable
                && !w.minimized
                && w.bounds.width == f64::from(client.rect.2)
                && w.bounds.height == f64::from(client.rect.3))
            .then_some((client, w.bounds))
        };
        let Some((before, bounds)) = find() else { return unproven() };
        if bounds != ctx.snapshot.window_bounds || self.screen_locked(false) {
            return unproven();
        }
        if before.maximized != maximize {
            let action = format!(
                r#"if (current && current.id === "{}" && current.pid === {pid})
                workspace.activeClient.setMaximize({maximize}, {maximize});"#,
                before.id
            );
            if let Err(effect) = ctx.fence.check() {
                return effect;
            }
            if run_script(&bus, &owner, 0, &action, Some(ctx.fence)).is_none() {
                return ActionEffect::Unverifiable {
                    reason: "KWin script interrupted".into(),
                    delivery_uncertain: true,
                };
            }
        }
        for _ in 0..10 {
            if let Some((after, _)) = find()
                && after.id == before.id
                && after.maximized == maximize
            {
                return ActionEffect::confirmed_one(ReadbackEvidence::WindowStateChanged {
                    window_id: id,
                    state: if maximize { "maximized" } else { "restored" }.into(),
                });
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        ActionEffect::suspected_noop("KWin did not confirm the requested frame")
    }
}
