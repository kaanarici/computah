use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Once;
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, IsWindowEnabled, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CWP_SKIPDISABLED, CWP_SKIPINVISIBLE, CWP_SKIPTRANSPARENT, ChildWindowFromPointEx, EnumWindows,
    FindWindowExW, GA_ROOT, GUITHREADINFO, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetAncestor, GetClassNameW, GetClientRect,
    GetForegroundWindow, GetGUIThreadInfo, GetWindow, GetWindowLongW, GetWindowRect, GetWindowTextW,
    GetWindowThreadProcessId, HWND_BOTTOM, IsHungAppWindow, IsIconic, IsWindowVisible, SW_HIDE, SW_RESTORE,
    SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SetForegroundWindow, SetWindowPos, ShowWindow, ShowWindowAsync, WindowFromPoint,
};
use windows::core::{BOOL, HRESULT, w};

use crate::driver::{ActionContext, DriverError};
use crate::lease::WINDOW_MOVED_TOLERANCE_PT;
use crate::platform::foreground_lease::{ForegroundNow, foreground_held};
use crate::protocol::{DeliveryMode, Rect, WindowInfo, WindowOperation};
use crate::receipt::{ActionEffect, ReadbackEvidence, RefusalCode};

use super::logic::{self, WindowCandidate};

pub(super) fn title(hwnd: HWND) -> String {
    let mut buf = [0_u16; 256];
    // SAFETY: `buf` is a writable UTF-16 buffer for the Win32 title query.
    let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if copied <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..(copied as usize).min(buf.len())])
    }
}

#[link(name = "user32")]
unsafe extern "system" {
    fn SetProcessDpiAwarenessContext(context: *mut c_void) -> BOOL;
    fn SetThreadDpiAwarenessContext(context: *mut c_void) -> *mut c_void;
    fn GetWindowDisplayAffinity(hwnd: HWND, affinity: *mut u32) -> BOOL;
}

#[link(name = "dwmapi")]
unsafe extern "system" {
    fn DwmGetWindowAttribute(hwnd: HWND, attribute: u32, value: *mut u32, size: u32) -> HRESULT;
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

/// Read the Win32 class name of `hwnd` into a UTF-8 `String` (empty on failure).
pub(super) fn class_name(hwnd: HWND) -> String {
    let mut cls = [0u16; 128];
    // SAFETY: Read-only Win32 class query into stack buffer.
    let len = unsafe { GetClassNameW(hwnd, &mut cls) } as usize;
    if len == 0 { String::new() } else { String::from_utf16_lossy(&cls[..len]) }
}

/// Read `(GWL_STYLE, GWL_EXSTYLE)` for `hwnd`.
pub(super) fn window_styles(hwnd: HWND) -> (u32, u32) {
    // SAFETY: Read-only style queries on a Win32 HWND.
    unsafe { (GetWindowLongW(hwnd, GWL_STYLE) as u32, GetWindowLongW(hwnd, GWL_EXSTYLE) as u32) }
}

/// True when DWM reports `hwnd` as cloaked (hidden UWP/virtual-desktop window).
pub(super) fn is_cloaked(hwnd: HWND) -> bool {
    const DWMWA_CLOAKED: u32 = 14;
    let mut cloaked = 0u32;
    // SAFETY: DWMWA_CLOAKED writes one DWORD to the writable stack buffer.
    let result = unsafe { DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked, size_of::<u32>() as u32) };
    result.is_ok() && cloaked != 0
}

/// True when `hwnd` has capture-exclusion / content-protection affinity (`WDA_MONITOR` or
/// `WDA_EXCLUDEFROMCAPTURE`) or the query fails (fail closed).
pub(super) fn display_affinity_protected(hwnd: HWND) -> bool {
    let mut affinity = 0u32;
    // SAFETY: Read-only display affinity query writing one DWORD into stack storage.
    let ok = unsafe { GetWindowDisplayAffinity(hwnd, &mut affinity) };
    !ok.as_bool() || affinity != 0
}

/// True for Chromium / Edge / Electron top-level windows (`Chrome_WidgetWin_*`) whose renderer
/// UIA document tree initializes lazily on the first UIA client probe.
pub(super) fn is_chromium_window(hwnd: HWND) -> bool {
    class_name(hwnd).starts_with("Chrome_WidgetWin_")
}

/// Locate a same-PID `Chrome_RenderWidgetHostHWND` child inside a Chromium/Electron/CEF/WebView2
/// top-level window so accessibility wake probes can reach the renderer directly.
pub(super) fn find_chromium_render_child(hwnd: HWND, pid: u32) -> Option<HWND> {
    // SAFETY: Read-only direct child window lookup on the verified HWND.
    let child = unsafe { FindWindowExW(Some(hwnd), None, w!("Chrome_RenderWidgetHostHWND"), None) }.ok()?;
    if child.0.is_null() {
        return None;
    }
    let core_pid = uwp_core_window_pid(hwnd);
    // SAFETY: Read-only root-ancestor check on the discovered child HWND.
    if owned_by_frame_or_core(child, pid, core_pid) && unsafe { GetAncestor(child, GA_ROOT) == hwnd } {
        Some(child)
    } else {
        None
    }
}

/// True when `hwnd` is a Chromium/Electron window or hosts a same-PID Chromium renderer child.
pub(super) fn is_chromium_or_webview_window(hwnd: HWND, pid: u32) -> bool {
    is_chromium_window(hwnd) || find_chromium_render_child(hwnd, pid).is_some()
}

/// True when `hwnd` has a same-PID `GW_OWNER` window that is currently disabled (canonical Win32
/// modal dialog state).
pub(super) fn owner_is_disabled(hwnd: HWND, pid: u32) -> bool {
    // SAFETY: Read-only owner and enabled-state queries on the verified HWND.
    unsafe {
        let Ok(owner) = GetWindow(hwnd, GW_OWNER) else { return false };
        !owner.0.is_null() && owned_by(owner, pid) && !IsWindowEnabled(owner).as_bool()
    }
}

/// Build a classified `WindowCandidate` for default observation / foreground selection.
pub(super) fn window_candidate(win: &WindowInfo, pid: u32, z_index: usize) -> Option<WindowCandidate> {
    let hwnd = verified_hwnd(win.window_id, pid).ok()?;
    let cls = class_name(hwnd);
    let (style, ex_style) = window_styles(hwnd);
    // SAFETY: Read-only enabled-state query on the verified HWND.
    let enabled = unsafe { IsWindowEnabled(hwnd).as_bool() };
    let owner_disabled = win.layer != 0 && owner_is_disabled(hwnd, pid);
    let (is_dialog_like, is_noise_strip) = logic::classify_window_style(logic::WindowStyleInfo {
        layer: win.layer,
        title: &win.title,
        class_name: &cls,
        style,
        ex_style,
        bounds: win.bounds,
        focused: win.focused,
        owner_disabled,
    });
    Some(WindowCandidate {
        window_id: win.window_id,
        layer: win.layer,
        selectable: win.selectable,
        focused: win.focused,
        enabled,
        owner_disabled,
        is_dialog_like,
        is_noise_strip,
        z_index,
    })
}

/// Enumerate visible top-level `ComboLBox` dropdown windows belonging to `pid` (or `hwnd`'s UWP
/// core PID) so `SelectOption` can find classic Win32 / wxPython combobox list items.
pub(super) fn find_same_pid_combo_lbox(hwnd: HWND, pid: u32) -> Vec<HWND> {
    struct Ctx {
        pid: u32,
        core_pid: Option<u32>,
        out: Vec<HWND>,
    }
    extern "system" fn enum_proc(candidate: HWND, lparam: LPARAM) -> BOOL {
        catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: `lparam` points to stack-owned `Ctx` alive for the duration of `EnumWindows`.
            let ctx = unsafe { &mut *(lparam.0 as *mut Ctx) };
            // SAFETY: Read-only visibility and ownership queries on the enumerated HWND.
            if unsafe { IsWindowVisible(candidate).as_bool() }
                && !is_cloaked(candidate)
                && owned_by_frame_or_core(candidate, ctx.pid, ctx.core_pid)
                && class_name(candidate).eq_ignore_ascii_case("ComboLBox")
            {
                ctx.out.push(candidate);
            }
            BOOL(1)
        }))
        .unwrap_or(BOOL(0))
    }
    let mut ctx = Ctx { pid, core_pid: uwp_core_window_pid(hwnd), out: Vec::new() };
    // SAFETY: Synchronous `EnumWindows` invoking `enum_proc` with stack-pinned `&mut ctx`.
    let _ok = unsafe { EnumWindows(Some(enum_proc), LPARAM((&raw mut ctx) as isize)) };
    ctx.out
}

/// Refusal reason when `hwnd` is disabled because a modal dialog blocks it. Posted messages,
/// `SendMessage` and UIA patterns ignore `EnableWindow(FALSE)`, so without this gate background
/// edits and clicks land behind an open dialog where a person could never reach them.
pub(super) fn modal_block_reason(hwnd: HWND, pid: u32) -> Option<String> {
    // SAFETY: Read-only enabled-state query on the verified HWND.
    let enabled = unsafe { IsWindowEnabled(hwnd).as_bool() };
    if enabled {
        return None;
    }
    let dialog = enabled_owned_popup(hwnd, pid).map(title);
    logic::modal_block_reason(&[enabled], dialog.as_deref())
}

/// True when `hwnd` accepts input (not disabled behind a modal dialog).
pub(super) fn is_enabled(hwnd: HWND) -> bool {
    // SAFETY: Read-only enabled-state query on a Win32 HWND.
    unsafe { IsWindowEnabled(hwnd).as_bool() }
}

/// Topmost visible, enabled, same-PID window owned (directly or transitively) by `hwnd`.
fn enabled_owned_popup(hwnd: HWND, pid: u32) -> Option<HWND> {
    struct Ctx {
        owner: HWND,
        pid: u32,
        found: Option<HWND>,
    }
    extern "system" fn enum_proc(candidate: HWND, lparam: LPARAM) -> BOOL {
        catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: `lparam` points to stack-owned `Ctx` alive for the duration of `EnumWindows`.
            let ctx = unsafe { &mut *(lparam.0 as *mut Ctx) };
            // SAFETY: Read-only visibility/enabled queries on the enumerated HWND.
            let live = unsafe { IsWindowVisible(candidate).as_bool() && IsWindowEnabled(candidate).as_bool() };
            if live && !is_cloaked(candidate) && owns_popup(ctx.owner, candidate, ctx.pid) {
                ctx.found = Some(candidate);
                return BOOL(0);
            }
            BOOL(1)
        }))
        .unwrap_or(BOOL(0))
    }
    let mut ctx = Ctx { owner: hwnd, pid, found: None };
    // SAFETY: Synchronous `EnumWindows` (top-down Z order) invoking `enum_proc` with stack-pinned `&mut ctx`.
    let _ok = unsafe { EnumWindows(Some(enum_proc), LPARAM((&raw mut ctx) as isize)) };
    ctx.found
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

pub(super) fn owned_by_frame_or_core(hwnd: HWND, frame_pid: u32, core_pid: Option<u32>) -> bool {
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

/// True when `hwnd` (or an optional resolved child HWND / UIA framework ID) belongs to UWP,
/// WinUI 3, or a XAML island where raw `PostMessageW` delivery must be refused.
pub(super) fn is_uwp_or_winui3_window(hwnd: HWND, framework_id: Option<&str>, child_hwnd: Option<HWND>) -> bool {
    if uwp_core_window_pid(hwnd).is_some() {
        return true;
    }
    let win_cls = class_name(hwnd);
    let child_cls = child_hwnd.map(class_name);
    logic::is_uwp_or_winui3_target(&win_cls, framework_id, child_cls.as_deref())
}

/// Walk down from `root_hwnd` to the deepest visible, enabled, same-PID child HWND covering
/// `screen_pt`, returning `(target_hwnd, client_pt)` even when `root_hwnd` is occluded by another
/// application's window. Fails closed (`None`) if `screen_pt` lies outside `root_hwnd`'s client
/// rect or hits a foreign-PID embedded child window.
pub(super) fn resolve_child_hwnd_at_point(
    root_hwnd: HWND,
    pid: u32,
    core_pid: Option<u32>,
    screen_pt: POINT,
) -> Option<(HWND, POINT)> {
    let mut client = screen_pt;
    let mut rect = RECT::default();
    // SAFETY: Read-only client coordinate and rect queries on the verified root HWND.
    unsafe {
        if !ScreenToClient(root_hwnd, &mut client).as_bool()
            || GetClientRect(root_hwnd, &mut rect).is_err()
            || !(rect.left..rect.right).contains(&client.x)
            || !(rect.top..rect.bottom).contains(&client.y)
        {
            return None;
        }
    }
    let mut current = root_hwnd;
    let mut current_client = client;
    let flags = CWP_SKIPINVISIBLE | CWP_SKIPDISABLED | CWP_SKIPTRANSPARENT;
    for _ in 0..32 {
        // SAFETY: Read-only child hit-test scoped strictly inside `current` (unaffected by occlusion).
        let child = unsafe { ChildWindowFromPointEx(current, current_client, flags) };
        if child.0.is_null() || child == current {
            break;
        }
        if !owned_by_frame_or_core(child, pid, core_pid) {
            return None;
        }
        // SAFETY: Read-only state and coordinate queries on the verified same-PID child HWND.
        let (ok, child_client) = unsafe {
            if !IsWindowVisible(child).as_bool() || !IsWindowEnabled(child).as_bool() {
                (false, POINT::default())
            } else {
                let mut pt = screen_pt;
                let mut cr = RECT::default();
                let in_rect = ScreenToClient(child, &mut pt).as_bool()
                    && GetClientRect(child, &mut cr).is_ok()
                    && (cr.left..cr.right).contains(&pt.x)
                    && (cr.top..cr.bottom).contains(&pt.y);
                (in_rect, pt)
            }
        };
        if !ok {
            break;
        }
        current = child;
        current_client = child_client;
    }
    Some((current, current_client))
}

/// Return the currently focused child HWND inside `root_hwnd`'s GUI thread (works even while
/// `root_hwnd` is in the background), strictly verifying same-PID and same-root ownership.
pub(super) fn focused_child_hwnd_in_window(root_hwnd: HWND, pid: u32, core_pid: Option<u32>) -> Option<HWND> {
    // SAFETY: Read-only thread and GUI focus queries on the verified window.
    unsafe {
        let tid = GetWindowThreadProcessId(root_hwnd, None);
        if tid == 0 {
            return None;
        }
        let mut info = GUITHREADINFO { cbSize: size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        if GetGUIThreadInfo(tid, &mut info).is_err() || info.hwndFocus.0.is_null() {
            return None;
        }
        let focus = info.hwndFocus;
        if !owned_by_frame_or_core(focus, pid, core_pid)
            || !IsWindowVisible(focus).as_bool()
            || !IsWindowEnabled(focus).as_bool()
        {
            return None;
        }
        let ga = GetAncestor(focus, GA_ROOT);
        (ga == root_hwnd || owns_popup(root_hwnd, ga, pid)).then_some(focus)
    }
}

struct ThreadInputAttachGuard {
    attach: u32,
    to: u32,
    active: bool,
}

impl Drop for ThreadInputAttachGuard {
    fn drop(&mut self) {
        if self.active {
            // SAFETY: Balances the matching `AttachThreadInput(..., true)` on the same thread pair.
            let _detached = unsafe { AttachThreadInput(self.attach, self.to, false) };
        }
    }
}

/// Demote a background window `stolen_fg` that unexpectedly took foreground and restore `prior_hwnd`
/// without leaving `stolen_fg` raised above `prior_hwnd`.
pub(super) fn restore_background_foreground(stolen_fg: HWND, prior_hwnd: HWND) {
    // SAFETY: Both HWNDs were verified by the caller (`stolen_fg` belongs to the background target
    // PID and `prior_hwnd` is still valid, visible, and non-iconic).
    unsafe {
        // Push the focus-stealing background window to the bottom without activating it.
        let _demoted =
            SetWindowPos(stolen_fg, Some(HWND_BOTTOM), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        let _restored = SetForegroundWindow(prior_hwnd);
        if GetForegroundWindow() == prior_hwnd {
            return;
        }
        // Under Windows 11's foreground lock, a background helper cannot always restore another
        // process's window unless briefly attached to the stealing foreground thread.
        if IsHungAppWindow(stolen_fg).as_bool() || IsHungAppWindow(prior_hwnd).as_bool() {
            return;
        }
        let fg_tid = GetWindowThreadProcessId(stolen_fg, None);
        let cur_tid = GetCurrentThreadId();
        if fg_tid != 0 && fg_tid != cur_tid && AttachThreadInput(cur_tid, fg_tid, true).as_bool() {
            let _guard = ThreadInputAttachGuard { attach: cur_tid, to: fg_tid, active: true };
            let _restored = SetForegroundWindow(prior_hwnd);
        }
    }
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

/// Bring a verified, foreground-authorized HWND to the foreground: restores if minimized, retries `SetForegroundWindow`
/// (bounded, `BringWindowToTop` fallback) while the OS refuses it, and gives up once another window takes it back.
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
        let held = || foreground_held(14, Duration::from_millis(4), || match (is_live(), GetForegroundWindow()) {
            (true, fg) if fg.0.is_null() => ForegroundNow::Nobody,
            (true, _) if is_foreground_for(hwnd, pid) => ForegroundNow::Target,
            _ => ForegroundNow::Other,
        });
        let deadline = Instant::now() + Duration::from_millis(250);
        for attempt in 0..5 {
            if !is_live() || !owned_by(hwnd, pid) || super::desktop::screen_locked() {
                return false;
            }
            let _fg = SetForegroundWindow(hwnd);
            if let Some(held) = held() {
                return held;
            }
            if attempt == 0 {
                release_unassigned_key();
            } else {
                drop(BringWindowToTop(hwnd));
                let _fg = SetForegroundWindow(hwnd);
                if let Some(held) = held() {
                    return held;
                }
            }
            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        held() == Some(true)
    }
}

/// Windows lets a background process take the foreground only right after it sent input. The release of an
/// unassigned virtual key (0xE8) is input that no app acts on.
fn release_unassigned_key() {
    let ki = KEYBDINPUT { wVk: VIRTUAL_KEY(0xE8), dwFlags: KEYEVENTF_KEYUP, ..Default::default() };
    // SAFETY: One initialized keyboard INPUT that lives for the call.
    unsafe { SendInput(&[INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki } }], size_of::<INPUT>() as i32) };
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

// WinEvent callbacks are delivered on the thread that installed the out-of-context hook.
// Keep them independent of frame sampling so an unresponsive application cannot delay a modal.
mod watch {
    use std::cell::{Cell, OnceCell};
    use std::hash::{DefaultHasher, Hash, Hasher};
    use std::sync::{Arc, mpsc};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
    use windows::Win32::UI::WindowsAndMessaging::{
        EVENT_OBJECT_DESTROY, EVENT_OBJECT_FOCUS, EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_NAMECHANGE,
        EVENT_OBJECT_SHOW, EVENT_OBJECT_STATECHANGE, EVENT_SYSTEM_DIALOGSTART, EVENT_SYSTEM_FOREGROUND,
        GA_ROOT, GetAncestor, GetForegroundWindow, GetMessageW, MSG, OBJID_WINDOW, PM_NOREMOVE, PeekMessageW,
        PostThreadMessageW, WINEVENT_OUTOFCONTEXT, WM_QUIT,
    };

    use super::{is_enabled, owned_by, owns_popup, verified_hwnd};
    use crate::driver::DriverError;
    use crate::platform::windows::capture;
    use crate::protocol::WindowChange;
    use crate::receipt::RefusalCode;
    use crate::server::WindowSignals;

    const FRAME_INTERVAL: Duration = Duration::from_millis(60);

    struct Target {
        window: HWND,
        pid: u32,
        foreground: Cell<bool>,
        changes: Arc<WindowSignals>,
    }

    thread_local! { static TARGET: OnceCell<Target> = const { OnceCell::new() }; }

    extern "system" fn changed(
        _: HWINEVENTHOOK, event: u32, hwnd: HWND, object: i32, child: i32, _: u32, _: u32,
    ) {
        TARGET.with(|slot| {
            let Some(target) = slot.get() else { return };
            let same = hwnd == target.window;
            let window = object == OBJID_WINDOW.0 && child == 0;
            let change = match event {
                EVENT_SYSTEM_FOREGROUND if target.foreground.replace(same) != same => WindowChange::Focus,
                EVENT_OBJECT_DESTROY if same && window => WindowChange::Closed,
                EVENT_OBJECT_LOCATIONCHANGE if same && window => WindowChange::Bounds,
                EVENT_OBJECT_NAMECHANGE if same && window => WindowChange::Title,
                EVENT_OBJECT_STATECHANGE if same && window && !is_enabled(hwnd) => WindowChange::Modal,
                EVENT_SYSTEM_DIALOGSTART | EVENT_OBJECT_SHOW if window && !is_enabled(target.window)
                    && owns_popup(target.window, hwnd, target.pid) => WindowChange::Modal,
                // SAFETY: Read-only root lookup on the event's HWND.
                EVENT_OBJECT_FOCUS if same || unsafe { GetAncestor(hwnd, GA_ROOT) } == target.window => WindowChange::Focus,
                _ => return,
            };
            target.changes.notify(change);
        });
    }

    struct Listener {
        thread_id: u32,
        hook_thread: Option<JoinHandle<()>>,
        stop: mpsc::Sender<()>,
        frames: Option<JoinHandle<()>>,
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            let _stopped = self.stop.send(());
            // SAFETY: PeekMessage created the thread queue before the readiness acknowledgment.
            drop(unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) });
            for handle in [self.hook_thread.take(), self.frames.take()].into_iter().flatten() {
                drop(handle.join());
            }
        }
    }

    impl WindowSignals {
        pub(crate) fn attach(self: &Arc<Self>, pid: u32, id: u64) -> Result<Box<dyn Send>, DriverError> {
            verified_hwnd(id, pid)?;
            let changes = Arc::clone(self);
            let (ready, started) = mpsc::sync_channel(1);
            let hook_thread = thread::Builder::new().name("computah-winevent".into()).spawn(move || {
                let Ok(window) = verified_hwnd(id, pid) else { return };
                // SAFETY: Thread-local callbacks outlive the hooks. All hooks are removed on this
                // same message-pump thread, including partial setup failure. No input is attached.
                unsafe {
                    let mut msg = MSG::default();
                    let _has_msg = PeekMessageW(&raw mut msg, None, 0, 0, PM_NOREMOVE);
                    TARGET.with(|slot| drop(slot.set(Target {
                        window, pid, foreground: Cell::new(GetForegroundWindow() == window), changes,
                    })));
                    let hooks = [
                        (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, 0),
                        (EVENT_SYSTEM_DIALOGSTART, EVENT_SYSTEM_DIALOGSTART, pid),
                        (EVENT_OBJECT_DESTROY, EVENT_OBJECT_NAMECHANGE, pid),
                    ].map(|(lo, hi, process)| {
                        SetWinEventHook(lo, hi, None, Some(changed), process, 0, WINEVENT_OUTOFCONTEXT)
                    });
                    if !hooks.iter().any(HWINEVENTHOOK::is_invalid) && owned_by(window, pid)
                        && ready.send(GetCurrentThreadId()).is_ok()
                    {
                        while GetMessageW(&raw mut msg, None, 0, 0).0 > 0 {}
                    }
                    for hook in hooks {
                        if !hook.is_invalid() {
                            let _removed = UnhookWinEvent(hook);
                        }
                    }
                }
            }).map_err(|e| DriverError::new(e.to_string()))?;
            let thread_id = started.recv().map_err(|_| DriverError::new("WinEvent subscription failed"))?;
            let (stop, cancelled) = mpsc::channel();
            let mut listener = Listener { hook_thread: Some(hook_thread), thread_id, stop, frames: None };
            let changes = Arc::clone(self);
            // WinEvents don't cover canvas paints. Sample the existing bounded, PID-validated
            // PrintWindow path, never the accessibility tree. Retain only a digest.
            let sample = move || {
                let mut digest = DefaultHasher::new();
                capture::capture(pid, id, 128, None)?.0.data_url.hash(&mut digest);
                Ok::<_, DriverError>(digest.finish())
            };
            let mut last = sample()?;
            listener.frames = Some(thread::Builder::new().name("computah-frame-watch".into()).spawn(move || {
                while cancelled.recv_timeout(FRAME_INTERVAL) == Err(mpsc::RecvTimeoutError::Timeout) {
                    match sample() {
                        Ok(digest) => {
                            if last != digest {
                                last = digest;
                                changes.notify(WindowChange::Frame);
                            }
                        }
                        Err(err) if err.refusal == Some(RefusalCode::WindowMoved) => continue,
                        Err(err) => {
                            // A closing HWND can stop painting before EVENT_OBJECT_DESTROY.
                            // Keep the hook armed for one interval before ending the watch as
                            // unavailable. Destroy and unwatch both wake this wait immediately.
                            if err.refusal == Some(RefusalCode::BackgroundUnavailable)
                                && verified_hwnd(id, pid).is_ok()
                                && cancelled.recv_timeout(FRAME_INTERVAL) != Err(mpsc::RecvTimeoutError::Timeout)
                            {
                                break;
                            }
                            changes.notify(if verified_hwnd(id, pid).is_ok() {
                                WindowChange::Unavailable
                            } else {
                                WindowChange::Closed
                            });
                            break;
                        }
                    }
                }
            }).map_err(|e| DriverError::new(e.to_string()))?);
            Ok(Box::new(listener))
        }
    }
}
