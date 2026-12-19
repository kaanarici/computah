//! An agent display gives windows separate coordinates on the logged-in desktop.
//! The key app, menu bar, clipboard and input devices remain shared. Creation still
//! requires the existing runtime-only CGVirtualDisplay. No private focus API is added.
//! On client EOF the daemon returns windows moved via SetFrame before dropping the
//! display. If the daemon itself is killed, WindowServer owns re-homing and the final
//! frame is not guaranteed. Never move a window the person took to another screen.

#![allow(unsafe_code, reason = "isolated macOS CoreGraphics CGVirtualDisplay Objective-C runtime FFI")]

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::driver::DriverError;
use crate::protocol::{DisplayInfo, Rect, WindowOperation};

use super::capture::{find_window_by_id, list_displays};
use super::cf_helpers::cf_string;
use super::ffi::{CGDisplayCopyDisplayMode, CGGetDisplaysWithPoint, CGPoint, CGSize, CfRef};
use super::objc_rt::{AutoreleasePool, objc_class, objc_msgSend, objc_sel, responds_to_selector};

const MIN_WIDTH: u32 = 640;
const MAX_WIDTH: u32 = 3840;
const MIN_HEIGHT: u32 = 480;
const MAX_HEIGHT: u32 = 2160;
const K_CG_NULL_DIRECT_DISPLAY: u32 = 0;
const K_CG_CONFIGURE_FOR_SESSION: u32 = 1;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGBeginDisplayConfiguration(config: *mut *mut c_void) -> i32;
    fn CGConfigureDisplayOrigin(config: *mut c_void, display: u32, x: i32, y: i32) -> i32;
    fn CGConfigureDisplayWithDisplayMode(
        config: *mut c_void,
        display: u32,
        mode: *const c_void,
        options: *const c_void,
    ) -> i32;
    fn CGConfigureDisplayMirrorOfDisplay(config: *mut c_void, display: u32, master: u32) -> i32;
    fn CGCompleteDisplayConfiguration(config: *mut c_void, option: u32) -> i32;
    fn CGCancelDisplayConfiguration(config: *mut c_void) -> i32;
    fn CGDisplayMirrorsDisplay(display: u32) -> u32;
}

unsafe extern "C" {
    fn dispatch_get_global_queue(identifier: isize, flags: usize) -> *mut c_void;
}

struct OwnedVirtualDisplay {
    id: u32,
    _handle: CfRef,
}

// SetFrame runs on the dispatch thread, while the connection owner can drop its display
// on a different thread. Keep only actual moves, never an inventory of the user's windows.
type SavedFrames = HashMap<(u32, u64), (CfRef, Rect)>;
static MOVES: LazyLock<Mutex<HashMap<u32, SavedFrames>>> = LazyLock::new(Mutex::default);

fn screen(rect: Rect) -> Option<u32> {
    let (x, y) = rect.center();
    let (mut id, mut count) = (0, 0);
    // SAFETY: Both out-pointers are live and the display list is limited to one entry.
    let rc = unsafe { CGGetDisplaysWithPoint(CGPoint { x, y }, 1, &raw mut id, &raw mut count) };
    (rc == 0 && count == 1).then_some(id)
}

pub(super) fn record_move(pid: u32, id: u64, window: &CfRef, before: Option<Rect>, after: Option<Rect>) {
    let (Some(from), Some(to)) = (before, after) else { return };
    let mut moves = MOVES.lock().unwrap_or_else(|e| e.into_inner());
    if moves.is_empty() {
        return;
    }
    let (Some(src), Some(dst)) = (screen(from), screen(to)) else { return };
    if src == dst {
        return;
    }
    let saved = moves.get_mut(&src).and_then(|frames| frames.remove(&(pid, id)));
    if let Some(frames) = moves.get_mut(&dst) {
        frames.insert((pid, id), saved.unwrap_or_else(|| (window.clone(), from)));
    }
}

impl Drop for OwnedVirtualDisplay {
    fn drop(&mut self) {
        // Do not hold MOVES across AX calls. The restore itself goes through SetFrame.
        let saved = MOVES.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.id);
        let Some(frames) = saved.filter(|frames| !frames.is_empty()) else { return };
        let _pool = AutoreleasePool::new();
        if super::cf_helpers::query_session_security().0 {
            return;
        }
        for ((pid, id), (window, bounds)) in frames {
            if let Ok(Some(current)) = find_window_by_id(pid, id)
                && screen(current.bounds) == Some(self.id)
                && screen(bounds).is_some_and(|target| target != self.id)
                && super::ax::element_window_id(window.as_ptr()) == Some(id)
            {
                let _ = super::verify::perform_window_op(pid, id, &WindowOperation::SetFrame { bounds });
            }
        }
    }
}

/// Thread-safe registry of session-owned macOS virtual displays.
#[derive(Default)]
pub(super) struct VirtualDisplayRegistry {
    displays: Mutex<HashMap<u32, OwnedVirtualDisplay>>,
}

/// Clamp requested virtual display dimensions to safe macOS WindowServer bounds.
#[must_use]
pub fn clamp_virtual_display_size(width: u32, height: u32) -> (u32, u32) {
    (width.clamp(MIN_WIDTH, MAX_WIDTH), height.clamp(MIN_HEIGHT, MAX_HEIGHT))
}

/// Compute a non-overlapping right-edge origin `(x, y)` flush against the rightmost existing
/// display so WindowServer integrates the virtual display cleanly into the display topology.
#[must_use]
pub fn virtual_display_origin(existing: &[DisplayInfo]) -> (i32, i32) {
    existing
        .iter()
        .max_by_key(|d| (d.bounds.x + d.bounds.width).ceil() as i32)
        .map_or((1920, 0), |d| ((d.bounds.x + d.bounds.width).ceil() as i32, d.bounds.y.floor() as i32))
}

impl VirtualDisplayRegistry {
    pub(super) fn create(
        &self,
        width: u32,
        height: u32,
        hi_dpi: bool,
        name: Option<&str>,
    ) -> Result<DisplayInfo, DriverError> {
        let _pool = AutoreleasePool::new();
        let (logical_w, logical_h) = clamp_virtual_display_size(width, height);
        let scale: u32 = if hi_dpi { 2 } else { 1 };
        let max_px_w = logical_w.saturating_mul(scale);
        let max_px_h = logical_h.saturating_mul(scale);
        let display_name = name.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("Computah Virtual Display");
        // Serialize layout changes for concurrent clients of this daemon.
        let mut guard = self.displays.lock().unwrap_or_else(|e| e.into_inner());
        let existing = list_displays()?;
        let (origin_x, origin_y) = virtual_display_origin(&existing);
        let modes = existing
            .iter()
            .map(|d| {
                // SAFETY: Active display ID. Copy returns an owned mode.
                (d, CfRef::from_owned(unsafe { CGDisplayCopyDisplayMode(d.display_id) }))
            })
            .collect::<Vec<_>>();

        let (handle, display_id) =
            create_cg_virtual_display(display_name, logical_w, logical_h, max_px_w, max_px_h, hi_dpi)?;

        // Wait briefly (up to 1.5s) for WindowServer to publish the new display in `CGGetActiveDisplayList`.
        let mut published: Option<DisplayInfo> = None;
        let deadline = Instant::now() + Duration::from_millis(1_500);
        while Instant::now() < deadline {
            if let Ok(all) = list_displays()
                && let Some(found) = all.into_iter().find(|d| d.display_id == display_id)
            {
                published = Some(found);
                break;
            }
            std::thread::sleep(Duration::from_millis(40));
        }

        // A new hardware identity can make WindowServer reset the built-in panel to its
        // default scaled resolution. Reapply changed modes in the same session transaction
        // as the extension, never persisting them to the user's display preferences.
        let current = list_displays()?;
        let mut changes = Vec::new();
        for (old, mode) in &modes {
            let Some(now) = current.iter().find(|d| d.display_id == old.display_id) else {
                return Err(DriverError::new("display disconnected while creating agent display"));
            };
            if now.bounds == old.bounds && now.scale == old.scale {
                continue;
            }
            // A virtual display can have no copyable mode. A shifted origin alone
            // requires only CGConfigureDisplayOrigin, never a mode switch.
            let resized = old.bounds.width != now.bounds.width
                || old.bounds.height != now.bounds.height
                || old.scale != now.scale;
            let mode = if resized {
                Some(mode.as_ref().ok_or_else(|| DriverError::new("could not preserve current display mode"))?)
            } else {
                None
            };
            changes.push((*old, mode));
        }
        // SAFETY: Pure read-only CoreGraphics query for the new display.
        let mirrored = unsafe { CGDisplayMirrorsDisplay(display_id) } != K_CG_NULL_DIRECT_DISPLAY;
        if mirrored || !changes.is_empty() {
            configure_session_display_layout(display_id, origin_x, origin_y, &changes)?;
            published = list_displays()?.into_iter().find(|d| d.display_id == display_id);
        }

        if hi_dpi && published.as_ref().is_some_and(|d| !is_hi_dpi(d)) {
            // WindowServer can publish before switching to the backing mode; give it a moment.
            let deadline = Instant::now() + Duration::from_millis(500);
            while Instant::now() < deadline && published.as_ref().is_some_and(|d| !is_hi_dpi(d)) {
                std::thread::sleep(Duration::from_millis(40));
                if let Some(d) = list_displays().unwrap_or_default().into_iter().find(|d| d.display_id == display_id) {
                    published = Some(d);
                }
            }
            if let Some(d) = published.as_ref().filter(|d| !is_hi_dpi(d)) {
                let message = hi_dpi_refusal(d);
                drop(handle);
                return Err(DriverError::new(message));
            }
        }

        if let Some(found) = published {
            let current = list_displays()?;
            if found.is_main
                || existing.iter().any(|old| {
                    old.display_id == display_id
                        || !current.iter().any(|now| {
                            old.display_id == now.display_id
                                && old.bounds == now.bounds
                                && old.scale == now.scale
                                && old.is_main == now.is_main
                        })
                })
                || current.iter().any(|d| d.display_id != display_id && d.bounds.intersection(&found.bounds).is_some())
            {
                return Err(DriverError::new("WindowServer did not provide a separate virtual display"));
            }
            MOVES.lock().unwrap_or_else(|e| e.into_inner()).insert(display_id, HashMap::new());
            guard.insert(display_id, OwnedVirtualDisplay { id: display_id, _handle: handle });
            return Ok(found);
        }

        drop(handle);
        Err(DriverError::new(format!("virtual display {display_id} was not published by WindowServer within 1500 ms")))
    }

    pub(super) fn remove(&self, display_id: u32) -> bool {
        let mut guard = self.displays.lock().unwrap_or_else(|e| e.into_inner());
        if guard.remove(&display_id).is_some() {
            // Releasing the owned handle triggers async WindowServer teardown; wait briefly so
            // immediate `displays` calls reflect removal cleanly.
            let deadline = Instant::now() + Duration::from_millis(1_500);
            while Instant::now() < deadline {
                if list_displays().is_ok_and(|all| all.iter().all(|d| d.display_id != display_id)) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(40));
            }
        }
        false
    }

    pub(super) fn remove_all(&self) {
        self.displays.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

fn is_hi_dpi(display: &DisplayInfo) -> bool {
    display.scale >= 1.5
}

fn hi_dpi_refusal(display: &DisplayInfo) -> String {
    format!(
        "hiDpi was requested but macOS gave virtual display {} a {}x mode ({}x{} pt); the display was removed. \
         Retry with hiDpi: false to accept a 1x display",
        display.display_id, display.scale, display.bounds.width, display.bounds.height
    )
}

fn configure_session_display_layout(
    display_id: u32,
    x: i32,
    y: i32,
    changes: &[(&DisplayInfo, Option<&CfRef>)],
) -> Result<(), DriverError> {
    let mut cfg: *mut c_void = std::ptr::null_mut();
    // SAFETY: Standard CoreGraphics display configuration transaction scoped to the user session.
    unsafe {
        let rc = CGBeginDisplayConfiguration(&raw mut cfg);
        if rc != 0 || cfg.is_null() {
            return Err(DriverError::new(format!("CGBeginDisplayConfiguration failed ({rc})")));
        }
        let m_rc = CGConfigureDisplayMirrorOfDisplay(cfg, display_id, K_CG_NULL_DIRECT_DISPLAY);
        for (old, mode) in changes {
            let id = old.display_id;
            let rc = mode.map_or(0, |mode| CGConfigureDisplayWithDisplayMode(cfg, id, mode.as_ptr(), std::ptr::null()));
            if rc != 0 || CGConfigureDisplayOrigin(cfg, id, old.bounds.x as i32, old.bounds.y as i32) != 0 {
                let _ = CGCancelDisplayConfiguration(cfg);
                return Err(DriverError::new(format!("could not preserve display {id} (mode={rc})")));
            }
        }
        let o_rc = CGConfigureDisplayOrigin(cfg, display_id, x, y);
        if m_rc != 0 || o_rc != 0 {
            let _ = CGCancelDisplayConfiguration(cfg);
            return Err(DriverError::new(format!("CGConfigureDisplay layout failed (mirror={m_rc}, origin={o_rc})")));
        }
        let c_rc = CGCompleteDisplayConfiguration(cfg, K_CG_CONFIGURE_FOR_SESSION);
        if c_rc != 0 {
            return Err(DriverError::new(format!("CGCompleteDisplayConfiguration failed ({c_rc})")));
        }
    }
    Ok(())
}

fn create_cg_virtual_display(
    name: &str,
    logical_w: u32,
    logical_h: u32,
    max_px_w: u32,
    max_px_h: u32,
    hi_dpi: bool,
) -> Result<(CfRef, u32), DriverError> {
    // SAFETY: Every Objective-C class & selector is verified at runtime via `objc_class` and
    // `responds_to_selector` before invoking `objc_msgSend`.
    unsafe {
        let (Some(cls_desc), Some(cls_mode), Some(cls_settings), Some(cls_disp), Some(cls_array)) = (
            objc_class("CGVirtualDisplayDescriptor"),
            objc_class("CGVirtualDisplayMode"),
            objc_class("CGVirtualDisplaySettings"),
            objc_class("CGVirtualDisplay"),
            objc_class("NSArray"),
        ) else {
            return Err(DriverError::new("CGVirtualDisplay runtime classes are unavailable on this macOS version"));
        };

        let sel_alloc = objc_sel("alloc").ok_or_else(|| DriverError::new("missing alloc selector"))?;
        let sel_init = objc_sel("init").ok_or_else(|| DriverError::new("missing init selector"))?;
        let sel_set_name = objc_sel("setName:").ok_or_else(|| DriverError::new("missing setName:"))?;
        let sel_set_w = objc_sel("setMaxPixelsWide:").ok_or_else(|| DriverError::new("missing setMaxPixelsWide:"))?;
        let sel_set_h = objc_sel("setMaxPixelsHigh:").ok_or_else(|| DriverError::new("missing setMaxPixelsHigh:"))?;
        let sel_set_mm =
            objc_sel("setSizeInMillimeters:").ok_or_else(|| DriverError::new("missing setSizeInMillimeters:"))?;
        let sel_set_vendor = objc_sel("setVendorID:").ok_or_else(|| DriverError::new("missing setVendorID:"))?;
        let sel_set_product = objc_sel("setProductID:").ok_or_else(|| DriverError::new("missing setProductID:"))?;
        let sel_set_serial = objc_sel("setSerialNum:").ok_or_else(|| DriverError::new("missing setSerialNum:"))?;
        let sel_set_queue = objc_sel("setQueue:").ok_or_else(|| DriverError::new("missing setQueue:"))?;
        let sel_init_mode = objc_sel("initWithWidth:height:refreshRate:")
            .ok_or_else(|| DriverError::new("missing initWithWidth:height:refreshRate:"))?;
        let sel_set_hidpi = objc_sel("setHiDPI:").ok_or_else(|| DriverError::new("missing setHiDPI:"))?;
        let sel_set_modes = objc_sel("setModes:").ok_or_else(|| DriverError::new("missing setModes:"))?;
        let sel_array_with_obj =
            objc_sel("arrayWithObject:").ok_or_else(|| DriverError::new("missing arrayWithObject:"))?;
        let sel_init_desc =
            objc_sel("initWithDescriptor:").ok_or_else(|| DriverError::new("missing initWithDescriptor:"))?;
        let sel_apply = objc_sel("applySettings:").ok_or_else(|| DriverError::new("missing applySettings:"))?;
        let sel_display_id = objc_sel("displayID").ok_or_else(|| DriverError::new("missing displayID"))?;

        let msg_id: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        let msg_id_ptr: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        let msg_void_ptr: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
            std::mem::transmute(objc_msgSend as *const c_void);
        let msg_void_u32: extern "C" fn(*mut c_void, *mut c_void, u32) =
            std::mem::transmute(objc_msgSend as *const c_void);
        let msg_void_size: extern "C" fn(*mut c_void, *mut c_void, CGSize) =
            std::mem::transmute(objc_msgSend as *const c_void);
        let msg_init_mode: extern "C" fn(*mut c_void, *mut c_void, u32, u32, f64) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        let msg_bool_ptr: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> u8 =
            std::mem::transmute(objc_msgSend as *const c_void);
        let msg_u32: extern "C" fn(*mut c_void, *mut c_void) -> u32 =
            std::mem::transmute(objc_msgSend as *const c_void);

        let desc_alloc = msg_id(cls_desc, sel_alloc);
        let desc = CfRef::from_owned(msg_id(desc_alloc, sel_init).cast_const())
            .ok_or_else(|| DriverError::new("failed to allocate CGVirtualDisplayDescriptor"))?;
        for sel in [sel_set_name, sel_set_w, sel_set_h, sel_set_mm, sel_set_vendor, sel_set_product, sel_set_serial] {
            if !responds_to_selector(desc.as_mut_ptr(), sel) {
                return Err(DriverError::new("CGVirtualDisplayDescriptor missing required selector"));
            }
        }
        let cf_name = cf_string(name).ok_or_else(|| DriverError::new("failed to allocate display name CFString"))?;
        msg_void_ptr(desc.as_mut_ptr(), sel_set_name, cf_name.as_mut_ptr());
        msg_void_u32(desc.as_mut_ptr(), sel_set_w, max_px_w);
        msg_void_u32(desc.as_mut_ptr(), sel_set_h, max_px_h);
        msg_void_size(desc.as_mut_ptr(), sel_set_mm, CGSize { width: 527.0, height: 296.0 });
        msg_void_u32(desc.as_mut_ptr(), sel_set_vendor, 0xC0DE);
        msg_void_u32(desc.as_mut_ptr(), sel_set_product, 0x0001);
        // WindowServer keys saved arrangements by vendor/product/serial. Distinguish
        // simultaneous displays both in a shared daemon and in separate helpers.
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let serial = std::process::id() | (NEXT.fetch_add(1, Ordering::Relaxed) << 17);
        msg_void_u32(desc.as_mut_ptr(), sel_set_serial, serial);
        if responds_to_selector(desc.as_mut_ptr(), sel_set_queue) {
            let queue = dispatch_get_global_queue(0, 0);
            if !queue.is_null() {
                msg_void_ptr(desc.as_mut_ptr(), sel_set_queue, queue);
            }
        }

        let disp_alloc = msg_id(cls_disp, sel_alloc);
        let disp = CfRef::from_owned(msg_id_ptr(disp_alloc, sel_init_desc, desc.as_mut_ptr()).cast_const())
            .ok_or_else(|| DriverError::new("CGVirtualDisplay initWithDescriptor returned nil"))?;
        if !responds_to_selector(disp.as_mut_ptr(), sel_apply)
            || !responds_to_selector(disp.as_mut_ptr(), sel_display_id)
        {
            return Err(DriverError::new("CGVirtualDisplay missing applySettings:/displayID selectors"));
        }

        let mode_alloc = msg_id(cls_mode, sel_alloc);
        let mode = CfRef::from_owned(msg_init_mode(mode_alloc, sel_init_mode, logical_w, logical_h, 60.0).cast_const())
            .ok_or_else(|| DriverError::new("CGVirtualDisplayMode init failed"))?;
        let modes_arr = msg_id_ptr(cls_array, sel_array_with_obj, mode.as_mut_ptr());
        if modes_arr.is_null() {
            return Err(DriverError::new("NSArray arrayWithObject returned nil"));
        }

        let settings_alloc = msg_id(cls_settings, sel_alloc);
        let settings = CfRef::from_owned(msg_id(settings_alloc, sel_init).cast_const())
            .ok_or_else(|| DriverError::new("CGVirtualDisplaySettings init failed"))?;
        if responds_to_selector(settings.as_mut_ptr(), sel_set_hidpi) {
            msg_void_u32(settings.as_mut_ptr(), sel_set_hidpi, u32::from(hi_dpi));
        }
        if responds_to_selector(settings.as_mut_ptr(), sel_set_modes) {
            msg_void_ptr(settings.as_mut_ptr(), sel_set_modes, modes_arr);
        }

        if msg_bool_ptr(disp.as_mut_ptr(), sel_apply, settings.as_mut_ptr()) == 0 {
            return Err(DriverError::new("CGVirtualDisplay applySettings returned false"));
        }
        let display_id = msg_u32(disp.as_mut_ptr(), sel_display_id);
        if display_id == 0 {
            return Err(DriverError::new("CGVirtualDisplay returned displayID 0"));
        }
        Ok((disp, display_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Rect;

    #[test]
    fn virtual_display_clamps_dimensions_and_places_right_of_existing_monitors() {
        assert_eq!(clamp_virtual_display_size(200, 100), (MIN_WIDTH, MIN_HEIGHT));
        assert_eq!(clamp_virtual_display_size(9999, 9999), (MAX_WIDTH, MAX_HEIGHT));
        assert_eq!(clamp_virtual_display_size(1920, 1080), (1920, 1080));

        let existing = vec![
            DisplayInfo {
                display_id: 1,
                bounds: Rect { x: 0.0, y: 0.0, width: 1800.0, height: 1169.0 },
                visible_bounds: Rect { x: 0.0, y: 39.0, width: 1800.0, height: 1130.0 },
                scale: 2.0,
                is_main: true,
            },
            DisplayInfo {
                display_id: 5,
                bounds: Rect { x: 843.0, y: -1440.0, width: 2560.0, height: 1440.0 },
                visible_bounds: Rect { x: 843.0, y: -1440.0, width: 2560.0, height: 1440.0 },
                scale: 1.0,
                is_main: false,
            },
        ];
        assert_eq!(virtual_display_origin(&existing), (3403, -1440));
        assert!(is_hi_dpi(&existing[0]));
        assert!(!is_hi_dpi(&existing[1]));
    }
}
