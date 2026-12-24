use std::ffi::c_void;
use std::mem::size_of_val;

use windows::core::BOOL;

use crate::driver::DriverError;
use crate::receipt::RefusalCode;

#[link(name = "user32")]
unsafe extern "system" {
    fn OpenInputDesktop(flags: u32, inherit: BOOL, access: u32) -> *mut c_void;
    fn GetUserObjectInformationW(
        object: *mut c_void,
        index: i32,
        info: *mut c_void,
        bytes: u32,
        needed: *mut u32,
    ) -> BOOL;
    fn CloseDesktop(desktop: *mut c_void) -> BOOL;
}

struct InputDesktop(std::ptr::NonNull<c_void>);

impl Drop for InputDesktop {
    fn drop(&mut self) {
        // SAFETY: This is the handle returned by OpenInputDesktop, owned solely by this guard.
        let _closed = unsafe { CloseDesktop(self.0.as_ptr()) };
    }
}

pub(super) fn screen_locked() -> bool {
    const DESKTOP_READOBJECTS: u32 = 1;
    const UOI_NAME: i32 = 2;
    // SAFETY: Opens a non-inheritable, read-only handle in the current window station.
    let Some(desktop) = std::ptr::NonNull::new(unsafe { OpenInputDesktop(0, BOOL(0), DESKTOP_READOBJECTS) }) else {
        return true;
    };
    let desktop = InputDesktop(desktop);
    let mut name = [0u16; 256];
    let mut needed = 0;
    // SAFETY: The active desktop is owned by the guard and the output is a writable UTF-16 buffer.
    let read = unsafe {
        GetUserObjectInformationW(
            desktop.0.as_ptr(),
            UOI_NAME,
            name.as_mut_ptr().cast(),
            size_of_val(&name) as u32,
            &mut needed,
        )
    };
    let desktop_name = name.split(|&unit| unit == 0).next();
    !read.as_bool() || !desktop_name.is_some_and(|units| units.iter().copied().eq("Default".encode_utf16()))
}

pub(super) fn require_unlocked() -> Result<(), DriverError> {
    if screen_locked() {
        Err(DriverError::refused(RefusalCode::ScreenLocked, "the active Windows input desktop is not Default"))
    } else {
        Ok(())
    }
}

use super::{WindowsDriver, capture, runtime_id, uia, window};
use crate::desktop::{Desktop, Item, extent, sensitive, stale, windows_kind};
use crate::{AppInfo, DeliveryMode, RevocationFence, SurfaceDriver};
use std::time::{Duration, Instant};
use windows::Win32::UI::Accessibility::{IUIAutomationInvokePattern, UIA_InvokePatternId};

pub(super) fn observe(
    driver: &WindowsDriver,
    apps: &[AppInfo],
    screenshot: bool,
    target: Option<(&Item, &RevocationFence)>,
) -> Result<Desktop, DriverError> {
    let _physical = window::PhysicalPixels::enter()?;
    require_unlocked()?;
    let displays = driver.list_displays()?;
    let automation = uia::cached_uia()?;
    // SAFETY: read-only request for the control view of this thread's UIA instance.
    let walker =
        unsafe { automation.ControlViewWalker() }.map_err(|_| DriverError::new("UIA control view unavailable"))?;
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut items = Vec::new();
    let mut hit = None;
    for win in driver.list_windows(None)?.into_iter().filter(|w| w.on_screen) {
        if Instant::now() >= deadline {
            break;
        }
        let Some(app) = apps.iter().find(|a| a.pid == win.pid) else { continue };
        if target.is_some_and(|(t, _)| t.pid != win.pid) || crate::policy::blocked_app_info_reason(app).is_some() {
            continue;
        }
        let Ok(hwnd) = window::verified_hwnd(win.window_id, win.pid) else { continue };
        if window::display_affinity_protected(hwnd) {
            continue;
        }
        let Some(kind) = windows_kind(&window::class_name(hwnd), app.bundle_path.as_deref().unwrap_or_default()) else {
            continue;
        };
        // SAFETY: UIA elements, walker and patterns are used only in this COM apartment.
        unsafe {
            let Ok(root) = automation.ElementFromHandle(hwnd) else { continue };
            let mut stack = vec![(root, kind)];
            let start = items.len();
            let mut safe = kind != "dialog";
            let mut budget = 256;
            while let Some((el, parent)) = stack.pop() {
                if budget == 0 || items.len() >= 768 || Instant::now() >= deadline {
                    safe = false;
                    break;
                }
                budget -= 1;
                if el.CurrentProcessId().ok() != Some(win.pid as i32) {
                    continue;
                }
                if !el.CurrentIsPassword().is_ok_and(|v| !v.as_bool()) {
                    safe = false;
                    continue;
                }
                if uia::is_dialog_element(&el) {
                    safe = false;
                }
                let Some(role) = el.CurrentControlType().ok().map(uia::role_name) else { continue };
                if role == "edit" {
                    safe = false;
                    continue;
                }
                let class = el.CurrentClassName().map(|s| s.to_string()).unwrap_or_default();
                let kind = if parent == "taskbar"
                    && matches!(
                        class.as_str(),
                        "TrayNotifyWnd" | "SystemTray.SystemTrayFrame" | "SystemTray.NotifyIconView"
                    ) {
                    "tray"
                } else {
                    parent
                };
                let label = el.CurrentName().map(|s| s.to_string()).unwrap_or_default();
                if sensitive(&label) {
                    safe = false;
                }
                if !label.is_empty() && el.CurrentIsOffscreen().is_ok_and(|v| !v.as_bool()) {
                    let runtime = runtime_id::live(&el);
                    let invoke = safe
                        && runtime.is_some()
                        && matches!(role, "button" | "list_item")
                        && (kind != "notification" || matches!(label.to_lowercase().as_str(), "dismiss" | "close"))
                        && el.CurrentIsEnabled().is_ok_and(|v| v.as_bool())
                        && el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId).is_ok();
                    let item = Item {
                        pid: app.pid,
                        owner: app.app_id.clone(),
                        kind: kind.into(),
                        role: role.into(),
                        label: crate::policy::plain_label(&label, 512),
                        bounds: uia::live_bounds(&el),
                        anchor: format!("{}:{runtime:?}", win.window_id),
                        action: invoke.then(|| "Invoke".into()),
                    };
                    if invoke && target.is_some_and(|(t, _)| t == &item) {
                        if hit.is_some() {
                            return Err(stale());
                        }
                        hit = Some((items.len(), el.clone(), hwnd));
                    }
                    items.push(item);
                }
                let mut child = walker.GetFirstChildElement(&el);
                while let Ok(node) = child {
                    if stack.len() >= budget {
                        safe = false;
                        break;
                    }
                    child = walker.GetNextSiblingElement(&node);
                    stack.push((node, kind));
                }
            }
            if !safe {
                for item in &mut items[start..] {
                    item.action = None;
                }
            }
        }
    }
    if let Some((t, fence)) = target {
        let (idx, el, hwnd) = hit.ok_or_else(stale)?;
        if items[idx] != *t
            || !window::owned_by(hwnd, t.pid)
            || uia::safe_control(&el, DeliveryMode::Background).is_err()
        {
            return Err(stale());
        }
        let mut view = Desktop::default();
        // SAFETY: a single synchronous invoke on the pinned element, after live identity and security checks.
        unsafe {
            if el.CurrentName().ok().map(|s| s.to_string()).as_ref() != Some(&t.label)
                || uia::live_bounds(&el) != t.bounds
            {
                return Err(stale());
            }
            let invoke =
                el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId).map_err(|_| stale())?;
            require_unlocked()?;
            if fence.is_revoked() {
                return Err(stale());
            }
            let front = window::foreground();
            invoke.Invoke().map_err(|_| DriverError::new("UIA action delivery unknown"))?;
            for _ in 0..8 {
                std::thread::sleep(Duration::from_millis(60));
                if let Some(active) = window::foreground()
                    && Some(active) != front
                    && let Ok(active_hwnd) = window::verified_hwnd(active.0, active.1)
                    && crate::desktop::title_matches(t, &window::title(active_hwnd))
                {
                    view.evidence = Some("A matching window became active".into());
                    break;
                }
                if el.CurrentIsOffscreen().is_ok_and(|v| v.as_bool())
                    || el.CurrentName().is_ok_and(|v| v != t.label)
                {
                    view.evidence = Some("UIA item changed".into());
                    break;
                }
            }
        }
        return Ok(view);
    }
    let screenshot = if screenshot { Some(capture::capture_desktop(extent(&displays)?)?) } else { None };
    Ok(Desktop { displays, items, screenshot, evidence: None })
}
