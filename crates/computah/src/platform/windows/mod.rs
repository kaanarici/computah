//! Windows 10 1903+ / Windows 11 HWND, UI Automation and native input driver.

#![allow(unsafe_code, reason = "isolated Windows Win32/UIA COM FFI")]

mod capture;
mod clipboard;
mod contract;
mod desktop;
mod input;
pub(crate) use input::emergency_release;
mod logic;
mod runtime_id;
mod surface;
mod uia;
mod window;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO};
use windows::Win32::System::Threading::{
    CreateProcessW, GetCurrentThreadId, GetProcessTimes, OpenProcess, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW, STARTF_USESHOWWINDOW,
    STARTUPINFOW,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, EVENT_SYSTEM_FOREGROUND, EnumWindows, GW_OWNER, GetForegroundWindow, GetMessageW, GetWindow, GetWindowTextW,
    GetWindowThreadProcessId, HC_ACTION, HHOOK, IsIconic, IsWindowVisible, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG,
    PM_NOREMOVE, PeekMessageW, PostQuitMessage, PostThreadMessageW, SW_SHOWNOACTIVATE, SetForegroundWindow,
    SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WINEVENT_OUTOFCONTEXT, WM_KEYDOWN, WM_NULL, WM_QUIT, WM_SYSKEYDOWN,
};
use windows::core::{BOOL, HRESULT, PCWSTR, PWSTR};

use crate::driver::{ActionContext, DriverError, FOREGROUND_KEPT, RevocationFence, SurfaceDriver};
use crate::lease::WINDOW_MOVED_TOLERANCE_PT;
use crate::platform::StartupEnv;
use crate::platform::foreground_lease::{CrossAgentForegroundLease, ForegroundLeaseConfig};
use crate::platform::planner::{WindowsDispatchPlan, WindowsTargetMeta, plan_windows_action};
use crate::policy::plain_label;
use crate::protocol::{
    ActionKind, AppInfo, CapturedImage, DeliveryMode, DisplayInfo, ElementSummary, MouseButton, ObserveSurface,
    PermissionStatus, PlatformCapabilities, Rect, WindowInfo, WindowOperation,
};
use crate::receipt::{ActionEffect, RefusalCode};
use crate::tree::AxTree;

use self::contract::WindowElementIdTable;
pub(crate) use contract::refused_windows_chord;
use self::logic::FocusWatch;
use self::uia::{CachedWinElement, UiaOp};

type EscapeCallback = Arc<dyn Fn(String) + Send + Sync>;
type EscapeLatch = Arc<Mutex<Option<String>>>;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(name: PCWSTR) -> HINSTANCE;
    fn ReadProcessMemory(
        process: HANDLE,
        base: *const std::ffi::c_void,
        buf: *mut std::ffi::c_void,
        size: usize,
        read: *mut usize,
    ) -> BOOL;
}

#[link(name = "version")]
unsafe extern "system" {
    fn GetFileVersionInfoSizeW(filename: PCWSTR, handle: *mut u32) -> u32;
    fn GetFileVersionInfoW(filename: PCWSTR, handle: u32, len: u32, data: *mut std::ffi::c_void) -> BOOL;
    fn VerQueryValueW(
        block: *const std::ffi::c_void,
        sub_block: PCWSTR,
        buffer: *mut *mut std::ffi::c_void,
        len: *mut u32,
    ) -> BOOL;
}

struct EscapeHookState {
    foreground_id: String,
    triggered: AtomicBool,
    active_fence: Mutex<Option<Weak<AtomicBool>>>,
    escaped: EscapeLatch,
}

impl EscapeHookState {
    fn trip_fence_nonblocking(&self) {
        if let Ok(mut guard) = self.active_fence.try_lock()
            && let Some(weak) = guard.take()
            && let Some(flag) = weak.upgrade()
        {
            flag.store(true, Ordering::Release);
        }
    }

    fn trip_fence_blocking(&self) {
        if let Ok(mut guard) = self.active_fence.lock()
            && let Some(weak) = guard.take()
            && let Some(flag) = weak.upgrade()
        {
            flag.store(true, Ordering::Release);
        }
    }
}

thread_local! {
    static ACTIVE_ESCAPE_STATE: RefCell<Option<Arc<EscapeHookState>>> = const { RefCell::new(None) };
}

struct EscapeTlsGuard;

impl Drop for EscapeTlsGuard {
    fn drop(&mut self) {
        ACTIVE_ESCAPE_STATE.with(|slot| {
            *slot.borrow_mut() = None;
        });
    }
}

struct HookGuard(HHOOK);

impl Drop for HookGuard {
    fn drop(&mut self) {
        // SAFETY: Unhooks the WH_KEYBOARD_LL installed on this thread.
        drop(unsafe { UnhookWindowsHookEx(self.0) });
    }
}

extern "system" fn ll_keyboard_proc(n_code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    drop(catch_unwind(AssertUnwindSafe(|| {
        let msg = wparam.0 as u32;
        if n_code == HC_ACTION as i32 && (msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN) && lparam.0 != 0 {
            // SAFETY: For HC_ACTION in WH_KEYBOARD_LL, lparam points to a valid KBDLLHOOKSTRUCT.
            let info = unsafe { *(lparam.0 as *const KBDLLHOOKSTRUCT) };
            // Only physical human Escape aborts; ignore synthetic injected Escape keys.
            if !info.flags.contains(LLKHF_INJECTED) && info.vkCode == u32::from(VK_ESCAPE.0) {
                ACTIVE_ESCAPE_STATE.with(|slot| {
                    if let Ok(guard) = slot.try_borrow()
                        && let Some(state) = guard.as_ref()
                        && !state.triggered.swap(true, Ordering::AcqRel)
                    {
                        state.trip_fence_nonblocking();
                        if let Ok(mut latch) = state.escaped.try_lock() {
                            *latch = Some(state.foreground_id.clone());
                        }
                        // SAFETY: Wakes this thread's GetMessageW loop so it unhooks and runs escape_cb off-hook.
                        unsafe { PostQuitMessage(0) };
                    }
                });
            }
        }
    })));
    // Never block Escape or any other key.
    // SAFETY: Standard low-level hook chaining.
    unsafe { CallNextHookEx(None, n_code, wparam, lparam) }
}

struct EscapeMonitor {
    state: Arc<EscapeHookState>,
    pump: HookThread,
}

struct HookThread {
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl EscapeMonitor {
    fn start(
        foreground_id: &str,
        escaped: EscapeLatch,
        on_escape: Option<EscapeCallback>,
    ) -> Result<Self, DriverError> {
        let state = Arc::new(EscapeHookState {
            foreground_id: foreground_id.to_string(),
            triggered: AtomicBool::new(false),
            active_fence: Mutex::new(None),
            escaped,
        });
        let thread_state = Arc::clone(&state);
        let (tx, rx) = mpsc::sync_channel::<Result<u32, String>>(1);
        let handle = thread::Builder::new()
            .name("computah-win-escape-hook".to_string())
            .spawn(move || {
                // Force creation of this thread's message queue before signaling ready.
                let mut msg = MSG::default();
                // SAFETY: Initializes the calling thread's Win32 message queue.
                let _queued = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE) };

                ACTIVE_ESCAPE_STATE.with(|slot| {
                    *slot.borrow_mut() = Some(Arc::clone(&thread_state));
                });
                let _tls_guard = EscapeTlsGuard;

                // SAFETY: Obtains the current module handle (or null) and installs WH_KEYBOARD_LL on this thread.
                let hook = unsafe {
                    let module = GetModuleHandleW(PCWSTR::null());
                    let module_opt = (!module.0.is_null()).then_some(module);
                    SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), module_opt, 0)
                };
                let hook = match hook {
                    Ok(h) => h,
                    Err(err) => {
                        drop(tx.send(Err(format!("SetWindowsHookExW(WH_KEYBOARD_LL) failed: {err}"))));
                        return;
                    }
                };
                let hook_guard = HookGuard(hook);
                // SAFETY: Returns this thread's Win32 ID for PostThreadMessageW(WM_QUIT).
                let tid = unsafe { GetCurrentThreadId() };
                if tx.send(Ok(tid)).is_err() {
                    return;
                }

                // SAFETY: Standard Win32 message loop pumping WH_KEYBOARD_LL callbacks until WM_QUIT.
                while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {}

                // Unhook before notifying escape_cb so the hook is never left active.
                drop(hook_guard);
                drop(_tls_guard);

                if thread_state.triggered.load(Ordering::Acquire) {
                    thread_state.trip_fence_blocking();
                    if let Ok(mut latch) = thread_state.escaped.lock() {
                        *latch = Some(thread_state.foreground_id.clone());
                    }
                    if let Some(cb) = on_escape {
                        let fg_id = thread_state.foreground_id.clone();
                        // Run callback on a fresh thread so `leave_foreground` can join cleanly without deadlock.
                        drop(thread::Builder::new().name("computah-win-escape-cb".to_string()).spawn(move || cb(fg_id)));
                    }
                }
            })
            .map_err(|err| DriverError::new(format!("failed to spawn Windows Escape monitor thread: {err}")))?;

        match rx.recv() {
            Ok(Ok(thread_id)) => Ok(Self { state, pump: HookThread { thread_id, thread: Some(handle) } }),
            Ok(Err(message)) => {
                drop(handle.join());
                Err(DriverError::refused(RefusalCode::BackgroundUnavailable, message))
            }
            Err(_) => {
                drop(handle.join());
                Err(DriverError::new("Windows Escape monitor thread exited before installing hook"))
            }
        }
    }

    fn attach_fence(&self, fence: &RevocationFence) {
        if self.state.triggered.load(Ordering::Acquire) {
            fence.revoke();
            return;
        }
        if let Ok(mut guard) = self.state.active_fence.lock() {
            *guard = Some(fence.downgrade());
        }
        if self.state.triggered.load(Ordering::Acquire) {
            fence.revoke();
        }
    }
}

impl HookThread {
    fn stop(&mut self) {
        if let Some(handle) = self.thread.take() {
            if !handle.is_finished() {
                // SAFETY: The hook thread created a message queue before sending its ID.
                drop(unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) });
            }
            if thread::current().id() != handle.thread().id() {
                drop(handle.join());
            }
        }
    }
}

impl Drop for HookThread {
    fn drop(&mut self) {
        self.stop();
    }
}

type Watches = Arc<Mutex<Vec<FocusWatch>>>;

struct FocusGuard<'a> {
    watches: Watches,
    action: &'a str,
    dispatched: bool,
}

impl Drop for FocusGuard<'_> {
    fn drop(&mut self) {
        FocusMonitor::check(&self.watches, Some((self.action, self.dispatched)));
    }
}

struct FocusMonitor {
    watches: Watches,
    pump: HookThread,
}

// LockSetForegroundWindow belongs to the foreground process. This helper is a bystander.
// WinEvents can reenter, so only wake the installer here and check live focus off the callback.
extern "system" fn foreground_changed(_: HWINEVENTHOOK, _: u32, _: HWND, _: i32, _: i32, _: u32, _: u32) {
    // SAFETY: Out-of-context events run on our message thread. No pointers cross threads.
    drop(unsafe { PostThreadMessageW(GetCurrentThreadId(), WM_NULL, WPARAM(0), LPARAM(0)) });
}

impl FocusMonitor {
    fn start() -> Option<Self> {
        let watches = Watches::default();
        let pending = Arc::clone(&watches);
        let (tx, rx) = mpsc::sync_channel(1);
        // SAFETY: A dedicated queue installs, pumps and removes its own out-of-context hook.
        let thread = thread::Builder::new().name("computah-win-focus".into()).spawn(move || unsafe {
            let mut msg = MSG::default();
            let _queued = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
            let event = EVENT_SYSTEM_FOREGROUND;
            let hook = SetWinEventHook(event, event, None, Some(foreground_changed), 0, 0, WINEVENT_OUTOFCONTEXT);
            if hook.is_invalid() { return; }
            if tx.send(GetCurrentThreadId()).is_ok() {
                while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                    Self::check(&pending, None);
                }
            }
            let _removed = UnhookWinEvent(hook);
        }).ok()?;
        Some(Self { watches, pump: HookThread { thread_id: rx.recv().ok()?, thread: Some(thread) } })
    }

    fn check(watches: &Watches, finished: Option<(&str, bool)>) {
        let Ok(mut pending) = watches.lock() else { return };
        if pending.is_empty() { return; }
        let now = window::foreground();
        let input = window::last_input();
        if let Some(prior) = logic::check_focus(&mut pending, now, input, Instant::now(), finished)
            && let (Some(current), Some(input)) = (now, input)
        {
            window::restore_background_foreground(current, prior, input);
        }
    }
}

struct ForegroundReservation {
    id: String,
    generation: u64,
    prior: Option<(u64, u32)>,
    activated: Option<(u64, u32)>,
    escape_monitor: EscapeMonitor,
    _cross_agent: CrossAgentForegroundLease,
}

#[derive(Default)]
struct ForegroundSlot {
    generation: u64,
    active: Option<ForegroundReservation>,
    background: Option<FocusMonitor>,
    retired: VecDeque<String>,
}

impl ForegroundSlot {
    fn disarm(&self, pid: Option<u32>) {
        if let Some(monitor) = &self.background && let Ok(mut pending) = monitor.watches.lock() {
            pending.retain(|watch| pid.is_some_and(|p| watch.target.1 != p));
        }
    }

    fn retire(&mut self, foreground_id: &str) -> Option<ForegroundReservation> {
        if !self.retired.iter().any(|id| id == foreground_id) {
            if self.retired.len() >= 64 {
                self.retired.pop_front();
            }
            self.retired.push_back(foreground_id.to_string());
        }
        if self.active.as_ref()?.id != foreground_id { return None; }
        self.disarm(None);
        self.active.take()
    }
}

struct RetainedWinSnapshot {
    pid: u32,
    window_id: u64,
    elements: HashMap<u32, CachedWinElement>,
}

const MAX_WINDOWS_ID_TABLES: usize = 64;

#[derive(Default)]
struct WinIdTableStore {
    unlease_epochs: HashMap<u32, u64>,
    tables: HashMap<(u32, u64), WindowElementIdTable>,
}

impl WinIdTableStore {
    fn epoch(&self, pid: u32) -> u64 {
        self.unlease_epochs.get(&pid).copied().unwrap_or(0)
    }

    fn take(&mut self, key: (u32, u64)) -> (u64, WindowElementIdTable) {
        let epoch = self.epoch(key.0);
        let table = self.tables.remove(&key).unwrap_or_default();
        (epoch, table)
    }

    fn put_if_live(&mut self, key: (u32, u64), start_epoch: u64, table: WindowElementIdTable) {
        if self.epoch(key.0) != start_epoch {
            return;
        }
        if self.tables.len() >= MAX_WINDOWS_ID_TABLES
            && !self.tables.contains_key(&key)
            && let Some(evict_key) = self.tables.keys().next().copied()
        {
            self.tables.remove(&evict_key);
        }
        self.tables.insert(key, table);
    }

    fn on_app_unleased(&mut self, pid: u32) {
        let entry = self.unlease_epochs.entry(pid).or_insert(0);
        *entry = entry.saturating_add(1);
        self.tables.retain(|&(p, _), _| p != pid);
    }
}

pub struct WindowsDriver {
    foreground_lease_cfg: ForegroundLeaseConfig,
    foreground: Mutex<ForegroundSlot>,
    escaped: EscapeLatch,
    escape_callback: Mutex<Option<EscapeCallback>>,
    element_metas: Mutex<HashMap<String, RetainedWinSnapshot>>,
    element_id_tables: Mutex<WinIdTableStore>,
}

impl WindowsDriver {
    #[must_use]
    pub fn new(env: &StartupEnv) -> Self {
        Self {
            foreground_lease_cfg: env.foreground_lease_config(),
            foreground: Mutex::new(ForegroundSlot::default()),
            escaped: Arc::default(),
            escape_callback: Mutex::new(None),
            element_metas: Mutex::new(HashMap::new()),
            element_id_tables: Mutex::new(WinIdTableStore::default()),
        }
    }
}

impl Drop for WindowsDriver {
    fn drop(&mut self) {
        surface::hide_occluded_chromium_windows();
    }
}

fn as_effect(err: DriverError) -> ActionEffect {
    ActionEffect::refused(err.refusal.unwrap_or(RefusalCode::BackgroundUnavailable), err.message)
}

#[repr(C)]
struct OsVersion {
    size: u32,
    major: u32,
    minor: u32,
    build: u32,
    platform: u32,
    service_pack: [u16; 128],
}

/// `computah --process-ancestors <pid>`: `pid` and its parents, nearest first, as JSON `[{pid, ppid, name, exe?}]`.
/// One process snapshot, so the MCP host-app check needs no PowerShell or WMI.
pub fn process_ancestors_json(pid: u32) -> String {
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
    };
    let mut table = HashMap::new();
    // SAFETY: The snapshot handle is owned and closed here; `entry.dwSize` is set before the first call.
    unsafe {
        if let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            let mut more = Process32FirstW(snapshot, &mut entry).is_ok();
            while more {
                let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
                table.insert(entry.th32ProcessID, (entry.th32ParentProcessID, name));
                more = Process32NextW(snapshot, &mut entry).is_ok();
            }
            drop(CloseHandle(snapshot));
        }
    }
    let chain = logic::ancestor_chain(pid, |p| table.get(&p).cloned(), |p| query_process_identity(p).map(|(path, _)| path));
    serde_json::Value::Array(
        chain
            .into_iter()
            .map(|link| {
                let mut entry = serde_json::json!({ "pid": link.pid, "ppid": link.ppid, "name": link.name });
                if let Some(exe) = link.exe {
                    entry["exe"] = exe.into();
                }
                entry
            })
            .collect(),
    )
    .to_string()
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn RtlGetVersion(version: *mut OsVersion) -> i32;
}

#[link(name = "shcore")]
unsafe extern "system" {
    fn GetDpiForMonitor(hmonitor: HMONITOR, dpi_type: u32, dpi_x: *mut u32, dpi_y: *mut u32) -> HRESULT;
}

fn os_version() -> Option<OsVersion> {
    let mut version = OsVersion {
        size: size_of::<OsVersion>() as u32,
        major: 0,
        minor: 0,
        build: 0,
        platform: 0,
        service_pack: [0; 128],
    };
    // SAFETY: The stack output uses the OSVERSIONINFOW C layout and declares its size.
    (unsafe { RtlGetVersion(&mut version) } == 0).then_some(version)
}

fn query_process_identity(pid: u32) -> Option<(String, u64)> {
    if pid == 0 {
        return None;
    }
    let mut buf = vec![0u16; 32_768];
    let mut len = buf.len() as u32;
    // SAFETY: Both queries use the same owned process handle and writable buffers. Close it after both.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let path = QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let times = GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user);
        drop(CloseHandle(handle));
        if path.is_err() || times.is_err() || len == 0 {
            return None;
        }
        let creation = (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime);
        let path = String::from_utf16(buf.get(..len as usize)?).ok()?;
        Some((path, creation))
    }
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQueryInformationProcess(process: HANDLE, class: u32, info: *mut std::ffi::c_void, len: u32, ret: *mut u32) -> i32;
}

/// A process's command line via `ProcessCommandLineInformation` (needs only limited query access).
fn query_process_command_line(pid: u32) -> Option<String> {
    const PROCESS_COMMAND_LINE_INFORMATION: u32 = 60;
    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *const u16,
    }
    let mut buf = vec![0u64; 8 * 1024];
    let mut ret = 0u32;
    // SAFETY: The handle is owned and closed here; `buf` is a writable, 8-aligned 64 KiB buffer that
    // receives a UNICODE_STRING whose `buffer` points inside it, read only within `length`.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let status = NtQueryInformationProcess(
            handle,
            PROCESS_COMMAND_LINE_INFORMATION,
            buf.as_mut_ptr().cast(),
            (buf.len() * 8) as u32,
            &mut ret,
        );
        drop(CloseHandle(handle));
        if status < 0 {
            return None;
        }
        let us = &*buf.as_ptr().cast::<UnicodeString>();
        if us.buffer.is_null() {
            return None;
        }
        String::from_utf16(std::slice::from_raw_parts(us.buffer, usize::from(us.length) / 2)).ok()
    }
}

/// Read a 64-bit Windows process's current working directory (`PEB.ProcessParameters.CurrentDirectory.DosPath`)
/// so unpacked Electron apps launched with relative arguments (`electron.exe .`) resolve their `package.json`.
#[cfg(target_pointer_width = "64")]
fn query_process_cwd(pid: u32) -> Option<std::path::PathBuf> {
    const PROCESS_BASIC_INFORMATION_CLASS: u32 = 0;
    const PROCESS_VM_READ_FLAG: u32 = 0x0010;
    const PEB_PROCESS_PARAMETERS_OFFSET: usize = 0x20;
    const PARAMS_CWD_DOS_PATH_OFFSET: usize = 0x38;
    const MAX_CWD_BYTES: usize = 4096;

    #[repr(C)]
    struct ProcessBasicInformation {
        reserved1: usize,
        peb_base_address: usize,
        reserved2: [usize; 2],
        unique_process_id: usize,
        reserved3: usize,
    }
    #[repr(C)]
    struct RemoteUnicodeString {
        length: u16,
        maximum_length: u16,
        _pad: u32,
        buffer: usize,
    }

    // SAFETY: Owns the opened process handle and reads only bounded fixed-size structs/strings from PEB.
    unsafe {
        let access = windows::Win32::System::Threading::PROCESS_ACCESS_RIGHTS(
            PROCESS_QUERY_LIMITED_INFORMATION.0 | PROCESS_VM_READ_FLAG,
        );
        let handle = OpenProcess(access, false, pid).ok()?;
        let read_mem = |addr: usize, dst: *mut u8, len: usize| -> bool {
            let mut got = 0usize;
            addr != 0
                && ReadProcessMemory(handle, addr as *const std::ffi::c_void, dst.cast(), len, &mut got).as_bool()
                && got == len
        };
        let mut pbi = std::mem::zeroed::<ProcessBasicInformation>();
        let mut ret = 0u32;
        let status = NtQueryInformationProcess(
            handle,
            PROCESS_BASIC_INFORMATION_CLASS,
            (&raw mut pbi).cast(),
            u32::try_from(std::mem::size_of::<ProcessBasicInformation>()).ok()?,
            &mut ret,
        );
        if status < 0 || pbi.peb_base_address == 0 {
            drop(CloseHandle(handle));
            return None;
        }
        let mut params_addr = 0usize;
        if !read_mem(
            pbi.peb_base_address.checked_add(PEB_PROCESS_PARAMETERS_OFFSET)?,
            (&raw mut params_addr).cast(),
            std::mem::size_of::<usize>(),
        ) {
            drop(CloseHandle(handle));
            return None;
        }
        let mut cwd_us = std::mem::zeroed::<RemoteUnicodeString>();
        if !read_mem(
            params_addr.checked_add(PARAMS_CWD_DOS_PATH_OFFSET)?,
            (&raw mut cwd_us).cast(),
            std::mem::size_of::<RemoteUnicodeString>(),
        ) || cwd_us.length == 0
            || usize::from(cwd_us.length) > MAX_CWD_BYTES
            || cwd_us.buffer == 0
        {
            drop(CloseHandle(handle));
            return None;
        }
        let u16_len = usize::from(cwd_us.length) / 2;
        let mut wide = vec![0u16; u16_len];
        let ok = read_mem(cwd_us.buffer, wide.as_mut_ptr().cast(), u16_len * 2);
        drop(CloseHandle(handle));
        if !ok {
            return None;
        }
        String::from_utf16(&wide).ok().map(|s| std::path::PathBuf::from(s.trim_end_matches('\0')))
    }
}

#[cfg(not(target_pointer_width = "64"))]
fn query_process_cwd(_pid: u32) -> Option<std::path::PathBuf> {
    None
}

/// Cached immutable Win32 PE `FileDescription` / `ProductName` for a binary on disk (e.g.
/// `"Google Chrome for Testing"` for Chrome for Testing's `chrome.exe`).
fn query_pe_product_name(exe_path: &str) -> Option<String> {
    static CACHE: std::sync::OnceLock<Mutex<HashMap<String, Option<String>>>> = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(cached) = guard.get(exe_path)
    {
        return cached.clone();
    }
    let wide_path: Vec<u16> = exe_path.encode_utf16().chain(std::iter::once(0)).collect();
    let resolved = (|| -> Option<String> {
        let mut handle = 0u32;
        // SAFETY: `wide_path` is NUL-terminated UTF-16; version buffer is owned and sized by Win32.
        let size = unsafe { GetFileVersionInfoSizeW(PCWSTR(wide_path.as_ptr()), &mut handle) };
        if size == 0 || size > 2 * 1024 * 1024 {
            return None;
        }
        let mut block = vec![0u8; size as usize];
        // SAFETY: `block` has length `size` as returned by `GetFileVersionInfoSizeW`.
        if unsafe { !GetFileVersionInfoW(PCWSTR(wide_path.as_ptr()), 0, size, block.as_mut_ptr().cast()).as_bool() } {
            return None;
        }
        let query_str = |sub: &str| -> Option<String> {
            let wsub: Vec<u16> = sub.encode_utf16().chain(std::iter::once(0)).collect();
            let mut ptr = std::ptr::null_mut();
            let mut len = 0u32;
            // SAFETY: `block` is a valid version info resource; `ptr` points within `block` for `len` UTF-16 units.
            if unsafe { !VerQueryValueW(block.as_ptr().cast(), PCWSTR(wsub.as_ptr()), &mut ptr, &mut len).as_bool() }
                || ptr.is_null()
                || len == 0
            {
                return None;
            }
            // SAFETY: `ptr` points to `len` readable u16 values inside `block`.
            let slice = unsafe { std::slice::from_raw_parts(ptr.cast::<u16>(), len as usize) };
            let trimmed = slice.split(|&c| c == 0).next().unwrap_or(slice);
            String::from_utf16(trimmed).ok()
        };
        let mut langs: Vec<(u16, u16)> = Vec::new();
        {
            let wsub: Vec<u16> = "\\VarFileInfo\\Translation".encode_utf16().chain(std::iter::once(0)).collect();
            let mut ptr = std::ptr::null_mut();
            let mut len = 0u32;
            // SAFETY: Reads `(u16, u16)` translation table entries bounded by `len` bytes inside `block`.
            if unsafe { VerQueryValueW(block.as_ptr().cast(), PCWSTR(wsub.as_ptr()), &mut ptr, &mut len).as_bool() }
                && !ptr.is_null()
                && len >= 4
            {
                let pairs = (len as usize / 4).min(8);
                // SAFETY: `ptr` points to `pairs * 2` readable `u16` values inside `block` (`len >= 4`).
                let entries = unsafe { std::slice::from_raw_parts(ptr.cast::<u16>(), pairs * 2) };
                for idx in 0..pairs {
                    langs.push((entries[idx * 2], entries[idx * 2 + 1]));
                }
            }
        }
        if !langs.contains(&(0x0409, 0x04B0)) {
            langs.push((0x0409, 0x04B0));
        }
        for key in ["FileDescription", "ProductName"] {
            for &(lang, cp) in &langs {
                if let Some(raw) = query_str(&format!("\\StringFileInfo\\{lang:04x}{cp:04x}\\{key}"))
                    && let Some(clean) = logic::sanitize_pe_product_name(&raw)
                {
                    return Some(clean);
                }
            }
        }
        None
    })();
    if let Ok(mut guard) = cache.lock() {
        if guard.len() > 256 {
            guard.clear();
        }
        guard.insert(exe_path.to_string(), resolved.clone());
    }
    resolved
}

fn spawn_background_process(cmdline: &str) -> Result<u32, DriverError> {
    let mut wide: Vec<u16> = cmdline.encode_utf16().chain(std::iter::once(0)).collect();
    let si = STARTUPINFOW {
        cb: u32::try_from(std::mem::size_of::<STARTUPINFOW>()).unwrap_or(0),
        dwFlags: STARTF_USESHOWWINDOW,
        wShowWindow: u16::try_from(SW_SHOWNOACTIVATE.0).unwrap_or(4),
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    // SAFETY: `wide` is a mutable NUL-terminated UTF-16 command line buffer owned for the
    // duration of `CreateProcessW`, and handles in `pi` are closed immediately on success.
    let res = unsafe {
        CreateProcessW(
            PCWSTR::null(),
            Some(PWSTR(wide.as_mut_ptr())),
            None,
            None,
            false,
            PROCESS_CREATION_FLAGS(0),
            None,
            PCWSTR::null(),
            &si,
            &mut pi,
        )
    };
    if let Err(err) = res {
        return Err(DriverError::new(format!("CreateProcessW({cmdline}) failed: {err}")));
    }
    let pid = pi.dwProcessId;
    // SAFETY: Both handles were freshly created by `CreateProcessW`.
    unsafe {
        if !pi.hThread.is_invalid() {
            drop(CloseHandle(pi.hThread));
        }
        if !pi.hProcess.is_invalid() {
            drop(CloseHandle(pi.hProcess));
        }
    }
    Ok(pid)
}

impl SurfaceDriver for WindowsDriver {
    fn platform_name(&self) -> &'static str {
        "windows"
    }

    fn minimum_os(&self) -> &'static str {
        contract::MIN_WINDOWS_OS_VERSION
    }

    fn supported_os(&self) -> bool {
        os_version().is_some_and(|v| contract::is_supported_windows_build(v.major, v.build))
    }

    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            platform: "windows".to_string(),
            os_version: os_version()
                .map_or_else(|| "unknown".to_string(), |v| format!("{}.{}.{}", v.major, v.minor, v.build)),
            background_semantic_ax: true,
            background_input_routing: true,
            foreground_input_lock: false,
            occlusion_proof_capture: true,
            human_activity_yield: false,
            binary_signature_pinning: false,
            self_disclaim_available: false,
            optional_spi_focus_preserve: false,
            optional_spi_window_location: false,
        }
    }

    fn permissions(&self) -> PermissionStatus {
        PermissionStatus {
            accessibility_trusted: true,
            screen_recording_trusted: true,
            input_monitoring_trusted: false,
            screen_locked: desktop::screen_locked(),
            secure_input_active: false,
            responsible_self: true,
        }
    }

    fn read_clipboard(&self) -> Result<Vec<crate::ClipboardItem>, DriverError> {
        clipboard::read()
    }

    fn list_apps(&self) -> Result<Vec<AppInfo>, DriverError> {
        let windows = self.list_windows(None)?;
        Ok(logic::build_windows_apps(&windows, query_process_identity, |pid| {
            let exe = query_process_identity(pid).map(|(p, _)| p);
            let is_electron = exe
                .as_deref()
                .and_then(|p| logic::windows_exe_file_and_stem(p).0)
                .is_some_and(|f| f.eq_ignore_ascii_case("electron.exe"));
            if is_electron {
                let cmd = query_process_command_line(pid);
                let cwd = query_process_cwd(pid);
                logic::electron_product_name_with_context(cmd.as_deref(), exe.as_deref(), cwd.as_deref())
            } else {
                exe.as_deref().and_then(query_pe_product_name)
            }
        }))
    }

    fn desktop(&self, apps: &[AppInfo], screenshot: bool, target: Option<(&crate::desktop::Item, &crate::RevocationFence)>) -> Result<crate::desktop::Desktop, DriverError> {
        desktop::observe(self, apps, screenshot, target)
    }

    fn list_displays(&self) -> Result<Vec<DisplayInfo>, DriverError> {
        const MONITORINFOF_PRIMARY: u32 = 1;
        let _physical_pixels = window::PhysicalPixels::enter()?;
        struct DisplayEnumCtx {
            next_id: u32,
            out: Vec<DisplayInfo>,
        }
        extern "system" fn monitor_proc(hmon: HMONITOR, _hdc: HDC, _rect: *mut RECT, lparam: LPARAM) -> BOOL {
            catch_unwind(AssertUnwindSafe(|| {
                // SAFETY: `lparam` points to stack-owned `DisplayEnumCtx` alive during `EnumDisplayMonitors`.
                let ctx = unsafe { &mut *(lparam.0 as *mut DisplayEnumCtx) };
                let mut info = MONITORINFO {
                    cbSize: u32::try_from(std::mem::size_of::<MONITORINFO>()).unwrap_or(0),
                    ..Default::default()
                };
                // SAFETY: Pure Win32 monitor query on enumerated `hmon`.
                if unsafe { GetMonitorInfoW(hmon, &raw mut info).as_bool() } {
                    let r = info.rcMonitor;
                    let w = info.rcWork;
                    let mut dpi_x: u32 = 0;
                    let mut dpi_y: u32 = 0;
                    // SAFETY: MDT_EFFECTIVE_DPI (0) writes effective X/Y DPI for the enumerated monitor.
                    let scale = if unsafe { GetDpiForMonitor(hmon, 0, &mut dpi_x, &mut dpi_y) }.is_ok() && dpi_x > 0 {
                        f64::from(dpi_x) / 96.0
                    } else {
                        1.0
                    };
                    ctx.next_id = ctx.next_id.saturating_add(1);
                    ctx.out.push(DisplayInfo {
                        display_id: ctx.next_id,
                        bounds: Rect {
                            x: f64::from(r.left),
                            y: f64::from(r.top),
                            width: f64::from(r.right - r.left),
                            height: f64::from(r.bottom - r.top),
                        },
                        visible_bounds: Rect {
                            x: f64::from(w.left),
                            y: f64::from(w.top),
                            width: f64::from(w.right - w.left),
                            height: f64::from(w.bottom - w.top),
                        },
                        scale,
                        is_main: (info.dwFlags & MONITORINFOF_PRIMARY) != 0,
                    });
                }
                BOOL(1)
            }))
            .unwrap_or(BOOL(0))
        }
        let mut ctx = DisplayEnumCtx { next_id: 0, out: Vec::new() };
        // SAFETY: `EnumDisplayMonitors` synchronously invokes `monitor_proc` with stack-pinned `&mut ctx`.
        let _ok = unsafe { EnumDisplayMonitors(None, None, Some(monitor_proc), LPARAM((&raw mut ctx) as isize)).as_bool() };
        ctx.out.sort_by(|a, b| b.is_main.cmp(&a.is_main).then(a.display_id.cmp(&b.display_id)));
        Ok(ctx.out)
    }

    fn list_windows(&self, filter_pid: Option<u32>) -> Result<Vec<WindowInfo>, DriverError> {
        let _physical_pixels = window::PhysicalPixels::enter()?;
        struct EnumCtx {
            filter_pid: Option<u32>,
            fg_hwnd: isize,
            out: Vec<WindowInfo>,
        }

        extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
            catch_unwind(AssertUnwindSafe(|| visit_window(hwnd, lparam))).unwrap_or(BOOL(0))
        }

        fn visit_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
            // SAFETY: `lparam` points to stack-owned `EnumCtx` alive for duration of `EnumWindows`.
            let ctx = unsafe { &mut *(lparam.0 as *mut EnumCtx) };
            // SAFETY: Pure Win32 window queries on enumerated HWND.
            unsafe {
                if !IsWindowVisible(hwnd).as_bool() || window::is_cloaked(hwnd) {
                    return BOOL(1);
                }
                let mut pid: u32 = 0;
                if GetWindowThreadProcessId(hwnd, Some(&mut pid)) == 0 || pid == 0 {
                    return BOOL(1);
                }
                if let Some(want) = ctx.filter_pid
                    && pid != want
                {
                    return BOOL(1);
                }
                let Some(bounds) = window::bounds(hwnd) else { return BOOL(1) };
                let mut title_buf = [0u16; 241];
                let copied = GetWindowTextW(hwnd, &mut title_buf) as usize;
                let title = title_buf
                    .get(..copied)
                    .map_or_else(String::new, |text| plain_label(&String::from_utf16_lossy(text), 120));
                let minimized = IsIconic(hwnd).as_bool();
                let raw_hwnd = hwnd.0 as isize;
                let owned = GetWindow(hwnd, GW_OWNER).is_ok();
                if logic::is_tiny_ghost_window(owned, &title, bounds) {
                    return BOOL(1);
                }
                ctx.out.push(WindowInfo {
                    dialog: false,
                    window_id: hwnd.0 as usize as u64,
                    pid,
                    title,
                    bounds,
                    focused: raw_hwnd == ctx.fg_hwnd,
                    selectable: !minimized,
                    minimized,
                    off_space: false,
                    on_screen: !minimized,
                    layer: i32::from(owned),
                });
            }
            BOOL(1)
        }

        // SAFETY: GetForegroundWindow takes no pointers.
        let fg_hwnd = unsafe { GetForegroundWindow().0 as isize };
        let mut ctx = EnumCtx { filter_pid, fg_hwnd, out: Vec::new() };
        // SAFETY: `enum_proc` receives valid pointer to `ctx` for synchronous EnumWindows call.
        unsafe { EnumWindows(Some(enum_proc), LPARAM((&raw mut ctx) as isize)) }
            .map_err(|err| DriverError::new(format!("EnumWindows failed: {err}")))?;
        Ok(ctx.out)
    }

    fn window_bounds(&self, pid: u32, window_id: u64) -> Result<Option<Rect>, DriverError> {
        let _physical_pixels = window::PhysicalPixels::enter()?;
        Ok(window::verified_hwnd(window_id, pid).ok().and_then(window::bounds))
    }

    fn launch_app_background(
        &self,
        bundle_id: &str,
        deadline: std::time::Instant,
        shutting_down: &AtomicBool,
    ) -> Result<(), DriverError> {
        desktop::require_unlocked()?;
        if shutting_down.load(Ordering::Acquire) {
            return Err(DriverError::refused(
                RefusalCode::LeaseRevoked,
                "helper is shutting down; cancelled background launch",
            ));
        }
        if std::time::Instant::now() >= deadline {
            return Err(DriverError::new(format!("launch deadline already elapsed before starting {bundle_id}")));
        }
        let cmdline = logic::windows_launch_command(bundle_id);
        spawn_background_process(&cmdline).map(|_| ())
    }

    fn open_documents_background(
        &self,
        bundle_id: &str,
        paths: &[String],
        deadline: std::time::Instant,
        shutting_down: &AtomicBool,
    ) -> Result<(), DriverError> {
        desktop::require_unlocked()?;
        if shutting_down.load(Ordering::Acquire) {
            return Err(DriverError::refused(RefusalCode::LeaseRevoked, "helper is shutting down; cancelled background document open"));
        }
        if std::time::Instant::now() >= deadline {
            return Err(DriverError::new(format!("launch deadline already elapsed before opening documents in {bundle_id}")));
        }
        let apps = self.list_apps().unwrap_or_default();
        let (base_cmd, running_pids) = logic::resolve_windows_open_target(&apps, bundle_id);
        let target_exe_file = (!base_cmd.contains('!') && !base_cmd.to_ascii_lowercase().starts_with("explorer.exe "))
            .then(|| logic::windows_exe_file_and_stem(&base_cmd).0)
            .flatten()
            .filter(|f| !f.eq_ignore_ascii_case("explorer.exe") && !logic::is_generic_windows_runtime(f))
            .map(str::to_string);
        let is_target_pid = |pid: u32, spawned_pid: u32| -> bool {
            pid != 0 && ((spawned_pid != 0 && pid == spawned_pid) || running_pids.contains(&pid) || target_exe_file.as_deref().is_some_and(|want| {
                query_process_identity(pid)
                    .and_then(|(path, _)| logic::windows_exe_file_and_stem(&path).0.map(|f| f.eq_ignore_ascii_case(want)))
                    .unwrap_or(false)
            }))
        };
        let prior = window::foreground().filter(|&(_, pid)| !is_target_pid(pid, 0)).zip(window::last_input());
        let spawned_pid = spawn_background_process(&logic::windows_open_documents_command(&base_cmd, paths))?;
        if let Some((prior, input)) = prior {
            let until = (Instant::now() + Duration::from_millis(350)).min(deadline);
            while Instant::now() < until && !shutting_down.load(Ordering::Acquire) && !desktop::screen_locked() {
                thread::sleep(Duration::from_millis(25).min(until.saturating_duration_since(Instant::now())));
                if let Some(now) = window::foreground().filter(|&fg| fg != prior) {
                    if is_target_pid(now.1, spawned_pid) {
                        window::restore_background_foreground(now, prior, input);
                    }
                    break;
                }
            }
        }
        Ok(())
    }

    fn verify_app_identity(&self, app: &AppInfo) -> Result<(), RefusalCode> {
        let (path, creation) = query_process_identity(app.pid).ok_or(RefusalCode::AppIdentityChanged)?;
        if app.bundle_path.as_deref() == Some(&path)
            && app.code_identity.as_deref() == Some(format!("{path}@{creation}").as_str())
        {
            Ok(())
        } else {
            Err(RefusalCode::AppIdentityChanged)
        }
    }

    fn human_interacted_since(&self, _pid: u32, _window_id: u64, _since_epoch_ms: u64) -> bool {
        false
    }

    fn observe_tree(
        &self,
        pid: u32,
        window_id: Option<u64>,
        whole: bool,
        max_chars: usize,
        snapshot_slot: &str,
    ) -> Result<AxTree, DriverError> {
        self.observe_surface_tree(
            pid,
            window_id,
            window_id.is_some(),
            ObserveSurface::Window,
            whole,
            max_chars,
            snapshot_slot,
        )
    }

    fn observe_surface_tree(
        &self,
        pid: u32,
        window_id: Option<u64>,
        explicit_window: bool,
        surface: ObserveSurface,
        whole: bool,
        _max_chars: usize,
        snapshot_slot: &str,
    ) -> Result<AxTree, DriverError> {
        desktop::require_unlocked()?;
        let _physical_pixels = window::PhysicalPixels::enter()?;
        let start_epoch = std::cell::Cell::new(0u64);
        let (tree, metas) = surface::observe(
            pid,
            window_id,
            explicit_window,
            surface,
            whole,
            self.list_windows(Some(pid))?,
            |key| {
                let (epoch, table) = self
                    .element_id_tables
                    .lock()
                    .ok()
                    .map(|mut store| store.take(key))
                    .unwrap_or_else(|| (0, WindowElementIdTable::default()));
                start_epoch.set(epoch);
                table
            },
            |(p, wid)| {
                let mut ids = HashSet::new();
                if let Ok(snaps) = self.element_metas.lock() {
                    for snap in snaps.values() {
                        if snap.pid == p && snap.window_id == wid {
                            ids.extend(snap.elements.keys().copied());
                        }
                    }
                }
                ids
            },
            |key, table| {
                if let Ok(mut store) = self.element_id_tables.lock() {
                    store.put_if_live(key, start_epoch.get(), table);
                }
            },
        )?;
        self.element_metas
            .lock()
            .map_err(|_| DriverError::new("Windows snapshot lock poisoned"))?
            .insert(snapshot_slot.to_string(), RetainedWinSnapshot { pid, window_id: tree.window_id, elements: metas });
        Ok(tree)
    }

    fn capture_window(&self, pid: u32, window_id: u64, max_side: u32) -> Result<CapturedImage, DriverError> {
        Ok(capture::capture(pid, window_id, max_side, None)?.0)
    }

    fn capture_window_with_options(
        &self, pid: u32, window_id: u64, max_side: u32, _: f64, region: Option<Rect>,
    ) -> Result<crate::platform::png::WindowCapture, DriverError> {
        capture::capture(pid, window_id, max_side, region)
    }

    fn preflight_action(&self, ctx: &ActionContext<'_>) -> Result<(), DriverError> {
        desktop::require_unlocked()?;
        if let ActionKind::PressKey { chord, .. } = ctx.kind
            && let Some(reason) = contract::refused_windows_chord(chord, ctx.delivery_mode)
        {
            return Err(DriverError::refused(RefusalCode::BlockedKeyChord, reason));
        }
        if ctx.delivery_mode != DeliveryMode::Background {
            return Ok(());
        }
        let foreground_only = "action requires Windows foreground delivery";
        let reason = match ctx.kind {
            ActionKind::Paste { .. } => {
                return Err(DriverError::refused(RefusalCode::UnsupportedPlatform, "Windows paste is foreground-only"));
            }
            ActionKind::TypeText { target: None, .. } =>
                "Windows type_text without a target element is foreground-only; pass an element ref or use set_value",
            ActionKind::PressKey { chord, .. } if !contract::is_background_postable_key(chord) => foreground_only,
            ActionKind::WindowOp { operation } if super::window_control::windows_activates(operation) => foreground_only,
            _ => return Ok(()),
        };
        Err(DriverError::refused(RefusalCode::BackgroundUnavailable, reason))
    }

    fn perform_action(&self, ctx: &ActionContext<'_>) -> ActionEffect {
        // Attach the foreground fence to our active Escape monitor so a physical Escape press
        // revokes the in-flight action immediately. Fail closed if no matching reservation is live.
        if let Some(fg_id) = ctx.fence.foreground_id() {
            if let Ok(slot) = self.foreground.lock()
                && let Some(res) = slot.active.as_ref().filter(|r| r.id == fg_id)
            {
                if ctx.delivery_mode == DeliveryMode::Foreground {
                    slot.disarm(None);
                }
                res.escape_monitor.attach_fence(ctx.fence);
            } else {
                ctx.fence.revoke();
            }
        }
        let mut guard = match self.watch_background(ctx) {
            Ok(guard) => guard,
            Err(effect) => return effect,
        };
        let effect = self.act(ctx).unwrap_or_else(|effect| effect);
        if let Some(guard) = &mut guard {
            guard.dispatched = effect.refusal_code().is_none();
        }
        effect
    }

    fn foreground_wait(&self) -> Duration {
        self.foreground_lease_cfg.wait_duration()
    }

    fn enter_foreground(&self, foreground_id: &str, _reason: &str) -> Result<(), DriverError> {
        let cross_agent = CrossAgentForegroundLease::acquire_with_config(&self.foreground_lease_cfg, foreground_id)?;
        let on_escape = self.escape_callback.lock().ok().and_then(|g| g.clone());
        let escape_monitor = EscapeMonitor::start(foreground_id, Arc::clone(&self.escaped), on_escape)?;
        let mut slot = self.foreground.lock().map_err(|_| DriverError::new("Windows foreground lock poisoned"))?;
        if slot.retired.iter().any(|id| id == foreground_id) {
            return Err(DriverError::refused(
                RefusalCode::LeaseRevoked,
                format!("foreground reservation {foreground_id} was already retired before hook install"),
            ));
        }
        slot.disarm(None);
        slot.generation = slot.generation.saturating_add(1);
        let reservation = ForegroundReservation {
            id: foreground_id.to_string(), generation: slot.generation, prior: window::foreground(),
            activated: None, escape_monitor, _cross_agent: cross_agent,
        };
        let stale = slot.active.replace(reservation);
        drop(slot); // Joining the old hook must not hold the reservation lock.
        drop(stale);
        Ok(())
    }

    fn activate_foreground_app(&self, foreground_id: &str, pid: u32, window_id: Option<u64>) -> Result<(), &'static str> {
        let is_live = || {
            self.foreground.lock().ok().is_some_and(|slot| slot.active.as_ref().is_some_and(|r| r.id == foreground_id))
        };
        if let Ok(slot) = self.foreground.lock() && slot.active.as_ref().is_some_and(|r| r.id == foreground_id) {
            slot.disarm(None);
        } else {
            return Err(FOREGROUND_KEPT);
        }
        let target_hwnd = match window_id {
            Some(wid) => window::verified_hwnd(wid, pid).ok(),
            None => self.list_windows(Some(pid)).ok().and_then(|windows| {
                let candidates: Vec<_> =
                    windows.iter().enumerate().filter_map(|(z, w)| window::window_candidate(w, pid, z)).collect();
                let best_wid = logic::select_default_window(&candidates, ObserveSurface::Window)
                    .or_else(|| windows.first().map(|w| w.window_id))?;
                window::verified_hwnd(best_wid, pid).ok()
            }),
        };
        let hwnd = target_hwnd.ok_or("the app has no window the driver could verify and bring to the front")?;
        if !window::activate_hwnd(hwnd, pid, is_live) {
            return Err(FOREGROUND_KEPT);
        }
        if let Ok(mut slot) = self.foreground.lock()
            && let Some(reservation) = slot.active.as_mut().filter(|r| r.id == foreground_id)
        {
            reservation.activated = Some((hwnd.0 as usize as u64, pid));
        }
        Ok(())
    }

    fn leave_foreground(&self, foreground_id: &str) {
        let owned = self.foreground.lock().ok().and_then(|mut slot| slot.retire(foreground_id));
        if let Some(mut reservation) = owned {
            reservation.escape_monitor.pump.stop();
            // Do not steal focus from a newer foreground reservation that activated while the old
            // monitor thread was joining.
            let superseded = self
                .foreground
                .lock()
                .ok()
                .is_none_or(|slot| slot.active.is_some() || slot.generation != reservation.generation);
            if !superseded
                && let (Some((prior_id, prior_pid)), Some((active_id, active_pid))) =
                    (reservation.prior, reservation.activated)
                && prior_id != active_id
                && let Ok(active) = window::verified_hwnd(active_id, active_pid)
                && let Ok(prior) = window::verified_hwnd(prior_id, prior_pid)
                && window::is_foreground_for(active, active_pid)
            {
                // SAFETY: Restore only if no newer reservation took over and foreground is still on `active`.
                let _activated = unsafe { SetForegroundWindow(prior) };
            }
        }
    }

    fn set_escape_callback(&self, callback: EscapeCallback) {
        if let Ok(mut guard) = self.escape_callback.lock() {
            *guard = Some(callback);
        }
    }

    fn take_escape_triggered(&self) -> Option<String> {
        self.escaped.lock().ok().and_then(|mut latch| latch.take())
    }

    fn on_app_unleased(&self, pid: u32) {
        if let Ok(slot) = self.foreground.lock() {
            slot.disarm(Some(pid));
        }
        if let Ok(mut store) = self.element_id_tables.lock() {
            store.on_app_unleased(pid);
        }
        if let Ok(mut snaps) = self.element_metas.lock() {
            snaps.retain(|_, snap| snap.pid != pid);
        }
    }

    fn inherit_snapshot_handles(&self, from_slot: &str, to_slot: &str) {
        if let Ok(mut guard) = self.element_metas.lock() {
            let copied = guard.get(from_slot).map(|src| (src.pid, src.window_id, src.elements.clone()));
            if let Some((pid, window_id, items)) = copied
                && !items.is_empty()
            {
                let dst = guard.entry(to_slot.to_string()).or_insert_with(|| RetainedWinSnapshot {
                    pid,
                    window_id,
                    elements: HashMap::new(),
                });
                for (id, el) in items {
                    dst.elements.entry(id).or_insert(el);
                }
            }
        }
    }

    fn release_snapshot(&self, snapshot_slot: &str) {
        if let Ok(mut guard) = self.element_metas.lock() {
            guard.remove(snapshot_slot);
        }
    }

    fn read_element_text(
        &self,
        pid: u32,
        window_id: u64,
        snapshot_slot: &str,
        element_id: u32,
        from: usize,
        max_chars: usize,
    ) -> Result<Option<(String, Option<usize>, bool)>, DriverError> {
        let stale = || {
            DriverError::refused(
                RefusalCode::StaleElement,
                format!("element [{element_id}] handle is no longer retained; read the window again"),
            )
        };
        let meta = self
            .element_metas
            .lock()
            .ok()
            .and_then(|slots| {
                let snap = slots.get(snapshot_slot)?;
                (snap.pid == pid && snap.window_id == window_id).then(|| snap.elements.get(&element_id).cloned())?
            })
            .ok_or_else(stale)?;
        let hwnd = window::verified_hwnd(window_id, pid)?;
        let uia = uia::cached_uia()?;
        // Live value, so a read after typing sees what was typed, with its newlines.
        let el = uia::resolve_target(&uia, hwnd, pid, Some(&meta), DeliveryMode::Background).map_err(|_| stale())?;
        // SAFETY: Read-only UIA property query on the resolved element.
        if !unsafe { el.CurrentIsPassword() }.is_ok_and(|p| !p.as_bool()) {
            return Err(DriverError::refused(RefusalCode::PasswordField, "cannot read text from a password field"));
        }
        let Some(text) = uia::current_editable_value(&el) else { return Ok(None) };
        let (sliced, total, truncated) = crate::engine::slice_chars_window(&text, from, max_chars);
        Ok(Some((sliced, Some(total), truncated)))
    }
}

impl WindowsDriver {
    fn watch_background<'a>(&self, ctx: &ActionContext<'a>) -> Result<Option<FocusGuard<'a>>, ActionEffect> {
        if ctx.delivery_mode != DeliveryMode::Background { return Ok(None); }
        let unavailable = || ActionEffect::refused(RefusalCode::BackgroundUnavailable, "cannot monitor Windows foreground");
        let target = (ctx.snapshot.window_id, ctx.lease.app.pid);
        let hwnd = window::verified_hwnd(target.0, target.1).map_err(as_effect)?;
        let core = window::uwp_core_window_pid(hwnd);
        let mut slot = self.foreground.lock().map_err(|_| unavailable())?;
        let input = window::last_input().ok_or_else(unavailable)?;
        let Some(prior) = window::foreground() else { return Ok(None) };
        if window::pid_matches(prior.1, target.1, core) {
            return Ok(None);
        }
        if slot.background.as_ref().and_then(|m| m.pump.thread.as_ref()).is_none_or(JoinHandle::is_finished) {
            slot.background = FocusMonitor::start();
        }
        let watches = &slot.background.as_ref().ok_or_else(unavailable)?.watches;
        let mut pending = watches.lock().map_err(|_| unavailable())?;
        pending.retain(|w| w.until.is_none_or(|end| Instant::now() < end));
        pending.push(FocusWatch {
            action: ctx.action_id.to_string(), prior, target, core, input,
            fence: ctx.fence.clone(), until: None,
        });
        Ok(Some(FocusGuard { watches: Arc::clone(watches), action: ctx.action_id, dispatched: false }))
    }

    fn act(&self, ctx: &ActionContext<'_>) -> Result<ActionEffect, ActionEffect> {
        ctx.fence.check()?;
        self.preflight_action(ctx).map_err(as_effect)?;
        let _physical_pixels = window::PhysicalPixels::enter().map_err(as_effect)?;
        let pid = ctx.lease.app.pid;
        let id = ctx.snapshot.window_id;
        let hwnd = window::verified_hwnd(id, pid).map_err(as_effect)?;
        if !matches!(ctx.kind, ActionKind::WindowOp { .. })
            && window::bounds(hwnd).is_none_or(|b| b.moved_beyond(&ctx.snapshot.window_bounds, WINDOW_MOVED_TOLERANCE_PT))
        {
            return Err(ActionEffect::refused(RefusalCode::WindowMoved, "HWND moved after observation"));
        }
        let activated = || {
            if let Some(foreground_id) = ctx.fence.foreground_id()
                && let Ok(mut slot) = self.foreground.lock()
                && let Some(reservation) = slot.active.as_mut().filter(|r| r.id == foreground_id)
            {
                reservation.activated = Some((id, pid));
            }
        };
        if let ActionKind::WindowOp { operation } = ctx.kind {
            let app = &ctx.lease.app;
            let shared = app.app_id.starts_with("uwp:") || app.bundle_path.as_deref().is_some_and(|path|
                logic::windows_exe_file_and_stem(path).1.is_some_and(|stem| stem.eq_ignore_ascii_case("ApplicationFrameHost")));
            let app_pid = super::window_control::windows_app_pid(
                pid, shared, &app.name, &window::title(hwnd), window::uwp_core_window_pid(hwnd),
            ).ok_or_else(|| ActionEffect::refused(RefusalCode::SurfaceIdentityUnproven, "unverified hosted app frame"))?;
            if matches!(operation, WindowOperation::Quit | WindowOperation::Close) {
                let quit = *operation == WindowOperation::Quit;
                let mut targets = vec![id];
                if quit && !shared {
                    targets.extend(self.list_windows(Some(pid)).map_err(as_effect)?.into_iter()
                        .filter(|w| w.layer == 0 && w.window_id != id).map(|w| w.window_id));
                }
                return Ok(window::close(ctx, &targets, quit, app_pid));
            }
            let result = window::perform(hwnd, ctx, operation);
            if super::window_control::windows_activates(operation)
                && window::is_foreground_for(hwnd, pid)
            {
                activated();
            }
            return Ok(result);
        }
        // SAFETY: Reads current visibility and minimized state for the verified HWND.
        if unsafe { IsIconic(hwnd).as_bool() || !IsWindowVisible(hwnd).as_bool() } {
            return Err(ActionEffect::refused(RefusalCode::BackgroundUnavailable, "HWND is hidden or minimized"));
        }
        if let Some(reason) = window::modal_block_reason(hwnd, pid) {
            return Err(ActionEffect::refused(RefusalCode::CoveredTarget, reason));
        }
        let cache = |summary: Option<&ElementSummary>| -> Result<Option<CachedWinElement>, ActionEffect> {
            let Some(summary) = summary else { return Ok(None) };
            let want_label = logic::normalize_uia_name(&summary.label);
            let result = self.element_metas.lock().ok().and_then(|metas| {
                let exact = metas.get(&ctx.snapshot.snapshot_id).map(|snap| &snap.elements);
                let same_window = metas
                    .iter()
                    .filter(|(slot, snap)| {
                        slot.as_str() != ctx.snapshot.snapshot_id.as_str() && snap.pid == pid && snap.window_id == id
                    })
                    .map(|(_, snap)| &snap.elements);
                logic::lookup_retained_element_meta(exact, same_window, summary.element_id, |entry| {
                    want_label.is_empty() || logic::normalize_uia_name(entry.cached_name()) == want_label
                })
                .cloned()
            });
            result.map(Some).ok_or_else(|| {
                ActionEffect::refused(
                    RefusalCode::StaleElement,
                    "target UIA identity was not retained for this snapshot",
                )
            })
        };
        let primary = cache(ctx.resolved_element)?;
        let secondary = cache(ctx.secondary_element)?;
        let mut uia = uia::cached_uia().map_err(as_effect)?;
        // Verify persistent COM/UIA connectivity before resolving or mutating; transparently reconnect once on disconnect.
        let _root_probe = uia::element_from_handle_resilient(&mut uia, hwnd).map_err(|_| {
            ActionEffect::refused(RefusalCode::BackgroundUnavailable, "cannot resolve the UIA window root")
        })?;
        let uia = &uia;

        let dispatch = |op: UiaOp<'_>, element_id: u32| -> Result<ActionEffect, ActionEffect> {
            if ctx.delivery_mode == DeliveryMode::Background
                && matches!(op, UiaOp::Select | UiaOp::Check(_) | UiaOp::Toggle | UiaOp::SelectOption(_))
                && window::is_chromium_or_webview_window(hwnd, pid)
            {
                return Err(ActionEffect::refused(RefusalCode::BackgroundUnavailable,
                    "Chromium selection and toggle patterns can activate the window; use foreground()"));
            }
            let element = uia::resolve_target(uia, hwnd, pid, primary.as_ref(), ctx.delivery_mode)?;
            let root = uia::WindowRoot::new(uia, hwnd, pid)?;
            let first = uia::dispatch(&root, &element, element_id, op, ctx.delivery_mode, ctx.fence);
            if logic::should_retry_rebind_after_check(uia::classify_check_error(&first), false)
                && let Ok(rebound) = uia::rebind_target(uia, hwnd, pid, primary.as_ref(), ctx.delivery_mode)
            {
                return Ok(uia::dispatch(&root, &rebound, element_id, op, ctx.delivery_mode, ctx.fence));
            }
            Ok(first)
        };

        // Stateful or explicitly named semantic actions do not map to keyboard/mouse input.
        match ctx.kind {
            ActionKind::SetChecked { target, checked } => return dispatch(UiaOp::Check(*checked), target.element_id),
            ActionKind::SetExpanded { target, expanded } => return dispatch(UiaOp::Expand(*expanded), target.element_id),
            ActionKind::SelectText { target, text, prefix, suffix, mode } => {
                let op = UiaOp::SelectText { text, prefix: prefix.as_deref(), suffix: suffix.as_deref(), mode: *mode };
                return dispatch(op, target.element_id);
            }
            ActionKind::Drag { .. } if ctx.delivery_mode == DeliveryMode::Background && window::is_chromium_or_webview_window(hwnd, pid) => {
                return Err(ActionEffect::refused(RefusalCode::BackgroundUnavailable, "Chromium drags can steal focus; use foreground()"));
            }
            ActionKind::SetValue { target, value } => return dispatch(UiaOp::SetValue(value), target.element_id),
            ActionKind::TypeText { target: Some(target), text, .. } if ctx.delivery_mode == DeliveryMode::Background => {
                return dispatch(UiaOp::TypeTextBackground(text), target.element_id);
            }
            ActionKind::SelectOption { target, value } => {
                if primary
                    .as_ref()
                    .is_some_and(|p| p.supports_value || p.supports_legacy_value || p.supports_expand || p.is_combo_box())
                {
                    return dispatch(UiaOp::SelectOption(value), target.element_id);
                }
                return Err(ActionEffect::refused(
                    RefusalCode::BackgroundUnavailable,
                    "target exposes neither UIA ExpandCollapsePattern nor writable ValuePattern for select_option",
                ));
            }
            ActionKind::SecondaryAction { target, action_name } => match action_name.as_str() {
                "select" => return dispatch(UiaOp::Select, target.element_id),
                "invoke" => return dispatch(UiaOp::Invoke, target.element_id),
                _ => return Err(ActionEffect::refused(RefusalCode::InvalidAction, "unknown Windows UIA action")),
            },
            // Chromium activates its window on UIA Invoke/Toggle/Select and on posted mouse input, so a
            // background click there is the element's accessible default action or a refusal.
            ActionKind::Click { button, click_count, modifiers, .. }
                if ctx.delivery_mode == DeliveryMode::Background && window::is_chromium_or_webview_window(hwnd, pid) =>
            {
                if *button == MouseButton::Left && *click_count == 1 && modifiers.is_empty()
                    && let (Some(el), Some(p)) = (ctx.resolved_element, &primary)
                    && p.supports_legacy_action && !p.is_combo_box()
                {
                    return dispatch(UiaOp::Invoke, el.element_id);
                }
                return Err(ActionEffect::refused(RefusalCode::BackgroundUnavailable, uia::CHROMIUM_BACKGROUND_CLICK_HINT));
            }
            ActionKind::Click { button: MouseButton::Left, click_count: 1, modifiers, .. }
                if ctx.delivery_mode == DeliveryMode::Background && modifiers.is_empty() =>
            {
                if let (Some(el), Some(p)) = (ctx.resolved_element, &primary) {
                    if p.is_combo_box() && !p.supports_toggle {
                        return Err(ActionEffect::refused(
                            RefusalCode::BackgroundUnavailable,
                            "direct background click on a combo box requires foreground mode; use select(ref, optionLabel) to pick an option in the background",
                        ));
                    }
                    if !p.supports_toggle && !p.supports_invoke {
                        if p.supports_select { return dispatch(UiaOp::Select, el.element_id); }
                        if p.supports_legacy_action { return dispatch(UiaOp::Invoke, el.element_id); }
                        if p.supports_expand { return dispatch(UiaOp::ExpandToggle, el.element_id); }
                    }
                }
            }
            ActionKind::Scroll { direction, amount, .. } if ctx.delivery_mode == DeliveryMode::Background => {
                if let Some(el_sum) = ctx.resolved_element
                    && primary.as_ref().is_some_and(|p| p.supports_scroll)
                {
                    return dispatch(UiaOp::Scroll(*direction, *amount), el_sum.element_id);
                }
                let root = uia::WindowRoot::new(uia, hwnd, pid)?;
                let start = primary
                    .as_ref()
                    .and_then(|c| uia::resolve_target(uia, hwnd, pid, Some(c), ctx.delivery_mode).ok());
                if let Some(scrollable) =
                    uia::find_scrollable_target(uia, &root, start.as_ref(), ctx.resolved_point, *direction)
                {
                    let el_id = ctx.resolved_element.map_or(0, |e| e.element_id);
                    let op = UiaOp::Scroll(*direction, *amount);
                    return Ok(uia::dispatch(&root, &scrollable, el_id, op, ctx.delivery_mode, ctx.fence));
                }
            }
            _ => {}
        }

        let mut meta = WindowsTargetMeta {
            pid,
            hwnd: id,
            window_bounds: ctx.snapshot.window_bounds,
            is_minimized: false,
            is_occluded: true,
            is_uwp_or_winui3: true,
            local_drag_only: false,
            is_password: primary.as_ref().is_some_and(|c| c.is_password),
            element_id: ctx.resolved_element.map(|e| e.element_id),
            supports_invoke: primary.as_ref().is_some_and(|c| c.supports_invoke),
            supports_value: primary.as_ref().is_some_and(|c| c.supports_value),
            supports_toggle: primary.as_ref().is_some_and(|c| c.supports_toggle),
            supports_scroll: primary.as_ref().is_some_and(|c| c.supports_scroll),
        };
        let resolve = |cached: Option<&CachedWinElement>| {
            cached.map(|el| uia::resolve_target(uia, hwnd, pid, Some(el), ctx.delivery_mode)).transpose()
        };
        let plan =
            |meta: &WindowsTargetMeta| plan_windows_action(meta, ctx.delivery_mode, ctx.kind, ctx.resolved_point);
        let mut planned = plan(&meta);
        if matches!(planned, WindowsDispatchPlan::Refuse { code: RefusalCode::BackgroundUnavailable, .. })
            && ctx.delivery_mode == DeliveryMode::Background
        {
            match ctx.kind {
                ActionKind::Hover { .. } => {
                    let expected = resolve(primary.as_ref())?;
                    let (_, _, point) = input::background_endpoint(hwnd, ctx, uia, expected.as_ref(), ctx.resolved_point)?;
                    meta.is_occluded = false;
                    meta.is_uwp_or_winui3 = false;
                    planned = plan_windows_action(&meta, ctx.delivery_mode, ctx.kind, Some((point.x.into(), point.y.into())));
                }
                ActionKind::Click { button: MouseButton::Left, click_count: 1 | 2, modifiers, .. }
                    if modifiers.is_empty() =>
                {
                    let expected = resolve(primary.as_ref())?;
                    let (_, _, point) =
                        input::background_endpoint(hwnd, ctx, uia, expected.as_ref(), ctx.resolved_point)?;
                    meta.is_occluded = false;
                    meta.is_uwp_or_winui3 = false;
                    planned = plan_windows_action(
                        &meta, ctx.delivery_mode, ctx.kind, Some((f64::from(point.x), f64::from(point.y))),
                    );
                }
                ActionKind::Drag { .. } => {
                    let source = resolve(primary.as_ref())?;
                    let (child, _, _) = input::background_endpoint(hwnd, ctx, uia, source.as_ref(), ctx.resolved_point)?;
                    meta.local_drag_only = input::local_drag_only(child);
                    meta.is_uwp_or_winui3 = false;
                    planned = plan(&meta);
                }
                ActionKind::PressKey { chord, .. }
                    if input::background_key_eligible(hwnd, ctx, uia, chord) =>
                {
                    meta.is_occluded = false;
                    meta.is_uwp_or_winui3 = false;
                    planned = plan_windows_action(&meta, ctx.delivery_mode, ctx.kind, ctx.resolved_point);
                }
                _ => {}
            }
        }
        match planned {
            WindowsDispatchPlan::UiaMenu { .. } => {
                let ActionKind::InvokeMenu { path, .. } = ctx.kind else {
                    return Err(ActionEffect::refused(RefusalCode::InvalidAction, "unexpected UIA menu plan"));
                };
                let menu = uia::resolve_target(uia, hwnd, pid, primary.as_ref(), ctx.delivery_mode)?;
                uia::invoke_menu(&uia::WindowRoot::new(uia, hwnd, pid)?, menu, path, ctx)
            }
            WindowsDispatchPlan::Refuse { code, reason } => Err(ActionEffect::refused(code, reason)),
            WindowsDispatchPlan::BackgroundUiaInvoke { element_id, .. } => dispatch(UiaOp::Invoke, element_id),
            WindowsDispatchPlan::BackgroundUiaToggle { element_id, .. } => dispatch(UiaOp::Toggle, element_id),
            WindowsDispatchPlan::BackgroundUiaScroll { element_id, .. } => {
                let ActionKind::Scroll { direction, amount, .. } = ctx.kind else {
                    return Err(ActionEffect::refused(RefusalCode::InvalidAction, "unexpected UIA scroll plan"));
                };
                dispatch(UiaOp::Scroll(*direction, *amount), element_id)
            }
            WindowsDispatchPlan::ForegroundSendInput { .. } => Ok(input::foreground(
                hwnd,
                ctx,
                uia,
                resolve(primary.as_ref())?.as_ref(),
                resolve(secondary.as_ref())?.as_ref(),
                activated,
            )),
            WindowsDispatchPlan::BackgroundWin32Hover => {
                use crate::platform::hover;
                let expected = resolve(primary.as_ref())?;
                let (_, _, point) = input::background_endpoint(hwnd, ctx, uia, expected.as_ref(), ctx.resolved_point)?;
                // SAFETY: background_endpoint checked the live UIA root and password state.
                let help = expected.as_ref().and_then(|el| unsafe { el.CurrentHelpText() }.ok()).map(|s| s.to_string());
                if window::is_chromium_or_webview_window(hwnd, pid) {
                    return Err(hover::unavailable("Posted pointer input can activate this Chromium window", help.as_deref()));
                }
                Ok(hover::verify(self, ctx, (point.x.into(), point.y.into()), help.as_deref(), || {
                    match input::background_pointer(hwnd, ctx, uia, expected.as_ref(), None, 0) {
                        ActionEffect::Unverifiable { .. } => Ok(()),
                        other => Err(other),
                    }
                }))
            }
            WindowsDispatchPlan::BackgroundWin32Drag { .. } => Ok(input::background_pointer(
                hwnd, ctx, uia, resolve(primary.as_ref())?.as_ref(), resolve(secondary.as_ref())?.as_ref(), 1,
            )),
            WindowsDispatchPlan::BackgroundWin32PostMessage {
                button: MouseButton::Left,
                click_count: click_count @ (1 | 2),
                modifiers,
                ..
            } if modifiers.is_empty() => {
                let target_el = resolve(primary.as_ref())?;
                let first = input::background_pointer(hwnd, ctx, uia, target_el.as_ref(), None, click_count);
                if primary.is_some()
                    && logic::should_retry_rebind_after_check(uia::classify_check_error(&first), false)
                    && let Ok(rebound) = uia::rebind_target(uia, hwnd, pid, primary.as_ref(), ctx.delivery_mode)
                {
                    return Ok(input::background_pointer(hwnd, ctx, uia, Some(&rebound), None, click_count));
                }
                Ok(first)
            }
            WindowsDispatchPlan::BackgroundWin32PostKey { chord, .. } => {
                let target_el = resolve(primary.as_ref())?;
                let first = input::background_press_key(hwnd, ctx, uia, target_el.as_ref(), &chord);
                if primary.is_some()
                    && logic::should_retry_rebind_after_check(uia::classify_check_error(&first), false)
                    && let Ok(rebound) = uia::rebind_target(uia, hwnd, pid, primary.as_ref(), ctx.delivery_mode)
                {
                    return Ok(input::background_press_key(hwnd, ctx, uia, Some(&rebound), &chord));
                }
                Ok(first)
            }
            _ => Err(ActionEffect::refused(RefusalCode::InvalidAction, "unexpected Windows input routing plan")),
        }
    }
}
