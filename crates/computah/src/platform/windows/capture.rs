use std::sync::{Mutex, mpsc};
use std::time::Duration;

#[cfg(windows)]
use {
    super::{desktop, window, logic::{
        MAX_CAPTURE_OVERLAYS, UNPAINTED_BGRA, composite_bgra_overlay, is_overlay_popup_candidate,
    }},
    crate::{driver::DriverError, lease::WINDOW_MOVED_TOLERANCE_PT, protocol::Rect, receipt::RefusalCode},
    crate::platform::{planner::{WgcCaptureDecision, plan_windows_capture}, png},
    std::{ffi::c_void, mem::{MaybeUninit, size_of}, panic::{AssertUnwindSafe, catch_unwind}},
    windows::{core::BOOL, Win32::{
        Foundation::{HWND, LPARAM, WPARAM},
        Graphics::Gdi::{BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
            DeleteDC, DeleteObject, GdiFlush, HBITMAP, HDC, HGDIOBJ, SelectObject},
        UI::WindowsAndMessaging::{EnumWindows, IsHungAppWindow, IsIconic, IsWindowVisible, PW_RENDERFULLCONTENT,
            SMTO_ABORTIFHUNG, SMTO_BLOCK, SendMessageTimeoutW, WM_NULL, WS_EX_LAYERED, WS_EX_NOREDIRECTIONBITMAP},
    }},
};

// Unknown classes may be composited. Only known GDI hosts get plain PrintWindow first.
fn print_modes(class: &str, full: u32, composited: impl FnOnce() -> bool) -> [u32; 2] {
    let classic = class.starts_with("WindowsForms")
        || matches!(class, "#32770" | "#32768" | "ComboLBox" | "Notepad" | "wxWindowNR");
    if classic && !composited() { [0, full] } else { [full, 0] }
}

// Ignore alpha (undefined on GDI output) and unpainted corners when checking for uniform RGB.
fn usable(pixels: &mut [[u8; 4]], sentinel: [u8; 4], overlay: bool) -> bool {
    let Some(first) = pixels.iter().find(|p| **p != sentinel).copied() else { return false };
    let varied = pixels.iter().any(|p| *p != sentinel && p[..3] != first[..3]);
    if varied && !overlay {
        pixels.iter_mut().filter(|p| **p == sentinel).for_each(|p| p.fill(0));
    }
    varied
}

fn on_worker<T: Send + 'static>(timeout: Duration, paint: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    type Job = Box<dyn FnOnce() + Send>;
    static WORKER: Mutex<Option<mpsc::Sender<Job>>> = Mutex::new(None);
    // Only callers lock. Never queue paints behind a stuck HWND or join an abandoned thread.
    let mut worker = WORKER.lock().map_err(|_| "PrintWindow worker lock poisoned")?;
    let sender = if let Some(sender) = worker.as_ref() {
        sender
    } else {
        let (tx, jobs) = mpsc::channel::<Job>();
        std::thread::Builder::new().name("computah-win-capture".into())
            .spawn(move || jobs.into_iter().for_each(|job| job()))
            .map_err(|e| format!("failed to spawn PrintWindow worker: {e}"))?;
        worker.insert(tx)
    };
    let (tx, rx) = mpsc::sync_channel(1);
    // A failed send also drops the reply sender, so recv_timeout reports Disconnected.
    drop(sender.send(Box::new(move || drop(tx.send(paint())))));
    rx.recv_timeout(timeout).map_err(|err| {
        *worker = None;
        match err {
            mpsc::RecvTimeoutError::Timeout => format!("PrintWindow timed out after {}ms", timeout.as_millis()),
            mpsc::RecvTimeoutError::Disconnected => "PrintWindow worker terminated unexpectedly".into(),
        }
    })
}

#[cfg(windows)]
#[link(name = "user32")]
unsafe extern "system" {
    // windows-rs exposes this under Win32_Storage_Xps.
    fn PrintWindow(hwnd: HWND, dc: HDC, flags: u32) -> BOOL;
}

#[cfg(windows)]
fn ensure_responsive(hwnd: HWND, timeout_ms: u32) -> Result<(), DriverError> {
    // SAFETY: IsHungAppWindow can lag a fresh freeze. Keep the shorter bounded WM_NULL probe.
    unsafe {
        if IsHungAppWindow(hwnd).as_bool() {
            return Err(unavailable("target window is not responding"));
        }
        let flags = SMTO_ABORTIFHUNG | SMTO_BLOCK;
        if SendMessageTimeoutW(hwnd, WM_NULL, WPARAM(0), LPARAM(0), flags, timeout_ms, None).0 == 0 {
            return Err(unavailable(format!("target window did not respond to WM_NULL within {timeout_ms}ms")));
        }
    }
    Ok(())
}

#[cfg(windows)]
enum Source { Window(HWND), Desktop(Rect) }

#[cfg(windows)]
struct Dib {
    dc: HDC,
    bitmap: HBITMAP,
    previous: Option<HGDIOBJ>,
}

#[cfg(windows)]
impl Dib {
    fn paint(source: Source, width: u32, height: u32, flags: u32, overlay: bool) -> Result<Option<Vec<u8>>, DriverError> {
        // Two u32 dimensions fit in u64. This cap also bounds both positive dimensions to i32.
        let count = u64::from(width) * u64::from(height);
        if !(1..=128 * 1024 * 1024 / 4).contains(&count) {
            return Err(unavailable("window pixel buffer exceeds capture limits"));
        }
        let len = count as usize * 4;
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: Allocates a private memory DC with no screen-sampling operations.
        let dc = unsafe { CreateCompatibleDC(None) };
        if dc.is_invalid() {
            return Err(unavailable("CreateCompatibleDC failed"));
        }
        let mut dib = Self { dc, bitmap: HBITMAP::default(), previous: None };
        let mut raw: *mut c_void = std::ptr::null_mut();
        // SAFETY: Valid header describes a top-down BI_RGB bitmap. GDI owns the returned storage.
        dib.bitmap = unsafe { CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut raw, None, 0) }
            .map_err(|e| unavailable(format!("CreateDIBSection failed: {e}")))?;
        if raw.is_null() {
            return Err(unavailable("CreateDIBSection returned no pixel buffer"));
        }
        let raw = raw.cast::<MaybeUninit<[u8; 4]>>();
        // SAFETY: Initialize all len bytes once, before GDI selection or any reads.
        unsafe { std::slice::from_raw_parts_mut(raw, len / 4) }.fill(MaybeUninit::new(UNPAINTED_BGRA));
        // SAFETY: Both handles are owned by dib and have not been selected before.
        let previous = unsafe { SelectObject(dc, HGDIOBJ(dib.bitmap.0)) };
        if previous.is_invalid() {
            return Err(unavailable("SelectObject failed"));
        }
        dib.previous = Some(previous);
        // SAFETY: The selected DIB has the requested dimensions. A desktop DC is borrowed
        // only for an explicit whole-desktop request and released on the acquiring thread.
        let (printed, flushed) = unsafe {
            let printed = match source {
                Source::Window(hwnd) => PrintWindow(hwnd, dc, flags),
                Source::Desktop(area) => {
                    use windows::Win32::Graphics::Gdi::{GetDC, ReleaseDC, BitBlt, SRCCOPY, CAPTUREBLT};
                    let screen = GetDC(None);
                    if screen.is_invalid() { return Err(unavailable("Desktop DC unavailable")); }
                    let result = BitBlt(dc, 0, 0, width as i32, height as i32, Some(screen),
                        area.x as i32, area.y as i32, SRCCOPY | CAPTUREBLT);
                    let _released = ReleaseDC(None, screen);
                    BOOL::from(result.is_ok())
                }
            };
            (printed, GdiFlush())
        };
        if !flushed.as_bool() {
            return Err(unavailable("GdiFlush failed after capture"));
        }
        // SAFETY: The private DIB was initialized before selection and all GDI writes are flushed.
        let pixels = unsafe { std::slice::from_raw_parts_mut(raw.cast::<u8>(), len) };
        Ok((printed.as_bool() && usable(pixels.as_chunks_mut::<4>().0, UNPAINTED_BGRA, overlay)).then(|| pixels.to_vec()))
    }
}

#[cfg(windows)]
impl Drop for Dib {
    fn drop(&mut self) {
        // SAFETY: Restore the stock bitmap, destroy our DC (which also deselects on restore failure),
        // then delete the now-unselected owned bitmap. No handle is shared with any other thread.
        unsafe {
            if let Some(previous) = self.previous {
                let _replaced = SelectObject(self.dc, previous);
            }
            let _deleted_dc = DeleteDC(self.dc);
            if !self.bitmap.is_invalid() {
                let _deleted_bitmap = DeleteObject(HGDIOBJ(self.bitmap.0));
            }
        }
    }
}

#[cfg(windows)]
fn unavailable(message: impl Into<String>) -> DriverError {
    DriverError::refused(RefusalCode::BackgroundUnavailable, message)
}

#[cfg(windows)]
fn paint_window_bounded(
    hwnd: HWND, pid: u32, (w, h): (u32, u32), overlay: bool, validate: impl Fn() -> Result<Rect, DriverError>,
) -> Result<(Vec<u8>, Rect), DriverError> {
    let raw = hwnd.0 as usize;
    let timeout = if overlay { Duration::from_millis(600) } else { Duration::from_secs(2) };
    let modes = print_modes(&window::class_name(hwnd), PW_RENDERFULLCONTENT, || {
        window::window_styles(hwnd).1 & (WS_EX_LAYERED | WS_EX_NOREDIRECTIONBITMAP).0 != 0
            || window::find_chromium_render_child(hwnd, pid).is_some()
    });
    for flags in modes {
        let pixels = on_worker(timeout, move || Dib::paint(Source::Window(HWND(raw as *mut c_void)), w, h, flags, overlay))
            .map_err(unavailable)??;
        let bounds = validate()?;
        if let Some(pixels) = pixels {
            return Ok((pixels, bounds));
        }
    }
    Err(unavailable("neither PrintWindow mode painted the target window"))
}

#[cfg(windows)]
fn visible(hwnd: HWND) -> bool {
    // SAFETY: Read-only state queries on the candidate HWND.
    unsafe { IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() }
}

#[cfg(windows)]
fn popup_bounds(hwnd: HWND, pid: u32, core_pid: Option<u32>) -> Option<Rect> {
    if !visible(hwnd) || !window::owned_by_frame_or_core(hwnd, pid, core_pid)
        || window::is_cloaked(hwnd) || window::display_affinity_protected(hwnd)
    {
        return None;
    }
    window::bounds(hwnd)
}

// Enumerate above the base, then composite the topmost eligible popups in painter's order.
#[cfg(windows)]
fn composite_popups(base_hwnd: HWND, pid: u32, base_bounds: Rect, base_pixels: &mut [u8], base_size: (u32, u32)) {
    struct OverlayEnumCtx {
        base_hwnd: HWND,
        pid: u32,
        core_pid: Option<u32>,
        base_bounds: Rect,
        overlays: Vec<HWND>,
    }

    extern "system" fn enum_proc(cur: HWND, lparam: LPARAM) -> BOOL {
        catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: `lparam` points to stack-owned `OverlayEnumCtx` alive during `EnumWindows`.
            let ctx = unsafe { &mut *(lparam.0 as *mut OverlayEnumCtx) };
            if cur == ctx.base_hwnd {
                return BOOL(0);
            }
            let Some(ov_bounds) = popup_bounds(cur, ctx.pid, ctx.core_pid) else { return BOOL(1) };
            let is_owned = window::owns_popup(ctx.base_hwnd, cur, ctx.pid);
            let cls = window::class_name(cur);
            let (style, ex_style) = window::window_styles(cur);
            if is_overlay_popup_candidate(is_owned, &cls, style, ex_style, ctx.base_bounds, ov_bounds) {
                ctx.overlays.push(cur);
            }
            BOOL::from(ctx.overlays.len() < MAX_CAPTURE_OVERLAYS)
        }))
        .unwrap_or(BOOL(0))
    }

    let core_pid = window::uwp_core_window_pid(base_hwnd);
    let mut ctx = OverlayEnumCtx { base_hwnd, pid, core_pid, base_bounds, overlays: Vec::new() };
    // SAFETY: Synchronous `EnumWindows` invoking `enum_proc` with stack-pinned `&mut ctx`.
    let _done = unsafe { EnumWindows(Some(enum_proc), LPARAM((&raw mut ctx) as isize)) };
    for popup in ctx.overlays.into_iter().rev() {
        let validate = || popup_bounds(popup, pid, core_pid).ok_or_else(|| unavailable("popup unavailable"));
        let Ok(live) = validate() else { continue };
        let size = (live.width as u32, live.height as u32);
        if ensure_responsive(popup, 200).is_ok()
            && let Ok((pixels, bounds)) = paint_window_bounded(popup, pid, size, true, validate)
        {
            let _written = composite_bgra_overlay(base_pixels, base_size, base_bounds, &pixels, size, bounds);
        }
    }
}

#[cfg(windows)]
pub(super) fn capture_desktop(area: Rect) -> Result<crate::CapturedImage, DriverError> {
    desktop::require_unlocked()?;
    let (w, h) = (area.width as u32, area.height as u32);
    let pixels = Dib::paint(Source::Desktop(area), w, h, 0, false)?.ok_or_else(|| unavailable("Blank desktop"))?;
    let full = crate::platform::planner::compute_downscale_dimensions(w, h, crate::protocol::MAX_OBSERVE_SCREENSHOT_SIDE);
    Ok(png::window_capture(0, area, "desktop", full, None, None, || png::rgb_from_bgra(&pixels, (w, h), full))?.0)
}

#[cfg(windows)]
pub(super) fn capture(pid: u32, id: u64, max_side: u32, region: Option<Rect>) -> Result<png::WindowCapture, DriverError> {
    desktop::require_unlocked()?;
    let _physical_pixels = window::PhysicalPixels::enter()?;
    let hwnd = window::verified_hwnd(id, pid)?;
    if !visible(hwnd) {
        return Err(unavailable("capture requires a visible, non-minimized HWND"));
    }
    ensure_responsive(hwnd, 500)?;
    let before = window::bounds(hwnd).ok_or_else(|| unavailable("GetWindowRect failed before capture"))?;
    let (sw, sh) = (before.width as u32, before.height as u32);
    let validate = || -> Result<Rect, DriverError> {
        desktop::require_unlocked()?;
        let moved = || DriverError::refused(RefusalCode::WindowMoved, "HWND changed during PrintWindow capture");
        window::verified_hwnd(id, pid).map_err(|_| moved())?;
        window::bounds(hwnd)
            .filter(|after| visible(hwnd) && !before.moved_beyond(after, WINDOW_MOVED_TOLERANCE_PT))
            .ok_or_else(moved)
    };
    let (mut pixels, _) = paint_window_bounded(hwnd, pid, (sw, sh), false, validate)?;
    composite_popups(hwnd, pid, before, &mut pixels, (sw, sh));
    let after = validate()?;
    let WgcCaptureDecision::PrintWindowFallback { target_w, target_h } =
        plan_windows_capture(before, after, false, false, sw, sh, max_side)
            .map_err(|code| DriverError::refused(code, "PrintWindow capture validation failed"))?
    else {
        return Err(unavailable("unexpected capture backend"));
    };
    let (encoded, target_w, target_h) = png::fit_bgra(&pixels, (sw, sh), (target_w, target_h), png::PNG_BUDGET)
        .ok_or_else(|| unavailable("PNG encoding failed within the screenshot budget"))?;
    let full = (target_w, target_h);
    let shot = png::window_capture(id, before, "print_window", full, region, Some(encoded), || {
        png::rgb_from_bgra(&pixels, (sw, sh), full)
    })?;
    validate()?;
    Ok(shot)
}

// Also runnable on non-Windows hosts with rustc --edition=2024 --test capture.rs.
#[test]
fn gdi_first_only_for_classic_windows() {
    for class in ["WindowsForms10.Window.8.app.0.123", "#32770", "Notepad"] {
        assert_eq!(print_modes(class, 2, || false), [0, 2]);
        assert_eq!(print_modes(class, 2, || true), [2, 0]);
    }
    for class in ["Chrome_WidgetWin_1", "ApplicationFrameWindow", "Windows.UI.Core.CoreWindow",
                  "MozillaWindowClass", "WinUIDesktopWin32WindowClass", "HwndWrapper[app]", ""] {
        assert_eq!(print_modes(class, 2, || false), [2, 0]);
    }
}

#[test]
fn blank_paints_need_fallback() {
    let gap = [1, 254, 3, 173];
    assert!(!usable(&mut [gap; 4], gap, false));
    assert!(!usable(&mut [[0; 4]; 4], gap, false));
    assert!(!usable(&mut [gap, [7; 4], [7, 7, 7, 0]], gap, false));
    let mut frame = [gap, [0; 4], [1, 0, 0, 0]];
    assert!(usable(&mut frame, gap, true));
    assert_eq!(frame[0], gap);
    assert!(usable(&mut frame, gap, false));
    assert_eq!(frame[0], [0; 4]);
}

#[test]
fn worker_reused_until_timeout() -> Result<(), String> {
    let id = || on_worker(Duration::from_secs(1), || std::thread::current().id());
    let first = id()?;
    assert_eq!(id()?, first);
    let (release, blocked) = mpsc::channel::<()>();
    let result = on_worker(Duration::from_millis(50), move || blocked.recv_timeout(Duration::from_secs(5)));
    assert!(result.is_err_and(|e| e.contains("timed out")));
    assert_ne!(id()?, first);
    release.send(()).map_err(|e| e.to_string())
}
