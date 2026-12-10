//! Opt-in (`COMPUTAH_AGENT_CURSOR=1`) per-agent colored virtual cursor overlay on macOS.
//!
//! When disabled (default), this module performs zero allocations and spawns zero processes.
//! When enabled, the driver lazily spawns `computah --cursor-overlay` (this same binary) with a
//! piped stdin channel and streams compact NDJSON cursor events (`click`, `drag`, `type`, `scroll`,
//! `hover`, `hide`). The overlay runs as `NSApplicationActivationPolicyProhibited` with borderless,
//! click-through (`ignoresMouseEvents = true`) `NSWindow` + `CAShapeLayer` pointers — never taking
//! focus, never moving the real HID cursor, and rendering cleanly across multi-monitor setups
//! (including Retina 2x and negative-Y external displays).

#![allow(unsafe_code, reason = "isolated macOS AppKit/QuartzCore cursor overlay FFI")]

use std::collections::{HashMap, VecDeque};
use std::ffi::{CString, c_void};
use std::io::{self, BufRead, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::ffi::{CGDisplayBounds, CGMainDisplayID, CGPoint, CGRect, CGSize, CfRef};
use super::objc_rt::{
    AutoreleasePool, class_addMethod, ensure_appkit_loaded, objc_allocateClassPair, objc_class, objc_getClass,
    objc_msgSend, objc_registerClassPair, objc_sel,
};

const WINDOW_SIZE_PT: f64 = 96.0;
const HOTSPOT_X_PT: f64 = 36.0;
const HOTSPOT_Y_PT: f64 = 36.0;
const IDLE_HIDE_SECS: f64 = 3.0;
const RIPPLE_DURATION_SECS: f64 = 0.52;

/// Distinct high-contrast per-agent cursor palette `(r, g, b)` in `0.0..=1.0`.
const AGENT_PALETTE: [(f64, f64, f64); 8] = [
    (0.145, 0.388, 0.922), // Electric Blue (#2563EB)
    (0.063, 0.725, 0.506), // Emerald (#10B981)
    (0.976, 0.451, 0.086), // Coral Orange (#F97316)
    (0.545, 0.361, 0.965), // Violet (#8B5CF6)
    (0.957, 0.247, 0.369), // Rose (#F43F5E)
    (0.024, 0.714, 0.831), // Cyan (#06B6D4)
    (0.918, 0.702, 0.031), // Amber (#EAB308)
    (0.851, 0.275, 0.937), // Magenta (#D946EF)
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CursorEvent {
    Action {
        agent: String,
        action: String,
        x: f64,
        y: f64,
        #[serde(default)]
        ripple: bool,
    },
    Hide {
        agent: String,
    },
}

/// Pick the next distinct palette slot across concurrent `--cursor-overlay` processes on the same
/// machine (persisted in a tiny temp-dir counter file under `flock`), falling back to deterministic
/// hashing of `agent_id` if the counter file is unavailable. Guarantees the first 8 parallel agents
/// running with `COMPUTAH_AGENT_CURSOR=1` receive 8 distinct high-contrast colors with zero collisions.
fn allocate_palette_slot(agent_id: &str) -> usize {
    use std::fs::OpenOptions;
    use std::io::{Read, Seek, SeekFrom};
    use std::os::fd::AsRawFd;

    // SAFETY: `geteuid()` is a thread-safe POSIX syscall with no preconditions.
    let euid = unsafe { libc::geteuid() };
    let path = std::env::temp_dir().join(format!("computah-cursor-slot-{euid}.dat"));
    if let Ok(mut file) = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path) {
        let fd = file.as_raw_fd();
        // SAFETY: `fd` is a valid open file descriptor; LOCK_EX serializes the 1-byte counter update.
        if unsafe { libc::flock(fd, libc::LOCK_EX) } == 0 {
            let mut buf = [0u8; 1];
            let slot = if file.read(&mut buf).unwrap_or(0) == 1 {
                usize::from(buf[0]) % AGENT_PALETTE.len()
            } else {
                0
            };
            let next = ((slot + 1) % AGENT_PALETTE.len()) as u8;
            drop(file.seek(SeekFrom::Start(0)));
            drop(file.write_all(&[next]));
            drop(file.flush());
            // SAFETY: Releases the lock acquired above.
            let _ = unsafe { libc::flock(fd, libc::LOCK_UN) };
            return slot;
        }
    }
    hash_palette_slot(agent_id)
}

fn hash_palette_slot(agent_id: &str) -> usize {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in agent_id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (hash as usize) % AGENT_PALETTE.len()
}

/// Deterministic palette color for an agent/lease identifier.
#[must_use]
pub fn agent_color_rgb(agent_id: &str) -> (f64, f64, f64) {
    AGENT_PALETTE[hash_palette_slot(agent_id)]
}

/// Convert a CoreGraphics global screen point `(cg_x, cg_y)` (top-left origin, negative-Y for
/// displays above main) to the AppKit bottom-left origin of the cursor overlay `NSWindow` so the
/// pointer tip lands exactly at `(cg_x, cg_y)`.
#[must_use]
pub fn cg_to_cocoa_window_origin(
    cg_x: f64,
    cg_y: f64,
    main_display_height: f64,
    window_size: f64,
    hotspot_x: f64,
    hotspot_y: f64,
) -> (f64, f64) {
    let cocoa_x = cg_x - hotspot_x;
    let cocoa_tip_y = main_display_height - cg_y;
    let cocoa_y = cocoa_tip_y - (window_size - hotspot_y);
    (cocoa_x, cocoa_y)
}

struct OverlayProcess {
    child: Child,
    stdin: ChildStdin,
}

impl Drop for OverlayProcess {
    fn drop(&mut self) {
        drop(self.stdin.flush());
        drop(self.child.kill());
        drop(self.child.wait());
    }
}

/// Driver-side client handle for the opt-in macOS agent cursor overlay.
pub(super) struct AgentCursorOverlay {
    enabled: bool,
    proc: Mutex<Option<OverlayProcess>>,
}

impl AgentCursorOverlay {
    #[must_use]
    pub(super) fn new(enabled: bool) -> Self {
        Self { enabled, proc: Mutex::new(None) }
    }

    #[must_use]
    pub(super) fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub(super) fn emit_action(&self, agent: &str, action: &str, point: (f64, f64), ripple: bool) {
        if !self.enabled || !point.0.is_finite() || !point.1.is_finite() {
            return;
        }
        self.send(&CursorEvent::Action {
            agent: agent.to_string(),
            action: action.to_string(),
            x: point.0,
            y: point.1,
            ripple,
        });
    }

    pub(super) fn hide(&self, agent: &str) {
        if !self.enabled {
            return;
        }
        if let Ok(guard) = self.proc.lock()
            && guard.is_none()
        {
            return;
        }
        self.send(&CursorEvent::Hide { agent: agent.to_string() });
    }

    fn send(&self, event: &CursorEvent) {
        let Ok(line) = serde_json::to_string(event) else {
            return;
        };
        let Ok(mut guard) = self.proc.lock() else {
            return;
        };
        if guard.is_none() {
            let Ok(exe) = std::env::current_exe() else {
                return;
            };
            let Ok(mut child) = Command::new(exe)
                .arg("--cursor-overlay")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            else {
                return;
            };
            let Some(stdin) = child.stdin.take() else {
                drop(child.kill());
                drop(child.wait());
                return;
            };
            *guard = Some(OverlayProcess { child, stdin });
        }
        if let Some(proc) = guard.as_mut()
            && (writeln!(proc.stdin, "{line}").is_err() || proc.stdin.flush().is_err())
        {
            *guard = None;
        }
    }
}

// ============================================================================
// Subprocess implementation (`computah --cursor-overlay`)
// ============================================================================

#[link(name = "QuartzCore", kind = "framework")]
unsafe extern "C" {}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPathCreateMutable() -> *mut c_void;
    fn CGPathMoveToPoint(path: *mut c_void, m: *const c_void, x: f64, y: f64);
    fn CGPathAddLineToPoint(path: *mut c_void, m: *const c_void, x: f64, y: f64);
    fn CGPathCloseSubpath(path: *mut c_void);
    fn CGPathCreateWithEllipseInRect(rect: CGRect, transform: *const c_void) -> *const c_void;
    fn CGPathRelease(path: *const c_void);
    fn CGColorCreateGenericRGB(r: f64, g: f64, b: f64, a: f64) -> *const c_void;
    fn CGColorRelease(color: *const c_void);
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CATransform3D {
    m11: f64,
    m12: f64,
    m13: f64,
    m14: f64,
    m21: f64,
    m22: f64,
    m23: f64,
    m24: f64,
    m31: f64,
    m32: f64,
    m33: f64,
    m34: f64,
    m41: f64,
    m42: f64,
    m43: f64,
    m44: f64,
}

impl CATransform3D {
    fn scale(s: f64) -> Self {
        Self {
            m11: s,
            m12: 0.0,
            m13: 0.0,
            m14: 0.0,
            m21: 0.0,
            m22: s,
            m23: 0.0,
            m24: 0.0,
            m31: 0.0,
            m32: 0.0,
            m33: 1.0,
            m34: 0.0,
            m41: 0.0,
            m42: 0.0,
            m43: 0.0,
            m44: 1.0,
        }
    }
}

struct CursorVisual {
    window: CfRef,
    ripple_layer: CfRef,
    cur_x: f64,
    cur_y: f64,
    target_x: f64,
    target_y: f64,
    last_event: Instant,
    ripple_start: Option<Instant>,
    visible: bool,
}

struct OverlayState {
    events: Mutex<VecDeque<CursorEvent>>,
    eof: AtomicBool,
    cursors: Mutex<HashMap<String, CursorVisual>>,
}

static OVERLAY_STATE: OnceLock<Arc<OverlayState>> = OnceLock::new();

fn build_cursor_visual(agent: &str, cg_x: f64, cg_y: f64, main_h: f64) -> Option<CursorVisual> {
    let (r, g, b) = AGENT_PALETTE[allocate_palette_slot(agent)];
    let (wx, wy) = cg_to_cocoa_window_origin(cg_x, cg_y, main_h, WINDOW_SIZE_PT, HOTSPOT_X_PT, HOTSPOT_Y_PT);

    // SAFETY: Runs exclusively on the macOS AppKit main thread after `NSApplication.sharedApplication`.
    unsafe {
        let cls_win = objc_class("NSWindow")?;
        let cls_color = objc_class("NSColor")?;
        let cls_layer = objc_class("CALayer")?;
        let cls_shape = objc_class("CAShapeLayer")?;

        let sel_alloc = objc_sel("alloc")?;
        let sel_init_win = objc_sel("initWithContentRect:styleMask:backing:defer:")?;
        let sel_clear = objc_sel("clearColor")?;
        let sel_set_bg = objc_sel("setBackgroundColor:")?;
        let sel_set_opaque = objc_sel("setOpaque:")?;
        let sel_set_shadow = objc_sel("setHasShadow:")?;
        let sel_set_ignore = objc_sel("setIgnoresMouseEvents:")?;
        let sel_set_level = objc_sel("setLevel:")?;
        let sel_set_behavior = objc_sel("setCollectionBehavior:")?;
        let sel_set_released = objc_sel("setReleasedWhenClosed:")?;
        let sel_content_view = objc_sel("contentView")?;
        let sel_set_layer = objc_sel("setLayer:")?;
        let sel_set_wants_layer = objc_sel("setWantsLayer:")?;
        let sel_layer = objc_sel("layer")?;
        let sel_new = objc_sel("new")?;
        let sel_set_path = objc_sel("setPath:")?;
        let sel_set_fill = objc_sel("setFillColor:")?;
        let sel_set_stroke = objc_sel("setStrokeColor:")?;
        let sel_set_line_width = objc_sel("setLineWidth:")?;
        let sel_set_bounds = objc_sel("setBounds:")?;
        let sel_set_position = objc_sel("setPosition:")?;
        let sel_set_opacity = objc_sel("setOpacity:")?;
        let sel_set_shadow_opacity = objc_sel("setShadowOpacity:")?;
        let sel_set_shadow_radius = objc_sel("setShadowRadius:")?;
        let sel_add_sublayer = objc_sel("addSublayer:")?;
        let sel_order_front = objc_sel("orderFrontRegardless")?;

        let send_id: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_init_win: extern "C" fn(*mut c_void, *mut c_void, CGRect, usize, usize, u8) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_id_arg: extern "C" fn(*mut c_void, *mut c_void, *const c_void) =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_bool: extern "C" fn(*mut c_void, *mut c_void, u8) = std::mem::transmute(objc_msgSend as *const c_void);
        let send_isize: extern "C" fn(*mut c_void, *mut c_void, isize) =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_usize: extern "C" fn(*mut c_void, *mut c_void, usize) =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_f64: extern "C" fn(*mut c_void, *mut c_void, f64) = std::mem::transmute(objc_msgSend as *const c_void);
        let send_f32: extern "C" fn(*mut c_void, *mut c_void, f32) = std::mem::transmute(objc_msgSend as *const c_void);
        let send_rect: extern "C" fn(*mut c_void, *mut c_void, CGRect) =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_pt: extern "C" fn(*mut c_void, *mut c_void, CGPoint) =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_void: extern "C" fn(*mut c_void, *mut c_void) = std::mem::transmute(objc_msgSend as *const c_void);

        let frame = CGRect {
            origin: CGPoint { x: wx, y: wy },
            size: CGSize { width: WINDOW_SIZE_PT, height: WINDOW_SIZE_PT },
        };
        let raw_win = send_init_win(send_id(cls_win, sel_alloc), sel_init_win, frame, 0, 2, 0);
        let window = CfRef::from_owned(raw_win)?;

        send_bool(raw_win, sel_set_released, 0);
        send_bool(raw_win, sel_set_opaque, 0);
        send_bool(raw_win, sel_set_shadow, 0);
        send_bool(raw_win, sel_set_ignore, 1);
        let clear = send_id(cls_color, sel_clear);
        send_id_arg(raw_win, sel_set_bg, clear);
        send_isize(raw_win, sel_set_level, 1000);
        // CanJoinAllSpaces (1<<0) | Stationary (1<<4) | IgnoresCycle (1<<6) | FullScreenAuxiliary (1<<8)
        send_usize(raw_win, sel_set_behavior, (1 << 0) | (1 << 4) | (1 << 6) | (1 << 8));

        let content_view = send_id(raw_win, sel_content_view);
        let backing_raw = send_id(cls_layer, sel_new);
        let _backing_guard = CfRef::from_owned(backing_raw)?;
        send_id_arg(content_view, sel_set_layer, backing_raw);
        send_bool(content_view, sel_set_wants_layer, 1);
        let root_layer = send_id(content_view, sel_layer);
        if root_layer.is_null() {
            return None;
        }

        // Expanding click ripple ring centered on the cursor tip `(HOTSPOT_X_PT, WINDOW_SIZE_PT - HOTSPOT_Y_PT)`.
        let tip_y = WINDOW_SIZE_PT - HOTSPOT_Y_PT;
        let ripple_raw = send_id(cls_shape, sel_new);
        let ripple_layer = CfRef::from_owned(ripple_raw)?;
        let ring_rect = CGRect {
            origin: CGPoint { x: 0.0, y: 0.0 },
            size: CGSize { width: 34.0, height: 34.0 },
        };
        let ring_path = CGPathCreateWithEllipseInRect(ring_rect, ptr::null());
        let ring_fill = CGColorCreateGenericRGB(r, g, b, 0.28);
        let ring_stroke = CGColorCreateGenericRGB(r, g, b, 0.96);
        send_rect(ripple_raw, sel_set_bounds, ring_rect);
        send_pt(ripple_raw, sel_set_position, CGPoint { x: HOTSPOT_X_PT, y: tip_y });
        send_id_arg(ripple_raw, sel_set_path, ring_path);
        send_id_arg(ripple_raw, sel_set_fill, ring_fill);
        send_id_arg(ripple_raw, sel_set_stroke, ring_stroke);
        send_f64(ripple_raw, sel_set_line_width, 2.8);
        send_f32(ripple_raw, sel_set_opacity, 0.0);
        CGPathRelease(ring_path);
        CGColorRelease(ring_fill);
        CGColorRelease(ring_stroke);
        send_id_arg(root_layer, sel_add_sublayer, ripple_raw);

        // Crisp colored pointer arrow with white border; tip at `(HOTSPOT_X_PT, tip_y)` in Cocoa coords.
        let arrow_raw = send_id(cls_shape, sel_new);
        let _arrow_guard = CfRef::from_owned(arrow_raw)?;
        let path = CGPathCreateMutable();
        CGPathMoveToPoint(path, ptr::null(), HOTSPOT_X_PT, tip_y);
        CGPathAddLineToPoint(path, ptr::null(), HOTSPOT_X_PT, tip_y - 27.0);
        CGPathAddLineToPoint(path, ptr::null(), HOTSPOT_X_PT + 7.0, tip_y - 20.5);
        CGPathAddLineToPoint(path, ptr::null(), HOTSPOT_X_PT + 13.5, tip_y - 31.0);
        CGPathAddLineToPoint(path, ptr::null(), HOTSPOT_X_PT + 17.8, tip_y - 28.8);
        CGPathAddLineToPoint(path, ptr::null(), HOTSPOT_X_PT + 11.4, tip_y - 18.4);
        CGPathAddLineToPoint(path, ptr::null(), HOTSPOT_X_PT + 20.0, tip_y - 18.0);
        CGPathCloseSubpath(path);
        let arrow_fill = CGColorCreateGenericRGB(r, g, b, 0.98);
        let arrow_stroke = CGColorCreateGenericRGB(1.0, 1.0, 1.0, 0.98);
        send_id_arg(arrow_raw, sel_set_path, path);
        send_id_arg(arrow_raw, sel_set_fill, arrow_fill);
        send_id_arg(arrow_raw, sel_set_stroke, arrow_stroke);
        send_f64(arrow_raw, sel_set_line_width, 2.2);
        send_f32(arrow_raw, sel_set_shadow_opacity, 0.45);
        send_f64(arrow_raw, sel_set_shadow_radius, 3.0);
        CGPathRelease(path);
        CGColorRelease(arrow_fill);
        CGColorRelease(arrow_stroke);
        send_id_arg(root_layer, sel_add_sublayer, arrow_raw);

        send_void(raw_win, sel_order_front);

        Some(CursorVisual {
            window,
            ripple_layer,
            cur_x: cg_x,
            cur_y: cg_y,
            target_x: cg_x,
            target_y: cg_y,
            last_event: Instant::now(),
            ripple_start: None,
            visible: true,
        })
    }
}

extern "C" fn overlay_tick(_this: *mut c_void, _cmd: *mut c_void, _timer: *mut c_void) {
    let _pool = AutoreleasePool::new();
    let Some(state) = OVERLAY_STATE.get() else {
        return;
    };

    let drained: Vec<CursorEvent> = state
        .events
        .lock()
        .map(|mut q| q.drain(..).collect())
        .unwrap_or_default();

    // SAFETY: Main-thread AppKit / CoreGraphics calls.
    unsafe {
        let main_h = CGDisplayBounds(CGMainDisplayID()).size.height.max(1.0);
        let Some(sel_set_origin) = objc_sel("setFrameOrigin:") else { return };
        let Some(sel_order_front) = objc_sel("orderFrontRegardless") else { return };
        let Some(sel_order_out) = objc_sel("orderOut:") else { return };
        let Some(sel_set_opacity) = objc_sel("setOpacity:") else { return };
        let Some(sel_set_transform) = objc_sel("setTransform:") else { return };

        let send_pt: extern "C" fn(*mut c_void, *mut c_void, CGPoint) =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_void: extern "C" fn(*mut c_void, *mut c_void) = std::mem::transmute(objc_msgSend as *const c_void);
        let send_id_arg: extern "C" fn(*mut c_void, *mut c_void, *const c_void) =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_f32: extern "C" fn(*mut c_void, *mut c_void, f32) = std::mem::transmute(objc_msgSend as *const c_void);
        let send_xform: extern "C" fn(*mut c_void, *mut c_void, CATransform3D) =
            std::mem::transmute(objc_msgSend as *const c_void);

        let now = Instant::now();
        if let Ok(mut cursors) = state.cursors.lock() {
            for ev in drained {
                match ev {
                    CursorEvent::Action { agent, x, y, ripple, .. } => {
                        if let Some(vis) = cursors.get_mut(&agent) {
                            vis.target_x = x;
                            vis.target_y = y;
                            vis.last_event = now;
                            if ripple {
                                vis.ripple_start = Some(now);
                            }
                            if !vis.visible {
                                vis.cur_x = x;
                                vis.cur_y = y;
                                let (wx, wy) = cg_to_cocoa_window_origin(
                                    x,
                                    y,
                                    main_h,
                                    WINDOW_SIZE_PT,
                                    HOTSPOT_X_PT,
                                    HOTSPOT_Y_PT,
                                );
                                send_pt(vis.window.as_ptr().cast_mut(), sel_set_origin, CGPoint { x: wx, y: wy });
                                send_void(vis.window.as_ptr().cast_mut(), sel_order_front);
                                vis.visible = true;
                            }
                        } else if let Some(mut vis) = build_cursor_visual(&agent, x, y, main_h) {
                            if ripple {
                                vis.ripple_start = Some(now);
                            }
                            cursors.insert(agent, vis);
                        }
                    }
                    CursorEvent::Hide { agent } => {
                        if let Some(vis) = cursors.get_mut(&agent)
                            && vis.visible
                        {
                            send_id_arg(vis.window.as_ptr().cast_mut(), sel_order_out, ptr::null());
                            vis.visible = false;
                        }
                    }
                }
            }

            for vis in cursors.values_mut() {
                if !vis.visible {
                    continue;
                }
                if now.duration_since(vis.last_event).as_secs_f64() > IDLE_HIDE_SECS {
                    send_id_arg(vis.window.as_ptr().cast_mut(), sel_order_out, ptr::null());
                    vis.visible = false;
                    continue;
                }
                let dx = vis.target_x - vis.cur_x;
                let dy = vis.target_y - vis.cur_y;
                if dx.abs() > 0.4 || dy.abs() > 0.4 {
                    vis.cur_x += dx * 0.35;
                    vis.cur_y += dy * 0.35;
                } else {
                    vis.cur_x = vis.target_x;
                    vis.cur_y = vis.target_y;
                }
                let (wx, wy) = cg_to_cocoa_window_origin(
                    vis.cur_x,
                    vis.cur_y,
                    main_h,
                    WINDOW_SIZE_PT,
                    HOTSPOT_X_PT,
                    HOTSPOT_Y_PT,
                );
                send_pt(vis.window.as_ptr().cast_mut(), sel_set_origin, CGPoint { x: wx, y: wy });

                if let Some(started) = vis.ripple_start {
                    let t = (now.duration_since(started).as_secs_f64() / RIPPLE_DURATION_SECS).clamp(0.0, 1.0);
                    if t >= 1.0 {
                        send_f32(vis.ripple_layer.as_ptr().cast_mut(), sel_set_opacity, 0.0);
                        vis.ripple_start = None;
                    } else {
                        let scale = 0.45 + 1.25 * t;
                        let alpha = (1.0 - t) as f32;
                        send_xform(vis.ripple_layer.as_ptr().cast_mut(), sel_set_transform, CATransform3D::scale(scale));
                        send_f32(vis.ripple_layer.as_ptr().cast_mut(), sel_set_opacity, alpha);
                    }
                }
            }
        }

        if state.eof.load(Ordering::Acquire)
            && let (Some(cls_app), Some(sel_shared), Some(sel_terminate)) =
                (objc_class("NSApplication"), objc_sel("sharedApplication"), objc_sel("terminate:"))
        {
            let send_id: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
                std::mem::transmute(objc_msgSend as *const c_void);
            let app = send_id(cls_app, sel_shared);
            send_id_arg(app, sel_terminate, ptr::null());
        }
    }
}

fn tick_target_class() -> Option<*mut c_void> {
    static CLS: OnceLock<usize> = OnceLock::new();
    let ptr = *CLS.get_or_init(|| {
        // SAFETY: Registers a single process-wide NSObject subclass with `-tick:` timer callback.
        unsafe {
            let Some(super_cls) = objc_class("NSObject") else {
                return 0;
            };
            let Ok(name) = CString::new("ComputahCursorOverlayTicker") else {
                return 0;
            };
            let existing = objc_getClass(name.as_ptr());
            if !existing.is_null() {
                return existing as usize;
            }
            let cls = objc_allocateClassPair(super_cls, name.as_ptr(), 0);
            if cls.is_null() {
                return 0;
            }
            if let (Some(sel_tick), Ok(sig)) = (objc_sel("tick:"), CString::new("v@:@")) {
                let _ = class_addMethod(cls, sel_tick, overlay_tick as *const c_void, sig.as_ptr());
            }
            objc_registerClassPair(cls);
            cls as usize
        }
    });
    (ptr != 0).then_some(ptr as *mut c_void)
}

/// Entrypoint for `computah --cursor-overlay`: runs a non-activating AppKit RunLoop rendering
/// per-agent colored cursors streamed over stdin until stdin closes.
pub fn run_overlay_process() {
    if !ensure_appkit_loaded() {
        return;
    }
    let state = Arc::new(OverlayState {
        events: Mutex::new(VecDeque::new()),
        eof: AtomicBool::new(false),
        cursors: Mutex::new(HashMap::new()),
    });
    drop(OVERLAY_STATE.set(Arc::clone(&state)));

    let reader_state = Arc::clone(&state);
    drop(thread::Builder::new().name("computah-cursor-stdin".to_string()).spawn(move || {
        let stdin = io::stdin();
        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(ev) = serde_json::from_str::<CursorEvent>(&line)
                && let Ok(mut q) = reader_state.events.lock()
            {
                if q.len() >= 128 {
                    q.pop_front();
                }
                q.push_back(ev);
            }
        }
        reader_state.eof.store(true, Ordering::Release);
    }));

    let _pool = AutoreleasePool::new();
    // SAFETY: Initializes AppKit on the main thread with prohibited activation policy (no dock icon, no focus steal).
    unsafe {
        let Some(cls_app) = objc_class("NSApplication") else { return };
        let Some(cls_timer) = objc_class("NSTimer") else { return };
        let Some(cls_ticker) = tick_target_class() else { return };
        let Some(sel_shared) = objc_sel("sharedApplication") else { return };
        let Some(sel_policy) = objc_sel("setActivationPolicy:") else { return };
        let Some(sel_new) = objc_sel("new") else { return };
        let Some(sel_sched) = objc_sel("scheduledTimerWithTimeInterval:target:selector:userInfo:repeats:") else {
            return;
        };
        let Some(sel_tick) = objc_sel("tick:") else { return };
        let Some(sel_run) = objc_sel("run") else { return };

        let send_id: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_policy: extern "C" fn(*mut c_void, *mut c_void, isize) -> u8 =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_timer: extern "C" fn(*mut c_void, *mut c_void, f64, *mut c_void, *mut c_void, *mut c_void, u8) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_void: extern "C" fn(*mut c_void, *mut c_void) = std::mem::transmute(objc_msgSend as *const c_void);

        let app = send_id(cls_app, sel_shared);
        // NSApplicationActivationPolicyProhibited = 2 (no dock icon, never activates or steals focus).
        let _ = send_policy(app, sel_policy, 2);
        let ticker = send_id(cls_ticker, sel_new);
        let _timer = send_timer(
            cls_timer,
            sel_sched,
            Duration::from_millis(16).as_secs_f64(),
            ticker,
            sel_tick,
            ptr::null_mut(),
            1,
        );
        send_void(app, sel_run);
    }
}

#[cfg(test)]
mod tests {
    use super::{AGENT_PALETTE, agent_color_rgb, cg_to_cocoa_window_origin};

    #[test]
    fn agent_color_is_deterministic_and_within_palette() {
        let c1 = agent_color_rgb("lease-alpha");
        let c2 = agent_color_rgb("lease-alpha");
        assert_eq!(c1, c2);
        assert!(AGENT_PALETTE.contains(&c1));
    }

    #[test]
    fn cg_to_cocoa_origin_handles_primary_and_negative_y_external_displays() {
        // Primary display 1800x1169, point (100, 200): tip at Cocoa (100, 969), window origin at (82, 923).
        let (x, y) = cg_to_cocoa_window_origin(100.0, 200.0, 1169.0, 64.0, 18.0, 18.0);
        assert_eq!((x, y), (82.0, 923.0));

        // External display above primary at negative Y (-1300): tip at Cocoa (-1600, 2469), origin (-1618, 2423).
        let (ex, ey) = cg_to_cocoa_window_origin(-1600.0, -1300.0, 1169.0, 64.0, 18.0, 18.0);
        assert_eq!((ex, ey), (-1618.0, 2423.0));
    }
}
