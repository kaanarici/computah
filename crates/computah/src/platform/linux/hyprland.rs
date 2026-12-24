//! Native Wayland clients only. Keep the AT-SPI object as the public handle.
//! Bind it to a single live Hyprland toplevel before using compositor IPC.
use super::{
    ActionContext, ActionEffect, ActionKind, DeliveryMode, DriverError, LinuxDisplayBackend, LinuxDriver,
    ReadbackEvidence, Rect, RefusalCode, atspi, capture, derive_surface_id, state,
};
use crate::protocol::WindowOperation;
use std::process::Command;

#[derive(serde::Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Client {
    pid: u32,
    title: String,
    stable_id: String,
    mapped: bool,
    hidden: bool,
    xwayland: bool,
    size: (u32, u32),
    fullscreen: u32,
}

fn ctl(args: &[&str]) -> Option<Vec<u8>> {
    let out =
        Command::new("/usr/bin/timeout").args(["-k", "0.1", "0.5", "/usr/bin/hyprctl"]).args(args).output().ok()?;
    out.status.success().then_some(out.stdout)
}

impl LinuxDriver {
    pub(super) fn hyprland(&self) -> bool {
        matches!(&self.backend, LinuxDisplayBackend::Wayland { desktop, .. }
            if desktop.split(':').any(|d| d.eq_ignore_ascii_case("Hyprland")))
    }

    pub(super) fn hypr_unlocked(&self) -> Option<bool> {
        let LinuxDisplayBackend::Wayland { wayland_display, .. } = &self.backend else { return None };
        let signature = self.hypr_signature.as_deref()?;
        let instances: Vec<serde_json::Value> = serde_json::from_slice(&ctl(&["-j", "instances"])?).ok()?;
        if !instances.iter().any(|i| i["instance"] == signature && i["wl_socket"] == *wayland_display) {
            return None;
        }
        let status: serde_json::Value = serde_json::from_slice(&ctl(&["-j", "locked"])?).ok()?;
        status["locked"].as_bool().map(|locked| !locked)
    }

    fn hypr_client(&self, pid: u32, id: u64) -> Option<(Client, Rect)> {
        let conn = self.connect_a11y().ok()?;
        let windows = atspi::app_windows_with_apps(&conn, Some(pid));
        let [(_, _, win)] = windows.as_slice() else { return None };
        if derive_surface_id(pid, &win.bus, &win.path) != id
            || atspi::bus_pid(&conn, &win.bus) != Some(pid)
            || !atspi::states(&conn, win).is_some_and(|s| s.has(state::SHOWING) && !s.has(state::DEFUNCT))
        {
            return None;
        }
        let bounds = atspi::extents(&conn, win)?;
        let title = atspi::name(&conn, win)?;
        let clients: Vec<Client> = serde_json::from_slice(&ctl(&["-j", "clients"])?).ok()?;
        let mut owned = clients.into_iter().filter(|c| c.pid == pid);
        let c = owned.next()?;
        let (w, h) = c.size;
        if owned.next().is_some()
            || !c.mapped
            || c.hidden
            || c.xwayland
            || c.title != title
            || title.is_empty()
            || c.stable_id.is_empty()
            || !c.stable_id.bytes().all(|b| b.is_ascii_hexdigit())
            || w == 0
            || h == 0
            || u64::from(w) * u64::from(h) > 33_554_432
            || bounds.width != f64::from(w)
            || bounds.height != f64::from(h)
        {
            return None;
        }
        Some((c, bounds))
    }

    pub(super) fn capture_hypr(
        &self,
        pid: u32,
        id: u64,
        max_side: u32,
        region: Option<Rect>,
    ) -> Result<crate::platform::png::WindowCapture, DriverError> {
        let (client, bounds) = self
            .hypr_client(pid, id)
            .ok_or_else(|| capture::unproven("expected one matching native Hyprland toplevel"))?;
        let out = Command::new("/usr/bin/timeout")
            .args(["-k", "1", "3", "/usr/bin/grim", "-T", &client.stable_id, "-t", "ppm", "-"])
            .output()
            .map_err(|_| capture::unproven("requires grim with toplevel capture"))?;
        let (w, h) = client.size;
        let header = format!("P6\n{w} {h}\n255\n");
        let rgb = out
            .stdout
            .strip_prefix(header.as_bytes())
            .filter(|p| out.status.success() && p.len() == w as usize * h as usize * 3)
            .ok_or_else(|| capture::unproven("grim did not return an exact 1:1 toplevel frame"))?;
        if self.hypr_client(pid, id) != Some((client, bounds)) || self.screen_locked(false) {
            return Err(capture::unproven("Hyprland target or lock changed during capture"));
        }
        capture::encode_region(rgb, (w, h), bounds, id, max_side, "hyprland-toplevel", region)
    }

    pub(super) fn dispatch_hypr(&self, ctx: &ActionContext<'_>) -> ActionEffect {
        let pid = ctx.lease.app.pid;
        let id = ctx.snapshot.window_id;
        let refused = || {
            ActionEffect::refused(
                RefusalCode::SurfaceIdentityUnproven,
                "requires a unique native Hyprland window with matching AT-SPI identity and Lua dispatch",
            )
        };
        let Some((client, bounds)) = self.hypr_client(pid, id) else { return refused() };
        if bounds != ctx.snapshot.window_bounds {
            return refused();
        }
        let command = match ctx.kind {
            ActionKind::PressKey { chord, .. } if ctx.resolved_element.is_none() => {
                let Ok(chord) = crate::policy::normalize_key_chord(chord) else { return refused() };
                let (mods, key) = chord.rsplit_once('+').unwrap_or(("", &chord));
                if !key.bytes().all(|b| b.is_ascii_alphanumeric()) {
                    return refused();
                }
                let mods = mods.replace("cmd", "super").replace('+', " ").to_ascii_uppercase();
                format!(r#"send_shortcut({{window=w,mods="{mods}",key="{key}"}})"#)
            }
            ActionKind::WindowOp { operation: WindowOperation::Maximize } => {
                r#"window.fullscreen({window=w,mode="maximized",action="set"})"#.into()
            }
            ActionKind::WindowOp { operation: WindowOperation::Restore } => {
                r#"window.fullscreen({window=w,mode="maximized",action="unset"})"#.into()
            }
            _ => return ActionEffect::refused(RefusalCode::UnsupportedPlatform, "unsupported Hyprland operation"),
        };
        // Only numeric PID, validated hex ID and normalized key names enter Lua.
        // Re-resolve and dispatch in the same compositor event-loop iteration.
        let foreground =
            ctx.delivery_mode == DeliveryMode::Foreground || matches!(ctx.kind, ActionKind::WindowOp { .. });
        let script = format!(
            r#"local w
for _,v in ipairs(hl.get_windows()) do
    if v.pid=={pid} then assert(not w); w=v end
end
assert(w and w.stable_id=="{}" and w.mapped and not w.hidden and not w.xwayland and (not {foreground} or w.active))
assert(hl.dispatch(hl.dsp.{command}).ok)"#,
            client.stable_id
        );
        if self.screen_locked(false) {
            return ActionEffect::refused(RefusalCode::ScreenLocked, "Hyprland locked or unavailable");
        }
        if let Err(e) = ctx.fence.check() {
            return e;
        }
        if ctl(&["eval", &script]).is_none_or(|s| s.trim_ascii() != b"ok") {
            return ActionEffect::Unverifiable {
                reason: "Hyprland did not acknowledge Lua dispatch".into(),
                delivery_uncertain: true,
            };
        }
        if let ActionKind::WindowOp { operation } = ctx.kind {
            let maximized = matches!(operation, WindowOperation::Maximize);
            for _ in 0..12 {
                if let Some((after, _)) = self.hypr_client(pid, id)
                    && after.stable_id == client.stable_id
                    && after.fullscreen == u32::from(maximized)
                {
                    return ActionEffect::confirmed_one(ReadbackEvidence::WindowStateChanged {
                        window_id: id,
                        state: if maximized { "maximized" } else { "restored" }.into(),
                    });
                }
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
            return ActionEffect::suspected_noop("Hyprland window state did not settle");
        }
        ActionEffect::unverifiable("Hyprland accepted the targeted shortcut; verify its effect in the app")
    }
}
