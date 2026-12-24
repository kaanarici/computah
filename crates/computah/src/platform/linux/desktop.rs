use super::{
    LinuxDriver,
    atspi::{self, state},
    capture, input,
};
use crate::desktop::{Desktop, Item, extent, linux_kind, sensitive, stale};
use crate::{AppInfo, DriverError, RevocationFence, SurfaceDriver};
use std::time::{Duration, Instant};

pub(super) fn observe(
    driver: &LinuxDriver,
    apps: &[AppInfo],
    screenshot: bool,
    target: Option<(&Item, &RevocationFence)>,
) -> Result<Desktop, DriverError> {
    let displays = driver.list_displays()?;
    let conn = driver.connect_a11y()?;
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut items = Vec::new();
    let mut hit = None;
    for root in atspi::applications(&conn) {
        if Instant::now() >= deadline {
            break;
        }
        let Some(pid) = atspi::bus_pid(&conn, &root.bus) else { continue };
        let Some(app) = apps.iter().find(|a| a.pid == pid) else { continue };
        let Some(exe) = app.bundle_path.as_deref() else { continue };
        if target.is_some_and(|(t, _)| t.pid != pid) || crate::policy::blocked_app_info_reason(app).is_some() {
            continue;
        }
        for window in atspi::children(&conn, &root).into_iter().take(48) {
            let role = atspi::role_name(&conn, &window);
            let Some(kind) = linux_kind(&role, exe) else { continue };
            let start = items.len();
            let mut safe = kind != "dialog" && exe.starts_with("/usr/");
            let mut stack = vec![(window, kind)];
            let mut budget = 256;
            while let Some((node, parent)) = stack.pop() {
                if budget == 0 || items.len() >= 768 || Instant::now() >= deadline {
                    safe = false;
                    break;
                }
                budget -= 1;
                if node.bus != root.bus {
                    continue;
                }
                let Some((id, role)) = atspi::live_role(&conn, &node) else {
                    safe = false;
                    continue;
                };
                let Some(flags) = atspi::states(&conn, &node) else {
                    safe = false;
                    continue;
                };
                if id == atspi::ROLE_PASSWORD_TEXT
                    || flags.has(state::EDITABLE)
                    || flags.has(state::MODAL)
                    || matches!(role.as_str(), "dialog" | "alert")
                {
                    safe = false;
                    if id == atspi::ROLE_PASSWORD_TEXT || flags.has(state::EDITABLE) {
                        continue;
                    }
                }
                let kind = match role.as_str() {
                    "status bar" if parent == "taskbar" => "tray",
                    "notification" => "notification",
                    _ => parent,
                };
                let label = atspi::name(&conn, &node)
                    .filter(|s| !s.is_empty())
                    .or_else(|| atspi::description(&conn, &node))
                    .unwrap_or_default();
                if sensitive(&label) {
                    safe = false;
                }
                if flags.has(state::SHOWING) && !label.is_empty() {
                    let clickable = safe
                        && flags.has(state::ENABLED)
                        && matches!(role.as_str(), "push button" | "toggle button" | "icon" | "list item")
                        && (kind != "notification" || matches!(label.to_lowercase().as_str(), "close" | "dismiss"));
                    let index = clickable
                        .then(|| input::action_index(&conn, &node, &["click", "press", "activate", "open"]))
                        .flatten();
                    let item = Item {
                        pid,
                        owner: app.app_id.clone(),
                        kind: kind.into(),
                        role,
                        label: crate::policy::plain_label(&label, 512),
                        bounds: atspi::extents(&conn, &node),
                        action: index.map(|i| i.to_string()),
                        anchor: format!("{}:{}", node.bus, node.path),
                    };
                    if let Some(index) = index
                        && target.is_some_and(|(t, _)| t == &item)
                    {
                        if hit.is_some() {
                            return Err(stale());
                        }
                        hit = Some((items.len(), node.clone(), index, flags));
                    }
                    items.push(item);
                }
                let (children, truncated) = atspi::children_bounded(&conn, &node);
                if truncated {
                    safe = false;
                }
                stack.extend(children.into_iter().rev().map(|n| (n, kind)));
            }
            if !safe {
                for item in &mut items[start..] {
                    item.action = None;
                }
            }
        }
    }
    if let Some((t, fence)) = target {
        let (idx, node, index, before) = hit.ok_or_else(stale)?;
        if items[idx] != *t
            || driver.session_security() != (false, false)
            || atspi::bus_pid(&conn, &node.bus) != Some(t.pid)
            || atspi::name(&conn, &node).as_deref() != Some(&t.label)
            || atspi::live_role(&conn, &node).is_none_or(|(id, role)| id == atspi::ROLE_PASSWORD_TEXT || role != t.role)
            || input::action_index(&conn, &node, &["click", "press", "activate", "open"]) != Some(index)
        {
            return Err(stale());
        }
        let front = driver.with_x(|x| x.active_client_window()).flatten();
        if input::do_action(&conn, &node, index, fence) != Ok(true) {
            return Err(DriverError::new("AT-SPI action not confirmed"));
        }
        let mut view = Desktop::default();
        for _ in 0..8 {
            std::thread::sleep(Duration::from_millis(60));
            if let Some(active) = driver.with_x(|x| x.active_client_window()).flatten()
                && Some(active) != front
                && driver
                    .list_windows(Some(active.1))?
                    .iter()
                    .any(|w| w.window_id == active.0 && crate::desktop::title_matches(t, &w.title))
            {
                view.evidence = Some("A matching window became active".into());
                break;
            }
            if let Some(after) = atspi::states(&conn, &node)
                && [state::CHECKED, state::SELECTED, state::EXPANDED, state::SHOWING]
                    .iter()
                    .any(|&bit| before.has(bit) != after.has(bit))
            {
                view.evidence = Some("AT-SPI item state changed".into());
                break;
            }
        }
        return Ok(view);
    }
    let screenshot = if screenshot {
        let area = extent(&displays)?;
        let (w, h) = (area.width as u32, area.height as u32);
        let pixels = driver
            .with_x(|x| x.read_rgb(x.root(), area.x as i32, area.y as i32, w, h, x.root()))
            .ok_or_else(|| DriverError::new("Desktop capture requires X11"))?
            .map_err(DriverError::new)?;
        Some(capture::encode_capture(
            &pixels,
            w,
            h,
            area,
            0,
            crate::protocol::MAX_OBSERVE_SCREENSHOT_SIDE,
            "x11_desktop",
        )?)
    } else {
        None
    };
    Ok(Desktop { displays, items, screenshot, evidence: None })
}
