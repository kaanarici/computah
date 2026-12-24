//! Opt-in (`COMPUTAH_AGENT_CURSOR=1`) per-agent cursor overlay on macOS.
//!
//! Off by default: no allocations, no processes. When on, the driver lazily spawns
//! `computah --cursor-overlay` (this binary) and streams NDJSON cursor events (`click`, `drag`,
//! `drag_end`, `type`, `scroll`, `hover`, `hide`) over its stdin. The overlay runs with the
//! prohibited activation policy and borderless click-through windows, so it never takes focus,
//! never moves the real pointer and never receives input.
//!
//! Each agent gets a wide, rounded dart in its own color with a white rim and a soft shadow. Its name shows
//! as it appears and then fades; it stays while several agents share this overlay. Two critically
//! damped springs glide the cursor between points and keep their velocity when retargeted mid-flight.
//! As in Cua Driver, a new cursor starts a short way up-left of its first target, and one that had
//! faded comes back where it last was, so it is always seen travelling to what it acts on.
//! A click presses the arrow on arrival and sends out one thin ring; a drag holds the press until it
//! lands. Cursors fade in where they act and fade out after a
//! quiet spell. Reduce Motion drops the glide and the ring's growth. The frame timer runs only while
//! something moves, so an idle overlay costs no wakeups.

#![allow(unsafe_code, reason = "isolated macOS AppKit/QuartzCore cursor overlay FFI")]

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::ffi::{CString, c_char, c_void};
use std::io::{self, BufRead, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::ffi::{CGDisplayBounds, CGGetDisplaysWithPoint, CGMainDisplayID, CGPoint, CGRect, CGSize, CfRef, kCFRunLoopDefaultMode};
use super::objc_rt::{
    AutoreleasePool, class_addMethod, ensure_appkit_loaded, objc_allocateClassPair, objc_class, objc_getClass,
    objc_msgSend, objc_registerClassPair, objc_sel, responds_to_selector,
};

/// Per-agent colors, ordered so the first three agents differ most; each carries white pill text.
const AGENT_PALETTE: [(f64, f64, f64); 8] = [
    (0.184, 0.420, 1.000), // Blue #2F6BFF
    (0.949, 0.384, 0.059), // Orange #F2620F
    (0.086, 0.639, 0.290), // Green #16A34A
    (0.878, 0.200, 0.478), // Pink #E0337A
    (0.545, 0.361, 0.965), // Violet #8B5CF6
    (0.031, 0.569, 0.698), // Teal #0891B2
    (0.898, 0.282, 0.302), // Red #E5484D
    (0.310, 0.275, 0.898), // Indigo #4F46E5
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
/// running with `COMPUTAH_AGENT_CURSOR=1` receive 8 distinct colors with zero collisions.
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

/// Where the cursor window's top-left corner sits from the agent's point, in CG points. The window
/// starts just right of and below the point, so a hit test at the point (verify.rs, foreground.rs)
/// never finds the overlay covering the target it is clicking.
const CURSOR_WINDOW_OFFSET: f64 = 1.0;
/// The arrow's tip inside the cursor window (y down); with the offset, the tip draws ~2 pt from the point.
const TIP: (f64, f64) = (3.4, 3.4);
/// The dart from its tip: two wings and the control point of the curved back edge between them.
const WING: (f64, f64) = (6.2, 20.2);
const BACK: f64 = 9.0;
/// Round-joined strokes over that outline: the color's rounds its corners, the white one adds the rim.
const ROUNDING: f64 = 2.4;
const RIM: f64 = 1.8;
const PILL_AT: (f64, f64) = (18.0, 25.0);
const PILL_H: f64 = 18.0;
const PILL_PAD: f64 = 8.0;
const SHADOW_ROOM: f64 = 6.0;
const RING_WINDOW: f64 = 64.0;
const RING_D: f64 = 36.0;

/// Critically damped (Apple damping 1.0); settles in about the response time.
const GLIDE_RESPONSE_SECS: f64 = 0.36;
const ARRIVE_PT: f64 = 3.0;
const FADE_IN_SECS: f64 = 0.18;
const FADE_OUT_SECS: f64 = 0.22;
const PRESS_SCALE: f64 = 0.86;
const PRESS_DOWN_SECS: f64 = 0.07;
const PRESS_UP_SECS: f64 = 0.2;
const RING_SECS: f64 = 0.45;
const IDLE_FADE_SECS: f64 = 8.0;
/// How far from its first target a new cursor appears, per axis.
const FIRST_GLIDE_PT: f64 = 140.0;
const NAME_SECS: f64 = 2.0;
const NAME_FADE_SECS: f64 = 0.4;
/// Frame clock when the window display link (macOS 14+) is unavailable.
const TICK_SECS: f64 = 1.0 / 60.0;
// CanJoinAllSpaces | Stationary | IgnoresCycle | FullScreenAuxiliary
const COLLECTION_BEHAVIOR: usize = (1 << 0) | (1 << 4) | (1 << 6) | (1 << 8);
const CONTENTS_SCALE: f64 = 2.0;
/// `NSScreenSaverWindowLevel`; hit tests in capture.rs skip this binary's windows at this level.
pub(super) const WINDOW_LEVEL: isize = 1000;

#[link(name = "QuartzCore", kind = "framework")]
unsafe extern "C" {
    static kCALineJoinRound: *const c_void;
    static kCAGradientLayerRadial: *const c_void;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPathCreateMutable() -> *mut c_void;
    fn CGPathMoveToPoint(path: *mut c_void, m: *const c_void, x: f64, y: f64);
    fn CGPathAddLineToPoint(path: *mut c_void, m: *const c_void, x: f64, y: f64);
    fn CGPathAddQuadCurveToPoint(path: *mut c_void, m: *const c_void, cx: f64, cy: f64, x: f64, y: f64);
    fn CGPathCloseSubpath(path: *mut c_void);
    fn CGPathCreateWithEllipseInRect(rect: CGRect, transform: *const c_void) -> *const c_void;
    fn CGPathCreateWithRoundedRect(rect: CGRect, cw: f64, ch: f64, transform: *const c_void) -> *const c_void;
    fn CGColorCreateGenericRGB(r: f64, g: f64, b: f64, a: f64) -> *const c_void;
}

/// `msg!(obj, "sel:", arg => Type, ... ; -> Ret)` sends one Objective-C message.
macro_rules! msg {
    ($obj:expr, $sel:literal $(, $arg:expr => $ty:ty)* ; -> $ret:ty) => {{
        let f: extern "C" fn(*mut c_void, *mut c_void $(, $ty)*) -> $ret =
            std::mem::transmute(objc_msgSend as *const c_void);
        f($obj, sel($sel) $(, $arg)*)
    }};
    ($obj:expr, $sel:literal $(, $arg:expr => $ty:ty)*) => { msg!($obj, $sel $(, $arg => $ty)* ; -> ()) };
}

unsafe fn sel(name: &str) -> *mut c_void {
    // SAFETY: Static selector names; registration has no preconditions.
    unsafe { objc_sel(name) }.unwrap_or(ptr::null_mut())
}

unsafe fn cls(name: &str) -> *mut c_void {
    // SAFETY: Class lookup has no preconditions; a missing class is nil, and messaging nil is a no-op.
    unsafe { objc_class(name) }.unwrap_or(ptr::null_mut())
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CATransform3D([f64; 16]);

impl CATransform3D {
    fn scale(s: f64) -> Self {
        let mut m = [0.0; 16];
        (m[0], m[5], m[10], m[15]) = (s, s, 1.0, 1.0);
        Self(m)
    }
}

/// Exact step of one axis of a critically damped spring, so every frame rate traces the same path
/// and a new target mid-flight keeps the current velocity.
fn spring_step(x: f64, v: f64, target: f64, dt: f64, response: f64) -> (f64, f64) {
    let w = std::f64::consts::TAU / response;
    let a = x - target;
    let b = v + w * a;
    let e = (-w * dt).exp();
    (target + (a + b * dt) * e, (b - w * (a + b * dt)) * e)
}

/// `cubic-bezier(0.23, 1, 0.32, 1)`, the strong UI ease-out.
fn ease_out(t: f64) -> f64 {
    let bez = |p1: f64, p2: f64, s: f64| {
        let u = 1.0 - s;
        3.0 * u * u * s * p1 + 3.0 * u * s * s * p2 + s * s * s
    };
    let (mut lo, mut hi) = (0.0, 1.0);
    for _ in 0..24 {
        let mid = (lo + hi) * 0.5;
        if bez(0.23, 0.32, mid) < t { lo = mid } else { hi = mid }
    }
    bez(1.0, 1.0, (lo + hi) * 0.5)
}

#[derive(Clone, Copy)]
struct Tween {
    from: f64,
    to: f64,
    start: Instant,
    secs: f64,
}

impl Tween {
    fn still(v: f64, now: Instant) -> Self {
        Self { from: v, to: v, start: now, secs: 0.0 }
    }
    fn progress(&self, now: Instant) -> f64 {
        if self.secs <= 0.0 { 1.0 } else { (now.duration_since(self.start).as_secs_f64() / self.secs).min(1.0) }
    }
    fn value(&self, now: Instant) -> f64 {
        self.from + (self.to - self.from) * ease_out(self.progress(now))
    }
    fn done(&self, now: Instant) -> bool {
        self.progress(now) >= 1.0
    }
    fn retarget(&mut self, to: f64, secs: f64, now: Instant) {
        *self = Self { from: self.value(now), to, start: now, secs };
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Gesture {
    None,
    Click,
    Type,
    DragStart,
    DragEnd,
}

fn gesture(action: &str, ripple: bool) -> Gesture {
    match action {
        "drag" => Gesture::DragStart,
        "drag_end" => Gesture::DragEnd,
        "type" => Gesture::Type,
        _ if ripple => Gesture::Click,
        _ => Gesture::None,
    }
}

/// Cocoa origin of a `w`x`h` window whose top-left corner is `(dx, dy)` CG points from `(x, y)`.
fn window_origin(x: f64, y: f64, main_h: f64, (dx, dy): (f64, f64), h: f64) -> (f64, f64) {
    (x + dx, main_h - (y + dy) - h)
}

/// Up-left of `target`, inside its display; from the display's top-left corner, down-right of it.
fn first_position(target: [f64; 2], display: CGRect) -> [f64; 2] {
    let (origin, size) = ([display.origin.x, display.origin.y], [display.size.width, display.size.height]);
    let from = |offset: f64| {
        std::array::from_fn(|i| (target[i] + offset).min(origin[i] + size[i] - 2.0).max(origin[i] + 2.0))
    };
    let start: [f64; 2] = from(-FIRST_GLIDE_PT);
    if (0..2).all(|i| (start[i] - target[i]).abs() < 8.0) { from(FIRST_GLIDE_PT) } else { start }
}

fn display_at(point: [f64; 2]) -> CGRect {
    let (mut display, mut count) = (0, 0);
    // SAFETY: Reads display geometry into two live locals.
    unsafe {
        let rc = CGGetDisplaysWithPoint(CGPoint { x: point[0], y: point[1] }, 1, &raw mut display, &raw mut count);
        CGDisplayBounds(if rc == 0 && count > 0 { display } else { CGMainDisplayID() })
    }
}

struct Cursor {
    window: CfRef,
    group: *mut c_void,
    /// The name pill and its text.
    tag: *mut c_void,
    size: (f64, f64),
    ring_window: CfRef,
    ring: *mut c_void,
    pos: [f64; 2],
    vel: [f64; 2],
    target: [f64; 2],
    placed: [f64; 2],
    opacity: Tween,
    scale: Tween,
    name: Tween,
    name_until: Instant,
    release_at: Option<Instant>,
    ring_start: Option<Instant>,
    pending: Gesture,
    last_event: Instant,
    shown: bool,
    applied: (f32, f64, f32),
}

fn rgba(r: f64, g: f64, b: f64, a: f64) -> Option<CfRef> {
    // SAFETY: Returns an owned (+1) CGColor.
    CfRef::from_owned(unsafe { CGColorCreateGenericRGB(r, g, b, a) })
}

/// A borderless, transparent, click-through window that can never become key or main.
unsafe fn make_window(w: f64, h: f64) -> Option<(CfRef, *mut c_void)> {
    // SAFETY: Main-thread AppKit calls on objects created here.
    unsafe {
        let frame = CGRect { origin: CGPoint { x: 0.0, y: 0.0 }, size: CGSize { width: w, height: h } };
        let raw = msg!(cls("NSWindow"), "alloc"; -> *mut c_void);
        let raw = msg!(raw, "initWithContentRect:styleMask:backing:defer:", frame => CGRect, 0usize => usize, 2usize => usize, 0u8 => u8; -> *mut c_void);
        let window = CfRef::from_owned(raw)?;
        msg!(raw, "setReleasedWhenClosed:", 0u8 => u8);
        msg!(raw, "setOpaque:", 0u8 => u8);
        msg!(raw, "setHasShadow:", 0u8 => u8);
        msg!(raw, "setIgnoresMouseEvents:", 1u8 => u8);
        msg!(raw, "setBackgroundColor:", msg!(cls("NSColor"), "clearColor"; -> *mut c_void) => *mut c_void);
        msg!(raw, "setLevel:", WINDOW_LEVEL => isize);
        msg!(raw, "setCollectionBehavior:", COLLECTION_BEHAVIOR => usize);
        msg!(raw, "setAnimationBehavior:", 2isize => isize);
        let view = msg!(raw, "contentView"; -> *mut c_void);
        let root = msg!(cls("CALayer"), "new"; -> *mut c_void);
        msg!(view, "setLayer:", root => *mut c_void);
        msg!(view, "setWantsLayer:", 1u8 => u8);
        msg!(root, "release");
        Some((window, root))
    }
}

/// A new layer inside `parent`, which keeps it alive.
unsafe fn add_layer(parent: *mut c_void, class: &str, frame: CGRect) -> *mut c_void {
    // SAFETY: Main-thread Core Animation calls; `parent` retains the new layer.
    unsafe {
        let layer = msg!(cls(class), "new"; -> *mut c_void);
        msg!(layer, "setFrame:", frame => CGRect);
        msg!(parent, "addSublayer:", layer => *mut c_void);
        msg!(layer, "release");
        layer
    }
}

/// Two colors between two points, both in units of the layer with y up.
unsafe fn set_gradient(layer: *mut c_void, colors: [&CfRef; 2], from: (f64, f64), to: (f64, f64)) {
    let colors = colors.map(CfRef::as_ptr);
    // SAFETY: Main-thread Core Animation calls; the array retains both colors and the layer retains the array.
    unsafe {
        let array = msg!(cls("NSArray"), "arrayWithObjects:count:", colors.as_ptr() => *const *const c_void, 2usize => usize; -> *mut c_void);
        msg!(layer, "setColors:", array => *mut c_void);
        msg!(layer, "setStartPoint:", CGPoint { x: from.0, y: from.1 } => CGPoint);
        msg!(layer, "setEndPoint:", CGPoint { x: to.0, y: to.1 } => CGPoint);
    }
}

unsafe fn add_shape(parent: *mut c_void, path: &CfRef, fill: &CfRef, stroke: &CfRef, width: f64, shadow: bool) -> *mut c_void {
    // SAFETY: Main-thread Core Animation calls; `parent` retains the new layer.
    unsafe {
        let layer = msg!(cls("CAShapeLayer"), "new"; -> *mut c_void);
        msg!(layer, "setContentsScale:", CONTENTS_SCALE => f64);
        msg!(layer, "setPath:", path.as_ptr() => *const c_void);
        msg!(layer, "setFillColor:", fill.as_ptr() => *const c_void);
        msg!(layer, "setStrokeColor:", stroke.as_ptr() => *const c_void);
        msg!(layer, "setLineWidth:", width => f64);
        msg!(layer, "setLineJoin:", kCALineJoinRound => *const c_void);
        if shadow {
            msg!(layer, "setShadowPath:", path.as_ptr() => *const c_void);
            msg!(layer, "setShadowOpacity:", 0.24f32 => f32);
            msg!(layer, "setShadowRadius:", 3.5 => f64);
            msg!(layer, "setShadowOffset:", CGSize { width: 0.0, height: -1.5 } => CGSize);
        }
        msg!(parent, "addSublayer:", layer => *mut c_void);
        msg!(layer, "release");
        layer
    }
}

impl Cursor {
    /// Arrow and name pill in the agent's color, plus a separate ring window.
    fn build(color: (f64, f64, f64), label: &str, now: Instant) -> Option<Self> {
        let (r, g, b) = color;
        let fill = rgba(r, g, b, 1.0)?;
        let white = rgba(1.0, 1.0, 1.0, 1.0)?;
        // SAFETY: Runs on the AppKit main thread inside the overlay's autorelease pool.
        unsafe {
            let text = msg!(cls("CATextLayer"), "new"; -> *mut c_void);
            let _text_guard = CfRef::from_owned(text)?;
            let label = CString::new(label).ok()?;
            let ns_label = msg!(cls("NSString"), "stringWithUTF8String:", label.as_ptr() => *const c_char; -> *mut c_void);
            let font = msg!(cls("NSFont"), "systemFontOfSize:weight:", 11.0 => f64, 0.3 => f64; -> *mut c_void);
            msg!(text, "setString:", ns_label => *mut c_void);
            msg!(text, "setFont:", font => *mut c_void);
            msg!(text, "setFontSize:", 11.0 => f64);
            msg!(text, "setForegroundColor:", white.as_ptr() => *const c_void);
            msg!(text, "setContentsScale:", CONTENTS_SCALE => f64);
            let text_size = msg!(text, "preferredFrameSize"; -> CGSize);
            let pill_w = (text_size.width + 2.0 * PILL_PAD).ceil();
            let (w, h) = (PILL_AT.0 + pill_w + SHADOW_ROOM, PILL_AT.1 + PILL_H + SHADOW_ROOM);
            let up = |y: f64| h - y;

            let (window, root) = make_window(w, h)?;
            let group = msg!(cls("CALayer"), "new"; -> *mut c_void);
            msg!(group, "setBounds:", CGRect { origin: CGPoint { x: 0.0, y: 0.0 }, size: CGSize { width: w, height: h } } => CGRect);
            msg!(group, "setAnchorPoint:", CGPoint { x: TIP.0 / w, y: up(TIP.1) / h } => CGPoint);
            msg!(group, "setPosition:", CGPoint { x: TIP.0, y: up(TIP.1) } => CGPoint);
            msg!(group, "setOpacity:", 0.0f32 => f32);
            msg!(root, "addSublayer:", group => *mut c_void);
            msg!(group, "release");

            let arrow = CfRef::from_owned(CGPathCreateMutable())?;
            let a = arrow.as_ptr().cast_mut();
            CGPathMoveToPoint(a, ptr::null(), TIP.0, up(TIP.1));
            CGPathAddLineToPoint(a, ptr::null(), TIP.0 + WING.0, up(TIP.1 + WING.1));
            CGPathAddQuadCurveToPoint(a, ptr::null(), TIP.0 + BACK, up(TIP.1 + BACK), TIP.0 + WING.1, up(TIP.1 + WING.0));
            CGPathCloseSubpath(a);
            // A hairline keeps the white rim visible on white.
            let hairline = rgba(0.0, 0.0, 0.0, 0.13)?;
            add_shape(group, &arrow, &hairline, &hairline, ROUNDING + 2.0 * RIM + 1.0, true);
            add_shape(group, &arrow, &white, &white, ROUNDING + 2.0 * RIM, false);
            let whole = CGRect { origin: CGPoint { x: 0.0, y: 0.0 }, size: CGSize { width: w, height: h } };
            let body = add_layer(group, "CALayer", whole);
            let shape = add_shape(body, &arrow, &fill, &fill, ROUNDING, false);
            msg!(body, "setMask:", shape => *mut c_void);
            let toward = |to: f64, by: f64| rgba(r + (to - r) * by, g + (to - g) * by, b + (to - b) * by, 1.0);
            let span = WING.1 + 2.0 * TIP.0;
            let square = CGRect { origin: CGPoint { x: 0.0, y: up(span) }, size: CGSize { width: span, height: span } };
            let shade = add_layer(body, "CAGradientLayer", square);
            set_gradient(shade, [&toward(1.0, 0.16)?, &toward(0.0, 0.16)?], (0.1, 0.9), (0.75, 0.25));
            let light = add_layer(body, "CAGradientLayer", square);
            msg!(light, "setType:", kCAGradientLayerRadial => *const c_void);
            set_gradient(light, [&rgba(1.0, 1.0, 1.0, 0.34)?, &rgba(1.0, 1.0, 1.0, 0.0)?], (0.3, 0.72), (0.68, 0.34));

            let tag = add_layer(group, "CALayer", whole);

            let pill_rect = CGRect {
                origin: CGPoint { x: PILL_AT.0, y: up(PILL_AT.1 + PILL_H) },
                size: CGSize { width: pill_w, height: PILL_H },
            };
            let pill = CfRef::from_owned(CGPathCreateWithRoundedRect(pill_rect, PILL_H / 2.0, PILL_H / 2.0, ptr::null()))?;
            add_shape(tag, &pill, &fill, &fill, 0.0, true);
            let text_frame = CGRect {
                origin: CGPoint { x: PILL_AT.0 + PILL_PAD, y: pill_rect.origin.y + (PILL_H - text_size.height) / 2.0 },
                size: text_size,
            };
            msg!(text, "setFrame:", text_frame => CGRect);
            msg!(tag, "addSublayer:", text => *mut c_void);

            let (ring_window, ring_root) = make_window(RING_WINDOW, RING_WINDOW)?;
            let inset = (RING_WINDOW - RING_D) / 2.0;
            let circle = CGRect { origin: CGPoint { x: inset, y: inset }, size: CGSize { width: RING_D, height: RING_D } };
            let ring_path = CfRef::from_owned(CGPathCreateWithEllipseInRect(circle, ptr::null()))?;
            let ring_box = CGRect { origin: CGPoint { x: 0.0, y: 0.0 }, size: CGSize { width: RING_WINDOW, height: RING_WINDOW } };
            let ring_layer = add_layer(ring_root, "CALayer", ring_box);
            add_shape(ring_layer, &ring_path, &rgba(r, g, b, 0.07)?, &rgba(r, g, b, 0.75)?, 1.5, false);

            Some(Self {
                window,
                group,
                tag,
                size: (w, h),
                ring_window,
                ring: ring_layer,
                pos: [0.0; 2],
                vel: [0.0; 2],
                target: [0.0; 2],
                placed: [f64::NAN; 2],
                opacity: Tween::still(0.0, now),
                scale: Tween::still(1.0, now),
                name: Tween::still(1.0, now),
                name_until: now,
                release_at: None,
                ring_start: None,
                pending: Gesture::None,
                last_event: now,
                shown: false,
                applied: (0.0, 1.0, 1.0),
            })
        }
    }

    fn act(&mut self, at: [f64; 2], g: Gesture, now: Instant, main_h: f64, reduce: bool) {
        self.last_event = now;
        if !self.shown {
            if self.placed[0].is_nan() {
                self.pos = first_position(at, display_at(at));
            }
            self.scale = Tween::still(0.92, now);
            self.name = Tween::still(1.0, now);
            self.name_until = now + Duration::from_secs_f64(NAME_SECS);
            self.shown = true;
            // SAFETY: Main-thread AppKit call on our own window.
            unsafe { msg!(self.window.as_ptr().cast_mut(), "orderFrontRegardless") };
        }
        if self.opacity.to < 1.0 {
            self.opacity.retarget(1.0, FADE_IN_SECS, now);
            self.scale.retarget(1.0, FADE_IN_SECS, now);
        }
        if matches!(self.pending, Gesture::Click | Gesture::DragEnd) {
            self.start_ring(now, main_h);
        }
        self.target = at;
        if reduce {
            self.pos = at;
            self.vel = [0.0; 2];
        }
        self.pending = g;
    }

    fn fade_out(&mut self, now: Instant) {
        if self.shown && self.opacity.to > 0.0 {
            self.opacity.retarget(0.0, FADE_OUT_SECS, now);
            self.scale.retarget(0.96, FADE_OUT_SECS, now);
            self.release_at = None;
        }
    }

    fn press(&mut self, now: Instant, depth: f64, hold: bool) {
        self.scale.retarget(depth, PRESS_DOWN_SECS, now);
        self.release_at = (!hold).then(|| now + Duration::from_secs_f64(PRESS_DOWN_SECS));
    }

    /// Shows the ring centred on the current target, just below the arrow.
    fn start_ring(&mut self, now: Instant, main_h: f64) {
        self.ring_start = Some(now);
        let half = RING_WINDOW / 2.0;
        let (x, y) = window_origin(self.target[0], self.target[1], main_h, (-half, -half), RING_WINDOW);
        // SAFETY: Main-thread AppKit calls on windows this cursor owns.
        unsafe {
            let ring_win = self.ring_window.as_ptr().cast_mut();
            msg!(ring_win, "setFrameOrigin:", CGPoint { x, y } => CGPoint);
            let above = msg!(self.window.as_ptr().cast_mut(), "windowNumber"; -> isize);
            msg!(ring_win, "orderWindow:relativeTo:", -1isize => isize, above => isize);
        }
    }

    /// Advances one frame; returns whether anything is still moving.
    fn step(&mut self, now: Instant, dt: f64, main_h: f64, reduce: bool, alone: bool) -> bool {
        if !self.shown {
            return false;
        }
        let name = f64::from(!alone || now < self.name_until);
        if self.name.to != name {
            self.name.retarget(name, NAME_FADE_SECS, now);
        }
        if self.opacity.to > 0.0 && now.duration_since(self.last_event).as_secs_f64() > IDLE_FADE_SECS {
            self.fade_out(now);
        }
        let mut moving = false;
        for i in 0..2 {
            let (x, v) = spring_step(self.pos[i], self.vel[i], self.target[i], dt, GLIDE_RESPONSE_SECS);
            if (x - self.target[i]).abs() < 0.05 && v.abs() < 1.0 {
                (self.pos[i], self.vel[i]) = (self.target[i], 0.0);
            } else {
                (self.pos[i], self.vel[i]) = (x, v);
                moving = true;
            }
        }
        let distance = (self.pos[0] - self.target[0]).hypot(self.pos[1] - self.target[1]);
        if self.pending != Gesture::None && distance < ARRIVE_PT {
            match std::mem::replace(&mut self.pending, Gesture::None) {
                Gesture::Click => {
                    self.press(now, PRESS_SCALE, false);
                    self.start_ring(now, main_h);
                }
                Gesture::Type => self.press(now, 0.93, false),
                Gesture::DragStart => self.press(now, PRESS_SCALE, true),
                Gesture::DragEnd => {
                    self.scale.retarget(1.0, PRESS_UP_SECS, now);
                    self.start_ring(now, main_h);
                }
                Gesture::None => {}
            }
        }
        if self.release_at.is_some_and(|t| now >= t) {
            self.release_at = None;
            self.scale.retarget(1.0, PRESS_UP_SECS, now);
        }

        let win = self.window.as_ptr().cast_mut();
        // SAFETY: Main-thread AppKit / Core Animation calls on objects this cursor owns.
        unsafe {
            if self.pos != self.placed {
                let off = (CURSOR_WINDOW_OFFSET, CURSOR_WINDOW_OFFSET);
                let (wx, wy) = window_origin(self.pos[0], self.pos[1], main_h, off, self.size.1);
                msg!(win, "setFrameOrigin:", CGPoint { x: wx, y: wy } => CGPoint);
                self.placed = self.pos;
            }
            let (opacity, scale) = (self.opacity.value(now) as f32, self.scale.value(now));
            let name = self.name.value(now) as f32;
            if opacity != self.applied.0 {
                msg!(self.group, "setOpacity:", opacity => f32);
            }
            if scale != self.applied.1 {
                msg!(self.group, "setTransform:", CATransform3D::scale(scale) => CATransform3D);
            }
            if name != self.applied.2 {
                msg!(self.tag, "setOpacity:", name => f32);
            }
            self.applied = (opacity, scale, name);

            let ring_win = self.ring_window.as_ptr().cast_mut();
            if let Some(started) = self.ring_start {
                let t = now.duration_since(started).as_secs_f64() / RING_SECS;
                if t >= 1.0 {
                    msg!(ring_win, "orderOut:", ptr::null_mut::<c_void>() => *mut c_void);
                    self.ring_start = None;
                } else {
                    let grow = if reduce { 1.0 } else { 0.25 + 0.75 * ease_out(t) };
                    msg!(self.ring, "setTransform:", CATransform3D::scale(grow) => CATransform3D);
                    msg!(self.ring, "setOpacity:", (1.0 - t) as f32 => f32);
                }
            }
            if self.opacity.to == 0.0 && self.opacity.done(now) {
                msg!(win, "orderOut:", ptr::null_mut::<c_void>() => *mut c_void);
                msg!(ring_win, "orderOut:", ptr::null_mut::<c_void>() => *mut c_void);
                (self.shown, self.ring_start, self.pending) = (false, None, Gesture::None);
                return false;
            }
        }
        moving
            || self.pending != Gesture::None
            || !self.opacity.done(now)
            || !self.scale.done(now)
            || !self.name.done(now)
            || self.release_at.is_some()
            || self.ring_start.is_some()
    }
}

struct OverlayState {
    events: Mutex<VecDeque<CursorEvent>>,
    eof: AtomicBool,
}

static OVERLAY_STATE: OnceLock<Arc<OverlayState>> = OnceLock::new();
static TICKER: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static WAKE_PENDING: AtomicBool = AtomicBool::new(false);

struct Render {
    cursors: HashMap<String, Cursor>,
    timer: *mut c_void,
    fast: bool,
    link: *mut c_void,
    link_window: *mut c_void,
    active_window: *mut c_void,
    last: Instant,
    reduce: bool,
    name: Option<String>,
    stats: Option<(Instant, u32, Duration, Duration)>,
}

thread_local! {
    static RENDER: RefCell<Option<Render>> = const { RefCell::new(None) };
}

impl Render {
    fn frame(&mut self, events: Vec<CursorEvent>) {
        let now = Instant::now();
        let dt = now.duration_since(self.last).as_secs_f64().min(2.0 * TICK_SECS);
        self.last = now;
        // SAFETY: Main-thread AppKit / Core Animation calls.
        let main_h = unsafe { CGDisplayBounds(CGMainDisplayID()).size.height.max(1.0) };
        // SAFETY: Balanced CATransaction on the main thread; disables implicit layer animations.
        unsafe {
            msg!(cls("CATransaction"), "begin");
            msg!(cls("CATransaction"), "setDisableActions:", 1u8 => u8);
        }
        for ev in events {
            match ev {
                CursorEvent::Action { agent, action, x, y, ripple } => {
                    if !self.cursors.contains_key(&agent) {
                        let slot = allocate_palette_slot(&agent);
                        let label = self.name.clone().unwrap_or_else(|| format!("Agent {}", slot + 1));
                        let Some(c) = Cursor::build(AGENT_PALETTE[slot], &label, now) else { continue };
                        self.cursors.insert(agent.clone(), c);
                    }
                    if let Some(c) = self.cursors.get_mut(&agent) {
                        self.active_window = c.window.as_ptr().cast_mut();
                        c.act([x, y], gesture(&action, ripple), now, main_h, self.reduce);
                    }
                }
                CursorEvent::Hide { agent } => {
                    if let Some(c) = self.cursors.get_mut(&agent) {
                        c.fade_out(now);
                    }
                }
            }
        }
        let mut busy = false;
        let mut wait: Option<f64> = None;
        let alone = self.cursors.values().filter(|c| c.shown).count() < 2;
        for c in self.cursors.values_mut() {
            busy |= c.step(now, dt, main_h, self.reduce, alone);
            if c.shown && c.opacity.to > 0.0 {
                let mut left = IDLE_FADE_SECS - now.duration_since(c.last_event).as_secs_f64();
                if alone && c.name.to > 0.0 {
                    left = left.min(c.name_until.saturating_duration_since(now).as_secs_f64());
                }
                wait = Some(wait.map_or(left, |w| w.min(left)));
            }
        }
        // SAFETY: Commits the transaction begun above.
        unsafe { msg!(cls("CATransaction"), "commit") };
        self.schedule(busy, wait);
        if let Some((since, ticks, total, max)) = self.stats.as_mut() {
            let spent = now.elapsed();
            (*ticks, *total, *max) = (*ticks + 1, *total + spent, (*max).max(spent));
            if since.elapsed() >= Duration::from_secs(1) {
                let avg = total.as_micros() / u128::from((*ticks).max(1));
                eprintln!("cursor-overlay ticks={ticks} avg_us={avg} max_us={}", max.as_micros());
                self.stats = Some((Instant::now(), 0, Duration::ZERO, Duration::ZERO));
            }
        }
    }

    /// Frames come from the active cursor window's display link (vsync of the display it is on)
    /// only while something moves; otherwise one timer wakeup at the next idle fade, or none.
    fn schedule(&mut self, busy: bool, wait: Option<f64>) {
        if busy && self.resume_link() {
            self.set_timer(None);
            return;
        }
        if !self.link.is_null() {
            // SAFETY: Main-thread call on our retained CADisplayLink.
            unsafe { msg!(self.link, "setPaused:", 1u8 => u8) };
        }
        self.set_timer(if busy { Some((TICK_SECS, true)) } else { wait.map(|w| (w.max(0.05), false)) });
    }

    fn resume_link(&mut self) -> bool {
        let win = self.active_window;
        // SAFETY: Main-thread AppKit / Core Animation calls; cursor windows live as long as `self`.
        unsafe {
            if self.link_window != win {
                if !self.link.is_null() {
                    msg!(self.link, "invalidate");
                    msg!(self.link, "release");
                    self.link = ptr::null_mut();
                }
                self.link_window = win;
                if !responds_to_selector(win, sel("displayLinkWithTarget:selector:")) {
                    return false;
                }
                let link = msg!(win, "displayLinkWithTarget:selector:",
                    TICKER.load(Ordering::Acquire) => *mut c_void, sel("tick:") => *mut c_void; -> *mut c_void);
                if link.is_null() {
                    return false;
                }
                msg!(link, "retain");
                let run_loop = msg!(cls("NSRunLoop"), "mainRunLoop"; -> *mut c_void);
                msg!(link, "addToRunLoop:forMode:", run_loop => *mut c_void, kCFRunLoopDefaultMode => *const c_void);
                self.link = link;
            }
            if self.link.is_null() {
                return false;
            }
            msg!(self.link, "setPaused:", 0u8 => u8);
        }
        true
    }

    /// `Some((interval, repeats))` keeps exactly that timer; `None` cancels it.
    fn set_timer(&mut self, want: Option<(f64, bool)>) {
        if want.is_some_and(|(_, repeats)| repeats) && self.fast && !self.timer.is_null() {
            return;
        }
        // SAFETY: Main-thread NSTimer calls; we hold our own retain on `self.timer`.
        unsafe {
            if !self.timer.is_null() {
                msg!(self.timer, "invalidate");
                msg!(self.timer, "release");
                self.timer = ptr::null_mut();
            }
            let Some((interval, repeats)) = want else { return };
            let t = msg!(cls("NSTimer"), "scheduledTimerWithTimeInterval:target:selector:userInfo:repeats:",
                interval => f64, TICKER.load(Ordering::Acquire) => *mut c_void, sel("tick:") => *mut c_void,
                ptr::null_mut::<c_void>() => *mut c_void, u8::from(repeats) => u8; -> *mut c_void);
            if !t.is_null() {
                msg!(t, "setTolerance:", if repeats { 0.0 } else { 0.1 } => f64);
                msg!(t, "retain");
            }
            self.timer = t;
            self.fast = repeats;
        }
    }
}

extern "C" fn overlay_tick(_this: *mut c_void, _cmd: *mut c_void, _arg: *mut c_void) {
    let _pool = AutoreleasePool::new();
    WAKE_PENDING.store(false, Ordering::Release);
    let Some(state) = OVERLAY_STATE.get() else {
        return;
    };
    let events: Vec<CursorEvent> = state.events.lock().map(|mut q| q.drain(..).collect()).unwrap_or_default();
    RENDER.with_borrow_mut(|r| {
        if let Some(r) = r.as_mut() {
            r.frame(events);
        }
    });
    if state.eof.load(Ordering::Acquire) {
        // SAFETY: Main-thread AppKit call.
        unsafe {
            let app = msg!(cls("NSApplication"), "sharedApplication"; -> *mut c_void);
            msg!(app, "terminate:", ptr::null_mut::<c_void>() => *mut c_void);
        }
    }
}

/// Asks the main thread for one frame, at most one request in flight.
fn wake_main() {
    if WAKE_PENDING.swap(true, Ordering::AcqRel) {
        return;
    }
    let _pool = AutoreleasePool::new();
    // SAFETY: `performSelectorOnMainThread:` is thread-safe; the ticker lives for the process.
    unsafe {
        msg!(TICKER.load(Ordering::Acquire), "performSelectorOnMainThread:withObject:waitUntilDone:",
            sel("tick:") => *mut c_void, ptr::null_mut::<c_void>() => *mut c_void, 0u8 => u8);
    }
}

fn tick_target_class() -> Option<*mut c_void> {
    static CLS: OnceLock<usize> = OnceLock::new();
    let ptr = *CLS.get_or_init(|| {
        // SAFETY: Registers a single process-wide NSObject subclass with a `-tick:` method.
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

/// Entrypoint for `computah --cursor-overlay`: a non-activating AppKit run loop that draws the
/// agents' cursors streamed over stdin until stdin closes. `COMPUTAH_AGENT_NAME` names the pill
/// (default "Agent N"); `COMPUTAH_CURSOR_STATS=1` prints frame cost to stderr once a second.
#[allow(clippy::disallowed_methods, reason = "the overlay process reads its environment once, here at startup")]
pub fn run_overlay_process() {
    if !ensure_appkit_loaded() {
        return;
    }
    let name = std::env::var("COMPUTAH_AGENT_NAME").ok().map(|n| n.trim().chars().take(24).collect::<String>());
    let stats = std::env::var_os("COMPUTAH_CURSOR_STATS").is_some();
    let state = Arc::new(OverlayState { events: Mutex::new(VecDeque::new()), eof: AtomicBool::new(false) });
    drop(OVERLAY_STATE.set(Arc::clone(&state)));

    let _pool = AutoreleasePool::new();
    // SAFETY: Initializes AppKit on the main thread with the prohibited activation policy (no Dock
    // icon, never activates, never takes key focus).
    unsafe {
        let Some(ticker_cls) = tick_target_class() else { return };
        let app = msg!(cls("NSApplication"), "sharedApplication"; -> *mut c_void);
        let _ = msg!(app, "setActivationPolicy:", 2isize => isize; -> u8);
        TICKER.store(msg!(ticker_cls, "new"; -> *mut c_void), Ordering::Release);
        let workspace = msg!(cls("NSWorkspace"), "sharedWorkspace"; -> *mut c_void);
        let reduce = msg!(workspace, "accessibilityDisplayShouldReduceMotion"; -> u8) != 0;
        RENDER.with_borrow_mut(|r| {
            *r = Some(Render {
                cursors: HashMap::new(),
                timer: ptr::null_mut(),
                fast: false,
                link: ptr::null_mut(),
                link_window: ptr::null_mut(),
                active_window: ptr::null_mut(),
                last: Instant::now(),
                reduce,
                name: name.filter(|n| !n.is_empty()),
                stats: stats.then(|| (Instant::now(), 0, Duration::ZERO, Duration::ZERO)),
            });
        });

        let reader_state = Arc::clone(&state);
        drop(thread::Builder::new().name("computah-cursor-stdin".to_string()).spawn(move || {
            for line in io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                if let Ok(ev) = serde_json::from_str::<CursorEvent>(&line)
                    && let Ok(mut q) = reader_state.events.lock()
                {
                    if q.len() >= 128 {
                        q.pop_front();
                    }
                    q.push_back(ev);
                }
                wake_main();
            }
            reader_state.eof.store(true, Ordering::Release);
            wake_main();
            thread::sleep(Duration::from_millis(1500));
            std::process::exit(0);
        }));

        msg!(app, "run");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_origin_handles_primary_and_negative_y_external_displays() {
        assert_eq!(window_origin(100.0, 200.0, 1169.0, (-18.0, -18.0), 64.0), (82.0, 923.0));
        assert_eq!(window_origin(-1600.0, -1300.0, 1169.0, (-18.0, -18.0), 64.0), (-1618.0, 2423.0));
    }

    #[test]
    fn cursor_window_never_contains_its_own_point() {
        let (x, y, main_h, h) = (900.5, -700.25, 1169.0, 44.0);
        let off = (CURSOR_WINDOW_OFFSET, CURSOR_WINDOW_OFFSET);
        let (cx, cy) = window_origin(x, y, main_h, off, h);
        // Back to CG (top-left origin), as CGWindowList reports bounds; the hit test is inclusive.
        let (left, top) = (cx, main_h - (cy + h));
        assert!(left > x && top > y);
    }

    #[test]
    fn a_new_cursor_starts_near_its_target_on_the_same_display() {
        let display = CGRect { origin: CGPoint { x: -1600.0, y: 0.0 }, size: CGSize { width: 1600.0, height: 900.0 } };
        assert_eq!(first_position([-800.0, 400.0], display), [-940.0, 260.0]);
        assert_eq!(first_position([-1500.0, 400.0], display), [-1598.0, 260.0]);
        assert_eq!(first_position([-1597.0, 3.0], display), [-1457.0, 143.0]);
    }

    #[test]
    fn spring_settles_on_target_at_any_frame_rate() {
        let run = |dt: f64| {
            let (mut x, mut v) = (0.0, 0.0);
            let mut t = 0.0;
            while t < 0.3 {
                (x, v) = spring_step(x, v, 500.0, dt, GLIDE_RESPONSE_SECS);
                t += dt;
            }
            (x, v)
        };
        let (a, b) = (run(1.0 / 60.0), run(1.0 / 120.0));
        assert!((a.0 - b.0).abs() < 0.5, "{a:?} vs {b:?}");
        let (x, _) = (0..240).fold((0.0, 0.0), |(x, v), _| spring_step(x, v, 500.0, 1.0 / 120.0, GLIDE_RESPONSE_SECS));
        assert!((x - 500.0).abs() < 0.05);
        // Critically damped: never overshoots.
        let mut peak: f64 = 0.0;
        let _ = (0..240).fold((0.0, 0.0), |(x, v), _| {
            let s = spring_step(x, v, 500.0, 1.0 / 120.0, GLIDE_RESPONSE_SECS);
            peak = peak.max(s.0);
            s
        });
        assert!(peak <= 500.0 + 1e-9);
    }
}
