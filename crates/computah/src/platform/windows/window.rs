use std::ffi::c_void;
use std::sync::Once;
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, FindWindowExW, GA_ROOT, GUITHREADINFO, GW_OWNER, GetAncestor, GetClassNameW,
    GetForegroundWindow, GetGUIThreadInfo, GetWindow, GetWindowRect, GetWindowThreadProcessId, IsHungAppWindow,
    IsIconic, IsWindowVisible, SW_HIDE, SW_RESTORE, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE, SWP_ASYNCWINDOWPOS,
    SWP_NOACTIVATE, SWP_NOZORDER, SetForegroundWindow, SetWindowPos, ShowWindow, ShowWindowAsync, WindowFromPoint,
};
use windows::core::{BOOL, w};

use crate::driver::{ActionContext, DriverError};
use crate::lease::WINDOW_MOVED_TOLERANCE_PT;
use crate::protocol::{DeliveryMode, Rect, WindowOperation};
use crate::receipt::{ActionEffect, ReadbackEvidence, RefusalCode};

#[link(name = "user32")]
unsafe extern "system" {
    fn SetProcessDpiAwarenessContext(context: *mut c_void) -> BOOL;
    fn SetThreadDpiAwarenessContext(context: *mut c_void) -> *mut c_void;
}

// UIA bounds, virtual screen coordinates and capture must all use physical pixels.
pub(super) struct PhysicalPixels(*mut c_void);

impl PhysicalPixels {
    pub(super) fn enter() -> Result<Self, DriverError> {
        const PER_MONITOR_AWARE_V2: isize = -4;
        static PROCESS_DPI: Once = Once::new();
        PROCESS_DPI.call_once(|| {
            // SAFETY: Uses the documented Per-Monitor V2 pseudo-handle. A manifest or host may already set DPI.
            let _set = unsafe { SetProcessDpiAwarenessContext(PER_MONITOR_AWARE_V2 as *mut c_void) };
        });
        // SAFETY: Passes the documented pseudo-handle and changes the calling thread only.
        let prior = unsafe { SetThreadDpiAwarenessContext(PER_MONITOR_AWARE_V2 as *mut c_void) };
        if prior.is_null() {
            return Err(DriverError::refused(
                RefusalCode::UnsupportedPlatform,
                "per-monitor DPI awareness unavailable",
            ));
        }
        Ok(Self(prior))
    }
}

impl Drop for PhysicalPixels {
    fn drop(&mut self) {
        // SAFETY: Restores the original context on the same thread.
        unsafe { SetThreadDpiAwarenessContext(self.0) };
    }
}

pub(super) fn owned_by(hwnd: HWND, pid: u32) -> bool {
    let mut owner = 0;
    // SAFETY: Win32 validates the handle and writes at most one DWORD to owner.
    let thread = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut owner)) };
    thread != 0 && pid != 0 && owner == pid
}

/// True for Chromium / Edge / Electron top-level windows (`Chrome_WidgetWin_*`) whose renderer
/// UIA document tree initializes lazily on the first UIA client probe.
pub(super) fn is_chromium_window(hwnd: HWND) -> bool {
    let mut cls = [0u16; 64];
    // SAFETY: Read-only Win32 class query into stack buffer.
    let len = unsafe { GetClassNameW(hwnd, &mut cls) } as usize;
    len > 0 && String::from_utf16_lossy(&cls[..len]).starts_with("Chrome_WidgetWin_")
}

/// For UWP / WinUI apps hosted inside `ApplicationFrameHost.exe` (`ApplicationFrameWindow`),
/// returns the PID of the direct hosted `Windows.UI.Core.CoreWindow` child whose root ancestor
/// is `hwnd`. Returns `None` for normal Win32 windows.
pub(super) fn uwp_core_window_pid(hwnd: HWND) -> Option<u32> {
    let mut cls = [0u16; 64];
    // SAFETY: Read-only Win32 class query into stack buffer.
    let len = unsafe { GetClassNameW(hwnd, &mut cls) } as usize;
    if len == 0 || String::from_utf16_lossy(&cls[..len]) != "ApplicationFrameWindow" {
        return None;
    }
    // SAFETY: Read-only child window lookup for the verified ApplicationFrameWindow HWND.
    let core = unsafe { FindWindowExW(Some(hwnd), None, w!("Windows.UI.Core.CoreWindow"), None) }.ok()?;
    if core.0.is_null() {
        return None;
    }
    // SAFETY: Verifies the child CoreWindow's root ancestor is this exact frame HWND.
    if unsafe { GetAncestor(core, GA_ROOT) } != hwnd {
        return None;
    }
    let mut core_pid = 0u32;
    // SAFETY: Read-only PID query on the verified CoreWindow child HWND.
    let thread = unsafe { GetWindowThreadProcessId(core, Some(&mut core_pid)) };
    (thread != 0 && core_pid != 0).then_some(core_pid)
}

pub(super) fn pid_matches(observed_pid: u32, frame_pid: u32, core_pid: Option<u32>) -> bool {
    observed_pid != 0 && (observed_pid == frame_pid || core_pid == Some(observed_pid))
}

fn owned_by_frame_or_core(hwnd: HWND, frame_pid: u32, core_pid: Option<u32>) -> bool {
    owned_by(hwnd, frame_pid) || core_pid.is_some_and(|cp| owned_by(hwnd, cp))
}

pub(super) fn verified_hwnd(id: u64, pid: u32) -> Result<HWND, DriverError> {
    let hwnd = HWND(usize::try_from(id).map_or(std::ptr::null_mut(), |v| v as *mut c_void));
    if owned_by(hwnd, pid) {
        Ok(hwnd)
    } else {
        Err(DriverError::refused(RefusalCode::SurfaceIdentityUnproven, "HWND no longer belongs to the target PID"))
    }
}

pub(super) fn rect_from_raw(r: RECT) -> Rect {
    Rect {
        x: f64::from(r.left),
        y: f64::from(r.top),
        width: f64::from(r.right) - f64::from(r.left),
        height: f64::from(r.bottom) - f64::from(r.top),
    }
}

pub(super) fn bounds(hwnd: HWND) -> Option<Rect> {
    let mut r = RECT::default();
    // SAFETY: Synchronous query writing to initialized, stack-owned RECT.
    unsafe { GetWindowRect(hwnd, &mut r) }.ok()?;
    let rect = rect_from_raw(r);
    (rect.width > 0.0 && rect.height > 0.0).then_some(rect)
}

pub(super) fn hit_is_in_window(hwnd: HWND, pid: u32, point: POINT) -> bool {
    // SAFETY: Performs read-only hit-test and root-window query.
    let hit = unsafe { WindowFromPoint(point) };
    let core_pid = uwp_core_window_pid(hwnd);
    // SAFETY: GetAncestor accepts a window handle from WindowFromPoint.
    owned_by_frame_or_core(hit, pid, core_pid) && unsafe { GetAncestor(hit, GA_ROOT) == hwnd }
}

/// Foreground pointer hit check accepting either `hwnd` itself or a same-PID owned popup/dialog/menu
/// belonging to `hwnd` (so app menus and combobox popups do not falsely refuse as covered).
pub(super) fn hit_is_in_window_or_owned_popup(hwnd: HWND, pid: u32, point: POINT) -> bool {
    // SAFETY: Performs read-only hit-test and root-window query.
    let hit = unsafe { WindowFromPoint(point) };
    let core_pid = uwp_core_window_pid(hwnd);
    if !owned_by_frame_or_core(hit, pid, core_pid) {
        return false;
    }
    // SAFETY: GetAncestor accepts a window handle from WindowFromPoint.
    let root = unsafe { GetAncestor(hit, GA_ROOT) };
    root == hwnd || owns_popup(hwnd, root, pid)
}

/// Returns true when the current foreground HWND is `hwnd` itself or a same-PID owned
/// popup/dialog/menu window (`GW_OWNER` chain or `#32768` menu owned by `hwnd`).
pub(super) fn is_foreground_for(hwnd: HWND, pid: u32) -> bool {
    // SAFETY: Read-only foreground query.
    let fg = unsafe { GetForegroundWindow() };
    if fg == hwnd {
        return owned_by(hwnd, pid);
    }
    owns_popup(hwnd, fg, pid)
}

pub(super) fn owns_popup(hwnd: HWND, mut popup: HWND, pid: u32) -> bool {
    if hwnd == popup || !owned_by(popup, pid) || !owned_by(hwnd, pid) {
        return false;
    }
    let mut class = [0u16; 7];
    // SAFETY: Queries the verified popup thread and menu-owner HWND into an initialized GUITHREADINFO.
    unsafe {
        if GetClassNameW(popup, &mut class) == 6 && class[..6].iter().copied().eq("#32768".encode_utf16()) {
            let popup_thread = GetWindowThreadProcessId(popup, None);
            let mut info = GUITHREADINFO { cbSize: size_of::<GUITHREADINFO>() as u32, ..Default::default() };
            if popup_thread != 0
                && GetGUIThreadInfo(popup_thread, &mut info).is_ok()
                && !info.hwndMenuOwner.0.is_null()
                && owned_by(info.hwndMenuOwner, pid)
                && GetAncestor(info.hwndMenuOwner, GA_ROOT) == hwnd
            {
                return true;
            }
        }
    }
    for _ in 0..32 {
        if !owned_by(popup, pid) {
            return false;
        }
        // SAFETY: Queries the native owner of a validated, same-PID HWND.
        let Ok(owner) = (unsafe { GetWindow(popup, GW_OWNER) }) else { return false };
        if owner.0.is_null() {
            return false;
        }
        // SAFETY: `owner` is a live Win32 handle returned by `GetWindow(..., GW_OWNER)`.
        if owner == hwnd || (owned_by(owner, pid) && unsafe { GetAncestor(owner, GA_ROOT) == hwnd }) {
            return owned_by(hwnd, pid);
        }
        popup = owner;
    }
    false
}

/// Bring a verified, foreground-authorized HWND to the foreground: restores if minimized, retries
/// `SetForegroundWindow` with bounded verification and `BringWindowToTop` fallback.
pub(super) fn activate_hwnd(hwnd: HWND, pid: u32, is_live: impl Fn() -> bool) -> bool {
    if !is_live() || !owned_by(hwnd, pid) || super::desktop::screen_locked() {
        return false;
    }
    // SAFETY: All Win32 calls operate on the verified, foreground-authorized HWND.
    unsafe {
        if is_foreground_for(hwnd, pid) && !IsIconic(hwnd).as_bool() {
            return true;
        }
        if IsIconic(hwnd).as_bool() {
            let _restored = ShowWindow(hwnd, SW_RESTORE);
            let restore_deadline = Instant::now() + Duration::from_millis(120);
            while IsIconic(hwnd).as_bool() && Instant::now() < restore_deadline {
                if !is_live() || !owned_by(hwnd, pid) || super::desktop::screen_locked() {
                    return false;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
        let deadline = Instant::now() + Duration::from_millis(250);
        for attempt in 0..5 {
            if !is_live() || !owned_by(hwnd, pid) || super::desktop::screen_locked() {
                return false;
            }
            let _fg = SetForegroundWindow(hwnd);
            if is_foreground_for(hwnd, pid) {
                return true;
            }
            if attempt >= 1 {
                drop(BringWindowToTop(hwnd));
                let _fg = SetForegroundWindow(hwnd);
                if is_foreground_for(hwnd, pid) {
                    return true;
                }
            }
            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        is_foreground_for(hwnd, pid)
    }
}

fn poll(check: &impl Fn() -> Result<(), ActionEffect>, ready: impl Fn() -> bool) -> Result<bool, ActionEffect> {
    let deadline = Instant::now() + Duration::from_millis(80);
    loop {
        check()?;
        if ready() {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        thread::sleep(Duration::from_millis(4));
    }
}

fn partial(effect: ActionEffect) -> ActionEffect {
    ActionEffect::partial(1, format!("Win32 window operation was dispatched before interruption: {effect:?}"))
        .unwrap_or(effect)
}

pub(super) fn perform(hwnd: HWND, ctx: &ActionContext<'_>, op: &WindowOperation) -> ActionEffect {
    if ctx.delivery_mode != DeliveryMode::Foreground && matches!(op, WindowOperation::Raise | WindowOperation::Restore)
    {
        return ActionEffect::refused(
            RefusalCode::BackgroundUnavailable,
            "background window operations cannot activate a window",
        );
    }
    let check = || {
        if !owned_by(hwnd, ctx.lease.app.pid) {
            return Err(ActionEffect::refused(RefusalCode::SurfaceIdentityUnproven, "window ownership changed"));
        }
        if super::desktop::screen_locked() {
            return Err(ActionEffect::refused(RefusalCode::ScreenLocked, "Windows input desktop changed"));
        }
        ctx.fence.check()
    };
    if let Err(effect) = check() {
        return effect;
    }
    let shown = || {
        // SAFETY: Read-only state query, used inside the fenced poll.
        unsafe { !IsIconic(hwnd).as_bool() && IsWindowVisible(hwnd).as_bool() }
    };
    let confirmed = |state: String| {
        ActionEffect::confirmed_one(ReadbackEvidence::WindowStateChanged { window_id: ctx.snapshot.window_id, state })
    };
    let denied = |op| ActionEffect::refused(RefusalCode::PermissionDenied, format!("Win32 did not accept {op}"));
    let timeout = |state| ActionEffect::unverifiable(format!("Win32 queued the operation without confirming {state}"));

    // SAFETY: All Win32 calls use the verified HWND, primitive parameters and fenced read-back.
    unsafe {
        if IsHungAppWindow(hwnd).as_bool() {
            return ActionEffect::refused(RefusalCode::BackgroundUnavailable, "target window is not responding");
        }
        match op {
            WindowOperation::Raise => {
                let restored = IsIconic(hwnd).as_bool();
                if restored {
                    if let Err(effect) = check() {
                        return effect;
                    }
                    if !ShowWindowAsync(hwnd, SW_RESTORE).as_bool() {
                        return denied("restore");
                    }
                    match poll(&check, shown) {
                        Ok(true) => {}
                        Ok(false) => return timeout("restore before raise"),
                        Err(effect) => return partial(effect),
                    }
                }
                if let Err(effect) = check() {
                    return if restored { partial(effect) } else { effect };
                }
                if activate_hwnd(hwnd, ctx.lease.app.pid, || check().is_ok()) {
                    confirmed("raised".into())
                } else {
                    let effect =
                        ActionEffect::refused(RefusalCode::CoveredTarget, "target HWND did not become foreground");
                    if restored { partial(effect) } else { effect }
                }
            }
            WindowOperation::SetFrame { bounds: requested } => {
                let values = [requested.x, requested.y, requested.width, requested.height].map(f64::round);
                if values.into_iter().any(|v| !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&v))
                    || values[2] < 1.0
                    || values[3] < 1.0
                    || values[0] + values[2] > f64::from(i32::MAX)
                    || values[1] + values[3] > f64::from(i32::MAX)
                {
                    return ActionEffect::refused(RefusalCode::InvalidCoordinate, "invalid Win32 window rectangle");
                }
                let [x, y, width, height] = values.map(|v| v as i32);
                if let Err(effect) = check() {
                    return effect;
                }
                if SetWindowPos(hwnd, None, x, y, width, height, SWP_ASYNCWINDOWPOS | SWP_NOZORDER | SWP_NOACTIVATE)
                    .is_err()
                {
                    return denied("SetWindowPos");
                }
                let expected = Rect { x: values[0], y: values[1], width: values[2], height: values[3] };
                match poll(&check, || {
                    bounds(hwnd).is_some_and(|b| !b.moved_beyond(&expected, WINDOW_MOVED_TOLERANCE_PT))
                }) {
                    Ok(true) => confirmed(format!("frame {x},{y} {width}x{height}")),
                    Ok(false) => timeout("the requested frame"),
                    Err(effect) => partial(effect),
                }
            }
            op => {
                let (command, state) = match op {
                    WindowOperation::Minimize => (SW_SHOWMINNOACTIVE, "minimized"),
                    WindowOperation::Restore => (SW_RESTORE, "restored"),
                    WindowOperation::Hide => (SW_HIDE, "hidden"),
                    _ => (SW_SHOWNOACTIVATE, "shown"),
                };
                if let Err(effect) = check() {
                    return effect;
                }
                if !ShowWindowAsync(hwnd, command).as_bool() {
                    return denied(state);
                }
                match poll(&check, || match op {
                    WindowOperation::Minimize => IsIconic(hwnd).as_bool(),
                    WindowOperation::Hide => !IsWindowVisible(hwnd).as_bool(),
                    _ => shown(),
                }) {
                    Ok(true) => confirmed(state.into()),
                    Ok(false) => timeout(state),
                    Err(effect) => partial(effect),
                }
            }
        }
    }
}
