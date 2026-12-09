use std::cell::{Cell, RefCell};
use std::ptr::NonNull;
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    GetLastError, GlobalFree, HANDLE, HGLOBAL, HINSTANCE, HWND, LPARAM, LRESULT, SetLastError, WIN32_ERROR, WPARAM,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData, GetClipboardOwner,
    GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use crate::driver::RevocationFence;
use crate::platform::planner::clipboard_restore_allowed;
use crate::receipt::{ActionEffect, RefusalCode};

use super::contract::{CLIPBOARD_TOTAL_BUDGET_BYTES, ClipboardFormatKind, classify_clipboard_format};
use super::window;

const CF_UNICODETEXT: u32 = 13;
const PASTE_READ_TIMEOUT: Duration = Duration::from_millis(1500);
const PASTE_POLL_MS: u32 = 50;
const RESTORE_LOCK_TIMEOUT: Duration = Duration::from_millis(300);

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(name: PCWSTR) -> HINSTANCE;
}

fn unavailable(message: &str) -> ActionEffect {
    ActionEffect::refused(RefusalCode::BackgroundUnavailable, message)
}

struct Open;

impl Open {
    fn clipboard(hwnd: HWND) -> Option<Self> {
        // SAFETY: The message-only owner belongs to this thread and outlives the open guard.
        unsafe { OpenClipboard(Some(hwnd)) }.ok().map(|()| Self)
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: Balances one successful OpenClipboard on this thread.
        drop(unsafe { CloseClipboard() });
    }
}

struct Global(HGLOBAL);

impl Global {
    fn allocate(bytes: usize) -> Option<Self> {
        // SAFETY: Allocates a movable global block, as required by SetClipboardData.
        let handle = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) }.ok()?;
        if handle.0.is_null() { None } else { Some(Self(handle)) }
    }

    fn allocate_dword(value: u32) -> Option<Self> {
        let bytes = value.to_ne_bytes();
        let block = Self::allocate(bytes.len())?;
        {
            let locked = block.lock()?;
            // SAFETY: Destination is locked and sized for the 4-byte DWORD value.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), locked.ptr.as_ptr(), bytes.len()) };
        }
        Some(block)
    }

    fn lock(&self) -> Option<Locked> {
        Locked::new(self.0)
    }

    fn transfer(self, format: u32) -> bool {
        // SAFETY: The clipboard is open on this thread or is rendering this format on our behalf.
        if unsafe { SetClipboardData(format, Some(HANDLE(self.0.0))) }.is_err() {
            return false;
        }
        std::mem::forget(self);
        true
    }
}

impl Drop for Global {
    fn drop(&mut self) {
        // SAFETY: The guard owns this block unless ownership was transferred to the clipboard.
        drop(unsafe { GlobalFree(Some(self.0)) });
    }
}

struct Locked {
    handle: HGLOBAL,
    ptr: NonNull<u8>,
}

impl Locked {
    fn new(handle: HGLOBAL) -> Option<Self> {
        // SAFETY: The caller owns the live block or has its clipboard open until this guard drops.
        let ptr = NonNull::new(unsafe { GlobalLock(handle) }.cast())?;
        Some(Self { handle, ptr })
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        // SAFETY: Balances GlobalLock before the memory goes out of scope.
        drop(unsafe { GlobalUnlock(self.handle) });
    }
}

fn copy_formats() -> Option<Vec<(u32, Global)>> {
    let mut formats = Vec::new();
    let mut format = 0;
    let mut total_bytes: usize = 0;
    // SAFETY: The clipboard is open exclusively. All documented HGLOBAL standard and registered
    // formats are preserved up to CLIPBOARD_TOTAL_BUDGET_BYTES; non-HGLOBAL GDI/object/owner
    // formats and NULL delayed-render handles fail closed.
    unsafe {
        loop {
            SetLastError(WIN32_ERROR(0));
            format = EnumClipboardFormats(format);
            if format == 0 {
                return (GetLastError() == WIN32_ERROR(0)).then_some(formats);
            }
            if classify_clipboard_format(format) != ClipboardFormatKind::HGlobal {
                return None;
            }
            if formats.iter().any(|(seen, _)| *seen == format) {
                return None;
            }
            let Ok(handle) = GetClipboardData(format) else {
                return None;
            };
            if handle.0.is_null() {
                return None;
            }
            let source = HGLOBAL(handle.0);
            let bytes = GlobalSize(source);
            if bytes == 0 {
                return None;
            }
            total_bytes = total_bytes.checked_add(bytes)?;
            if total_bytes > CLIPBOARD_TOTAL_BUDGET_BYTES {
                return None;
            }
            let target = Global::allocate(bytes)?;
            {
                let source = Locked::new(source)?;
                let target = target.lock()?;
                std::ptr::copy_nonoverlapping(source.ptr.as_ptr(), target.ptr.as_ptr(), bytes);
            }
            formats.push((format, target));
        }
    }
}

struct Render<'a> {
    fence: &'a RevocationFence,
    target: HWND,
    pid: u32,
    payload: RefCell<Option<Global>>,
    installed_sequence: Cell<Option<isize>>,
    armed: Cell<bool>,
    rendered: Cell<bool>,
}

#[cfg(target_pointer_width = "32")]
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowLongW as GetWindowLongPtrW, SetWindowLongW as SetWindowLongPtrW,
};

extern "system" fn owner_proc(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: The window is private to this thread. Its userdata is the Box<Render> passed at
    // creation and cleared before DestroyWindow. WM_RENDERFORMAT takes no input pointer.
    unsafe {
        if message == WM_RENDERFORMAT {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Render<'_>;
            if let Some(render) = ptr.as_ref()
                && w.0 == CF_UNICODETEXT as usize
                && render.armed.get()
                && render.fence.check().is_ok()
                && window::is_foreground_for(render.target, render.pid)
                && GetClipboardOwner().ok() == Some(hwnd)
                && let Ok(mut payload) = render.payload.try_borrow_mut()
                && let Some(data) = payload.take()
                && data.transfer(CF_UNICODETEXT)
            {
                render.installed_sequence.set(Some(GetClipboardSequenceNumber() as isize));
                render.rendered.set(true);
            }
            return LRESULT(0);
        }
        if message == WM_RENDERALLFORMATS {
            // Never publish private paste data while tearing down the owner.
            return LRESULT(0);
        }
        DefWindowProcW(hwnd, message, w, l)
    }
}

fn make_owner(render: &Render<'_>) -> Option<HWND> {
    static REGISTERED: OnceLock<bool> = OnceLock::new();
    let name = w!("LumenComputerPasteOwner");
    // SAFETY: Registers our process-local window class and creates a message-only window on this thread.
    unsafe {
        let module = GetModuleHandleW(PCWSTR::null());
        if module.0.is_null()
            || !REGISTERED.get_or_init(|| {
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(owner_proc),
                    hInstance: module,
                    lpszClassName: name,
                    ..Default::default()
                }) != 0
            })
        {
            return None;
        }
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            name,
            PCWSTR::null(),
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(module),
            None,
        )
        .ok()?;
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, (render as *const Render<'_>) as _);
        Some(hwnd)
    }
}

pub(super) struct PasteClipboard<'a> {
    hwnd: HWND,
    render: Box<Render<'a>>,
    original: Vec<(u32, Global)>,
}

impl<'a> PasteClipboard<'a> {
    pub(super) fn install(
        text: &str,
        target: HWND,
        pid: u32,
        fence: &'a RevocationFence,
    ) -> Result<Self, ActionEffect> {
        if text.contains('\0') {
            return Err(ActionEffect::refused(RefusalCode::InvalidAction, "Win32 clipboard text cannot contain NUL"));
        }
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n").replace('\n', "\r\n");
        let utf16: Vec<u16> = normalized.encode_utf16().chain(std::iter::once(0)).collect();
        let memory_error = || unavailable("could not allocate Windows clipboard text");
        let memory = Global::allocate(size_of_val(utf16.as_slice())).ok_or_else(memory_error)?;
        {
            let locked = memory.lock().ok_or_else(memory_error)?;
            // SAFETY: Destination is locked and sized for the entire UTF-16 payload and terminator.
            unsafe { std::ptr::copy_nonoverlapping(utf16.as_ptr(), locked.ptr.as_ptr().cast(), utf16.len()) };
        }
        let render = Box::new(Render {
            fence,
            target,
            pid,
            payload: RefCell::new(Some(memory)),
            installed_sequence: Cell::new(None),
            armed: Cell::new(false),
            rendered: Cell::new(false),
        });
        let hwnd = make_owner(&render).ok_or_else(|| unavailable("could not create a Windows clipboard owner"))?;
        let mut clipboard = Self { hwnd, render, original: Vec::new() };
        let _open = Open::clipboard(hwnd).ok_or_else(|| unavailable("Windows clipboard is busy"))?;
        clipboard.original =
            copy_formats().ok_or_else(|| unavailable("cannot safely preserve the existing Windows clipboard"))?;
        fence.check()?;
        // SAFETY: We hold the clipboard open with a live owner and have saved its previous contents.
        // Set ExcludeClipboardContentFromMonitorProcessing plus CanIncludeInClipboardHistory=0 and
        // CanUploadToCloudClipboard=0 so agent pastes never pollute Win+V History or Cloud Clipboard.
        unsafe {
            let exclude_fmt = RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing"));
            let history_fmt = RegisterClipboardFormatW(w!("CanIncludeInClipboardHistory"));
            let cloud_fmt = RegisterClipboardFormatW(w!("CanUploadToCloudClipboard"));
            let exclude_marker = Global::allocate_dword(1).ok_or_else(memory_error)?;
            let history_marker = Global::allocate_dword(0).ok_or_else(memory_error)?;
            let cloud_marker = Global::allocate_dword(0).ok_or_else(memory_error)?;
            if exclude_fmt == 0 || history_fmt == 0 || cloud_fmt == 0 || EmptyClipboard().is_err() {
                return Err(unavailable("could not reserve the Windows clipboard"));
            }
            clipboard.render.installed_sequence.set(Some(GetClipboardSequenceNumber() as isize));
            let excluded = exclude_marker.transfer(exclude_fmt);
            let history_disabled = history_marker.transfer(history_fmt);
            let cloud_disabled = cloud_marker.transfer(cloud_fmt);
            // A null data handle advertises delayed rendering and normally returns NULL on success.
            let _delayed = SetClipboardData(CF_UNICODETEXT, None);
            let advertised = IsClipboardFormatAvailable(CF_UNICODETEXT).is_ok();
            clipboard.render.installed_sequence.set(Some(GetClipboardSequenceNumber() as isize));
            if !excluded || !history_disabled || !cloud_disabled || !advertised {
                return Err(unavailable("could not install the Windows clipboard text"));
            }
        }
        Ok(clipboard)
    }

    pub(super) fn arm(&self) -> Result<(), ActionEffect> {
        if !self.still_ours() {
            return Err(unavailable("Windows clipboard changed before paste"));
        }
        self.render.armed.set(true);
        Ok(())
    }

    pub(super) fn wait_for_read(&self, fence: &RevocationFence) -> Result<bool, ActionEffect> {
        let deadline = Instant::now() + PASTE_READ_TIMEOUT;
        loop {
            fence.check()?;
            let mut message = MSG::default();
            // SAFETY: Delivers sent messages (including WM_RENDERFORMAT) to this thread's private HWND.
            let _pending =
                unsafe { PeekMessageW(&mut message, Some(self.hwnd), 0, 0, PM_NOREMOVE | PM_QS_SENDMESSAGE) };
            if self.render.rendered.get() {
                return Ok(true);
            }
            if !self.still_ours() {
                return Ok(false);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(false);
            }
            let wait_ms = remaining.as_millis().min(u128::from(PASTE_POLL_MS)) as u32;
            // SAFETY: Wakes immediately on sent messages (WM_RENDERFORMAT) or every 50ms to recheck
            // the revocation fence and clipboard sequence number.
            let _wait = unsafe { MsgWaitForMultipleObjects(None, false, wait_ms, QS_SENDMESSAGE) };
        }
    }

    fn still_ours(&self) -> bool {
        // SAFETY: Read-only queries of this window station's clipboard owner and sequence.
        unsafe {
            GetClipboardOwner().ok() == Some(self.hwnd)
                && self.render.installed_sequence.get().is_some_and(|expected| {
                    let current = GetClipboardSequenceNumber();
                    clipboard_restore_allowed(expected, (current != 0).then_some(current as isize))
                })
        }
    }
}

impl Drop for PasteClipboard<'_> {
    fn drop(&mut self) {
        self.render.armed.set(false);
        let deadline = Instant::now() + RESTORE_LOCK_TIMEOUT;
        while self.still_ours() {
            if let Some(_open) = Open::clipboard(self.hwnd) {
                // SAFETY: The sequence/owner are rechecked while holding the exclusive clipboard lock.
                if self.still_ours() && unsafe { EmptyClipboard() }.is_ok() {
                    for (format, data) in self.original.drain(..) {
                        data.transfer(format);
                    }
                }
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(4));
        }
        // SAFETY: Destroys our private HWND before dropping the storage accessible to its callback.
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            drop(DestroyWindow(self.hwnd));
        }
    }
}
