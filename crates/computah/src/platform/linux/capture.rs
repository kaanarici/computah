//! Occlusion-proof per-window capture: XComposite backing pixmaps on X11/Xvfb, mask-driven `ZPixmap`
//! decoding, consent-bound Wayland window streams, area-filter downscaling, and PNG encoding.

use std::time::Duration;

use super::wayland::{CONSENT_HINT, PortalSession};
use super::x11::{Geometry, Redirect, XConn};
use crate::driver::DriverError;
use crate::lease::WINDOW_MOVED_TOLERANCE_PT;
use crate::platform::planner::compute_downscale_dimensions;
use crate::platform::png;
use crate::protocol::{CapturedImage, Rect};
use crate::receipt::RefusalCode;

/// Maximum wait for XDamage to confirm the client repainted a newly allocated backing pixmap.
const REPAINT_SETTLE: Duration = Duration::from_millis(600);

/// Pixel layout of one `ZPixmap` `XImage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelFormat {
    pub bits_per_pixel: u32,
    pub bytes_per_line: usize,
    pub msb_first: bool,
    pub red_mask: u64,
    pub green_mask: u64,
    pub blue_mask: u64,
}

fn channel(mask: u64) -> Option<(u64, u32, u32)> {
    (mask != 0).then(|| {
        let shift = mask.trailing_zeros();
        (mask, shift, (mask >> shift).trailing_ones())
    })
}

fn scale_channel(v: u64, bits: u32) -> u8 {
    if bits >= 8 {
        (v >> (bits - 8)) as u8
    } else {
        let max = (1u64 << bits) - 1;
        ((v * 255 + max / 2) / max) as u8
    }
}

/// Decode a 16/24/32-bpp `ZPixmap` into tightly packed RGB8 using its channel masks and byte order.
#[must_use]
pub fn decode_zpixmap_rgb(data: &[u8], width: usize, height: usize, f: &PixelFormat) -> Option<Vec<u8>> {
    let bpp = match f.bits_per_pixel {
        16 | 24 | 32 => (f.bits_per_pixel / 8) as usize,
        _ => return None,
    };
    if width == 0 || height == 0 || width.checked_mul(bpp)? > f.bytes_per_line {
        return None;
    }
    if data.len() < f.bytes_per_line.checked_mul(height)? {
        return None;
    }
    let chans = [channel(f.red_mask)?, channel(f.green_mask)?, channel(f.blue_mask)?];
    let mut out = Vec::with_capacity(width * height * 3);
    for row in data.chunks(f.bytes_per_line).take(height) {
        for px in row.get(..width * bpp)?.chunks_exact(bpp) {
            let v = if f.msb_first {
                px.iter().fold(0u64, |acc, b| (acc << 8) | u64::from(*b))
            } else {
                px.iter().rev().fold(0u64, |acc, b| (acc << 8) | u64::from(*b))
            };
            out.extend(chans.map(|(mask, shift, bits)| scale_channel((v & mask) >> shift, bits)));
        }
    }
    Some(out)
}

/// Area-average (box filter) RGB8 resample; returns `None` for inconsistent buffers or zero sizes.
#[must_use]
pub fn downscale_rgb(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize) -> Option<Vec<u8>> {
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 || src.len() != sw.checked_mul(sh)?.checked_mul(3)? {
        return None;
    }
    if (sw, sh) == (dw, dh) {
        return Some(src.to_vec());
    }
    let mut out = Vec::with_capacity(dw * dh * 3);
    for y in 0..dh {
        let y0 = y * sh / dh;
        let y1 = ((y + 1) * sh / dh).clamp(y0 + 1, sh);
        for x in 0..dw {
            let x0 = x * sw / dw;
            let x1 = ((x + 1) * sw / dw).clamp(x0 + 1, sw);
            let mut acc = [0u64; 3];
            for yy in y0..y1 {
                for px in src.get((yy * sw + x0) * 3..(yy * sw + x1) * 3)?.as_chunks::<3>().0 {
                    for (a, v) in acc.iter_mut().zip(px) {
                        *a += u64::from(*v);
                    }
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as u64;
            out.extend(acc.map(|a| ((a + n / 2) / n) as u8));
        }
    }
    Some(out)
}

/// Downscale to `max_side`, encode as PNG, and package with logical-point scale factors.
pub fn encode_capture(
    rgb: &[u8],
    width: u32,
    height: u32,
    bounds: Rect,
    window_id: u64,
    max_side: u32,
    backend: &str,
) -> Result<CapturedImage, DriverError> {
    Ok(encode_region(rgb, (width, height), bounds, window_id, max_side, backend, None)?.0)
}

pub(super) fn encode_region(
    rgb: &[u8], size: (u32, u32), bounds: Rect, window_id: u64, max_side: u32, backend: &str, region: Option<Rect>,
) -> Result<png::WindowCapture, DriverError> {
    let full = compute_downscale_dimensions(size.0, size.1, max_side);
    png::window_capture(window_id, bounds, backend, full, region, None, || {
        downscale_rgb(rgb, size.0 as usize, size.1 as usize, full.0 as usize, full.1 as usize)
    })
}

fn moved() -> DriverError {
    DriverError::refused(RefusalCode::WindowMoved, "window moved, resized, or unmapped during capture")
}

fn live_geometry(conn: &mut XConn, xid: u64, pid: u32) -> Result<Geometry, DriverError> {
    if conn.window_pid(xid) != Some(pid) {
        if conn.geometry(xid).is_none() {
            conn.remove_redirect(xid);
        }
        return Err(DriverError::refused(
            RefusalCode::SurfaceIdentityUnproven,
            format!("X11 window {xid:#x} is no longer owned by pid {pid} (_NET_WM_PID)"),
        ));
    }
    let Some(geo) = conn.geometry(xid) else {
        conn.remove_redirect(xid);
        return Err(moved());
    };
    if !geo.viewable {
        return Err(DriverError::refused(
            RefusalCode::BackgroundUnavailable,
            "X11 window is unmapped or minimized; restore it before capture",
        ));
    }
    if geo.bounds.width < 1.0 || geo.bounds.height < 1.0 {
        return Err(DriverError::refused(RefusalCode::BackgroundUnavailable, "X11 window has no drawable area"));
    }
    Ok(geo)
}

/// Raw X11 pixel grab result ready to downscale + PNG-encode without holding the X11 connection lock.
pub(super) struct GrabbedX11Pixels {
    pub rgb: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub bounds: Rect,
    pub backend: &'static str,
}

/// Composite an RGB8 overlay (`ov_size` at `ov_bounds`) onto a base RGB8 image (`base_size`
/// at `base_bounds`), clipping cleanly to the base image bounds.
pub fn blit_rgb_overlay(
    base: &mut [u8],
    base_size: (usize, usize),
    base_bounds: Rect,
    overlay: &[u8],
    ov_size: (usize, usize),
    ov_bounds: Rect,
) {
    let (base_w, base_h) = base_size;
    let (ov_w, ov_h) = ov_size;
    if base_w == 0 || base_h == 0 || ov_w == 0 || ov_h == 0 {
        return;
    }
    if base.len() < base_w.saturating_mul(base_h).saturating_mul(3)
        || overlay.len() < ov_w.saturating_mul(ov_h).saturating_mul(3)
    {
        return;
    }
    let dx = (ov_bounds.x - base_bounds.x).round() as isize;
    let dy = (ov_bounds.y - base_bounds.y).round() as isize;
    let src_x0 = (-dx).max(0) as usize;
    let src_y0 = (-dy).max(0) as usize;
    let dst_x0 = dx.max(0) as usize;
    let dst_y0 = dy.max(0) as usize;
    if src_x0 >= ov_w || src_y0 >= ov_h || dst_x0 >= base_w || dst_y0 >= base_h {
        return;
    }
    let copy_w = (ov_w - src_x0).min(base_w - dst_x0);
    let copy_h = (ov_h - src_y0).min(base_h - dst_y0);
    let row_bytes = copy_w * 3;
    for row in 0..copy_h {
        let src_off = ((src_y0 + row) * ov_w + src_x0) * 3;
        let dst_off = ((dst_y0 + row) * base_w + dst_x0) * 3;
        base[dst_off..dst_off + row_bytes].copy_from_slice(&overlay[src_off..src_off + row_bytes]);
    }
}

/// Grab exactly `xid`'s own pixels while holding the X11 connection; call `encode_capture` afterward
/// outside the X11 lock so concurrent AT-SPI2 / window queries never block on PNG encoding.
/// Retries once after a brief 40 ms settle if the window was mid-reposition during the grab, while
/// still failing closed with `WindowMoved` if it keeps moving or unmaps.
pub(super) fn grab_x11_pixels(
    conn: &mut XConn,
    xid: u64,
    pid: u32,
    verified_xvfb: bool,
) -> Result<GrabbedX11Pixels, DriverError> {
    match grab_x11_pixels_once(conn, xid, pid, verified_xvfb) {
        Err(err) if err.refusal == Some(RefusalCode::WindowMoved) => {
            std::thread::sleep(std::time::Duration::from_millis(40));
            grab_x11_pixels_once(conn, xid, pid, verified_xvfb)
        }
        other => other,
    }
}

fn grab_x11_pixels_once(
    conn: &mut XConn,
    xid: u64,
    pid: u32,
    verified_xvfb: bool,
) -> Result<GrabbedX11Pixels, DriverError> {
    let before = live_geometry(conn, xid, pid)?;
    let (w, h) = (before.bounds.width as u32, before.bounds.height as u32);
    let (mut rgb, backend) = if conn.has_composite() {
        (composite_pixels(conn, xid, &before)?, "xcomposite")
    } else if verified_xvfb {
        direct_pixels_guard(conn, xid, &before)?;
        let rgb = conn.read_rgb(xid, 0, 0, w, h, xid).map_err(DriverError::new)?;
        direct_pixels_guard(conn, xid, &before)?;
        (rgb, "x11-direct-unoccluded")
    } else {
        return Err(DriverError::refused(
            RefusalCode::SurfaceIdentityUnproven,
            "X server lacks XComposite; direct window reads are only trusted on a verified Xvfb display",
        ));
    };
    // Composite same-PID viewable overlays (override-redirect tooltips/menus/popovers and managed
    // WM_TRANSIENT_FOR/modal dialogs) back-to-front onto the window image so agents can read hover
    // tooltips, dropdown menus, and modal dialogs without exposing pixels from any other app.
    for (ov_xid, ov_bounds) in conn.same_pid_overlays(xid, pid, before.bounds) {
        let (ow, oh) = (ov_bounds.width as u32, ov_bounds.height as u32);
        if ow == 0 || oh == 0 {
            continue;
        }
        if let Ok(ov_pixels) = grab_overlay_rgb(conn, ov_xid, ow, oh, verified_xvfb) {
            blit_rgb_overlay(
                &mut rgb,
                (w as usize, h as usize),
                before.bounds,
                &ov_pixels,
                (ow as usize, oh as usize),
                ov_bounds,
            );
        }
    }
    let after = live_geometry(conn, xid, pid)?;
    if before.bounds.moved_beyond(&after.bounds, WINDOW_MOVED_TOLERANCE_PT) {
        return Err(moved());
    }
    Ok(GrabbedX11Pixels { rgb, width: w, height: h, bounds: after.bounds, backend })
}

/// Grab RGB8 pixels of a same-PID overlay window, temporarily calling `XCompositeRedirectWindow`
/// (`RedirectAutomatic`) before `NameWindowPixmap` when running without a compositor (e.g.
/// `xfwm4 --compositor=off`) so unoccluded tooltips/popovers composite cleanly instead of returning
/// `BadMatch`. Direct `XGetImage` fallback requires `verified_xvfb` and `direct_pixels_guard` so
/// foreign pixels stacked above the overlay can never leak into the capture.
fn grab_overlay_rgb(conn: &XConn, ov_xid: u64, ow: u32, oh: u32, verified_xvfb: bool) -> Result<Vec<u8>, String> {
    let Some(ov_geo) = conn.geometry(ov_xid) else {
        return Err("overlay window geometry unavailable".to_string());
    };
    let border = ov_geo.border.max(0);
    if conn.has_composite() {
        if let Some(pixmap) = conn.window_pixmap(ov_xid) {
            return conn.read_rgb(pixmap.pixmap, border, border, ow, oh, ov_xid);
        }
        if conn.occluders(ov_xid, ov_geo.bounds).is_some_and(|o| o.is_empty())
            && let Some(_temp_redirect) = conn.redirect_overlay_temp(ov_xid)
            && let Some(pixmap) = conn.window_pixmap(ov_xid)
        {
            return conn.read_rgb(pixmap.pixmap, border, border, ow, oh, ov_xid);
        }
    }
    if !verified_xvfb {
        return Err("direct overlay read requires verified Xvfb".to_string());
    }
    direct_pixels_guard(conn, ov_xid, &ov_geo).map_err(|e| e.message)?;
    let rgb = conn.read_rgb(ov_xid, 0, 0, ow, oh, ov_xid)?;
    direct_pixels_guard(conn, ov_xid, &ov_geo).map_err(|e| e.message)?;
    Ok(rgb)
}

/// Fail closed unless the window is topmost, unoccluded, and fully inside the root window.
fn direct_pixels_guard(conn: &XConn, xid: u64, geo: &Geometry) -> Result<(), DriverError> {
    let root = conn.geometry(conn.root()).ok_or_else(moved)?.bounds;
    let b = geo.bounds;
    let on_screen = b.x >= root.x && b.y >= root.y && b.x + b.width <= root.width && b.y + b.height <= root.height;
    let covered = conn.occluders(xid, b).is_none_or(|o| !o.is_empty()) || !conn.is_topmost(xid);
    if covered || !on_screen {
        return Err(DriverError::refused(
            RefusalCode::CoveredTarget,
            "without XComposite only a topmost, unoccluded, fully on-screen Xvfb window can be read",
        ));
    }
    Ok(())
}

fn composite_pixels(conn: &mut XConn, xid: u64, geo: &Geometry) -> Result<Vec<u8>, DriverError> {
    let size = (geo.bounds.width as i32, geo.bounds.height as i32);
    conn.refresh_redirects();
    let needs_proof = match conn.redirect_state(xid) {
        Some(r) if r.proven && !r.dirty && r.size == size => false,
        Some(_) => true,
        None => {
            let already_composited = conn.is_already_composited(xid);
            let occluded_before = !already_composited && conn.occluders(xid, geo.bounds).is_none_or(|o| !o.is_empty());
            if already_composited {
                if !conn.redirect(xid, size) {
                    return Err(DriverError::refused(
                        RefusalCode::SurfaceIdentityUnproven,
                        format!("XCompositeRedirectWindow({xid:#x}) was rejected by the X server"),
                    ));
                }
                // Desktop compositor already held a live offscreen pixmap for top_level(xid);
                // our backing pixmap initialized cleanly from it with zero occluder contamination.
                conn.set_redirect_state(xid, Redirect { size, dirty: false, proven: true });
                false
            } else if !occluded_before {
                if !conn.redirect(xid, size) {
                    return Err(DriverError::refused(
                        RefusalCode::SurfaceIdentityUnproven,
                        format!("XCompositeRedirectWindow({xid:#x}) was rejected by the X server"),
                    ));
                }
                if conn.occluders(xid, geo.bounds).is_some_and(|o| o.is_empty()) {
                    // Initial backing pixmap copied an unobstructed window (no foreign pixels possible).
                    conn.set_redirect_state(xid, Redirect { size, dirty: false, proven: true });
                    false
                } else {
                    true
                }
            } else {
                // Occluded on a non-composited desktop: atomically redirect and arm XDamage before
                // XSync so the client's server-Expose repaint is never missed.
                let repainted = conn.redirect_and_prove_repaint(xid, size, REPAINT_SETTLE).map_err(|()| {
                    DriverError::refused(
                        RefusalCode::SurfaceIdentityUnproven,
                        format!("XCompositeRedirectWindow({xid:#x}) was rejected by the X server"),
                    )
                })?;
                let occluded_now = conn.occluders(xid, geo.bounds).is_none_or(|o| !o.is_empty());
                if !repainted && occluded_now {
                    return Err(DriverError::refused(
                        RefusalCode::CoveredTarget,
                        "client did not confirm repaint of newly redirected occluded window; refusing first capture",
                    ));
                }
                conn.set_redirect_state(xid, Redirect { size, dirty: false, proven: true });
                false
            }
        }
    };
    if needs_proof {
        let occluded_now = !conn.is_already_composited(xid) && conn.occluders(xid, geo.bounds).is_none_or(|o| !o.is_empty());
        let repainted = if occluded_now { conn.prove_repaint(xid, REPAINT_SETTLE) } else { true };
        if !repainted && occluded_now {
            return Err(DriverError::refused(
                RefusalCode::CoveredTarget,
                "client did not confirm repaint of newly redirected occluded window; refusing first capture",
            ));
        }
        conn.set_redirect_state(xid, Redirect { size, dirty: false, proven: true });
    }
    let (w, h) = (size.0 as u32, size.1 as u32);
    let rgb = {
        let pixmap = conn.window_pixmap(xid).ok_or_else(|| {
            DriverError::refused(
                RefusalCode::SurfaceIdentityUnproven,
                "XCompositeNameWindowPixmap failed; the window has no backing pixmap",
            )
        })?;
        // The named pixmap includes the border; read only the inside area.
        conn.read_rgb(pixmap.pixmap, geo.border, geo.border, w, h, xid).map_err(DriverError::new)?
    };
    conn.refresh_redirects();
    if conn.redirect_state(xid).is_none_or(|r| r.dirty || !r.proven) {
        return Err(moved());
    }
    Ok(rgb)
}

pub(super) fn unproven(detail: &str) -> DriverError {
    DriverError::refused(RefusalCode::SurfaceIdentityUnproven, format!("Wayland window capture refused: {detail}"))
}

impl super::LinuxDriver {
    pub(super) fn capture_wayland(&self, pid: u32, id: u64, max_side: u32, region: Option<Rect>)
        -> Result<png::WindowCapture, DriverError> {
        let session = self.portal_session(None).ok_or_else(|| unproven(CONSENT_HINT))?;
        let kde = session.kde;
        let source = if kde {
            session.monitor_origin(pid, id, None).ok_or_else(|| unproven("expected one verified KWin window"))?;
            let cast = session.window_stream(pid, id).map_err(|e| unproven(&e.to_string()))?;
            if self.screen_locked(false) {
                return Err(DriverError::refused(RefusalCode::ScreenLocked, "desktop locked during consent"));
            }
            cast
        } else { session.clone() };
        let [stream] = source.streams() else { return Err(unproven("expected one authorized window stream")) };
        if stream.source_type != Some(2) {
            return Err(unproven(&format!("PipeWire node {} has no frame consumer for monitor or unknown sources", stream.node_id)));
        }
        let bounds = session.window_bounds(pid, id)
            .ok_or_else(|| unproven("select the focused window as the only window in the portal"))?;
        let size = if kde {
            let size = (bounds.width as i32, bounds.height as i32);
            if stream.size.is_some_and(|s| s != size) { return Err(unproven("KWin stream size mismatch")); }
            size
        } else { stream.size.ok_or_else(|| unproven("missing stream size"))? };
        let mut frame = window_pixels(&source, stream.node_id, size, bounds)?;
        // PipeWire can finish the first connection during KDE chooser
        // teardown without delivering a buffer. Never accept partial data.
        if kde && frame.is_none() && !self.screen_locked(false) && session.monitor_origin(pid, id, None).is_some() {
            frame = window_pixels(&source, stream.node_id, size, bounds)?;
        }
        let rgb = frame.ok_or_else(|| unproven("empty PipeWire read"))?;
        let image = encode_region(&rgb, (bounds.width as u32, bounds.height as u32), bounds,
            id, max_side, "wayland-screencast", region)?;
        if self.screen_locked(false) {
            return Err(DriverError::refused(RefusalCode::ScreenLocked, "desktop locked during capture"));
        }
        if !source.active() || session.window_bounds(pid, id) != Some(bounds)
            || (kde && session.monitor_origin(pid, id, None).is_none())
            || !self.portal_session(None).is_some_and(|live| std::sync::Arc::ptr_eq(&live, &session)) {
            return Err(unproven("window or portal session changed during capture"));
        }
        Ok(image)
    }
}

fn window_pixels(session: &PortalSession, node: u32, (w, h): (i32, i32), bounds: Rect) -> Result<Option<Vec<u8>>, DriverError> {
    use std::process::Command;

    // Mutter paints the window at the stream origin, padding the rest with
    // transparency. Only accept 1:1, window-local AT-SPI coordinates.
    if bounds.x != 0.0 || bounds.y != 0.0 || bounds.width > f64::from(w) || bounds.height > f64::from(h)
        || i64::from(w) * i64::from(h) > 33_554_432 {
        return Err(unproven("unsupported window or stream geometry"));
    }
    let fd = session.pipewire_fd().map_err(|e| unproven(&e.to_string()))?;
    // Negotiate the actual size (no scaler), read a single packed frame through
    // pipes and never let the consumer connect to the default PipeWire remote.
    let output = Command::new("/usr/bin/timeout")
        .args(["-k", "1", "4", "/usr/bin/gst-launch-1.0", "-q", "pipewiresrc", "fd=0",
            &format!("path={node}"), "num-buffers=1", "!", &format!("video/x-raw,format=BGRA,width={w},height={h}"),
            "!", "fdsink", "fd=1"])
        .stdin(fd).output().map_err(|e| unproven(&format!("cannot run PipeWire reader: {e}")))?;
    if output.status.success() && output.stdout.is_empty() { return Ok(None); }
    if !output.status.success() || output.stdout.len() != w as usize * h as usize * 4 {
        let detail = String::from_utf8_lossy(&output.stderr);
        return Err(unproven(&format!("PipeWire frame failed ({}, {} bytes for {w}x{h}): {}", output.status, output.stdout.len(),
            detail.lines().next().unwrap_or("missing or incomplete BGRA frame"))));
    }
    let (width, height) = (bounds.width as usize, bounds.height as usize);
    let mut rgb = Vec::with_capacity(width * height * 3);
    let mut visible = false;
    for (y, row) in output.stdout.chunks_exact(w as usize * 4).enumerate() {
        let end = if y < height { width * 4 } else { 0 };
        if row[end..].as_chunks::<4>().0.iter().any(|p| p[3] != 0) {
            return Err(unproven("pixels outside the AT-SPI window"));
        }
        for &[b, g, r, a] in row[..end].as_chunks::<4>().0 {
            visible |= a != 0;
            rgb.extend(if a == 0 { [0, 0, 0] } else { [r, g, b] });
        }
    }
    if !visible { return Err(unproven("empty window frame")); }
    Ok(Some(rgb))
}

#[cfg(test)]
mod tests {
    use super::grab_overlay_rgb;
    use crate::platform::linux::x11::{XConn, test_xvfb::EphemeralXvfb};

    #[test]
    fn grab_overlay_rgb_refuses_occluded_uncomposited_overlay_instead_of_reading_foreign_pixels() -> Result<(), String> {
        let Some(xvfb) = EphemeralXvfb::start(false) else { return Ok(()) };
        let conn = XConn::open(&xvfb.display, true)?;
        assert!(!conn.has_composite());
        let overlay = conn.create_colored_window(40, 40, 80, 80, 0x0000_ff00);
        let foreign = conn.create_colored_window(40, 40, 80, 80, 0x00ff_0000);
        let occluded = grab_overlay_rgb(&conn, overlay, 80, 80, true);
        conn.destroy_test_window(foreign);
        let unverified = grab_overlay_rgb(&conn, overlay, 80, 80, false);
        let ok = grab_overlay_rgb(&conn, overlay, 80, 80, true);
        conn.destroy_test_window(overlay);
        assert!(occluded.is_err(), "leaked pixels from occluding window on uncomposited Xvfb");
        assert!(unverified.is_err(), "direct overlay read must refuse when verified_xvfb is false");
        assert_eq!(&ok?[..3], &[0, 255, 0]);
        Ok(())
    }
}
