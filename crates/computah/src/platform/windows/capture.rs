use std::ffi::c_void;
use std::mem::size_of;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::NonNull;
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject,
    GdiFlush, HBITMAP, HDC, HGDIOBJ, SelectObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, IsHungAppWindow, IsIconic, IsWindowVisible, PW_RENDERFULLCONTENT, SMTO_ABORTIFHUNG, SMTO_BLOCK,
    SendMessageTimeoutW, WM_NULL,
};
use windows::core::BOOL;

use crate::driver::DriverError;
use crate::lease::WINDOW_MOVED_TOLERANCE_PT;
use crate::platform::planner::{WgcCaptureDecision, compute_scale_factors, plan_windows_capture};
use crate::protocol::{CapturedImage, Rect};
use crate::receipt::RefusalCode;

use super::logic::{MAX_CAPTURE_OVERLAYS, UNPAINTED_BGRA, composite_bgra_overlay, is_overlay_popup_candidate};
use super::{desktop, window};
use crate::platform::png;

const RESPONSIVE_PROBE_TIMEOUT_MS: u32 = 500;
const OVERLAY_RESPONSIVE_PROBE_TIMEOUT_MS: u32 = 200;
const BASE_PRINT_WINDOW_TIMEOUT: Duration = Duration::from_secs(2);
const OVERLAY_PRINT_WINDOW_TIMEOUT: Duration = Duration::from_millis(600);

#[repr(transparent)]
struct PrintWindowFlags(u32);

#[link(name = "user32")]
unsafe extern "system" {
    // windows-rs exposes this under Win32_Storage_Xps, not the Win32 UI features used here.
    fn PrintWindow(hwnd: HWND, dc: HDC, flags: PrintWindowFlags) -> BOOL;
}

/// Guard synchronous `PrintWindow` against hung or freshly-frozen windows:
/// `IsHungAppWindow` only flips after ~5 s, so we also probe with a bounded `WM_NULL`.
fn ensure_responsive(hwnd: HWND, timeout_ms: u32) -> Result<(), DriverError> {
    // SAFETY: Read-only hang check and bounded WM_NULL probe on the verified HWND.
    unsafe {
        if IsHungAppWindow(hwnd).as_bool() {
            return Err(unavailable("target window is not responding"));
        }
        let mut response: usize = 0;
        let ok = SendMessageTimeoutW(
            hwnd,
            WM_NULL,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            timeout_ms,
            Some(&mut response),
        );
        if ok.0 == 0 {
            return Err(unavailable(format!("target window did not respond to WM_NULL within {timeout_ms}ms")));
        }
    }
    Ok(())
}

struct Dib {
    dc: HDC,
    bitmap: HBITMAP,
    previous: Option<HGDIOBJ>,
    bytes: Option<NonNull<u8>>,
    len: usize,
}

impl Dib {
    fn new(width: u32, height: u32) -> Result<Self, DriverError> {
        const MAX_DIB_BYTES: usize = 128 * 1024 * 1024;
        let len = u64::from(width).checked_mul(u64::from(height)).and_then(|n| n.checked_mul(4));
        let len = len
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| (1..=MAX_DIB_BYTES).contains(n))
            .ok_or_else(|| unavailable("window pixel buffer exceeds capture limits"))?;
        let width = i32::try_from(width).map_err(|_| unavailable("invalid capture width"))?;
        let height = i32::try_from(height).map_err(|_| unavailable("invalid capture height"))?;
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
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
        let mut dib = Self { dc, bitmap: HBITMAP::default(), previous: None, bytes: None, len };
        let mut raw: *mut c_void = std::ptr::null_mut();
        // SAFETY: Valid header describes a top-down BI_RGB bitmap. GDI owns the returned storage.
        dib.bitmap = unsafe { CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut raw, None, 0) }
            .map_err(|e| unavailable(format!("CreateDIBSection failed: {e}")))?;
        dib.bytes = NonNull::new(raw.cast());
        let pixels = dib.bytes.ok_or_else(|| unavailable("CreateDIBSection returned no pixel buffer"))?;
        // SAFETY: No GDI operation uses the freshly allocated DIB yet. Initialize before creating slices.
        unsafe { pixels.as_ptr().write_bytes(0, len) };
        // SAFETY: Both handles are owned by dib and have not been selected before.
        let previous = unsafe { SelectObject(dc, HGDIOBJ(dib.bitmap.0)) };
        if previous.is_invalid() {
            return Err(unavailable("SelectObject failed"));
        }
        dib.previous = Some(previous);
        Ok(dib)
    }

    fn paint(&mut self, hwnd: HWND, flags: PrintWindowFlags, preserve_unpainted: bool) -> Result<bool, DriverError> {
        for pixel in self.pixels_mut()?.as_chunks_mut::<4>().0 {
            *pixel = UNPAINTED_BGRA;
        }
        // SAFETY: PrintWindow paints synchronously into the selected DIB. Flush before CPU access.
        let (printed, flushed) = unsafe { (PrintWindow(hwnd, self.dc, flags), GdiFlush()) };
        if !flushed.as_bool() {
            return Err(unavailable("GdiFlush failed after PrintWindow"));
        }
        let mut painted = false;
        for pixel in self.pixels_mut()?.as_chunks_mut::<4>().0 {
            if *pixel == UNPAINTED_BGRA {
                if !preserve_unpainted {
                    pixel.fill(0);
                }
            } else {
                painted = true;
            }
        }
        Ok(printed.as_bool() && painted)
    }

    fn pixels_mut(&mut self) -> Result<&mut [u8], DriverError> {
        let bytes = self.bytes.ok_or_else(|| unavailable("missing DIB pixels"))?;
        // SAFETY: The private DIB buffer was initialized before selection. Prior GDI writes were
        // flushed, and the borrowed slice cannot outlive the selected bitmap.
        Ok(unsafe { std::slice::from_raw_parts_mut(bytes.as_ptr(), self.len) })
    }
}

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

fn unavailable(message: impl Into<String>) -> DriverError {
    DriverError::refused(RefusalCode::BackgroundUnavailable, message)
}

fn paint_window_bounded(
    hwnd: HWND,
    width: u32,
    height: u32,
    flags: PrintWindowFlags,
    preserve_unpainted: bool,
    timeout: Duration,
) -> Result<Option<Vec<u8>>, DriverError> {
    let raw_hwnd = hwnd.0 as usize;
    let raw_flags = flags.0;
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("computah-win-capture".to_string())
        .spawn(move || {
            let hwnd = HWND(raw_hwnd as *mut c_void);
            let res = (|| -> Result<Option<Vec<u8>>, DriverError> {
                let mut dib = Dib::new(width, height)?;
                let painted = dib.paint(hwnd, PrintWindowFlags(raw_flags), preserve_unpainted)?;
                if painted {
                    Ok(Some(dib.pixels_mut()?.to_vec()))
                } else {
                    Ok(None)
                }
            })();
            drop(tx.send(res));
        })
        .map_err(|err| unavailable(format!("failed to spawn PrintWindow worker: {err}")))?;
    match rx.recv_timeout(timeout) {
        Ok(res) => res,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(unavailable(format!(
            "PrintWindow timed out after {}ms (target window stopped responding)",
            timeout.as_millis()
        ))),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            Err(unavailable("PrintWindow worker terminated unexpectedly"))
        }
    }
}

/// Enumerate visible, non-cloaked, non-protected, same-PID / owned popup windows stacked above
/// `base_hwnd` in bottom-to-top painter's order.
fn enumerate_overlay_popups(base_hwnd: HWND, pid: u32, base_bounds: Rect) -> Vec<(HWND, Rect)> {
    struct OverlayEnumCtx {
        base_hwnd: HWND,
        pid: u32,
        core_pid: Option<u32>,
        base_bounds: Rect,
        overlays: Vec<(HWND, Rect)>,
    }

    extern "system" fn enum_proc(cur: HWND, lparam: LPARAM) -> BOOL {
        catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: `lparam` points to stack-owned `OverlayEnumCtx` alive during `EnumWindows`.
            let ctx = unsafe { &mut *(lparam.0 as *mut OverlayEnumCtx) };
            if cur == ctx.base_hwnd {
                // Stop once we reach the base window so only windows stacked ABOVE it are included.
                return BOOL(0);
            }
            // SAFETY: Read-only visibility and iconic checks on the enumerated HWND.
            if unsafe { !IsWindowVisible(cur).as_bool() || IsIconic(cur).as_bool() } {
                return BOOL(1);
            }
            // Strictly enforce same-PID / UWP-core-PID and skip cloaked or capture-protected windows.
            if !window::owned_by_frame_or_core(cur, ctx.pid, ctx.core_pid)
                || window::is_cloaked(cur)
                || window::display_affinity_protected(cur)
            {
                return BOOL(1);
            }
            let Some(ov_bounds) = window::bounds(cur) else {
                return BOOL(1);
            };
            let is_owned = window::owns_popup(ctx.base_hwnd, cur, ctx.pid);
            let cls = window::class_name(cur);
            let (style, ex_style) = window::window_styles(cur);
            if is_overlay_popup_candidate(is_owned, &cls, style, ex_style, ctx.base_bounds, ov_bounds) {
                ctx.overlays.push((cur, ov_bounds));
            }
            BOOL(1)
        }))
        .unwrap_or(BOOL(0))
    }

    let mut ctx = OverlayEnumCtx {
        base_hwnd,
        pid,
        core_pid: window::uwp_core_window_pid(base_hwnd),
        base_bounds,
        overlays: Vec::new(),
    };
    // SAFETY: Synchronous `EnumWindows` invoking `enum_proc` with stack-pinned `&mut ctx`.
    let _done = unsafe { EnumWindows(Some(enum_proc), LPARAM((&raw mut ctx) as isize)) };
    ctx.overlays.truncate(MAX_CAPTURE_OVERLAYS);
    // `EnumWindows` returns top-to-bottom; reverse into bottom-to-top painter's order.
    ctx.overlays.reverse();
    ctx.overlays
}

fn composite_popups(base_hwnd: HWND, pid: u32, base_bounds: Rect, base_pixels: &mut [u8], base_size: (u32, u32)) {
    let core_pid = window::uwp_core_window_pid(base_hwnd);
    for (ov_hwnd, ov_bounds) in enumerate_overlay_popups(base_hwnd, pid, base_bounds) {
        // Re-verify ownership, visibility, protection, and responsiveness immediately before paint.
        // SAFETY: Read-only Win32 visibility and iconic checks on the verified same-PID HWND.
        let hidden_or_iconic = unsafe { !IsWindowVisible(ov_hwnd).as_bool() || IsIconic(ov_hwnd).as_bool() };
        if !window::owned_by_frame_or_core(ov_hwnd, pid, core_pid)
            || window::is_cloaked(ov_hwnd)
            || window::display_affinity_protected(ov_hwnd)
            || hidden_or_iconic
            || ensure_responsive(ov_hwnd, OVERLAY_RESPONSIVE_PROBE_TIMEOUT_MS).is_err()
        {
            continue;
        }
        let ow = ov_bounds.width.round().max(0.0) as u32;
        let oh = ov_bounds.height.round().max(0.0) as u32;
        if ow == 0 || oh == 0 {
            continue;
        }
        let mut ov_pixels = match paint_window_bounded(
            ov_hwnd,
            ow,
            oh,
            PrintWindowFlags(PW_RENDERFULLCONTENT),
            true,
            OVERLAY_PRINT_WINDOW_TIMEOUT,
        ) {
            Ok(Some(px)) => Some(px),
            Ok(None) => paint_window_bounded(ov_hwnd, ow, oh, PrintWindowFlags(0), true, OVERLAY_PRINT_WINDOW_TIMEOUT)
                .ok()
                .flatten(),
            Err(_) => None,
        };
        if let Some(ov_pixels) = ov_pixels.take()
            && window::owned_by_frame_or_core(ov_hwnd, pid, core_pid)
            && !window::display_affinity_protected(ov_hwnd)
            && let Some(live_bounds) = window::bounds(ov_hwnd)
        {
            let _written =
                composite_bgra_overlay(base_pixels, base_size, base_bounds, &ov_pixels, (ow, oh), live_bounds);
        }
    }
}

pub(super) fn capture(pid: u32, id: u64, max_side: u32) -> Result<CapturedImage, DriverError> {
    desktop::require_unlocked()?;
    let _physical_pixels = window::PhysicalPixels::enter()?;
    let hwnd = window::verified_hwnd(id, pid)?;
    // SAFETY: Read-only state queries for the verified handle.
    if unsafe { IsIconic(hwnd).as_bool() || !IsWindowVisible(hwnd).as_bool() } {
        return Err(unavailable("capture requires a visible, non-minimized HWND"));
    }
    ensure_responsive(hwnd, RESPONSIVE_PROBE_TIMEOUT_MS)?;
    let before = window::bounds(hwnd).ok_or_else(|| unavailable("GetWindowRect failed before capture"))?;
    let (sw, sh) = (before.width as u32, before.height as u32);
    let validate = || -> Result<Rect, DriverError> {
        desktop::require_unlocked()?;
        let moved = || DriverError::refused(RefusalCode::WindowMoved, "HWND changed during PrintWindow capture");
        window::verified_hwnd(id, pid).map_err(|_| moved())?;
        // SAFETY: Win32 read-only queries on the target window.
        if unsafe { IsIconic(hwnd).as_bool() || !IsWindowVisible(hwnd).as_bool() } {
            return Err(moved());
        }
        let after = window::bounds(hwnd).ok_or_else(moved)?;
        if before.moved_beyond(&after, WINDOW_MOVED_TOLERANCE_PT) {
            return Err(moved());
        }
        Ok(after)
    };
    let mut pixels =
        paint_window_bounded(hwnd, sw, sh, PrintWindowFlags(PW_RENDERFULLCONTENT), false, BASE_PRINT_WINDOW_TIMEOUT)?;
    validate()?;
    if pixels.is_none() {
        pixels = paint_window_bounded(hwnd, sw, sh, PrintWindowFlags(0), false, BASE_PRINT_WINDOW_TIMEOUT)?;
        validate()?;
    }
    let Some(mut pixels) = pixels else {
        return Err(unavailable("neither PrintWindow mode painted the target window"));
    };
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
    validate()?;
    let (scale_x, scale_y) = compute_scale_factors(before, target_w, target_h);
    Ok(CapturedImage {
        data_url: format!("data:image/png;base64,{}", STANDARD.encode(encoded)),
        width: target_w,
        height: target_h,
        scale_x,
        scale_y,
        window_id: id,
        captured_bounds: before,
        capture_backend: Some("print_window".to_string()),
        frame_hash: None,
        unchanged: false,
    })
}
