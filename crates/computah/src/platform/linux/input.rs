//! Action dispatch: AT-SPI2 semantic actions with live state read-back, and XTest pointer/keyboard
//! injection whose pressed buttons, modifiers, and temporary keymap entries are always released by RAII.

use std::collections::{HashSet, VecDeque};
use std::ffi::c_ulong;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use zbus::blocking::Connection;
use zbus::zvariant::OwnedObjectPath;

use super::atspi::{self, AtSpiRef, Obj, StateSet, call, state};
use super::x11::{DoneSignal, SelectionEvent, XConn, new_wake_pipe, stop_wake_thread};
use crate::driver::RevocationFence;
use crate::platform::planner::{drag_duration_secs, smootherstep};
use crate::policy::{is_password_node, is_sensitive_field_label, normalize_key_chord, plain_label};
use crate::protocol::{ActionKind, ActionTarget, MouseButton, Rect, ScrollDirection, TextSelectionMode};
use crate::receipt::{ActionEffect, ReadbackEvidence, RefusalCode, TextWant, text_readback};

const XK_SHIFT_L: u64 = 0xffe1;
const XK_SHIFT_R: u64 = 0xffe2;
const XK_CONTROL_L: u64 = 0xffe3;
const XK_ESCAPE: u64 = 0xff1b;
const CLICK_GAP: Duration = Duration::from_millis(40);
const KEY_GAP: Duration = Duration::from_millis(3);
const REMAP_SETTLE: Duration = Duration::from_millis(15);
/// Longer than GTK's 500 ms tooltip hover delay.
const TOOLTIP_SETTLE: Duration = Duration::from_millis(700);
const STATE_POLL: Duration = Duration::from_millis(40);
const STATE_DEADLINE: Duration = Duration::from_millis(1200);
const CLIPBOARD_READ_TIMEOUT: Duration = Duration::from_millis(300);
const CLIPBOARD_SERVE_TIMEOUT: Duration = Duration::from_millis(600);
const CLIPBOARD_POST_TRANSFER_GRACE: Duration = Duration::from_millis(60);
const MAX_CLIPBOARD_BACKUP_BYTES: usize = 4 * 1024 * 1024;
const MAX_CLIPBOARD_TARGETS_BYTES: usize = 256 * 1024;
const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_millis(250);
const SYNTHETIC_ESCAPE_WINDOW_MS: u64 = 250;
const ACTION_IFACE: &str = "org.a11y.atspi.Action";
const TEXT_READBACK_DEADLINE: Duration = Duration::from_millis(120);
const TEXT_READBACK_POLL: Duration = Duration::from_millis(30);
const REBIND_DEADLINE: Duration = Duration::from_millis(350);
const REBIND_MAX_NODES: usize = 600;
const REBIND_MAX_DEPTH: usize = 24;
const REBIND_MAX_DISTANCE_LABELED_PX: f64 = 120.0;
const REBIND_MAX_DISTANCE_UNLABELED_PX: f64 = 24.0;

/// Coordinates self-originated synthetic `PressKey("escape")` injection with the non-grabbing
/// Escape abort monitor so synthetic Escape never self-aborts while physical/other-client Escape
/// triggers immediate foreground revocation.
pub(super) struct SelfEscapeGate {
    epoch: Instant,
    active_count: AtomicU32,
    expected_synthetic: AtomicU32,
    last_synthetic_ms: AtomicU64,
}

impl Default for SelfEscapeGate {
    fn default() -> Self {
        Self {
            epoch: Instant::now(),
            active_count: AtomicU32::new(0),
            expected_synthetic: AtomicU32::new(0),
            last_synthetic_ms: AtomicU64::new(0),
        }
    }
}

pub(super) struct SyntheticEscapeGuard<'a> {
    gate: &'a SelfEscapeGate,
}

impl Drop for SyntheticEscapeGuard<'_> {
    fn drop(&mut self) {
        self.gate.last_synthetic_ms.store(self.gate.now_ms(), Ordering::Release);
        self.gate.active_count.fetch_sub(1, Ordering::AcqRel);
    }
}

impl SelfEscapeGate {
    fn now_ms(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX).max(1)
    }

    pub(super) fn begin_synthetic_escape(&self) -> SyntheticEscapeGuard<'_> {
        self.active_count.fetch_add(1, Ordering::AcqRel);
        self.last_synthetic_ms.store(self.now_ms(), Ordering::Release);
        self.expected_synthetic.fetch_add(1, Ordering::AcqRel);
        SyntheticEscapeGuard { gate: self }
    }

    /// Consume one expected synthetic Escape press observed via `XI_RawKeyPress`.
    /// Returns `true` if the press matches our own in-flight synthetic Escape (suppress abort),
    /// or `false` if it originated from a user or external client (trigger abort!).
    pub(super) fn consume_raw_escape(&self) -> bool {
        let active = self.active_count.load(Ordering::Acquire) > 0;
        let last = self.last_synthetic_ms.load(Ordering::Acquire);
        let age_ok = last != 0 && self.now_ms().saturating_sub(last) <= SYNTHETIC_ESCAPE_WINDOW_MS;
        if !active && !age_ok {
            self.expected_synthetic.store(0, Ordering::Release);
            return false;
        }
        let mut cur = self.expected_synthetic.load(Ordering::Acquire);
        while cur > 0 {
            match self.expected_synthetic.compare_exchange_weak(cur, cur - 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return true,
                Err(next) => cur = next,
            }
        }
        active
    }

    /// Suppression check for the `XQueryKeymap` polling fallback when XInput2 is unavailable.
    pub(super) fn is_poll_suppressed(&self) -> bool {
        if self.active_count.load(Ordering::Acquire) > 0 {
            return true;
        }
        let last = self.last_synthetic_ms.load(Ordering::Acquire);
        last != 0 && self.now_ms().saturating_sub(last) <= 100
    }
}

/// Which AT-SPI2 state `set_checked` / `set_expanded` drives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stateful {
    Checked,
    Expanded,
}

fn refused(code: RefusalCode, reason: impl Into<String>) -> ActionEffect {
    ActionEffect::refused(code, reason)
}

// ---------------------------------------------------------------------------------------------
// Keysym mapping
// ---------------------------------------------------------------------------------------------

/// X11 keysym of a canonical policy modifier (`ctrl`, `alt`, `shift`, `cmd`).
#[must_use]
pub fn modifier_keysym(canonical: &str) -> Option<u64> {
    match canonical {
        "ctrl" => Some(0xffe3),
        "alt" => Some(0xffe9),
        "shift" => Some(XK_SHIFT_L),
        "cmd" => Some(0xffeb),
        _ => None,
    }
}

/// X11 keysym of a normalized policy key name (letters, digits, ANSI punctuation, navigation, editing, F1-F12).
#[must_use]
pub fn key_keysym(key: &str) -> Option<u64> {
    if let [b] = key.as_bytes()
        && (b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'=' | b'[' | b']' | b'\\' | b';' | b'\'' | b',' | b'.' | b'/' | b'`'))
    {
        return Some(u64::from(b.to_ascii_lowercase()));
    }
    let sym = match key {
        "return" => 0xff0d,
        "tab" => 0xff09,
        "escape" => 0xff1b,
        "space" => 0x20,
        "backspace" => 0xff08,
        "delete" => 0xffff,
        "left" => 0xff51,
        "up" => 0xff52,
        "right" => 0xff53,
        "down" => 0xff54,
        "home" => 0xff50,
        "end" => 0xff57,
        "pageup" => 0xff55,
        "pagedown" => 0xff56,
        f => {
            let n: u64 = f.strip_prefix('f')?.parse().ok()?;
            if !(1..=12).contains(&n) {
                return None;
            }
            0xffbe + n - 1
        }
    };
    Some(sym)
}

/// Normalize `chord` through policy and map it to `(modifier keysyms, key keysym)`.
pub fn chord_keysyms(chord: &str) -> Result<(Vec<u64>, u64), String> {
    let normalized = normalize_key_chord(chord)?;
    let mut parts: Vec<&str> = normalized.split('+').collect();
    let key = parts.pop().ok_or("empty key chord")?;
    let mods = parts
        .iter()
        .map(|m| modifier_keysym(m).ok_or_else(|| format!("modifier \"{m}\" has no X11 keysym")))
        .collect::<Result<Vec<_>, _>>()?;
    let sym = key_keysym(key).ok_or_else(|| format!("key \"{key}\" is not dispatchable on X11"))?;
    Ok((mods, sym))
}

/// Compute the full list of modifier keycodes for a chord, automatically including `shift_code`
/// when the base key requires Shift on the active keyboard layout (without duplicating Shift).
pub fn resolve_chord_modifiers(mod_codes: &[u8], shift_code: u8, needs_shift: bool) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(mod_codes.len() + usize::from(needs_shift));
    for &code in mod_codes {
        if !out.contains(&code) {
            out.push(code);
        }
    }
    if needs_shift {
        if shift_code == 0 {
            return Err("keyboard has no Shift keycode for shifted chord".to_string());
        }
        if !out.contains(&shift_code) {
            out.push(shift_code);
        }
    }
    Ok(out)
}

/// Resolve whether `sym` matches `active_group`'s unshifted (`Some(false)`) or shifted (`Some(true)`)
/// level inside a flat `XGetKeyboardMapping` keysym slice (`[g0_l0, g0_l1, g1_l0, g1_l1, ...]`).
#[must_use]
pub fn resolve_keysym_in_levels(sym: u64, active_group: u8, syms: &[u64]) -> Option<bool> {
    let base = usize::from(active_group) * 2;
    let l0 = syms.get(base).copied().unwrap_or(0);
    let l1 = syms.get(base + 1).copied().unwrap_or(0);
    if l0 == sym {
        return Some(false);
    }
    if l1 == sym {
        return Some(true);
    }
    if (u64::from(b'A')..=u64::from(b'Z')).contains(&sym) && l0 == sym + 32 && l1 == 0 {
        // Standard X11 implicit-case mapping: a single lowercase ASCII keysym shifts to uppercase.
        return Some(true);
    }
    // If the active group slot is unpopulated (`0, 0`), X11 falls back to group 0.
    if active_group != 0 && l0 == 0 && l1 == 0 {
        return resolve_keysym_in_levels(sym, 0, syms);
    }
    None
}

/// True when every advertised X11 `CLIPBOARD` target is plain text or standard selection metadata,
/// meaning we can snapshot and losslessly restore the user's clipboard after foreground paste.
/// Any rich/binary format (images, HTML, file URI lists, custom MIME types) fails closed (`false`).
#[must_use]
pub fn is_restorable_clipboard_targets(target_names: &[&str]) -> bool {
    if target_names.is_empty() {
        return false;
    }
    let mut has_text = false;
    for &name in target_names {
        let lower = name.trim().to_ascii_lowercase();
        let is_meta =
            matches!(lower.as_str(), "targets" | "timestamp" | "multiple" | "save_targets" | "delete" | "atom");
        let is_text = matches!(
            lower.as_str(),
            "utf8_string"
                | "string"
                | "text"
                | "compound_text"
                | "text/plain"
                | "text/plain;charset=utf-8"
                | "text/plain;charset=utf8"
                | "text/plain;charset=us-ascii"
                | "text/plain;charset=iso-8859-1"
        );
        if is_text {
            has_text = true;
        } else if !is_meta {
            return false;
        }
    }
    has_text
}

/// Keysym for one typed character: Latin-1 keysyms equal their code point; everything else uses the
/// X11 Unicode keysym range `0x01000000 | codepoint`.
#[must_use]
pub fn char_keysym(c: char) -> u64 {
    match c {
        '\n' | '\r' => 0xff0d,
        '\t' => 0xff09,
        ' '..='~' | '\u{a0}'..='\u{ff}' => u64::from(u32::from(c)),
        _ => 0x0100_0000 | u64::from(u32::from(c)),
    }
}

// ---------------------------------------------------------------------------------------------
// AT-SPI2 semantic dispatch
// ---------------------------------------------------------------------------------------------

/// True when an AT-SPI2 node's live state set permits editable text writes (`STATE_EDITABLE`
/// present and `STATE_READ_ONLY` absent). Gecko, GTK3, and Qt expose `EditableText` on read-only
/// or static nodes that silently return `true` while mutating nothing.
#[must_use]
pub fn editable_state_allows_write(st: StateSet) -> bool {
    st.has(state::EDITABLE) && !st.has(state::READ_ONLY)
}

/// Background `InsertText` offset when no selection is active. A caret is a real insertion point
/// only on a focused field or where `select_text` placed it; an unfocused field's caret is a toolkit
/// artifact (GTK3 parks it at 0 after a programmatic `set_text`), so typing there appends at `end`.
#[must_use]
pub fn background_insert_offset(focused: bool, live_caret: Option<i32>, placed_caret: Option<i32>, end: i32) -> i32 {
    match live_caret.filter(|c| (0..=end).contains(c)) {
        Some(c) if focused || placed_caret == Some(c) => c,
        _ => end,
    }
}

/// `before` with `text` inserted at `offset` (Unicode scalars, or UTF-16 units when `utf16`).
#[must_use]
pub fn splice_at_offset(before: &str, offset: i32, utf16: bool, text: &str) -> Option<String> {
    let want = usize::try_from(offset).ok()?;
    let mut units = 0usize;
    for (byte, c) in before.char_indices() {
        if units == want {
            return Some(format!("{}{text}{}", &before[..byte], &before[byte..]));
        }
        units += if utf16 { c.len_utf16() } else { 1 };
    }
    (units == want).then(|| format!("{before}{text}"))
}

/// Carets `select_text` placed (keyed by AT-SPI2 bus + path), so background typing honors them.
fn placed_carets() -> &'static Mutex<std::collections::HashMap<(String, String), i32>> {
    static MAP: std::sync::OnceLock<Mutex<std::collections::HashMap<(String, String), i32>>> =
        std::sync::OnceLock::new();
    MAP.get_or_init(Default::default)
}

fn set_placed_caret(o: &Obj, caret: Option<i32>) {
    if let Ok(mut m) = placed_carets().lock() {
        let key = (o.bus.clone(), o.path.clone());
        match caret {
            Some(c) => m.insert(key, c),
            None => m.remove(&key),
        };
    }
}

/// True when a live AT-SPI2 role is compatible with an expected cached role during stale-element rebind.
#[must_use]
pub fn roles_compatible_for_rebind(expected: &str, live: &str) -> bool {
    let a = expected.trim().to_ascii_lowercase();
    let b = live.trim().to_ascii_lowercase();
    if a.is_empty() || b.is_empty() {
        return false;
    }
    a == b || matches!((a.as_str(), b.as_str()), ("entry", "text") | ("text", "entry"))
}

/// Euclidean distance in logical pixels between two valid positive-area rectangles' centers.
#[must_use]
pub fn rebind_bounds_distance(expected: Rect, candidate: Rect) -> Option<f64> {
    if expected.width <= 0.0
        || expected.height <= 0.0
        || candidate.width <= 0.0
        || candidate.height <= 0.0
    {
        return None;
    }
    let (ex, ey) = expected.center();
    let (cx, cy) = candidate.center();
    if !ex.is_finite() || !ey.is_finite() || !cx.is_finite() || !cy.is_finite() {
        return None;
    }
    Some((ex - cx).hypot(ey - cy))
}

/// Pure candidate metadata used to select a unique safe stale-element rebind match.
#[derive(Debug, Clone, PartialEq)]
pub struct RebindCandidate {
    pub role: String,
    pub label: String,
    pub bounds: Option<Rect>,
}

/// Select the unique best candidate matching `(expected_role, expected_label, expected_bounds)`.
/// Fails closed (`None`) on role mismatch, excessive distance, or ambiguous ties.
#[must_use]
pub fn pick_best_rebind_candidate(
    expected_role: &str,
    expected_label: &str,
    expected_bounds: Option<Rect>,
    candidates: &[RebindCandidate],
) -> Option<usize> {
    let want_label = expected_label.trim();
    let mut scored: Vec<(usize, f64)> = Vec::new();
    for (idx, cand) in candidates.iter().enumerate() {
        if !roles_compatible_for_rebind(expected_role, &cand.role) {
            continue;
        }
        let dist = if !want_label.is_empty() {
            if !cand.label.trim().eq_ignore_ascii_case(want_label) {
                continue;
            }
            match (expected_bounds, cand.bounds) {
                (Some(eb), Some(cb)) => {
                    let Some(d) = rebind_bounds_distance(eb, cb) else { continue };
                    if d > REBIND_MAX_DISTANCE_LABELED_PX {
                        continue;
                    }
                    d
                }
                _ => 0.0,
            }
        } else {
            let (Some(eb), Some(cb)) = (expected_bounds, cand.bounds) else {
                continue;
            };
            let Some(d) = rebind_bounds_distance(eb, cb) else { continue };
            if d > REBIND_MAX_DISTANCE_UNLABELED_PX {
                continue;
            }
            d
        };
        scored.push((idx, dist));
    }
    if scored.is_empty() {
        return None;
    }
    scored.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    if scored.len() >= 2 && (scored[1].1 - scored[0].1).abs() < 1.0 {
        // Ambiguous tie at identical proximity: fail closed rather than acting on the wrong control.
        return None;
    }
    Some(scored[0].0)
}

/// Dispatch-time re-check of the live node: requires a LIVE numeric `GetRole` response (failing
/// closed if `GetRole` fails or returns `ROLE_PASSWORD_TEXT` / any password role), rejects
/// `DEFUNCT`/`STALE` nodes, requires `ENABLED|SENSITIVE`, and refuses sensitive labels on editable targets.
fn live_guard(conn: &Connection, o: &Obj, editable: bool) -> Result<(String, StateSet), ActionEffect> {
    let (role_id, role) = atspi::live_role(conn, o)
        .ok_or_else(|| refused(RefusalCode::StaleElement, "target AT-SPI2 node failed live GetRole verification"))?;
    if role_id == atspi::ROLE_PASSWORD_TEXT || is_password_node(&role, false) {
        return Err(refused(RefusalCode::PasswordField, "target AT-SPI2 node is a password field at dispatch time"));
    }
    let st = atspi::states(conn, o)
        .ok_or_else(|| refused(RefusalCode::StaleElement, "target AT-SPI2 node no longer answers GetState"))?;
    if st.has(state::DEFUNCT)
        || st.has(state::STALE)
        || st.0 == 0
        || (!st.has(state::VISIBLE) && !st.has(state::SHOWING) && atspi::parent(conn, o).is_none())
    {
        return Err(refused(RefusalCode::StaleElement, "target AT-SPI2 node is defunct, detached, or stale"));
    }
    if !(st.has(state::ENABLED) || st.has(state::SENSITIVE)) {
        return Err(refused(RefusalCode::InvalidAction, "target AT-SPI2 node is disabled"));
    }
    if editable && atspi::name(conn, o).is_some_and(|n| is_sensitive_field_label(&n)) {
        return Err(refused(RefusalCode::SensitiveField, "editable target is labelled as a payment/OTP/secret field"));
    }
    Ok((role, st))
}

fn has_selectable_parent(conn: &Connection, o: &Obj, role: &str, st: StateSet) -> bool {
    if !(st.has(state::SELECTABLE) || atspi::is_selectable_item_role(role)) {
        return false;
    }
    let Some(parent) = atspi::parent(conn, o) else {
        return false;
    };
    if atspi::interfaces(conn, &parent).iter().any(|i| i.ends_with(".Selection")) {
        return true;
    }
    let parent_role = atspi::role_name(conn, &parent);
    matches!(parent_role.as_str(), "menu" | "popup menu")
        && atspi::parent(conn, &parent)
            .is_some_and(|gp| atspi::interfaces(conn, &gp).iter().any(|i| i.ends_with(".Selection")))
}

fn build_live_atspi_ref(
    conn: &Connection,
    o: &Obj,
    role: String,
    label: String,
    bounds: Option<Rect>,
) -> AtSpiRef {
    let ifaces = atspi::interfaces(conn, o);
    let has = |suffix: &str| ifaces.iter().any(|i| i.ends_with(suffix));
    let st = atspi::states(conn, o).unwrap_or_default();
    let supports_action = has(".Action") || has_selectable_parent(conn, o, &role, st);
    AtSpiRef {
        obj: o.clone(),
        role,
        label,
        bounds,
        is_password: false,
        sheet_cell: false,
        supports_action,
        supports_editable: has(".EditableText"),
    }
}

/// Safely rebind a stale cached AT-SPI2 element path within its verified window by
/// `(role, name, bounds proximity)`, verifying PID ownership and live non-password/non-secret
/// invariants before returning a fresh `AtSpiRef`.
#[allow(clippy::too_many_arguments, reason = "internal verified stale-element rebind parameters")]
pub(super) fn rebind_stale_atspi_element(
    conn: &Connection,
    win: &Obj,
    expected_pid: u32,
    stale: &AtSpiRef,
    expected_role: &str,
    expected_label: &str,
    expected_bounds: Option<Rect>,
    editable: bool,
) -> Option<AtSpiRef> {
    if stale.is_password
        || is_password_node(expected_role, false)
        || (editable && is_sensitive_field_label(expected_label))
    {
        return None;
    }
    if atspi::bus_pid(conn, &win.bus) != Some(expected_pid) {
        return None;
    }
    let deadline = Instant::now() + REBIND_DEADLINE;
    let want_label = expected_label.trim();
    // A web page in a helper process has its own connection: search the window's and the stale element's, no others.
    let same_side = |bus: &str| bus == win.bus || bus == stale.obj.bus;

    let inspect_live = |cand: &Obj| -> Option<(String, String, Option<Rect>)> {
        if !same_side(&cand.bus) {
            return None;
        }
        let (live_role, st) = live_guard(conn, cand, editable).ok()?;
        if editable && stale.supports_editable && !editable_state_allows_write(st) {
            return None;
        }
        if !roles_compatible_for_rebind(expected_role, &live_role) {
            return None;
        }
        let live_label = atspi::name(conn, cand).map(|s| plain_label(&s, 120)).unwrap_or_default();
        if !want_label.is_empty() && !live_label.trim().eq_ignore_ascii_case(want_label) {
            return None;
        }
        let live_bounds = atspi::extents(conn, cand);
        Some((live_role, live_label, live_bounds))
    };

    // Fast path: point hit-test descent from `win` at the cached element's center.
    if let Some(exp_b) = expected_bounds {
        let (cx, cy) = exp_b.center();
        if cx.is_finite() && cy.is_finite() {
            let (ix, iy) = (cx.round() as i32, cy.round() as i32);
            let mut cur = win.clone();
            let mut seen_path = HashSet::new();
            for _ in 0..16 {
                if Instant::now() >= deadline || !seen_path.insert((cur.bus.clone(), cur.path.clone())) {
                    break;
                }
                if let Some((live_role, live_label, live_bounds)) = inspect_live(&cur) {
                    let cand_meta = RebindCandidate {
                        role: live_role.clone(),
                        label: live_label.clone(),
                        bounds: live_bounds,
                    };
                    if pick_best_rebind_candidate(expected_role, expected_label, expected_bounds, &[cand_meta]).is_some()
                    {
                        return Some(build_live_atspi_ref(conn, &cur, live_role, live_label, live_bounds));
                    }
                }
                let Some((bus, path)) = call::<(String, OwnedObjectPath)>(
                    conn,
                    &cur,
                    "org.a11y.atspi.Component",
                    "GetAccessibleAtPoint",
                    &(ix, iy, 0u32),
                ) else {
                    break;
                };
                let p = path.as_str();
                if bus.is_empty() || p.is_empty() || p == "/org/a11y/atspi/null" || !same_side(&bus) {
                    break;
                }
                cur = Obj::new(bus, p);
            }
        }
    }

    // Bounded BFS fallback within `win` to handle shifted layout positions in dynamic DOM/React trees.
    let mut queue = VecDeque::from([(win.clone(), 0usize)]);
    let mut visited: HashSet<(String, String)> = HashSet::new();
    let mut budget = REBIND_MAX_NODES;
    let mut matches: Vec<(Obj, RebindCandidate)> = Vec::new();
    let want_menu = expected_role.to_ascii_lowercase().contains("menu");

    while let Some((node, depth)) = queue.pop_front() {
        if budget == 0 || Instant::now() >= deadline {
            break;
        }
        if !visited.insert((node.bus.clone(), node.path.clone())) {
            continue;
        }
        budget -= 1;

        if let Some((live_role, live_label, live_bounds)) = inspect_live(&node) {
            matches.push((node.clone(), RebindCandidate { role: live_role, label: live_label, bounds: live_bounds }));
        }

        if depth >= REBIND_MAX_DEPTH || Instant::now() >= deadline {
            continue;
        }
        let role = atspi::try_role_name(conn, &node).unwrap_or_default();
        if !want_menu && role == "menu bar" {
            continue;
        }
        let st = atspi::states(conn, &node).unwrap_or_default();
        if st.has(state::MANAGES_DESCENDANTS) {
            continue;
        }
        for child in atspi::children(conn, &node) {
            if same_side(&child.bus) && !visited.contains(&(child.bus.clone(), child.path.clone())) {
                queue.push_back((child, depth + 1));
            }
        }
    }

    let metas: Vec<RebindCandidate> = matches.iter().map(|(_, m)| m.clone()).collect();
    let best_idx = pick_best_rebind_candidate(expected_role, expected_label, expected_bounds, &metas)?;
    let (obj, meta) = &matches[best_idx];
    Some(build_live_atspi_ref(conn, obj, meta.role.clone(), meta.label.clone(), meta.bounds))
}

/// Verify `cached` is still live or safely rebind it within `win` ONLY when `live_guard` fails
/// with `StaleElement`. Never bypasses `PasswordField`, `SensitiveField`, or `InvalidAction`.
#[allow(clippy::too_many_arguments, reason = "verified live-check + stale-element rebind entry point")]
pub(super) fn resolve_live_or_rebind(
    conn: &Connection,
    win: &Obj,
    pid: u32,
    cached: &AtSpiRef,
    expected_role: &str,
    expected_label: &str,
    expected_bounds: Option<Rect>,
    editable: bool,
) -> Result<AtSpiRef, ActionEffect> {
    match live_guard(conn, &cached.obj, editable) {
        Ok(_) => Ok(cached.clone()),
        Err(eff) if !cached.sheet_cell && eff.refusal_code() == Some(RefusalCode::StaleElement) => {
            rebind_stale_atspi_element(conn, win, pid, cached, expected_role, expected_label, expected_bounds, editable)
                .ok_or(eff)
        }
        Err(eff) => Err(eff),
    }
}

/// Whether `item` is a GTK command that opens a dialog. An app that waits for it in `gtk_dialog_run` answers no accessibility
/// call until it closes, so in the background nothing could read or close it. LibreOffice draws with GTK but keeps answering.
pub(super) fn opens_gtk_dialog(conn: &Connection, app_id: &str, item: &Obj, label: &str) -> bool {
    (label.ends_with('…') || label.ends_with("..."))
        && app_id != super::identity::LIBREOFFICE_APP_ID
        && atspi::prop::<String>(conn, &Obj::new(&item.bus, atspi::ROOT_PATH), "org.a11y.atspi.Application", "ToolkitName").as_deref()
            == Some("gtk")
}

pub(super) fn gtk_dialog_refused() -> ActionEffect {
    let reason = "a GTK dialog can block accessibility; use foreground() and its shortcut or visible button";
    refused(RefusalCode::BackgroundUnavailable, reason)
}

pub(super) fn invoke_menu(
    conn: &Connection, root: &Obj, path: &[String], ctx: &crate::driver::ActionContext<'_>, allow_popup: bool,
) -> Result<ActionEffect, ActionEffect> {
    use crate::platform::menu::{invalid, linux_item, resolve};
    let deadline = Instant::now() + Duration::from_secs(3);
    let stale = || refused(RefusalCode::StaleElement, "Could not verify the complete AT-SPI menu level");
    let (kind, states) = live_guard(conn, root, false)?;
    if ctx.resolved_element.is_none_or(|el| el.role != kind)
        || (kind != "menu bar" && !states.has(state::SHOWING)) {
        return Err(stale());
    }
    let children = |parent: &Obj, _| {
        ctx.fence.check()?;
        let (kids, clipped) = atspi::children_bounded(conn, parent);
        if clipped { return Err(stale()); }
        let mut items = Vec::new();
        for child in kids {
            if child.bus != root.bus || Instant::now() >= deadline { return Err(stale()); }
            let (_, role) = atspi::live_role(conn, &child).ok_or_else(stale)?;
            if linux_item(&role) {
                let label = option_label(conn, &child).ok_or_else(stale)?;
                items.push((label, child));
            }
        }
        Ok(items)
    };
    let (label, item) = resolve(root.clone(), path, ctx.delivery_mode, children, |item, label, leaf| {
        let (role, st) = live_guard(conn, item, false)?;
        if !linux_item(&role) || option_label(conn, item).as_deref() != Some(label) { return Err(stale()); }
        if !st.has(state::ENABLED) { return Err(invalid(format!("Disabled menu item {label:?}"))); }
        if leaf && (role == "menu" || st.has(state::EXPANDABLE)) {
            return Err(invalid("The path ends at a submenu. Specify its command."));
        }
        if leaf && !allow_popup && opens_gtk_dialog(conn, &ctx.lease.app.app_id, item, label) {
            return Err(gtk_dialog_refused());
        }
        Ok(())
    })?;
    let index = action_index(conn, &item, &["activate", "click", "press", "toggle", "select"])
        .ok_or_else(|| invalid("No native menu action is available"))?;
    if let Some(keys) = call::<String>(conn, &item, ACTION_IFACE, "GetKeyBinding", &(index,)) {
        for chord in keys.split(';') {
            let chord = chord.replace('<', "").replace('>', "+");
            if let Some(reason) = crate::policy::blocked_menu_item_reason_in_mode("menu_item", "", Some(&chord), ctx.delivery_mode) {
                return Err(refused(RefusalCode::BlockedKeyChord, reason));
            }
        }
    }
    let (role, st) = live_guard(conn, &item, false)?;
    if !linux_item(&role) || !st.has(state::ENABLED) || option_label(conn, &item).as_ref() != Some(&label) {
        return Err(stale());
    }
    ctx.fence.check()?;
    match call::<bool>(conn, &item, ACTION_IFACE, "DoAction", &(index,)) {
        Some(true) => Ok(ActionEffect::unverifiable("AT-SPI menu action dispatched")),
        Some(false) => Err(invalid("AT-SPI refused the menu action")),
        None => Ok(ActionEffect::unverifiable("No AT-SPI reply. Inspect state before retrying.")),
    }
}

pub(super) fn action_index(conn: &Connection, o: &Obj, wanted: &[&str]) -> Option<i32> {
    let names = atspi::action_names(conn, o);
    wanted.iter().find_map(|w| names.iter().position(|n| n.eq_ignore_ascii_case(w))).and_then(|i| i32::try_from(i).ok())
}

pub(super) fn do_action(conn: &Connection, o: &Obj, index: i32, fence: &RevocationFence) -> Result<bool, ActionEffect> {
    fence.check()?;
    call::<bool>(conn, o, ACTION_IFACE, "DoAction", &(index,))
        .ok_or_else(|| refused(RefusalCode::BackgroundUnavailable, format!("AT-SPI2 DoAction({index}) failed")))
}

/// Poll live state until `pred` holds or the deadline passes (toolkits often apply actions on idle).
fn poll_state(conn: &Connection, o: &Obj, pred: impl Fn(StateSet) -> bool) -> Option<StateSet> {
    let deadline = Instant::now() + STATE_DEADLINE;
    loop {
        let st = atspi::states(conn, o);
        if st.is_some_and(&pred) || Instant::now() >= deadline {
            return st;
        }
        thread::sleep(STATE_POLL);
    }
}

/// Read an option/menu-item's visible label, falling back to its first child `label`/`static`
/// node when the menu item itself exposes an empty `Name` (e.g. custom GTK3 `GtkMenuItem`
/// wrapping a `GtkLabel`).
fn option_label(conn: &Connection, o: &Obj) -> Option<String> {
    if let Some(name) = atspi::name(conn, o) {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    for child in atspi::children(conn, o).into_iter().take(4) {
        let role = atspi::role_name(conn, &child);
        if matches!(role.as_str(), "label" | "static" | "text")
            && let Some(name) = atspi::name(conn, &child)
        {
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn selected_child(conn: &Connection, parent: &Obj) -> Option<Obj> {
    let (bus, path): (String, OwnedObjectPath) =
        call(conn, parent, "org.a11y.atspi.Selection", "GetSelectedChild", &(0_i32,))?;
    let path = path.as_str();
    (!bus.is_empty() && !path.is_empty() && path != "/org/a11y/atspi/null").then(|| Obj::new(bus, path))
}

fn selected_child_label(conn: &Connection, parent: &Obj) -> Option<String> {
    option_label(conn, &selected_child(conn, parent)?)
}

/// Check whether `combo` (or its `Selection` / child entry / toggle-button display) currently
/// reflects `label`, without calling `Text.GetText` on nodes that do not expose `.Text`
/// (avoiding GTK3 `ATK_IS_TEXT` critical assertions).
fn combo_selection_matches(
    conn: &Connection,
    combo: &Obj,
    sel_target: &Obj,
    opt_obj: &Obj,
    label: &str,
    combo_has_text: bool,
    sel_has_selection: bool,
) -> bool {
    if sel_has_selection
        && selected_child_label(conn, sel_target).is_some_and(|n| n.eq_ignore_ascii_case(label))
    {
        return true;
    }
    if sel_target != combo && atspi::states(conn, opt_obj).is_some_and(|st| st.has(state::SELECTED)) {
        return true;
    }
    if combo_has_text
        && read_text(conn, combo).as_deref().is_some_and(|t| t.trim().eq_ignore_ascii_case(label))
    {
        return true;
    }
    if atspi::name(conn, combo).as_deref().is_some_and(|n| n.trim().eq_ignore_ascii_case(label)) {
        return true;
    }
    for child in atspi::children(conn, combo).into_iter().take(4) {
        let role = atspi::role_name(conn, &child);
        if matches!(role.as_str(), "text" | "entry") {
            if read_text_if_supported(conn, &child).as_deref().is_some_and(|t| t.trim().eq_ignore_ascii_case(label)) {
                return true;
            }
        } else if matches!(role.as_str(), "toggle button" | "push button" | "label")
            && atspi::name(conn, &child).as_deref().is_some_and(|n| n.trim().eq_ignore_ascii_case(label))
        {
            return true;
        }
    }
    false
}

fn confirm_combo_selection(
    conn: &Connection,
    targets: (&Obj, &Obj, &Obj),
    label: &str,
    element_id: u32,
    expected_value: String,
    fallback_reason: String,
) -> ActionEffect {
    let (combo, sel_target, opt_obj) = targets;
    let combo_has_text = atspi::interfaces(conn, combo).iter().any(|i| i.ends_with(".Text"));
    let sel_has_selection = atspi::interfaces(conn, sel_target).iter().any(|i| i.ends_with(".Selection"));
    let deadline = Instant::now() + Duration::from_millis(120);
    loop {
        if combo_selection_matches(conn, combo, sel_target, opt_obj, label, combo_has_text, sel_has_selection) {
            return ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
                element_id,
                observed_value: label.to_string(),
                expected_value: Some(expected_value),
            });
        }
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    ActionEffect::unverifiable(fallback_reason)
}

/// Roles whose default `DoAction(0)` pops open a focus-grabbing X11 override-redirect menu
/// (e.g. GTK3 `GtkComboBox` calls `gtk_combo_box_popup()` -> `gdk_seat_grab()`, sending `FocusOut`
/// to the user's focused foreground window). Refused on default background clicks in favor of
/// `select(comboBoxRef, value)` or `click(menuItemRef)`.
#[must_use]
pub fn is_background_popup_trigger_role(role: &str) -> bool {
    matches!(role.trim().to_ascii_lowercase().as_str(), "combo box")
}

/// Priority-ordered default click action names across GTK, Qt, LibreOffice, and Chromium/Electron.
/// Excludes `"showContextMenu"` so primary clicks never accidentally open a focus-grabbing context menu.
#[must_use]
pub fn default_click_action_priority() -> &'static [&'static str] {
    &[
        "click",
        "press",
        "activate",
        "select",
        "toggle",
        "check",
        "uncheck",
        "jump",
        "clickancestor",
        "dodefault",
        "open",
    ]
}

fn is_context_menu_action(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(lower.as_str(), "showcontextmenu" | "show context menu" | "contextmenu" | "context menu")
}

fn has_clickable_action(conn: &Connection, o: &Obj) -> bool {
    if !atspi::interfaces(conn, o).iter().any(|i| i.ends_with(".Action")) {
        return false;
    }
    let names = atspi::action_names(conn, o);
    if names.is_empty() {
        return true;
    }
    names.iter().any(|n| !is_context_menu_action(n))
}

/// For a GTK3 `GtkComboBox` child (`combo box` -> `menu`/`popup menu` -> `menu item`) or any
/// selectable item inside a `Selection`-capable container (`list`, `list box`, `page tab list`,
/// `tree`, `table`, `combo box`), select its sibling index via `org.a11y.atspi.Selection.SelectChild`
/// directly in background mode without opening a focus-stealing popup menu.
fn try_select_combo_menu_item(
    conn: &Connection,
    item: &Obj,
    element_id: u32,
    fence: &RevocationFence,
) -> Option<ActionEffect> {
    let parent = atspi::parent(conn, item)?;
    let parent_role = atspi::role_name(conn, &parent);
    let (holder, sel_target, combo_root) = if matches!(parent_role.as_str(), "menu" | "popup menu") {
        let gp = atspi::parent(conn, &parent)?;
        if atspi::role_name(conn, &gp) != "combo box" {
            return None;
        }
        (parent, gp.clone(), gp)
    } else if parent_role == "combo box" {
        (parent.clone(), parent.clone(), parent)
    } else if matches!(
        parent_role.as_str(),
        "list" | "list box" | "page tab list" | "tree" | "tree table" | "table"
    ) {
        let root = atspi::parent(conn, &parent)
            .filter(|gp| atspi::role_name(conn, gp) == "combo box")
            .unwrap_or_else(|| parent.clone());
        (parent.clone(), parent, root)
    } else {
        return None;
    };
    if !atspi::interfaces(conn, &sel_target).iter().any(|i| i.ends_with(".Selection")) {
        return None;
    }
    let siblings = atspi::children(conn, &holder);
    let idx = siblings.iter().position(|c| c == item).and_then(|i| i32::try_from(i).ok())?;
    let label = option_label(conn, item).unwrap_or_default();
    if let Err(eff) = fence.check() {
        return Some(eff);
    }
    let ok = call::<bool>(conn, &sel_target, "org.a11y.atspi.Selection", "SelectChild", &(idx,)).unwrap_or(false);
    if !ok {
        // GTK3 `gtk_combo_box_accessible_add_selection` returns FALSE when `idx` is already active.
        if !label.is_empty()
            && (selected_child_label(conn, &sel_target).is_some_and(|cur| cur.eq_ignore_ascii_case(&label))
                || atspi::states(conn, item).is_some_and(|st| st.has(state::SELECTED)))
        {
            return Some(ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
                element_id,
                observed_value: label.clone(),
                expected_value: Some(label),
            }));
        }
        return None;
    }
    if !label.is_empty() {
        return Some(confirm_combo_selection(
            conn,
            (&combo_root, &sel_target, item),
            &label,
            element_id,
            label.clone(),
            "AT-SPI2 Selection.SelectChild succeeded in background".to_string(),
        ));
    }
    Some(ActionEffect::unverifiable("AT-SPI2 Selection.SelectChild succeeded in background"))
}

/// True when an AT-SPI2 role marks a web engine document root (`document web` / `document frame`).
#[must_use]
pub fn is_web_document_role(role: &str) -> bool {
    matches!(role.trim().to_ascii_lowercase().as_str(), "document web" | "document frame")
}

fn has_specific_clickable_action(conn: &Connection, o: &Obj) -> bool {
    if !atspi::interfaces(conn, o).iter().any(|i| i.ends_with(".Action")) {
        return false;
    }
    let names = atspi::action_names(conn, o);
    names.iter().any(|n| {
        let lower = n.trim().to_ascii_lowercase();
        !lower.is_empty() && !is_context_menu_action(&lower) && lower != "dodefault"
    })
}

/// Bounded BFS below `win` locating `document web` / `document frame` roots (used when Electron's
/// outer Views panels stop `win.GetAccessibleAtPoint` before reaching the Chromium web document).
fn find_web_documents_in_window(conn: &Connection, win: &Obj, max_docs: usize) -> Vec<Obj> {
    let deadline = Instant::now() + Duration::from_millis(180);
    let mut queue = VecDeque::from([(win.clone(), 0usize)]);
    let mut visited = HashSet::new();
    let mut budget = 300usize;
    let mut docs = Vec::new();
    while let Some((node, depth)) = queue.pop_front() {
        if budget == 0 || docs.len() >= max_docs || Instant::now() >= deadline {
            break;
        }
        if !visited.insert((node.bus.clone(), node.path.clone())) {
            continue;
        }
        budget -= 1;
        let role = atspi::try_role_name(conn, &node).unwrap_or_default();
        if is_web_document_role(&role) {
            docs.push(node);
            continue;
        }
        if matches!(role.as_str(), "menu bar" | "tool bar" | "status bar" | "notification" | "alert")
            || depth >= 14
        {
            continue;
        }
        if atspi::states(conn, &node).is_some_and(|st| st.has(state::MANAGES_DESCENDANTS)) {
            continue;
        }
        for child in atspi::children(conn, &node).into_iter().take(48) {
            if child.bus == win.bus && !visited.contains(&(child.bus.clone(), child.path.clone())) {
                queue.push_back((child, depth + 1));
            }
        }
    }
    docs
}

/// Resolve an in-window `(px, py)` coordinate click in background mode to the nearest same-PID
/// AT-SPI2 node with a click action (native GTK/Qt widgets and web documents alike, via live
/// `Component.GetAccessibleAtPoint` on the window and its web-document roots, plus snapshot-bounds
/// fallback), enforcing password and popup-focus-steal guards. `Ok(None)` means nothing there has an action.
pub(super) fn resolve_background_point_target(
    conn: &Connection,
    win: &Obj,
    pid: u32,
    point: (f64, f64),
    snapshot_hit: Option<&AtSpiRef>,
    web_doc_hints: &[Obj],
    allow_popup: bool,
) -> Result<Option<AtSpiRef>, ActionEffect> {
    let (px, py) = point;
    if atspi::bus_pid(conn, &win.bus) != Some(pid) {
        return Ok(None);
    }
    let mut seeds: Vec<Obj> = Vec::with_capacity(6);
    let mut push_seed = |obj: Obj| {
        if obj != *win && obj.bus == win.bus && !seeds.contains(&obj) {
            seeds.push(obj);
        }
    };

    // 1. Probe live `document web` / `document frame` roots directly first: Electron's outer
    //    Views `panel` wrappers stop `win.GetAccessibleAtPoint` at hop 1 before reaching the DOM,
    //    whereas `doc.GetAccessibleAtPoint(px, py, SCREEN)` hits the live DOM node directly.
    let mut doc_candidates: Vec<Obj> = web_doc_hints.iter().filter(|d| d.bus == win.bus).cloned().collect();
    if doc_candidates.is_empty() {
        doc_candidates = find_web_documents_in_window(conn, win, 6);
    }
    let mut ranked_docs: Vec<(Obj, Option<f64>)> = Vec::with_capacity(doc_candidates.len());
    for doc in doc_candidates {
        match atspi::extents(conn, &doc) {
            Some(ext) if ext.width > 0.0 && ext.height > 0.0 => {
                if ext.contains(px, py) {
                    ranked_docs.push((doc, Some(ext.width * ext.height)));
                }
            }
            _ => ranked_docs.push((doc, None)),
        }
    }
    ranked_docs.sort_by(|a, b| match (a.1, b.1) {
        (Some(area_a), Some(area_b)) => area_a.total_cmp(&area_b),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });
    for (doc, _) in ranked_docs {
        let hit = deepest_atspi_node_at_point(conn, &doc, px, py);
        if hit != doc {
            push_seed(hit);
        }
    }

    // 2. Also probe from the top-level window frame (covers direct Chromium/WebKit hit-testing).
    let live_hit = deepest_atspi_node_at_point(conn, win, px, py);
    push_seed(live_hit);

    // 3. Snapshot-retained element bounds fallback (always enforces password check).
    if let Some(snap) = snapshot_hit {
        if snap.is_password {
            return Err(refused(RefusalCode::PasswordField, "target coordinate lies inside a password field"));
        }
        push_seed(snap.obj.clone());
    }

    for seed in seeds {
        let mut cur = seed;
        let mut seen = HashSet::new();
        let mut generic_fallback: Option<(Obj, String)> = None;
        let mut fallback_hops_left: usize = 0;
        for _ in 0..16 {
            if cur == *win || cur.bus != win.bus || !seen.insert((cur.bus.clone(), cur.path.clone())) {
                break;
            }
            if let Some((role_id, role)) = atspi::live_role(conn, &cur) {
                if role_id == atspi::ROLE_PASSWORD_TEXT || is_password_node(&role, false) {
                    return Err(refused(
                        RefusalCode::PasswordField,
                        "live AT-SPI2 target at background click coordinate is a password field",
                    ));
                }
                if is_web_document_role(&role)
                    || matches!(
                        role.as_str(),
                        "frame"
                            | "dialog"
                            | "window"
                            | "application"
                            | "desktop frame"
                            | "scroll pane"
                            | "viewport"
                            | "menu bar"
                    )
                {
                    break;
                }
                if !allow_popup && is_background_popup_trigger_role(&role) {
                    return Err(refused(
                        RefusalCode::BackgroundUnavailable,
                        "clicking a combo box in background mode would open a focus-stealing popup menu; \
                         use select(comboBoxRef, value) or click(menuItemRef) directly instead",
                    ));
                }
                if let Ok((_, st)) = live_guard(conn, &cur, false) {
                    let specific =
                        has_specific_clickable_action(conn, &cur) || has_selectable_parent(conn, &cur, &role, st);
                    if specific {
                        let label = atspi::name(conn, &cur).map(|s| plain_label(&s, 120)).unwrap_or_default();
                        let bounds = atspi::extents(conn, &cur);
                        return Ok(Some(build_live_atspi_ref(conn, &cur, role, label, bounds)));
                    }
                    if generic_fallback.is_none() && has_clickable_action(conn, &cur) {
                        generic_fallback = Some((cur.clone(), role));
                        fallback_hops_left = 6;
                    }
                }
            }
            if generic_fallback.is_some() {
                if fallback_hops_left == 0 {
                    break;
                }
                fallback_hops_left -= 1;
            }
            let Some(parent) = atspi::parent(conn, &cur) else {
                break;
            };
            cur = parent;
        }
        if let Some((fb_obj, fb_role)) = generic_fallback {
            let label = atspi::name(conn, &fb_obj).map(|s| plain_label(&s, 120)).unwrap_or_default();
            let bounds = atspi::extents(conn, &fb_obj);
            return Ok(Some(build_live_atspi_ref(conn, &fb_obj, fb_role, label, bounds)));
        }
    }
    Ok(None)
}

/// Upgrade an `Unverifiable` coordinate-click `DoAction` to `Confirmed` when the target's accessible
/// name changes within a short window (e.g. a counter button relabelling itself).
pub(super) fn confirm_by_name_change(
    conn: &Connection,
    o: &Obj,
    before: Option<String>,
    element_id: u32,
    eff: ActionEffect,
) -> ActionEffect {
    if !matches!(eff, ActionEffect::Unverifiable { .. }) || before.is_none() {
        return eff;
    }
    let deadline = Instant::now() + Duration::from_millis(400);
    loop {
        let now = atspi::name(conn, o);
        if let Some(observed_value) = now.filter(|n| Some(n) != before.as_ref()) {
            return ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
                element_id,
                observed_value,
                expected_value: None,
            });
        }
        if Instant::now() >= deadline {
            return eff;
        }
        thread::sleep(STATE_POLL);
    }
}

/// Default (`None`) or named AT-SPI2 action; checkable targets are confirmed by a live state flip.
pub(super) fn invoke_action(
    conn: &Connection,
    o: &Obj,
    action_name: Option<&str>,
    element_id: u32,
    allow_popup: bool,
    fence: &RevocationFence,
) -> ActionEffect {
    let (role, st) = match live_guard(conn, o, false) {
        Ok(ok) => ok,
        Err(eff) => return eff,
    };
    if !allow_popup && action_name.is_none() && is_background_popup_trigger_role(&role) {
        return refused(
            RefusalCode::BackgroundUnavailable,
            "clicking a combo box in background mode would open a focus-stealing popup menu; \
             use select(comboBoxRef, value) or click(menuItemRef) directly instead",
        );
    }
    if action_name.is_none()
        && matches!(role.as_str(), "menu item" | "radio menu item" | "check menu item")
        && let Some(eff) = try_select_combo_menu_item(conn, o, element_id, fence)
    {
        return eff;
    }
    let has_action_iface = atspi::interfaces(conn, o).iter().any(|i| i.ends_with(".Action"));
    if action_name.is_none() && !has_action_iface {
        if let Some(eff) = try_select_combo_menu_item(conn, o, element_id, fence) {
            return eff;
        }
        return refused(RefusalCode::BackgroundUnavailable, "element exposes no AT-SPI2 Action or Selection parent");
    }
    let index = match action_name {
        None => match action_index(conn, o, default_click_action_priority()) {
            Some(i) => i,
            None => {
                let names = atspi::action_names(conn, o);
                if !names.is_empty() && names.iter().all(|n| is_context_menu_action(n)) {
                    if let Some(eff) = try_select_combo_menu_item(conn, o, element_id, fence) {
                        return eff;
                    }
                    return refused(
                        RefusalCode::BackgroundUnavailable,
                        "element only exposes showContextMenu; no primary AT-SPI2 click action available",
                    );
                }
                0
            }
        },
        Some(wanted) => match action_index(conn, o, &[wanted]) {
            Some(i) => i,
            None => {
                return refused(
                    RefusalCode::InvalidAction,
                    format!("AT-SPI2 element does not expose named action \"{wanted}\""),
                );
            }
        },
    };
    let before = st.checked(&role).filter(|_| action_name.is_none());
    match do_action(conn, o, index, fence) {
        Err(eff) => eff,
        Ok(false) => ActionEffect::suspected_noop(format!("AT-SPI2 DoAction({index}) returned false")),
        Ok(true) => match before {
            Some(prev) => {
                match poll_state(conn, o, |s| s.checked(&role) != Some(prev)).and_then(|s| s.checked(&role)) {
                    Some(after) if after != prev => ActionEffect::confirmed_one(ReadbackEvidence::CheckedFlipped {
                        element_id,
                        before: prev,
                        after,
                    }),
                    _ => ActionEffect::suspected_noop("AT-SPI2 DoAction succeeded but the checked state did not flip"),
                }
            }
            None => ActionEffect::unverifiable(format!("AT-SPI2 DoAction({index}) succeeded in background")),
        },
    }
}

/// Whole-field `EditableText.SetTextContents` gated on `STATE_EDITABLE && !STATE_READ_ONLY`
/// with mandatory `Text.GetText` read-back verification (returning `suspected_noop`, never
/// `confirmed`, if the text did not actually change).
pub(super) fn set_text(
    conn: &Connection,
    o: &Obj,
    element_id: u32,
    text: &str,
    fence: &RevocationFence,
) -> ActionEffect {
    let (_, st) = match live_guard(conn, o, true) {
        Ok(ok) => ok,
        Err(eff) => return eff,
    };
    if !editable_state_allows_write(st) {
        return refused(
            RefusalCode::InvalidAction,
            "target AT-SPI2 node is read-only or lacks STATE_EDITABLE; refusing SetTextContents",
        );
    }
    if let Err(eff) = fence.check() {
        return eff;
    }
    let before = read_text(conn, o);
    set_placed_caret(o, None);
    match call::<bool>(conn, o, "org.a11y.atspi.EditableText", "SetTextContents", &(text,)) {
        Some(true) => {
            match settle_text_readback(conn, o, element_id, &TextWant::Exact(text), before.as_deref(), TEXT_READBACK_DEADLINE) {
                ActionEffect::Unverifiable { .. } if read_text_if_supported(conn, o).is_none() => ActionEffect::suspected_noop(
                    "AT-SPI2 SetTextContents returned true but Text.GetText read-back was unavailable",
                ),
                eff => eff,
            }
        }
        Some(false) => ActionEffect::suspected_noop("AT-SPI2 SetTextContents returned false"),
        None => refused(RefusalCode::BackgroundUnavailable, "AT-SPI2 SetTextContents failed"),
    }
}

/// Poll a field's text until it holds `want` or `settle` passes, then judge it: a set or type that left the field
/// holding anything else is never reported as success.
pub(super) fn settle_text_readback(
    conn: &Connection,
    o: &Obj,
    element_id: u32,
    want: &TextWant<'_>,
    before: Option<&str>,
    settle: Duration,
) -> ActionEffect {
    let deadline = Instant::now() + settle;
    loop {
        let observed = read_text_if_supported(conn, o);
        if observed.as_deref().is_none_or(|t| want.holds(t)) || Instant::now() >= deadline {
            return text_readback(element_id, want, before, observed);
        }
        thread::sleep(TEXT_READBACK_POLL);
    }
}

/// The field's text and how many of its characters typing at the caret keeps (all but the selection).
pub(super) fn text_and_kept(conn: &Connection, o: &Obj) -> Option<(String, usize)> {
    let text = read_text_if_supported(conn, o)?;
    let selected = call::<i32>(conn, o, "org.a11y.atspi.Text", "GetNSelections", &())
        .filter(|n| *n > 0)
        .and_then(|_| call::<(i32, i32)>(conn, o, "org.a11y.atspi.Text", "GetSelection", &(0i32,)))
        .map_or(0, |(a, b)| usize::try_from(b.saturating_sub(a)).unwrap_or(0));
    let kept = text.chars().count().saturating_sub(selected);
    Some((text, kept))
}

pub(super) fn read_text(conn: &Connection, o: &Obj) -> Option<String> {
    let (role_id, role) = atspi::live_role(conn, o)?;
    if role_id == atspi::ROLE_PASSWORD_TEXT || is_password_node(&role, false) {
        return None;
    }
    let char_count = atspi::prop::<i32>(conn, o, "org.a11y.atspi.Text", "CharacterCount");
    let mut text: String = match char_count {
        Some(c) if c <= 0 => return Some(String::new()),
        Some(c) => call(conn, o, "org.a11y.atspi.Text", "GetText", &(0i32, c.min(65_536)))?,
        None => call(conn, o, "org.a11y.atspi.Text", "GetText", &(0i32, -1i32))?,
    };
    if char_count.is_none_or(|c| c <= 65_536) {
        atspi::drop_chromium_phantom_newline(conn, o, &mut text);
    }
    Some(text)
}

/// Read live `org.a11y.atspi.Text` ONLY when `o` actually advertises `.Text` in `GetInterfaces`,
/// preventing GTK3 `ATK_IS_TEXT` critical assertions on non-Text controls such as `GtkComboBox`.
pub(super) fn read_text_if_supported(conn: &Connection, o: &Obj) -> Option<String> {
    if !atspi::interfaces(conn, o).iter().any(|i| i.ends_with(".Text")) {
        return None;
    }
    read_text(conn, o)
}

/// Pure background numeric `SetValue` via `org.a11y.atspi.Value.CurrentValue` for controls that
/// expose `Value` instead of `EditableText` (e.g. Chromium `<input type="number">`, `<input type="range">`,
/// `<input type="time">` spin buttons, GTK3 `GtkSpinButton` / `GtkScale`).
pub(super) fn try_set_numeric_value(
    conn: &Connection,
    o: &Obj,
    element_id: u32,
    value: &str,
    fence: &RevocationFence,
) -> Option<ActionEffect> {
    let parsed = value.trim().parse::<f64>().ok().filter(|v| v.is_finite())?;
    if !atspi::interfaces(conn, o).iter().any(|i| i.ends_with(".Value")) {
        return None;
    }
    let (_, st) = match live_guard(conn, o, true) {
        Ok(ok) => ok,
        Err(eff) => return Some(eff),
    };
    if st.has(state::READ_ONLY) {
        return Some(refused(
            RefusalCode::InvalidAction,
            "target AT-SPI2 Value node is read-only; refusing CurrentValue update",
        ));
    }
    if let Err(eff) = fence.check() {
        return Some(eff);
    }
    let min_v = atspi::prop::<f64>(conn, o, "org.a11y.atspi.Value", "MinimumValue").filter(|v| v.is_finite());
    let max_v = atspi::prop::<f64>(conn, o, "org.a11y.atspi.Value", "MaximumValue").filter(|v| v.is_finite());
    let target_val = match (min_v, max_v) {
        (Some(lo), Some(hi)) if hi > lo => parsed.clamp(lo, hi),
        _ => parsed,
    };
    let val = zbus::zvariant::Value::F64(target_val);
    if conn
        .call_method(
            Some(o.bus.as_str()),
            o.path.as_str(),
            Some("org.freedesktop.DBus.Properties"),
            "Set",
            &("org.a11y.atspi.Value", "CurrentValue", val),
        )
        .is_err()
    {
        return None;
    }
    let deadline = Instant::now() + Duration::from_millis(120);
    loop {
        let after = atspi::prop::<f64>(conn, o, "org.a11y.atspi.Value", "CurrentValue");
        let landed = after.is_some_and(|a| (a - parsed).abs() < 1e-3);
        if landed || Instant::now() >= deadline {
            // A clamped or step-snapped value is not the value asked for.
            let shown = after.map(|a| if a.fract().abs() < 1e-6 { format!("{}", a.round() as i64) } else { format!("{a}") });
            let want = if landed { shown.clone().unwrap_or_default() } else { value.trim().to_string() };
            return Some(text_readback(element_id, &TextWant::Exact(&want), None, shown));
        }
        thread::sleep(Duration::from_millis(15));
    }
}

/// Prefer semantic AT-SPI2 `EditableText.InsertText` for targeted text entry (zero keymap mutation,
/// full Unicode fidelity). If a non-empty text selection is active (e.g. from `select_text`), deletes
/// the selected range first so typing replaces only the selection. Returns `Some(effect)` on confirmed
/// insertion or hard security/fence refusal, or `None` when the toolkit does not support `InsertText`
/// (or text contains Enter/Tab) so the caller can fall back cleanly to XTest.
pub(super) fn try_insert_text(
    conn: &Connection,
    o: &Obj,
    element_id: u32,
    text: &str,
    fence: &RevocationFence,
) -> Option<ActionEffect> {
    let (_, st) = match live_guard(conn, o, true) {
        Ok(ok) => ok,
        Err(eff) => return Some(eff),
    };
    if !editable_state_allows_write(st) {
        return Some(refused(
            RefusalCode::InvalidAction,
            "target AT-SPI2 node is read-only or lacks STATE_EDITABLE; refusing InsertText",
        ));
    }
    if let Err(eff) = fence.check() {
        return Some(eff);
    }
    if text.is_empty() || text.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\t')) {
        return None;
    }
    let byte_len = i32::try_from(text.len()).ok()?;
    let before = read_text(conn, o);
    let mut insert_at: Option<i32> = None;
    let mut deleted_selection = false;
    if let Some(n_sel) = call::<i32>(conn, o, "org.a11y.atspi.Text", "GetNSelections", &())
        && n_sel > 0
        && let Some((sel_start, sel_end)) = call::<(i32, i32)>(conn, o, "org.a11y.atspi.Text", "GetSelection", &(0i32,))
        && sel_start >= 0
        && sel_end > sel_start
        && call::<bool>(conn, o, "org.a11y.atspi.EditableText", "DeleteText", &(sel_start, sel_end)) == Some(true)
    {
        insert_at = Some(sel_start);
        deleted_selection = true;
    }
    let placed = placed_carets().lock().ok().and_then(|mut m| m.remove(&(o.bus.clone(), o.path.clone())));
    // Base text after any selection deletion, in the units the toolkit indexes offsets by.
    let base = if deleted_selection { read_text(conn, o) } else { before.clone() };
    let utf16 = base.as_deref().is_some_and(|b| atspi_uses_utf16_offsets(conn, o, b));
    let caret = insert_at.unwrap_or_else(|| {
        let end = base.as_deref().map_or(0, |b| {
            i32::try_from(if utf16 { b.encode_utf16().count() } else { b.chars().count() }).unwrap_or(0)
        });
        let live = atspi::prop::<i32>(conn, o, "org.a11y.atspi.Text", "CaretOffset");
        background_insert_offset(st.has(state::FOCUSED), live, placed, end)
    });
    if call::<bool>(conn, o, "org.a11y.atspi.EditableText", "InsertText", &(caret, text, byte_len)) != Some(true) {
        if deleted_selection {
            return Some(ActionEffect::unverifiable(
                "AT-SPI2 DeleteText succeeded but InsertText returned false; refusing XTest fallback",
            ));
        }
        return None;
    }
    // InsertText already mutated the target; never fall back to XTest (which would double-type).
    let expected = base.as_deref().and_then(|b| splice_at_offset(b, caret, utf16, text));
    let kept = base.as_deref().map_or(0, |b| b.chars().count());
    let want = expected.as_deref().map_or(TextWant::Inserted { kept, text }, TextWant::Exact);
    Some(settle_text_readback(conn, o, element_id, &want, before.as_deref(), TEXT_READBACK_DEADLINE))
}

/// Detect whether an AT-SPI2 `Text` provider indexes offsets in UTF-16 code units (e.g. Qt
/// `QString`) rather than Unicode scalar values (GTK/Chromium) by comparing its reported
/// `CharacterCount` against `full.encode_utf16().count()` when `full` contains non-BMP scalars.
fn atspi_uses_utf16_offsets(conn: &Connection, o: &Obj, full: &str) -> bool {
    let scalar_len = full.chars().count();
    let utf16_len = full.encode_utf16().count();
    if utf16_len == scalar_len {
        return false;
    }
    let Ok(expected_utf16) = i32::try_from(utf16_len) else {
        return false;
    };
    atspi::prop::<i32>(conn, o, "org.a11y.atspi.Text", "CharacterCount") == Some(expected_utf16)
}

/// Surgical background text selection or caret placement via `org.a11y.atspi.Text`.
#[allow(clippy::too_many_arguments, reason = "mirrors cross-OS SelectText parameters")]
pub(super) fn select_text(
    conn: &Connection,
    o: &Obj,
    element_id: u32,
    text: &str,
    prefix: Option<&str>,
    suffix: Option<&str>,
    mode: TextSelectionMode,
    fence: &RevocationFence,
    selection_allowed: impl FnOnce() -> bool,
) -> ActionEffect {
    if text.is_empty() {
        return refused(RefusalCode::InvalidAction, "select_text requires non-empty text");
    }
    if let Err(eff) = live_guard(conn, o, true) {
        return eff;
    }
    if let Err(eff) = fence.check() {
        return eff;
    }
    let Some(full) = read_text(conn, o) else {
        return refused(
            RefusalCode::BackgroundUnavailable,
            "target AT-SPI2 element does not expose readable Text for select_text",
        );
    };
    let matches: Vec<usize> = full
        .match_indices(text)
        .filter(|&(idx, _)| {
            prefix.is_none_or(|p| full[..idx].ends_with(p))
                && suffix.is_none_or(|s| full[idx + text.len()..].starts_with(s))
        })
        .map(|(idx, _)| idx)
        .collect();
    let byte_idx = match matches.as_slice() {
        [] => {
            return refused(RefusalCode::InvalidAction, "select_text needle was not found in the target text");
        }
        [only] => *only,
        _ => {
            return refused(
                RefusalCode::InvalidAction,
                "select_text needle matched multiple occurrences; pass prefix or suffix to disambiguate",
            );
        }
    };
    let utf16 = atspi_uses_utf16_offsets(conn, o, &full);
    let count_units = |s: &str| if utf16 { s.encode_utf16().count() } else { s.chars().count() };
    let Ok(start_chars) = i32::try_from(count_units(&full[..byte_idx])) else {
        return refused(RefusalCode::InvalidAction, "select_text start offset exceeds range");
    };
    let Ok(len_chars) = i32::try_from(count_units(text)) else {
        return refused(RefusalCode::InvalidAction, "select_text length exceeds range");
    };
    let Some(end_chars) = start_chars.checked_add(len_chars) else {
        return refused(RefusalCode::InvalidAction, "select_text end offset exceeds range");
    };

    if let Err(eff) = fence.check() {
        return eff;
    }
    if !selection_allowed() {
        return refused(
            RefusalCode::BackgroundUnavailable,
            "background selection could clear X11 PRIMARY; use foreground mode",
        );
    }
    set_placed_caret(o, None);
    if let Some(n_sel) = call::<i32>(conn, o, "org.a11y.atspi.Text", "GetNSelections", &()) {
        for _ in 0..n_sel.clamp(0, 8) {
            let _ = call::<bool>(conn, o, "org.a11y.atspi.Text", "RemoveSelection", &(0i32,));
        }
    }

    match mode {
        TextSelectionMode::Select => {
            let applied = call::<bool>(conn, o, "org.a11y.atspi.Text", "AddSelection", &(start_chars, end_chars))
                .unwrap_or(false)
                || call::<bool>(conn, o, "org.a11y.atspi.Text", "SetSelection", &(0i32, start_chars, end_chars))
                    .unwrap_or(false);
            if !applied {
                return refused(
                    RefusalCode::BackgroundUnavailable,
                    "AT-SPI2 Text.AddSelection/SetSelection failed on target element",
                );
            }
            let deadline = Instant::now() + TEXT_READBACK_DEADLINE;
            loop {
                let range = call::<(i32, i32)>(conn, o, "org.a11y.atspi.Text", "GetSelection", &(0i32,));
                if range == Some((start_chars, end_chars)) {
                    if read_text(conn, o).as_deref() != Some(full.as_str()) {
                        return ActionEffect::unverifiable("field changed or became unreadable during selection");
                    }
                    return ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
                        element_id,
                        observed_value: text.to_string(),
                        expected_value: Some(text.to_string()),
                    });
                }
                if Instant::now() >= deadline {
                    return match range {
                        Some(actual) => ActionEffect::suspected_noop(format!(
                            "AT-SPI2 selection landed at {actual:?} instead of ({start_chars}, {end_chars})"
                        )),
                        None => ActionEffect::unverifiable("AT-SPI2 GetSelection read-back unavailable"),
                    };
                }
                thread::sleep(TEXT_READBACK_POLL);
            }
        }
        TextSelectionMode::Before | TextSelectionMode::After => {
            let offset = if mode == TextSelectionMode::Before { start_chars } else { end_chars };
            if call::<bool>(conn, o, "org.a11y.atspi.Text", "SetCaretOffset", &(offset,)) != Some(true) {
                return refused(RefusalCode::BackgroundUnavailable, "AT-SPI2 Text.SetCaretOffset failed");
            }
            let side = if mode == TextSelectionMode::Before { "before" } else { "after" };
            let expected = format!("caret {side} {text}");
            match atspi::prop::<i32>(conn, o, "org.a11y.atspi.Text", "CaretOffset") {
                Some(cur) if cur == offset => {
                    set_placed_caret(o, Some(offset));
                    ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
                        element_id,
                        observed_value: expected.clone(),
                        expected_value: Some(expected),
                    })
                }
                Some(cur) => ActionEffect::suspected_noop(format!("AT-SPI2 caret landed at {cur} instead of {offset}")),
                None => ActionEffect::unverifiable("AT-SPI2 SetCaretOffset succeeded; CaretOffset read-back unavailable"),
            }
        }
    }
}

fn find_matching_scrollbar(
    conn: &Connection,
    root: &Obj,
    vertical: bool,
    depth: usize,
    visited: &mut HashSet<(String, String)>,
) -> Option<(Obj, f64, f64, f64)> {
    if depth == 0 || !visited.insert((root.bus.clone(), root.path.clone())) {
        return None;
    }
    let role = atspi::role_name(conn, root);
    if role == "scroll bar" {
        let st = atspi::states(conn, root).unwrap_or_default();
        let orient_matches = if st.has(state::VERTICAL) || st.has(state::HORIZONTAL) {
            if vertical { st.has(state::VERTICAL) } else { st.has(state::HORIZONTAL) }
        } else {
            atspi::extents(conn, root).is_some_and(|r| {
                r.x > -1e8
                    && r.y > -1e8
                    && r.width > 1.0
                    && r.height > 1.0
                    && if vertical { r.height > r.width } else { r.width > r.height }
            })
        };
        if orient_matches
            && atspi::interfaces(conn, root).iter().any(|i| i.ends_with(".Value"))
            && let (Some(cur), Some(min_v), Some(max_v)) = (
                atspi::prop::<f64>(conn, root, "org.a11y.atspi.Value", "CurrentValue"),
                atspi::prop::<f64>(conn, root, "org.a11y.atspi.Value", "MinimumValue"),
                atspi::prop::<f64>(conn, root, "org.a11y.atspi.Value", "MaximumValue"),
            )
            && cur.is_finite()
            && min_v.is_finite()
            && max_v.is_finite()
            && max_v > min_v
        {
            return Some((root.clone(), cur, min_v, max_v));
        }
    }
    for child in atspi::children(conn, root).into_iter().take(48) {
        if let Some(found) = find_matching_scrollbar(conn, &child, vertical, depth - 1, visited) {
            return Some(found);
        }
    }
    None
}

pub(super) fn scroll_action_names_for_direction(direction: ScrollDirection) -> &'static [&'static str] {
    match direction {
        ScrollDirection::Down => &["scrollDown", "scrollForward"],
        ScrollDirection::Up => &["scrollUp", "scrollBackward"],
        ScrollDirection::Right => &["scrollRight"],
        ScrollDirection::Left => &["scrollLeft"],
    }
}

pub(super) fn scroll_action_repeat_count(amount: f64) -> usize {
    if !amount.is_finite() {
        return 1;
    }
    ((amount.abs() / 3.0).round() as usize).clamp(1, 5)
}

fn deepest_atspi_node_at_point_in_coords(conn: &Connection, root: &Obj, ix: i32, iy: i32, coord_type: u32) -> Obj {
    let mut cur = root.clone();
    let mut seen = HashSet::new();
    for _ in 0..64 {
        if !seen.insert((cur.bus.clone(), cur.path.clone())) {
            break;
        }
        let Some((bus, path)) = call::<(String, OwnedObjectPath)>(
            conn,
            &cur,
            "org.a11y.atspi.Component",
            "GetAccessibleAtPoint",
            &(ix, iy, coord_type),
        ) else {
            break;
        };
        let p = path.as_str();
        if bus.is_empty() || p.is_empty() || p == "/org/a11y/atspi/null" || bus != root.bus {
            break;
        }
        let next = Obj::new(bus, p);
        if next == cur {
            break;
        }
        cur = next;
    }
    cur
}

fn deepest_atspi_node_at_point(conn: &Connection, root: &Obj, x: f64, y: f64) -> Obj {
    if !x.is_finite() || !y.is_finite() {
        return root.clone();
    }
    let (ix, iy) = (x.round() as i32, y.round() as i32);
    let screen_hit = deepest_atspi_node_at_point_in_coords(conn, root, ix, iy, 0u32);
    if screen_hit != *root {
        return screen_hit;
    }
    // Fallback for toolkits expecting `ATSPI_COORD_TYPE_WINDOW` (1) relative to root extents.
    if let Some(ext) = atspi::extents(conn, root)
        && ext.x.is_finite()
        && ext.y.is_finite()
    {
        let (wx, wy) = ((x - ext.x).round() as i32, (y - ext.y).round() as i32);
        if wx >= 0 && wy >= 0 {
            let win_hit = deepest_atspi_node_at_point_in_coords(conn, root, wx, wy, 1u32);
            if win_hit != *root {
                return win_hit;
            }
        }
    }
    screen_hit
}

fn find_scroll_action_on_node(conn: &Connection, o: &Obj, wanted: &[&str]) -> Option<i32> {
    if !atspi::interfaces(conn, o).iter().any(|i| i.ends_with(".Action")) {
        return None;
    }
    action_index(conn, o, wanted)
}

fn find_scroll_action_target(
    conn: &Connection,
    start: &Obj,
    root: &Obj,
    hints: &[Obj],
    wanted: &[&str],
) -> Option<(Obj, i32)> {
    let mut visited = HashSet::new();
    // 1. Check `start` (and any snapshot-hit hints) plus their ancestors up to the window frame so
    //    scrolling inside a nested scrollable container (`overflow: scroll/auto`) scrolls it first.
    for seed in std::iter::once(start).chain(hints.iter()) {
        if seed.bus != root.bus {
            continue;
        }
        let mut cur = seed.clone();
        for _ in 0..16 {
            if !visited.insert((cur.bus.clone(), cur.path.clone())) {
                break;
            }
            if let Some(idx) = find_scroll_action_on_node(conn, &cur, wanted) {
                return Some((cur, idx));
            }
            let role = atspi::role_name(conn, &cur);
            if matches!(role.as_str(), "frame" | "dialog" | "window" | "application" | "desktop frame") {
                break;
            }
            let Some(anc) = atspi::parent(conn, &cur) else { break };
            if anc.bus != root.bus {
                break;
            }
            cur = anc;
        }
    }
    // 2. Bounded BFS below `root` skipping toolbar/menubar/notification chrome to locate
    //    Chromium/Electron `document web` / scrollable panes.
    let mut queue = VecDeque::from([(root.clone(), 0usize)]);
    let mut bfs_visited = HashSet::new();
    let mut budget = 300usize;
    while let Some((node, depth)) = queue.pop_front() {
        if budget == 0 {
            break;
        }
        if !bfs_visited.insert((node.bus.clone(), node.path.clone())) {
            continue;
        }
        budget -= 1;
        let role = atspi::try_role_name(conn, &node).unwrap_or_default();
        if matches!(role.as_str(), "menu bar" | "tool bar" | "status bar" | "notification" | "alert") {
            continue;
        }
        if let Some(idx) = find_scroll_action_on_node(conn, &node, wanted) {
            return Some((node, idx));
        }
        if depth >= 12 {
            continue;
        }
        if atspi::states(conn, &node).is_some_and(|st| st.has(state::MANAGES_DESCENDANTS)) {
            continue;
        }
        for child in atspi::children(conn, &node).into_iter().take(48) {
            if child.bus == root.bus && !bfs_visited.contains(&(child.bus.clone(), child.path.clone())) {
                queue.push_back((child, depth + 1));
            }
        }
    }
    None
}

fn sample_scrollable_child_axis(conn: &Connection, container: &Obj, vertical: bool) -> Option<(Obj, f64)> {
    for child in atspi::children(conn, container).into_iter().take(12) {
        if let Some(ext) = atspi::extents(conn, &child)
            && ext.width > 0.0
            && ext.height > 0.0
            && ext.x.is_finite()
            && ext.y.is_finite()
        {
            return Some((child, if vertical { ext.y } else { ext.x }));
        }
    }
    None
}

/// Pure background AT-SPI2 scrolling via:
/// 1. `Value.CurrentValue` on a matching `scroll bar`,
/// 2. native AT-SPI2 scroll actions (`scrollDown`/`scrollUp`/`scrollLeft`/`scrollRight`, exposed
///    by Chromium/Electron `document web` and `overflow: scroll/auto` containers), or
/// 3. `Component.ScrollTo` on an off-screen element target.
///
/// Returns `None` when none is exposed so callers on foreground/owned Xvfb can fall back cleanly.
#[allow(clippy::too_many_arguments, reason = "background AT-SPI2 scroll target + point + hints + direction")]
pub(super) fn try_scroll_atspi(
    conn: &Connection,
    o: &Obj,
    element_id: u32,
    is_element_target: bool,
    point: Option<(f64, f64)>,
    scroll_hints: &[Obj],
    direction: ScrollDirection,
    amount: f64,
    fence: &RevocationFence,
) -> Option<ActionEffect> {
    if !amount.is_finite() {
        return Some(refused(RefusalCode::InvalidAction, "scroll amount must be finite"));
    }
    if let Err(eff) = live_guard(conn, o, false) {
        return Some(eff);
    }
    if let Err(eff) = fence.check() {
        return Some(eff);
    }
    let start = if is_element_target {
        o.clone()
    } else if let Some((px, py)) = point {
        deepest_atspi_node_at_point(conn, o, px, py)
    } else {
        o.clone()
    };
    let vertical = matches!(direction, ScrollDirection::Up | ScrollDirection::Down);
    let sign = match direction {
        ScrollDirection::Down | ScrollDirection::Right => 1.0,
        ScrollDirection::Up | ScrollDirection::Left => -1.0,
    };
    let mut visited = HashSet::new();
    let mut matched = find_matching_scrollbar(conn, &start, vertical, 6, &mut visited);
    if matched.is_none() {
        let mut cursor = start.clone();
        for _ in 0..6 {
            let Some(anc) = atspi::parent(conn, &cursor) else { break };
            let anc_role = atspi::role_name(conn, &anc);
            if matches!(anc_role.as_str(), "application" | "desktop frame") {
                break;
            }
            matched = find_matching_scrollbar(conn, &anc, vertical, 4, &mut visited);
            if matched.is_some() || matches!(anc_role.as_str(), "frame" | "dialog" | "window") {
                break;
            }
            cursor = anc;
        }
    }
    if let Some((sb, cur, min_v, max_v)) = matched {
        let min_inc = atspi::prop::<f64>(conn, &sb, "org.a11y.atspi.Value", "MinimumIncrement")
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(0.0);
        let step = min_inc.max((max_v - min_v) * 0.08).max(1.0);
        let mag = amount.abs().clamp(0.25, 25.0);
        let target_val = (cur + sign * step * mag).clamp(min_v, max_v);
        if (target_val - cur).abs() < f64::EPSILON {
            return Some(ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
                element_id,
                observed_value: format!("{cur:.1}"),
                expected_value: Some(format!("{target_val:.1}")),
            }));
        }
        let val = zbus::zvariant::Value::F64(target_val);
        if conn
            .call_method(
                Some(sb.bus.as_str()),
                sb.path.as_str(),
                Some("org.freedesktop.DBus.Properties"),
                "Set",
                &("org.a11y.atspi.Value", "CurrentValue", val),
            )
            .is_ok()
        {
            return match atspi::prop::<f64>(conn, &sb, "org.a11y.atspi.Value", "CurrentValue") {
                Some(after) if (after - cur).abs() > f64::EPSILON => {
                    Some(ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
                        element_id,
                        observed_value: format!("{after:.1}"),
                        expected_value: Some(format!("{target_val:.1}")),
                    }))
                }
                _ => Some(ActionEffect::unverifiable("AT-SPI2 scrollbar CurrentValue updated in background")),
            };
        }
    }
    let wanted_actions = scroll_action_names_for_direction(direction);
    if let Some((scroll_node, action_idx)) = find_scroll_action_target(conn, &start, o, scroll_hints, wanted_actions) {
        let probe_before = sample_scrollable_child_axis(conn, &scroll_node, vertical);
        let steps = scroll_action_repeat_count(amount);
        let mut any_ok = false;
        for _ in 0..steps {
            match do_action(conn, &scroll_node, action_idx, fence) {
                Ok(true) => any_ok = true,
                Ok(false) => break,
                Err(eff) => return Some(eff),
            }
        }
        if any_ok {
            if let Some((probe_obj, before_pos)) = probe_before {
                thread::sleep(Duration::from_millis(30));
                if let Some(after_ext) = atspi::extents(conn, &probe_obj) {
                    let after_pos = if vertical { after_ext.y } else { after_ext.x };
                    if (after_pos - before_pos).abs() >= 1.0 {
                        return Some(ActionEffect::confirmed_one(ReadbackEvidence::ScrollChanged {
                            element_id,
                            before_scroll: Some(before_pos),
                            after_scroll: Some(after_pos),
                        }));
                    }
                }
            }
            return Some(ActionEffect::unverifiable("AT-SPI2 scroll action delivered in background"));
        }
    }
    if is_element_target
        && atspi::interfaces(conn, o).iter().any(|i| i.ends_with(".Component"))
        && call::<bool>(conn, o, "org.a11y.atspi.Component", "ScrollTo", &(0u32,)) == Some(true)
    {
        return Some(ActionEffect::unverifiable("AT-SPI2 Component.ScrollTo delivered in background"));
    }
    None
}

fn find_atspi_option_child(
    conn: &Connection,
    root: &Obj,
    want: &str,
    depth: usize,
    visited: &mut HashSet<(String, String)>,
) -> Option<(Obj, String)> {
    if depth == 0 || !visited.insert((root.bus.clone(), root.path.clone())) {
        return None;
    }
    let mut ci_match: Option<(Obj, String)> = None;
    for child in atspi::children(conn, root).into_iter().take(64) {
        if let Some(trimmed) = option_label(conn, &child) {
            if trimmed == want {
                return Some((child, trimmed));
            }
            if ci_match.is_none() && trimmed.eq_ignore_ascii_case(want) {
                ci_match = Some((child.clone(), trimmed));
            }
        }
        if let Some(found) = find_atspi_option_child(conn, &child, want, depth - 1, visited) {
            return Some(found);
        }
    }
    ci_match
}

/// Try selecting a matching option directly via `org.a11y.atspi.Selection.SelectChild(index)` on
/// `container` (or on a direct `list`/`list box` child — never on a `menu`/`popup menu` shell,
/// where `SelectChild` only highlights the unmapped menu item without activating GTK's `"changed"`
/// signal). For GTK3 `GtkComboBox` (`combo_box` -> `menu` -> `menu_item`), calling `SelectChild`
/// on the `combo_box` itself updates the active index and emits `"changed"` without opening a popup.
fn try_select_child_via_selection_iface(
    conn: &Connection,
    container: &Obj,
    want: &str,
    fence: &RevocationFence,
) -> Result<Option<(Obj, Obj, String)>, ActionEffect> {
    let mut pairs: Vec<(Obj, Obj)> = vec![(container.clone(), container.clone())];
    for child in atspi::children(conn, container).into_iter().take(8) {
        let role = atspi::role_name(conn, &child);
        if matches!(role.as_str(), "menu" | "popup menu") {
            pairs.push((child, container.clone()));
        } else if matches!(role.as_str(), "list" | "list box") {
            pairs.push((child.clone(), child));
        }
    }
    for (holder, sel_target) in pairs {
        if !atspi::interfaces(conn, &sel_target).iter().any(|i| i.ends_with(".Selection")) {
            continue;
        }
        let kids = atspi::children(conn, &holder);
        if kids.is_empty() {
            continue;
        }
        let mut exact: Option<(i32, Obj, String)> = None;
        let mut ci: Option<(i32, Obj, String)> = None;
        for (idx, kid) in kids.into_iter().take(128).enumerate() {
            let Ok(idx_i32) = i32::try_from(idx) else {
                break;
            };
            let Some(trimmed) = option_label(conn, &kid) else {
                continue;
            };
            if trimmed == want {
                exact = Some((idx_i32, kid, trimmed));
                break;
            }
            if ci.is_none() && trimmed.eq_ignore_ascii_case(want) {
                ci = Some((idx_i32, kid, trimmed));
            }
        }
        let Some((idx_i32, opt_obj, label)) = exact.or(ci) else {
            continue;
        };
        live_guard(conn, &opt_obj, false)?;
        fence.check()?;
        let ok = call::<bool>(conn, &sel_target, "org.a11y.atspi.Selection", "SelectChild", &(idx_i32,)).unwrap_or(false);
        if ok || selected_child_label(conn, &sel_target).is_some_and(|cur| cur.eq_ignore_ascii_case(&label)) {
            return Ok(Some((sel_target, opt_obj, label)));
        }
    }
    Ok(None)
}

const MAX_SELECT_OPTION_LABELS: usize = 30;

/// Format the refusal reason when `select_option` is called with an empty value on a container
/// (matching macOS `ax_actions.rs` parity).
#[must_use]
pub fn format_select_option_missing_value(element_id: u32, available: &[String]) -> String {
    if available.is_empty() {
        "select_option requires a non-empty option value".to_string()
    } else {
        format!(
            "select_option requires an option value; available on element [{element_id}]: {}",
            available.join(", ")
        )
    }
}

/// Format the refusal reason when `select_option` cannot match `want` under `element_id`.
#[must_use]
pub fn format_select_option_not_found(want: &str, element_id: u32, available: &[String]) -> String {
    let clean_want = plain_label(want, 64);
    if available.is_empty() {
        format!("option \"{clean_want}\" not found under AT-SPI2 element [{element_id}]")
    } else {
        format!(
            "option \"{clean_want}\" not found under AT-SPI2 element [{element_id}]; available: {}",
            available.join(", ")
        )
    }
}

/// Enumerate selectable option labels under a `combo box` / `list` / `list box` / `menu` container
/// purely via read-only AT-SPI2 children (zero popup expansion, zero focus steal), capped at
/// `max_labels`.
fn collect_atspi_option_labels(conn: &Connection, container: &Obj, max_labels: usize) -> Vec<String> {
    if max_labels == 0 {
        return Vec::new();
    }
    let mut holders: Vec<Obj> = Vec::new();
    let direct_kids = atspi::children(conn, container);
    for child in direct_kids.iter().take(8) {
        let role = atspi::role_name(conn, child);
        if matches!(role.as_str(), "menu" | "popup menu" | "list" | "list box") {
            holders.push(child.clone());
        }
    }
    let mut labels: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let push_label = |labels: &mut Vec<String>, seen: &mut HashSet<String>, raw: String| {
        let clean = plain_label(&raw, 48);
        if !clean.is_empty() && labels.len() < max_labels && seen.insert(clean.to_ascii_lowercase()) {
            labels.push(clean);
        }
    };
    for holder in &holders {
        for kid in atspi::children(conn, holder).into_iter().take(128) {
            if labels.len() >= max_labels {
                break;
            }
            if let Some(lbl) = option_label(conn, &kid) {
                push_label(&mut labels, &mut seen, lbl);
            }
        }
    }
    if labels.is_empty() {
        let container_role = atspi::role_name(conn, container);
        let container_is_list =
            matches!(container_role.as_str(), "list" | "list box" | "menu" | "popup menu" | "page tab list");
        for kid in direct_kids.into_iter().take(128) {
            if labels.len() >= max_labels {
                break;
            }
            let kid_role = atspi::role_name(conn, &kid);
            let is_option = matches!(
                kid_role.as_str(),
                "menu item" | "list item" | "radio menu item" | "check menu item" | "page tab" | "tree item"
            ) || (container_is_list
                && !matches!(
                    kid_role.as_str(),
                    "scroll bar" | "push button" | "toggle button" | "separator"
                ));
            if is_option && let Some(lbl) = option_label(conn, &kid) {
                push_label(&mut labels, &mut seen, lbl);
            }
        }
    }
    labels
}

/// Select an option on a Linux AT-SPI2 combo box / dropdown menu (or directly on a combo box
/// `menu item` / `list item`) by label, avoiding focus-stealing popup expansion in background mode.
#[allow(clippy::too_many_arguments, reason = "AT-SPI2 select_option target, capabilities, popup policy, and fence")]
pub(super) fn select_option(
    conn: &Connection,
    o: &Obj,
    element_id: u32,
    value: &str,
    supports_editable: bool,
    supports_action: bool,
    allow_popup: bool,
    fence: &RevocationFence,
) -> ActionEffect {
    let (role, _) = match live_guard(conn, o, false) {
        Ok(ok) => ok,
        Err(eff) => return eff,
    };
    let want = value.trim();
    let is_option_item = matches!(role.as_str(), "menu item" | "list item" | "radio menu item" | "check menu item");

    // Empty value: on a selectable option item, select it directly via Selection.SelectChild
    // (zero focus steal); on a container (`combo box`/`list`/`list box`), enumerate available
    // child option labels without opening any popup (matching macOS `ax_actions.rs` parity).
    if want.is_empty() {
        if is_option_item && let Some(eff) = try_select_combo_menu_item(conn, o, element_id, fence) {
            return eff;
        }
        let mut container = o.clone();
        if is_option_item && let Some(parent) = atspi::parent(conn, o) {
            let p_role = atspi::role_name(conn, &parent);
            if matches!(p_role.as_str(), "combo box" | "list" | "list box") {
                container = parent;
            } else if matches!(p_role.as_str(), "menu" | "popup menu")
                && let Some(gp) = atspi::parent(conn, &parent)
                && atspi::role_name(conn, &gp) == "combo box"
            {
                container = gp;
            }
        }
        let available = collect_atspi_option_labels(conn, &container, MAX_SELECT_OPTION_LABELS);
        return refused(RefusalCode::InvalidAction, format_select_option_missing_value(element_id, &available));
    }

    // If called directly on a `menu item` or `list item` inside a combo box / list, either select
    // it directly when its label matches `want` or redirect to its enclosing combo box / list.
    let mut target_obj = o.clone();
    if is_option_item {
        if option_label(conn, o).is_some_and(|lbl| lbl.eq_ignore_ascii_case(want))
            && let Some(eff) = try_select_combo_menu_item(conn, o, element_id, fence)
        {
            return eff;
        }
        if let Some(parent) = atspi::parent(conn, o) {
            let p_role = atspi::role_name(conn, &parent);
            if matches!(p_role.as_str(), "combo box" | "list" | "list box") {
                target_obj = parent;
            } else if matches!(p_role.as_str(), "menu" | "popup menu")
                && let Some(gp) = atspi::parent(conn, &parent)
                && atspi::role_name(conn, &gp) == "combo box"
            {
                target_obj = gp;
            }
        }
    }
    match try_select_child_via_selection_iface(conn, &target_obj, want, fence) {
        Err(eff) => return eff,
        Ok(Some((sel_target, opt_obj, label))) => {
            return confirm_combo_selection(
                conn,
                (&target_obj, &sel_target, &opt_obj),
                &label,
                element_id,
                value.to_string(),
                "AT-SPI2 Selection.SelectChild returned true without readback confirmation".to_string(),
            );
        }
        Ok(None) => {}
    }
    if supports_editable && target_obj == *o {
        return set_text(conn, o, element_id, value, fence);
    }
    let mut visited = HashSet::new();
    let mut found = find_atspi_option_child(conn, &target_obj, want, 3, &mut visited);
    if found.is_none() && allow_popup && supports_action {
        if let Err(eff) = do_action(conn, &target_obj, 0, fence) {
            return eff;
        }
        thread::sleep(Duration::from_millis(80));
        visited.clear();
        found = find_atspi_option_child(conn, &target_obj, want, 3, &mut visited);
    }
    let Some((option, label)) = found else {
        let available = collect_atspi_option_labels(conn, &target_obj, MAX_SELECT_OPTION_LABELS);
        return refused(RefusalCode::InvalidAction, format_select_option_not_found(want, element_id, &available));
    };
    if let Err(eff) = live_guard(conn, &option, false) {
        return eff;
    }
    let act_idx = action_index(conn, &option, &["select", "click", "press", "activate"]).unwrap_or(0);
    match do_action(conn, &option, act_idx, fence) {
        Err(eff) => eff,
        Ok(false) => ActionEffect::suspected_noop(format!("AT-SPI2 DoAction on option \"{label}\" returned false")),
        Ok(true) => {
            let sel_holder = atspi::parent(conn, &option).unwrap_or_else(|| target_obj.clone());
            confirm_combo_selection(
                conn,
                (&target_obj, &sel_holder, &option),
                &label,
                element_id,
                value.to_string(),
                format!("AT-SPI2 DoAction on option \"{label}\" succeeded; selected state read-back unavailable"),
            )
        }
    }
}

/// Move AT-SPI2 keyboard focus to an element before element-targeted XTest typing.
const FOCUS_SETTLE: Duration = Duration::from_millis(60);

pub(super) fn grab_focus(
    conn: &Connection,
    o: &Obj,
    editable: bool,
    fence: &RevocationFence,
) -> Result<(), ActionEffect> {
    let (_, st) = live_guard(conn, o, editable)?;
    if st.has(state::FOCUSED) {
        return Ok(());
    }
    fence.check()?;
    let granted = call::<bool>(conn, o, "org.a11y.atspi.Component", "GrabFocus", &()).unwrap_or(false);
    if granted && poll_state(conn, o, |s| s.has(state::FOCUSED)).is_some_and(|s| s.has(state::FOCUSED)) {
        // A focus handler may hand focus on. Give it a moment to run before the caller relies on this field.
        thread::sleep(FOCUS_SETTLE);
        Ok(())
    } else {
        Err(refused(RefusalCode::BackgroundUnavailable, "AT-SPI2 GrabFocus could not focus the target element"))
    }
}

/// Idempotent `set_checked` / `set_expanded`: read the live state, confirm without acting when it
/// already matches, otherwise run the toggle action and require the live state to land on `desired`.
pub(super) fn set_state(
    conn: &Connection,
    o: &Obj,
    element_id: u32,
    which: Stateful,
    desired: bool,
    fence: &RevocationFence,
) -> ActionEffect {
    let (role, st) = match live_guard(conn, o, false) {
        Ok(ok) => ok,
        Err(eff) => return eff,
    };
    let read = |s: StateSet| match which {
        Stateful::Checked => s.checked(&role),
        Stateful::Expanded => s.expanded(),
    };
    let label = |v: bool| match (which, v) {
        (Stateful::Checked, true) => "checked",
        (Stateful::Checked, false) => "unchecked",
        (Stateful::Expanded, true) => "expanded",
        (Stateful::Expanded, false) => "collapsed",
    };
    if which == Stateful::Checked && st.has(state::INDETERMINATE) {
        return refused(
            RefusalCode::BackgroundUnavailable,
            format!("element [{element_id}] is in a mixed/indeterminate state; click directly and re-observe"),
        );
    }
    let Some(before) = read(st) else {
        return refused(
            RefusalCode::BackgroundUnavailable,
            format!("element [{element_id}] exposes no live AT-SPI2 {} state", label(desired)),
        );
    };
    if before == desired {
        return ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
            element_id,
            observed_value: label(desired).to_string(),
            expected_value: Some(label(desired).to_string()),
        });
    }
    let names: &[&str] = match (which, desired) {
        (Stateful::Checked, _) => &["toggle", "click", "press", "activate"],
        (Stateful::Expanded, true) => &["expand", "expand or contract", "toggle", "activate", "open", "click", "press"],
        (Stateful::Expanded, false) => {
            &["collapse", "expand or contract", "toggle", "activate", "close", "click", "press"]
        }
    };
    let Some(index) = action_index(conn, o, names) else {
        return refused(RefusalCode::BackgroundUnavailable, "element exposes no AT-SPI2 toggle/expand action");
    };
    match do_action(conn, o, index, fence) {
        Err(eff) => eff,
        Ok(false) => ActionEffect::suspected_noop(format!("AT-SPI2 DoAction({index}) returned false")),
        Ok(true) => match poll_state(conn, o, |s| read(s) == Some(desired)).and_then(read) {
            Some(after) if after == desired => match which {
                Stateful::Checked => {
                    ActionEffect::confirmed_one(ReadbackEvidence::CheckedFlipped { element_id, before, after })
                }
                Stateful::Expanded => ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
                    element_id,
                    observed_value: label(after).to_string(),
                    expected_value: Some(label(desired).to_string()),
                }),
            },
            Some(after) => {
                ActionEffect::suspected_noop(format!("AT-SPI2 DoAction succeeded but element stayed {}", label(after)))
            }
            None => ActionEffect::unverifiable("AT-SPI2 DoAction dispatched but the live state became unreadable"),
        },
    }
}

// ---------------------------------------------------------------------------------------------
// XTest injection
// ---------------------------------------------------------------------------------------------

/// Proven X11 target of one XTest action.
pub(super) struct XTarget<'a> {
    pub conn: &'a XConn,
    pub xid: u64,
    pub pid: u32,
    pub fence: &'a RevocationFence,
    pub escape_gate: Option<&'a SelfEscapeGate>,
    pub field: Option<FieldFocus<'a>>,
}

/// The text field the keys are meant for. A page can move focus at any time.
#[derive(Clone, Copy)]
pub(super) enum FieldFocus<'a> {
    /// It reported focus itself, so it is read again before every character.
    Own(&'a Connection, &'a Obj),
    /// It never did: a composite such as a date editor focuses an inner part, and some apps report nothing. Typing goes
    /// ahead unless another field of the window (second object) holds focus.
    Silent(&'a Connection, &'a Obj, &'a Obj),
}

impl<'a> FieldFocus<'a> {
    pub(super) fn of(conn: &'a Connection, win: &'a Obj, field: &'a Obj) -> Self {
        if atspi::states(conn, field).is_some_and(|s| s.has(state::EDITABLE) && s.has(state::FOCUSED)) {
            Self::Own(conn, field)
        } else {
            Self::Silent(conn, win, field)
        }
    }

    fn check(self) -> Result<(), ActionEffect> {
        let (conn, win, field) = match self {
            Self::Own(conn, field) => return verify_focused_control(conn, field),
            Self::Silent(conn, win, field) => (conn, win, field),
        };
        let deadline = Instant::now() + Duration::from_millis(400);
        let Some(mut cur) = atspi::find_descendant(conn, win, &[], &[state::FOCUSED, state::EDITABLE], 40, deadline) else {
            return Ok(());
        };
        for _ in 0..40 {
            if cur == *field {
                return Ok(());
            }
            let Some(up) = atspi::parent(conn, &cur).filter(|up| up != win) else { break };
            cur = up;
        }
        Err(refused(RefusalCode::StaleElement, "focus moved from this field to another one; read again and check which field to use"))
    }
}

impl XTarget<'_> {
    fn check_field(&self) -> Result<(), ActionEffect> {
        self.field.map_or(Ok(()), FieldFocus::check)
    }
}

/// Buttons and keys currently held down; every one is released (in reverse order) on drop, so an
/// error, fence trip, or panic can never leave a stuck modifier or mouse button.
struct Held<'a> {
    conn: &'a XConn,
    keys: Vec<u8>,
    buttons: Vec<u32>,
}

impl<'a> Held<'a> {
    fn new(conn: &'a XConn) -> Self {
        Self { conn, keys: Vec::new(), buttons: Vec::new() }
    }

    fn key_down(&mut self, code: u8) -> bool {
        let ok = self.conn.fake_key(code, true);
        if ok {
            self.keys.push(code);
        }
        ok
    }

    fn key_up(&mut self, code: u8) {
        if let Some(i) = self.keys.iter().rposition(|k| *k == code) {
            self.keys.remove(i);
        }
        self.conn.fake_key(code, false);
    }

    fn button_down(&mut self, button: u32) -> bool {
        let ok = self.conn.fake_button(button, true);
        if ok {
            self.buttons.push(button);
        }
        ok
    }

    fn button_up(&mut self, button: u32) {
        if let Some(i) = self.buttons.iter().rposition(|b| *b == button) {
            self.buttons.remove(i);
        }
        self.conn.fake_button(button, false);
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let conn = self.conn;
        for button in self.buttons.drain(..).rev() {
            conn.fake_button(button, false);
        }
        for key in self.keys.drain(..).rev() {
            conn.fake_key(key, false);
        }
        conn.flush();
    }
}

/// Single scratch unused keycode temporarily bound to Unicode keysyms; always restores its
/// original keysym mapping on drop so keymap corruption never leaks.
struct ScratchKeyGuard<'a> {
    conn: &'a XConn,
    code: u8,
    original_syms: Vec<u64>,
    mapped_sym: Option<u64>,
}

impl<'a> ScratchKeyGuard<'a> {
    fn acquire(conn: &'a XConn) -> Option<Self> {
        let code = conn.spare_keycode()?;
        let original = conn.keysyms_of(code);
        let original_syms = if original.is_empty() { vec![0, 0] } else { original };
        Some(Self { conn, code, original_syms, mapped_sym: None })
    }

    fn bind_sym(&mut self, sym: u64) -> bool {
        if self.mapped_sym == Some(sym) {
            return true;
        }
        if self.mapped_sym.is_some() {
            // Let the X client finish processing the prior key press before rewriting the scratch keycode.
            self.conn.sync();
            thread::sleep(REMAP_SETTLE);
        }
        if !self.conn.set_keysyms(self.code, &[sym, sym]) {
            return false;
        }
        self.mapped_sym = Some(sym);
        thread::sleep(REMAP_SETTLE);
        true
    }
}

impl Drop for ScratchKeyGuard<'_> {
    fn drop(&mut self) {
        if !self.conn.is_dead() {
            self.conn.sync();
            thread::sleep(REMAP_SETTLE);
            let _ = self.conn.set_keysyms(self.code, &self.original_syms);
        }
    }
}

/// Check the fence, then post one native event.
fn post(t: &XTarget<'_>, send: impl FnOnce() -> bool) -> Result<(), ActionEffect> {
    t.fence.check()?;
    sent(send())
}

fn sent(ok: bool) -> Result<(), ActionEffect> {
    ok.then_some(()).ok_or_else(|| refused(RefusalCode::BackgroundUnavailable, "the X server rejected an XTest event"))
}

/// Move the pointer to `point`. A same-PID tooltip already showing stays where the pointer was when
/// it appeared (GTK/Qt keep it while the pointer stays on that widget), so step onto the window's
/// own frame first to dismiss it, then re-enter at `point` and let the toolkit show the fresh one.
fn hover(t: &XTarget<'_>, point: Option<(f64, f64)>) -> Result<ActionEffect, ActionEffect> {
    let (x, y) = checked_point(t, point)?;
    let exit = (!t.conn.same_pid_tooltips(t.pid).is_empty()).then(|| frame_exit_point(t)).flatten();
    if let Some((ex, ey)) = exit {
        post(t, || t.conn.fake_motion(ex, ey))?;
        wait_for(t.conn, || t.conn.same_pid_tooltips(t.pid).is_empty());
    }
    post(t, || t.conn.fake_motion(x, y))?;
    t.conn.sync();
    if exit.is_none() {
        return Ok(ActionEffect::unverifiable(format!("XTest pointer moved to ({x}, {y})")));
    }
    wait_for(t.conn, || !t.conn.same_pid_tooltips(t.pid).is_empty());
    Ok(ActionEffect::unverifiable(format!("XTest pointer re-entered at ({x}, {y}) to refresh a stale tooltip")))
}

/// Uncovered point on the WM frame just outside the client, when the pointer is inside the client.
fn frame_exit_point(t: &XTarget<'_>) -> Option<(i32, i32)> {
    let client = t.conn.geometry(t.xid)?.bounds;
    let (px, py) = t.conn.pointer_position()?;
    client.contained_point((f64::from(px), f64::from(py)))?;
    let top = t.conn.top_level(t.xid).filter(|top| *top != t.xid)?;
    let f = t.conn.geometry(top)?.bounds;
    let (c, cx, cy) = (client, client.x + client.width / 2.0, client.y + client.height / 2.0);
    let (c_right, c_bottom, f_right, f_bottom) = (c.x + c.width, c.y + c.height, f.x + f.width, f.y + f.height);
    [
        (cx, (f.y + c.y) / 2.0, c.y - f.y),
        (cx, (c_bottom + f_bottom) / 2.0, f_bottom - c_bottom),
        ((f.x + c.x) / 2.0, cy, c.x - f.x),
        ((c_right + f_right) / 2.0, cy, f_right - c_right),
    ]
    .into_iter()
    .filter(|(.., margin)| *margin >= 1.0)
    .map(|(x, y, _)| (x.floor() as i32, y.floor() as i32))
    .find(|&(x, y)| {
        let probe = Rect { x: f64::from(x), y: f64::from(y), width: 1.0, height: 1.0 };
        t.conn.occluders(t.xid, probe).is_some_and(|o| o.is_empty())
    })
}

fn wait_for(conn: &XConn, done: impl Fn() -> bool) {
    let deadline = Instant::now() + TOOLTIP_SETTLE;
    loop {
        conn.sync();
        if done() || Instant::now() >= deadline {
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
}

/// Say which part of the window is covered, in the window's own coordinates, so the next attempt can avoid it.
pub(super) fn covered(t: &XTarget<'_>, x: i32, y: i32) -> ActionEffect {
    let window = t.conn.geometry(t.xid).map(|g| g.bounds);
    let area = window.and_then(|w| {
        let over = t.conn.occluders(t.xid, w)?.into_iter().find(|r| r.contains(f64::from(x), f64::from(y)))?;
        Some(covered_area(over, w))
    });
    refused(RefusalCode::CoveredTarget, area.unwrap_or_else(|| "another window covers this point; setFrame() can move this window clear of it".into()))
}

fn covered_area(over: Rect, window: Rect) -> String {
    let (left, top) = (over.x - window.x, over.y - window.y);
    format!("another window covers x {left:.0} to {:.0}, y {top:.0} to {:.0} of this window. Stay outside that area, or move this window clear of it with setFrame()",
        left + over.width, top + over.height)
}

/// Resolve a target point to root pixels, requiring it inside the live window and unobstructed.
fn checked_point(t: &XTarget<'_>, point: Option<(f64, f64)>) -> Result<(i32, i32), ActionEffect> {
    let (x, y) = point.ok_or_else(|| refused(RefusalCode::InvalidCoordinate, "action requires an in-window point"))?;
    let geo = t
        .conn
        .geometry(t.xid)
        .ok_or_else(|| refused(RefusalCode::WindowMoved, "target X11 window no longer exists"))?;
    if !geo.viewable {
        return Err(refused(RefusalCode::BackgroundUnavailable, "target X11 window is not mapped"));
    }
    let b = geo.bounds;
    if b.contained_point((x, y)).is_none() {
        return Err(refused(RefusalCode::InvalidCoordinate, format!("point ({x:.1}, {y:.1}) is outside {b:?}")));
    }
    let px = (x.round() as i32).clamp(b.x as i32, (b.x + b.width) as i32 - 1);
    let py = (y.round() as i32).clamp(b.y as i32, (b.y + b.height) as i32 - 1);
    if !t.conn.point_hits(t.xid, t.pid, px, py) {
        return Err(covered(t, px, py));
    }
    Ok((px, py))
}

fn keycode_for(conn: &XConn, sym: u64) -> Option<(u8, bool)> {
    let active_group = conn.xkb_active_group();
    let code = conn.keycode(sym);
    if code != 0 {
        if let Some(l0) = conn.xkb_keysym(code, active_group, 0) {
            if l0 == sym {
                return Some((code, false));
            }
            if conn.xkb_keysym(code, active_group, 1) == Some(sym) {
                return Some((code, true));
            }
        } else {
            let syms = conn.keysyms_of(code);
            if let Some(shifted) = resolve_keysym_in_levels(sym, active_group, &syms) {
                return Some((code, shifted));
            }
        }
    }
    // Scan the active XKB group across the display's keycode range (preferring unshifted level 0)
    // so multi-group layouts resolve keysyms accurately even when `XKeysymToKeycode` picks group 0.
    if let Some((min, max)) = conn.keycode_range()
        && conn.xkb_keysym(min, active_group, 0).is_some()
    {
        for kc in min..=max {
            if conn.xkb_keysym(kc, active_group, 0) == Some(sym) {
                return Some((kc, false));
            }
        }
        for kc in min..=max {
            if conn.xkb_keysym(kc, active_group, 1) == Some(sym) {
                return Some((kc, true));
            }
        }
    }
    None
}

fn shift_keycode(conn: &XConn) -> u8 {
    let left = conn.keycode(XK_SHIFT_L);
    if left != 0 { left } else { conn.keycode(XK_SHIFT_R) }
}

/// True when X11 keyboard focus is demonstrably inside `t.xid`, or inside a same-PID window or
/// PID-less transient / override-redirect popup while `_NET_ACTIVE_WINDOW` is `(t.xid, t.pid)`
/// (covering GTK3/LibreOffice/Java focus proxies & combobox popups without ever accepting a foreign PID).
fn has_proven_keyboard_focus(t: &XTarget<'_>) -> bool {
    t.conn.focus_is_owned_or_transient_popup(t.xid, t.pid)
}

fn focus_calc_cell(target: &XTarget<'_>, conn: &Connection, cell: &AtSpiRef) -> Result<bool, ActionEffect> {
    let (role, states) = live_guard(conn, &cell.obj, true)?;
    if role != "table cell" || !editable_state_allows_write(states)
        || atspi::name(conn, &cell.obj).as_ref() != Some(&cell.label)
    {
        return Err(refused(RefusalCode::InvalidAction, "Calc cell changed or is not editable"));
    }
    let Some(table) = atspi::parent(conn, &cell.obj).filter(|parent| parent.bus == cell.obj.bus) else {
        return Err(refused(RefusalCode::StaleElement, "Calc table is no longer available"));
    };
    let single = || match atspi::prop::<i32>(conn, &table, "org.a11y.atspi.Selection", "NSelectedChildren") {
        Some(0) => true,
        Some(1) => selected_child(conn, &table).as_ref() == Some(&cell.obj),
        _ => false,
    };
    let idle = || atspi::parent(conn, &table).is_some_and(|doc| {
        doc.bus == cell.obj.bus && atspi::role_name(conn, &doc) == "document spreadsheet"
            && atspi::prop::<i32>(conn, &doc, "org.a11y.atspi.Accessible", "ChildCount") == Some(1)
    });
    if !single() || !idle() {
        return Err(refused(RefusalCode::InvalidAction, "finish the current edit and select a single Calc cell first"));
    }
    let grid_focused = || has_proven_keyboard_focus(target)
        && atspi::states(conn, &table).is_some_and(|states| states.has(state::FOCUSED));
    if !grid_focused() {
        return Err(refused(RefusalCode::CoveredTarget, "Calc grid does not have keyboard focus"));
    }
    grab_focus(conn, &cell.obj, true, target.fence)?;
    if !grid_focused() || !single() || !idle() || atspi::name(conn, &cell.obj).as_ref() != Some(&cell.label)
        || !atspi::states(conn, &cell.obj).is_some_and(|states| states.has(state::FOCUSED))
    {
        return Err(refused(RefusalCode::CoveredTarget, "Calc did not focus the requested cell"));
    }
    target.fence.check().map(|()| !states.has(state::FOCUSED))
}

/// Prove keyboard focus is inside the target top-level, moving it there first if needed.
fn ensure_keyboard_focus(t: &XTarget<'_>) -> Result<(), ActionEffect> {
    focus_window(t)?;
    t.check_field()
}

fn focus_window(t: &XTarget<'_>) -> Result<(), ActionEffect> {
    if has_proven_keyboard_focus(t) {
        return Ok(());
    }
    let has_wm = t.conn.has_wm();
    post(t, || {
        if has_wm {
            t.conn.request_active(t.xid)
        } else {
            let _ = t.conn.raise(t.xid);
            t.conn.set_focus(t.xid)
        }
    })?;
    let fallback_at = Instant::now() + Duration::from_millis(150);
    let deadline = Instant::now() + Duration::from_millis(500);
    let mut forced_focus = !has_wm;
    while Instant::now() < deadline {
        t.conn.sync();
        if has_proven_keyboard_focus(t) {
            return Ok(());
        }
        if !forced_focus && Instant::now() >= fallback_at {
            forced_focus = true;
            // Some EWMH WMs ignore `_NET_ACTIVE_WINDOW` with timestamp 0 (focus-stealing
            // prevention) or apps like LibreOffice/Java wait for explicit raise + focus.
            post(t, || {
                let _ = t.conn.raise(t.xid);
                t.conn.set_focus(t.xid)
            })?;
        }
        thread::sleep(Duration::from_millis(20));
    }
    Err(refused(RefusalCode::BackgroundUnavailable, "keyboard focus could not be proven on the target window"))
}

/// Execute a pointer/keyboard action through XTest against a proven X11 window.
pub(super) fn dispatch_xtest(
    t: &XTarget<'_>,
    kind: &ActionKind,
    point: Option<(f64, f64)>,
    secondary: Option<(f64, f64)>,
    click_to_focus: bool,
    calc_cell: Option<(&Connection, &AtSpiRef)>,
) -> ActionEffect {
    if !t.conn.has_xtest() {
        return refused(RefusalCode::BackgroundUnavailable, "the X server does not offer the XTEST extension");
    }
    if t.conn.window_pid(t.xid) != Some(t.pid) {
        return refused(RefusalCode::SurfaceIdentityUnproven, "X11 window is no longer owned by the leased PID");
    }
    if point.is_some() && calc_cell.is_none() && (click_to_focus || matches!(kind, ActionKind::SetValue { .. })) {
        if let Err(effect) = click(t, point, MouseButton::Left, 1, &[]) {
            return effect;
        }
        thread::sleep(FOCUS_SETTLE);
    }
    let result = match kind {
        ActionKind::Click { target, button, click_count, modifiers } => match (calc_cell, target) {
            (Some((conn, cell)), ActionTarget::Element(reference)) => focus_calc_cell(t, conn, cell).map(|changed| {
                let element_id = reference.element_id;
                ActionEffect::confirmed_one(if changed {
                    ReadbackEvidence::FocusChanged {
                        element_id: Some(element_id), observed_role: Some(cell.role.clone()),
                        observed_label: Some(cell.label.clone()),
                    }
                } else {
                    ReadbackEvidence::ValueReadback {
                        element_id, observed_value: "focused".into(), expected_value: Some("focused".into()),
                    }
                })
            }),
            _ => click(t, point, *button, *click_count, modifiers),
        },
        ActionKind::Hover { .. } => hover(t, point),
        ActionKind::Drag { .. } => drag(t, point, secondary),
        ActionKind::Scroll { direction, amount, .. } => scroll(t, point, *direction, *amount),
        ActionKind::TypeText { text, newline_mode, .. } => type_text(t, text, *newline_mode),
        ActionKind::PressKey { chord, .. } => press_chord(t, chord),
        ActionKind::SetValue { value, .. } => (|| {
            if let Some((conn, cell)) = calc_cell {
                if value.chars().any(char::is_control) {
                    return Err(refused(RefusalCode::InvalidAction, "Calc values cannot contain control characters"));
                }
                focus_calc_cell(t, conn, cell)?;
                return if value.is_empty() {
                    press_chord(t, "delete")
                } else {
                    type_text(t, &format!("{value}\n"), crate::protocol::NewlineMode::Enter)
                };
            }
            press_chord(t, "ctrl+a")?;
            thread::sleep(Duration::from_millis(20));
            if value.is_empty() {
                press_chord(t, "backspace")
            } else {
                // A newline in a value is content: Shift+Enter breaks the line where Enter would submit a form.
                type_text(t, value, crate::protocol::NewlineMode::ShiftEnter)
            }
        })(),
        _ => Err(refused(RefusalCode::InvalidAction, "action has no XTest route")),
    };
    result.unwrap_or_else(std::convert::identity)
}

fn click(
    t: &XTarget<'_>,
    point: Option<(f64, f64)>,
    button: MouseButton,
    count: u8,
    modifiers: &[String],
) -> Result<ActionEffect, ActionEffect> {
    let (x, y) = checked_point(t, point)?;
    let mut mod_codes = Vec::new();
    for m in modifiers {
        let canonical = normalize_key_chord(&format!("{m}+a")).map_err(|e| refused(RefusalCode::InvalidAction, e))?;
        let sym = canonical.split('+').next().and_then(modifier_keysym);
        match sym.map(|s| t.conn.keycode(s)) {
            Some(code) if code != 0 => mod_codes.push(code),
            _ => return Err(refused(RefusalCode::InvalidAction, format!("modifier \"{m}\" has no keycode"))),
        }
    }
    let btn = match button {
        MouseButton::Left => 1,
        MouseButton::Middle => 2,
        MouseButton::Right => 3,
    };
    let count = count.clamp(1, 3);
    let mut held = Held::new(t.conn);
    post(t, || t.conn.fake_motion(x, y))?;
    for code in &mod_codes {
        post(t, || held.key_down(*code))?;
    }
    for i in 0..count {
        if i > 0 {
            t.conn.flush();
            thread::sleep(CLICK_GAP);
        }
        post(t, || held.button_down(btn))?;
        held.button_up(btn);
    }
    drop(held);
    t.conn.sync();
    Ok(ActionEffect::unverifiable(format!("XTest {button:?} click x{count} delivered at ({x}, {y})")))
}

pub(super) fn verify_pointer_control(conn: &Connection, window: &Obj, x: f64, y: f64) -> Result<(), ActionEffect> {
    live_guard(conn, &deepest_atspi_node_at_point(conn, window, x, y), true).map(|_| ())
}

/// Whether `chord` types a character rather than running a shortcut or moving around.
pub(super) fn types_character(chord: &str) -> bool {
    chord_keysyms(chord).is_ok_and(|(mods, key)| {
        mods.iter().all(|m| *m == XK_SHIFT_L) && !(0xff00..0x0100_0000).contains(&key)
    })
}

/// Refuse text with no named target when the focused control is a password or other secret field. `last` is the control
/// focused at the last read, which skips the search while it still holds focus.
pub(super) fn refuse_focused_secret(conn: &Connection, win: &Obj, last: Option<&Obj>, secrets: &[Obj]) -> Result<(), ActionEffect> {
    let focused = |o: &Obj| atspi::states(conn, o).is_some_and(|s| s.has(state::FOCUSED));
    let secret = |o: &Obj| match live_guard(conn, o, true) {
        Err(e) if matches!(e.refusal_code(), Some(RefusalCode::PasswordField | RefusalCode::SensitiveField)) => Err(e),
        _ => Ok(()),
    };
    if let Some(o) = secrets.iter().find(|o| focused(o)) {
        return secret(o);
    }
    if let Some(o) = last.filter(|o| atspi::states(conn, o).is_some_and(|s| s.has(state::FOCUSED) && s.has(state::EDITABLE))) {
        return secret(o);
    }
    let deadline = Instant::now() + Duration::from_millis(400);
    atspi::find_descendant(conn, win, &[], &[state::FOCUSED, state::EDITABLE], 40, deadline).map_or(Ok(()), |o| secret(&o))
}

pub(super) fn verify_focused_control(conn: &Connection, obj: &Obj) -> Result<(), ActionEffect> {
    if !live_guard(conn, obj, true)?.1.has(state::FOCUSED) {
        return Err(refused(RefusalCode::StaleElement, "focused control changed; read again"));
    }
    Ok(())
}

fn button_number(button: MouseButton) -> u32 {
    match button { MouseButton::Left => 1, MouseButton::Middle => 2, MouseButton::Right => 3 }
}

pub(crate) fn emergency_release(r: crate::input_batch::Release) {
    use crate::input_batch::Release;
    let Some(display) = crate::StartupEnv::capture().linux.display else { return };
    if let Ok(c) = XConn::open(&display, false) {
        match r {
            Release::Key(code) => c.fake_key(code as u8, false),
            Release::Button(b) => c.fake_button(button_number(b), false),
        };
        c.sync();
    }
}

pub(super) fn batch(t: &XTarget<'_>, ctx: &crate::ActionContext<'_>, events: &[crate::InputEvent],
    verify: impl Fn(Option<(f64, f64)>) -> Result<(), ActionEffect>) -> ActionEffect {
    use crate::input_batch::{self, Event, Release};
    let c = t.conn;
    let failed = || refused(RefusalCode::InvalidAction, "XTest unavailable, key already held or target changed");
    let mut codes = std::collections::HashMap::new();
    input_batch::run(ctx, events, |guard, event| {
        if !c.has_xtest() || c.window_pid(t.xid) != Some(t.pid) { return Err(failed()); }
        let send = |ok| if ok { c.sync(); Ok(()) } else { Err(failed()) };
        match event {
            Event::Move(p) => {
                let (x, y) = checked_point(t, Some(p))?;
                guard.check()?;
                send(c.fake_motion(x, y))
            }
            Event::Button(b, down, p) => {
                if down {
                    if !codes.is_empty() { verify(Some(p))?; }
                    if c.pointer_position() != Some(checked_point(t, Some(p))?) { return Err(failed()); }
                }
                guard.change(Release::Button(b), down, || send(c.fake_button(button_number(b), down)))
            }
            Event::Key(key, down) => {
                let code = if down {
                    let sym = modifier_keysym(&key).or_else(|| key_keysym(&key)).ok_or_else(failed)?;
                    let (code, shifted) = keycode_for(c, sym).ok_or_else(failed)?;
                    if shifted || c.key_is_pressed(code) { return Err(failed()); }
                    verify(None)?;
                    if !c.focus_within(t.xid) { return Err(failed()); }
                    codes.insert(key, code);
                    code
                } else { codes.remove(&key).ok_or_else(failed)? };
                guard.change(Release::Key(code.into()), down, || send(c.fake_key(code, down)))
            }
        }
    }).unwrap_or_else(|e| e)
}

/// Drag without the user's pointer, for background mode on a desktop someone else may be using.
pub(super) fn background_drag(t: &XTarget<'_>, from: Option<(f64, f64)>, to: Option<(f64, f64)>) -> ActionEffect {
    checked_point(t, from)
        .and_then(|from| super::spare_pointer::drag(t, from, checked_point(t, to)?))
        .unwrap_or_else(std::convert::identity)
}

fn drag(t: &XTarget<'_>, from: Option<(f64, f64)>, to: Option<(f64, f64)>) -> Result<ActionEffect, ActionEffect> {
    let (fx, fy) = checked_point(t, from)?;
    let (tx, ty) = checked_point(t, to)?;
    let (dx, dy) = (f64::from(tx - fx), f64::from(ty - fy));
    let duration = Duration::from_secs_f64(drag_duration_secs(dx.hypot(dy)));
    let steps = u32::try_from(duration.as_millis() / 8).unwrap_or(40).clamp(6, 40);
    let mut held = Held::new(t.conn);
    post(t, || t.conn.fake_motion(fx, fy))?;
    post(t, || held.button_down(1))?;
    t.conn.flush();
    thread::sleep(Duration::from_millis(30));
    for i in 1..=steps {
        let k = smootherstep(f64::from(i) / f64::from(steps));
        let (x, y) = ((f64::from(fx) + dx * k).round() as i32, (f64::from(fy) + dy * k).round() as i32);
        post(t, || t.conn.fake_motion(x, y))?;
        t.conn.flush();
        thread::sleep(duration / steps);
    }
    held.button_up(1);
    drop(held);
    t.conn.sync();
    Ok(ActionEffect::unverifiable(format!("XTest drag ({fx}, {fy}) -> ({tx}, {ty}) in {steps} steps")))
}

fn scroll(
    t: &XTarget<'_>,
    point: Option<(f64, f64)>,
    direction: ScrollDirection,
    amount: f64,
) -> Result<ActionEffect, ActionEffect> {
    if !amount.is_finite() {
        return Err(refused(RefusalCode::InvalidAction, "scroll amount must be finite"));
    }
    let (x, y) = checked_point(t, point)?;
    let button = match direction {
        ScrollDirection::Up => 4,
        ScrollDirection::Down => 5,
        ScrollDirection::Left => 6,
        ScrollDirection::Right => 7,
    };
    let notches = amount.abs().round().clamp(1.0, 50.0) as u32;
    let mut held = Held::new(t.conn);
    post(t, || t.conn.fake_motion(x, y))?;
    for _ in 0..notches {
        post(t, || held.button_down(button))?;
        held.button_up(button);
        t.conn.flush();
        thread::sleep(KEY_GAP);
    }
    drop(held);
    t.conn.sync();
    Ok(ActionEffect::unverifiable(format!("XTest scroll {direction:?} x{notches} at ({x}, {y})")))
}

/// When Caps Lock is active on X11, ASCII letters invert their Shift level.
#[must_use]
pub fn effective_shift_for_caps_lock(shifted: bool, ch: char, caps_lock_active: bool) -> bool {
    if caps_lock_active && ch.is_ascii_alphabetic() { !shifted } else { shifted }
}

fn type_text(
    t: &XTarget<'_>,
    raw: &str,
    newline_mode: crate::protocol::NewlineMode,
) -> Result<ActionEffect, ActionEffect> {
    let text = raw.replace("\r\n", "\n");
    if text.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')) {
        return Err(refused(RefusalCode::InvalidAction, "type_text cannot contain control characters"));
    }
    ensure_keyboard_focus(t)?;
    let shift = shift_keycode(t.conn);
    let caps_lock = t.conn.xkb_caps_lock_active();
    let mut held = Held::new(t.conn);
    let mut scratch: Option<ScratchKeyGuard<'_>> = None;
    let mut typed = 0usize;
    let mut may_move_focus = false;
    for c in text.chars() {
        let fail_or_partial = |err: ActionEffect| {
            if typed > 0 {
                ActionEffect::partial(typed as u32, format!("XTest typing interrupted after {typed} chars: {err:?}"))
                    .unwrap_or(err)
            } else {
                err
            }
        };
        t.fence.check().map_err(fail_or_partial)?;
        if !has_proven_keyboard_focus(t) {
            return Err(fail_or_partial(refused(
                RefusalCode::CoveredTarget,
                "keyboard focus left the target X11 window during typing",
            )));
        }
        // Tab and Enter are asked to move focus or submit, so what follows them is not tied to the first field.
        if !may_move_focus && matches!(t.field, Some(FieldFocus::Own(..))) {
            t.check_field().map_err(fail_or_partial)?;
        }
        may_move_focus |= c == '\t'
            || (matches!(c, '\n' | '\r') && newline_mode != crate::protocol::NewlineMode::ShiftEnter);
        let sym = char_keysym(c);
        let (code, raw_shifted) = match keycode_for(t.conn, sym) {
            Some((code, shifted)) if !t.conn.key_is_pressed(code) => (code, shifted),
            _ => {
                if scratch.is_none() {
                    scratch = ScratchKeyGuard::acquire(t.conn);
                }
                let Some(guard) = scratch.as_mut() else {
                    return Err(fail_or_partial(refused(
                        RefusalCode::BackgroundUnavailable,
                        "no spare keycode for text input",
                    )));
                };
                if t.conn.key_is_pressed(guard.code) || !guard.bind_sym(sym) {
                    return Err(fail_or_partial(refused(
                        RefusalCode::BackgroundUnavailable,
                        "keyboard remap for text input unavailable",
                    )));
                }
                (guard.code, false)
            }
        };
        let shifted = if c == '\n' && newline_mode == crate::protocol::NewlineMode::ShiftEnter {
            true
        } else {
            effective_shift_for_caps_lock(raw_shifted, c, caps_lock)
        };
        t.fence.check().map_err(fail_or_partial)?;
        // The user may bring another app forward at any moment: no client can move the focus between this read and the key.
        let frozen = t.conn.freeze();
        if !has_proven_keyboard_focus(t) {
            return Err(fail_or_partial(refused(
                RefusalCode::CoveredTarget,
                "keyboard focus left the target X11 window before key injection",
            )));
        }
        if shifted {
            if shift == 0 {
                return Err(fail_or_partial(refused(
                    RefusalCode::BackgroundUnavailable,
                    "keyboard has no Shift keycode",
                )));
            }
            sent(held.key_down(shift)).map_err(fail_or_partial)?;
        }
        sent(held.key_down(code)).map_err(fail_or_partial)?;
        held.key_up(code);
        if shifted {
            held.key_up(shift);
        }
        drop(frozen);
        typed += 1;
        thread::sleep(KEY_GAP);
    }
    drop(held);
    drop(scratch);
    t.conn.sync();
    Ok(ActionEffect::unverifiable(format!("XTest typed {typed} characters")))
}

fn press_chord(t: &XTarget<'_>, chord: &str) -> Result<ActionEffect, ActionEffect> {
    let (mods, key) = chord_keysyms(chord).map_err(|e| refused(RefusalCode::InvalidAction, e))?;
    let mut mod_codes = Vec::with_capacity(mods.len());
    for sym in mods {
        match t.conn.keycode(sym) {
            0 => return Err(refused(RefusalCode::InvalidAction, format!("modifier keysym {sym:#x} has no keycode"))),
            code => mod_codes.push(code),
        }
    }
    let Some((key_code, needs_shift)) = keycode_for(t.conn, key) else {
        return Err(refused(RefusalCode::InvalidAction, format!("keysym {key:#x} has no keycode")));
    };
    let codes = resolve_chord_modifiers(&mod_codes, shift_keycode(t.conn), needs_shift)
        .map_err(|e| refused(RefusalCode::BackgroundUnavailable, e))?;
    ensure_keyboard_focus(t)?;
    let _esc_guard = (key == XK_ESCAPE).then(|| t.escape_gate.map(SelfEscapeGate::begin_synthetic_escape)).flatten();
    t.fence.check()?;
    let frozen = t.conn.freeze();
    if !has_proven_keyboard_focus(t) {
        return Err(refused(RefusalCode::CoveredTarget, "keyboard focus left the target X11 window before the key"));
    }
    let mut held = Held::new(t.conn);
    for code in &codes {
        sent(held.key_down(*code))?;
    }
    sent(held.key_down(key_code))?;
    held.key_up(key_code);
    drop(held);
    drop(frozen);
    t.conn.sync();
    Ok(ActionEffect::unverifiable(format!("XTest key chord \"{chord}\" delivered")))
}

// ---------------------------------------------------------------------------------------------
// Foreground X11 CLIPBOARD paste with fail-closed backup & conditional restore
// ---------------------------------------------------------------------------------------------

// Target atom, actual property type and bytes. Aliases can have different encodings.
type SelectionData = Vec<(u64, u64, Vec<u8>)>;

enum ClipboardBackup {
    Empty,
    Data(SelectionData),
}

/// Outcome of `paste_x11`: the action effect plus an already-handed-off background clipboard
/// restore holder (when ownership stayed ours and a backup existed).
pub(super) struct PasteOutcome {
    pub effect: ActionEffect,
    pub restore_holder: Option<ClipboardRestoreHolder>,
}

/// Single replaceable background holder that serves restored user clipboard text after foreground
/// paste when no `CLIPBOARD_MANAGER` is present, exiting immediately on `SelectionClear`, wake pipe,
/// or drop (strictly bounded shutdown even against a wedged X server).
pub(super) struct ClipboardRestoreHolder {
    stop: Arc<AtomicBool>,
    wake_write: Option<OwnedFd>,
    done: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl ClipboardRestoreHolder {
    /// Atomically hand off `CLIPBOARD` ownership from `expected_prev_owner` (still alive!) to a
    /// dedicated restore holder window. If another client already claimed `CLIPBOARD` before the
    /// holder acquires it, aborts cleanly without overwriting the user's new clipboard.
    pub(super) fn handoff(display: &str, expected_prev_owner: u64, require_xvfb: bool, data: SelectionData) -> Option<Self> {
        let (wake_read, wake_write) = new_wake_pipe()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let done_clone = Arc::clone(&done);
        let disp = display.to_string();
        let ready = Arc::new((Mutex::new(None::<bool>), Condvar::new()));
        let ready_clone = Arc::clone(&ready);

        let handle = thread::Builder::new()
            .name("computah-clip-restore".to_string())
            .spawn(move || {
                let _done_signal = DoneSignal(done_clone);
                let signal = |ok: bool| {
                    if let Ok(mut guard) = ready_clone.0.lock() {
                        *guard = Some(ok);
                        ready_clone.1.notify_all();
                    }
                };
                let Ok(mut conn) = XConn::open(&disp, false) else { signal(false); return; };
                if require_xvfb && !conn.peer_is_xvfb() { signal(false); return; }
                let Some(win_id) = conn.create_helper_window_raw() else { signal(false); return; };
                let helper = MutHelperWindow { conn: &mut conn, window: win_id };
                let atoms = ClipboardAtoms::intern(helper.conn);
                // Verify CLIPBOARD is STILL owned by our live `temp_win` before claiming restore ownership.
                let claimed = atoms.clipboard != 0
                    && helper.conn.selection_owner(atoms.clipboard) == expected_prev_owner
                    && helper.conn.set_selection_owner(atoms.clipboard, helper.window)
                    && helper.conn.selection_owner(atoms.clipboard) == helper.window;
                signal(claimed);
                if !claimed {
                    return;
                }
                // If a clipboard manager exists, offer SAVE_TARGETS first so it can take over.
                if atoms.clipboard_manager != 0
                    && atoms.save_targets != 0
                    && helper.conn.selection_owner(atoms.clipboard_manager) != 0
                {
                    let _ = helper.conn.convert_selection(
                        atoms.clipboard_manager,
                        atoms.save_targets,
                        atoms.transfer_prop,
                        helper.window,
                    );
                }
                let wake_fd = wake_read.as_raw_fd();
                while !stop_clone.load(Ordering::Acquire) && !helper.conn.is_dead() {
                    if let Some(ev) = helper.conn.poll_selection_event_with_wake(Duration::from_millis(50), wake_fd) {
                        match ev {
                            SelectionEvent::Clear { window, selection }
                                if window == helper.window && selection == atoms.clipboard =>
                            {
                                break;
                            }
                            SelectionEvent::Request { owner, requestor, selection, target, property, time }
                                if owner == helper.window && selection == atoms.clipboard =>
                            {
                                let req = SelectionReq { requestor, selection, target, property, time };
                                let _ = serve_request(helper.conn, &atoms, req, &data);
                            }
                            SelectionEvent::Notify { requestor, selection, target, .. }
                                if requestor == helper.window
                                    && selection == atoms.clipboard_manager
                                    && target == atoms.save_targets =>
                            {
                                // Clipboard manager persisted the restored text; we can exit cleanly.
                                break;
                            }
                            _ => {}
                        }
                    }
                }
                drop(helper);
                drop(wake_read);
            })
            .ok()?;

        let (lock, cvar) = &*ready;
        let ok = lock
            .lock()
            .ok()
            .and_then(|guard| {
                cvar.wait_timeout_while(guard, Duration::from_millis(300), |v| v.is_none())
                    .ok()
                    .and_then(|(mut g, _)| g.take())
            })
            .unwrap_or(false);
        let mut holder = Self { stop, wake_write: Some(wake_write), done, thread: Some(handle) };
        if ok {
            Some(holder)
        } else {
            holder.stop();
            None
        }
    }

    pub(super) fn stop(&mut self) {
        stop_wake_thread(&self.stop, &mut self.wake_write, &self.done, &mut self.thread, SHUTDOWN_JOIN_TIMEOUT);
    }
}

impl Drop for ClipboardRestoreHolder {
    fn drop(&mut self) {
        self.stop();
    }
}

struct ClipboardAtoms {
    clipboard: u64,
    clipboard_manager: u64,
    save_targets: u64,
    targets: u64,
    incr: u64,
    transfer_prop: u64,
}

impl ClipboardAtoms {
    fn intern(conn: &XConn) -> Self {
        Self {
            clipboard: conn.intern_atom("CLIPBOARD"),
            clipboard_manager: conn.intern_atom("CLIPBOARD_MANAGER"),
            save_targets: conn.intern_atom("SAVE_TARGETS"),
            targets: conn.intern_atom("TARGETS"),
            incr: conn.intern_atom("INCR"),
            transfer_prop: conn.intern_atom("COMPUTAH_CLIPBOARD_TRANSFER"),
        }
    }


}

#[derive(Clone, Copy)]
struct SelectionReq {
    requestor: u64,
    selection: u64,
    target: u64,
    property: u64,
    time: c_ulong,
}

fn serve_request(conn: &XConn, atoms: &ClipboardAtoms, req: SelectionReq, data: &SelectionData) -> bool {
    let dest_prop = if req.property != 0 { req.property } else { req.target };
    let (prop, served_text) = if req.target == atoms.targets {
        let targets: Vec<_> = std::iter::once(atoms.targets).chain(data.iter().map(|d| d.0)).collect();
        let wrote = conn.set_property_atoms(req.requestor, dest_prop, &targets);
        (if wrote { dest_prop } else { 0 }, false)
    } else if let Some((_, ty, bytes)) = data.iter().find(|d| d.0 == req.target) {
        let wrote = conn.set_property_bytes(req.requestor, dest_prop, *ty, bytes);
        (if wrote { dest_prop } else { 0 }, wrote)
    } else {
        (0, false)
    };
    let _ = conn.send_selection_notify(req.requestor, req.selection, req.target, prop, req.time);
    served_text
}

fn read_selection_property(
    conn: &mut XConn,
    atoms: &ClipboardAtoms,
    win: u64,
    target: u64,
    max_bytes: usize,
) -> Result<(u64, i32, Vec<u8>), ActionEffect> {
    conn.delete_property(win, atoms.transfer_prop);
    if !conn.convert_selection(atoms.clipboard, target, atoms.transfer_prop, win) {
        return Err(refused(
            RefusalCode::BackgroundUnavailable,
            "failed to query existing X11 CLIPBOARD owner; refusing paste to preserve clipboard",
        ));
    }
    let deadline = Instant::now() + CLIPBOARD_READ_TIMEOUT;
    while let Some(rem) = deadline.checked_duration_since(Instant::now()) {
        let Some(ev) = conn.poll_selection_event(rem) else { break };
        if let SelectionEvent::Notify { requestor, selection, property, .. } = ev
            && requestor == win
            && selection == atoms.clipboard
        {
            if property == 0 {
                return Err(refused(
                    RefusalCode::BackgroundUnavailable,
                    "existing X11 CLIPBOARD owner rejected backup read; refusing paste",
                ));
            }
            let read_res = conn.read_property_bounded(win, property, 0, max_bytes);
            conn.delete_property(win, property);
            let (actual_type, format, bytes) = match read_res {
                Ok(Some(v)) => v,
                Ok(None) => {
                    return Err(refused(
                        RefusalCode::BackgroundUnavailable,
                        "failed to read X11 CLIPBOARD backup property; refusing paste",
                    ));
                }
                Err(()) => {
                    return Err(refused(
                        RefusalCode::BackgroundUnavailable,
                        "existing X11 CLIPBOARD payload exceeds safe backup limits; use type_text",
                    ));
                }
            };
            if actual_type == atoms.incr {
                return Err(refused(
                    RefusalCode::BackgroundUnavailable,
                    "existing X11 CLIPBOARD uses INCR streaming and cannot be safely snapshotted; use type_text",
                ));
            }
            return Ok((actual_type, format, bytes));
        }
    }
    Err(refused(
        RefusalCode::BackgroundUnavailable,
        "timed out reading existing X11 CLIPBOARD owner; refusing paste to preserve clipboard",
    ))
}

fn selection_targets(conn: &mut XConn, atoms: &ClipboardAtoms, win: u64) -> Result<Vec<u64>, ActionEffect> {
    let (_, format, raw_targets) =
        read_selection_property(conn, atoms, win, atoms.targets, MAX_CLIPBOARD_TARGETS_BYTES)?;
    if format != 32 {
        return Err(refused(
            RefusalCode::BackgroundUnavailable,
            "existing X11 CLIPBOARD TARGETS format is unsupported; refusing paste",
        ));
    }
    let target_atoms: Vec<u64> = raw_targets
        .as_chunks::<{ size_of::<c_ulong>() }>()
        .0
        .iter()
        .map(|a| c_ulong::from_ne_bytes(*a))
        .filter(|&a| a != 0)
        .collect();
    Ok(target_atoms)
}

pub(super) fn read_clipboard(conn: &mut XConn) -> Option<Vec<crate::ClipboardItem>> {
    let atoms = ClipboardAtoms::intern(conn);
    let owner = conn.selection_owner(atoms.clipboard);
    if owner == 0 { return Some(Vec::new()); }
    let win = conn.create_helper_window_raw()?;
    let helper = MutHelperWindow { conn, window: win };
    let targets = selection_targets(helper.conn, &atoms, win).ok()?;
    let mut remaining = MAX_CLIPBOARD_BACKUP_BYTES;
    let mut items: Vec<crate::ClipboardItem> = Vec::new();
    for &(name, format) in crate::clipboard::X11_FORMATS {
        let atom = helper.conn.intern_atom(name);
        if !targets.contains(&atom) || items.iter().any(|i| i.format == format) { continue; }
        let (_, bits, bytes) = read_selection_property(helper.conn, &atoms, win, atom, remaining).ok()?;
        if bits != 8 || helper.conn.selection_owner(atoms.clipboard) != owner { return None; }
        remaining = remaining.checked_sub(bytes.len())?;
        let item = crate::ClipboardItem::from_bytes(format, bytes)?;
        if format == crate::ClipboardFormat::FileUrl {
            for uri in item.data.lines().filter(|l| l.starts_with("file:///")) {
                items.push(crate::ClipboardItem { format, data: uri.to_owned() });
            }
        } else {
            items.push(item);
        }
    }
    Some(items)
}

fn backup_clipboard(conn: &mut XConn, atoms: &ClipboardAtoms, win: u64) -> Result<ClipboardBackup, ActionEffect> {
    if conn.selection_owner(atoms.clipboard) == 0 { return Ok(ClipboardBackup::Empty); }
    let target_atoms = selection_targets(conn, atoms, win)?;
    let names: Vec<String> = target_atoms.iter().filter_map(|&a| conn.atom_name(a)).collect();
    let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();
    if names.len() != target_atoms.len() || !is_restorable_clipboard_targets(&name_refs) {
        return Err(refused(
            RefusalCode::BackgroundUnavailable,
            "existing X11 CLIPBOARD contains non-text formats that cannot be losslessly restored; use type_text",
        ));
    }
    let mut saved = Vec::new();
    let mut remaining = MAX_CLIPBOARD_BACKUP_BYTES;
    for (target, name) in target_atoms.into_iter().zip(names) {
        if !is_restorable_clipboard_targets(&[&name]) { continue; } // protocol metadata
        if saved.len() >= 16 {
            return Err(refused(RefusalCode::BackgroundUnavailable, "too many clipboard representations"));
        }
        let (ty, bits, bytes) = read_selection_property(conn, atoms, win, target, remaining)?;
        if bits != 8 || bytes.len() > remaining {
            return Err(refused(RefusalCode::BackgroundUnavailable, "cannot restore X11 clipboard representation"));
        }
        remaining -= bytes.len();
        saved.push((target, ty, bytes));
    }
    Ok(ClipboardBackup::Data(saved))
}

struct MutHelperWindow<'a> {
    conn: &'a mut XConn,
    window: u64,
}

impl Drop for MutHelperWindow<'_> {
    fn drop(&mut self) {
        self.conn.destroy_helper_window_raw(self.window);
    }
}

fn finish_clipboard_restore(
    helper: &MutHelperWindow<'_>,
    atoms: &ClipboardAtoms,
    display: Option<&str>,
    require_xvfb: bool,
    backup: ClipboardBackup,
    ownership_lost: bool,
) -> Option<ClipboardRestoreHolder> {
    if ownership_lost || helper.conn.selection_owner(atoms.clipboard) != helper.window {
        return None;
    }
    match backup {
        ClipboardBackup::Empty => {
            if helper.conn.selection_owner(atoms.clipboard) == helper.window {
                let _ = helper.conn.set_selection_owner(atoms.clipboard, 0);
            }
            None
        }
        ClipboardBackup::Data(bytes) => {
            // Perform restore handoff WHILE `helper.window` is still alive and owns CLIPBOARD so
            // there is no gap where CLIPBOARD becomes unowned before the restore holder claims it.
            display.and_then(|d| ClipboardRestoreHolder::handoff(d, helper.window, require_xvfb, bytes))
        }
    }
}

/// Foreground-only X11 paste: fail-closed clipboard backup -> re-verify focus -> serve typed
/// `CLIPBOARD` -> re-verify focus right before `Ctrl+V` -> wait for selection transfer ->
/// atomically hand off restored clipboard while `temp_win` is still alive.
#[allow(clippy::too_many_arguments, reason = "proven window, payload, fence and target field")]
pub(super) fn paste_x11(
    conn: &mut XConn,
    display: Option<&str>,
    require_xvfb: bool,
    xid: u64,
    pid: u32,
    payload: &crate::PastePayload,
    fence: &RevocationFence,
    field: Option<FieldFocus<'_>>,
) -> PasteOutcome {
    let fail = |eff: ActionEffect| PasteOutcome { effect: eff, restore_holder: None };
    if !conn.has_xtest() {
        return fail(refused(RefusalCode::BackgroundUnavailable, "the X server does not offer the XTEST extension"));
    }
    if conn.window_pid(xid) != Some(pid) {
        return fail(refused(RefusalCode::SurfaceIdentityUnproven, "X11 window is no longer owned by the leased PID"));
    }
    {
        let target = XTarget { conn, xid, pid, fence, escape_gate: None, field };
        if let Err(eff) = ensure_keyboard_focus(&target) {
            return fail(eff);
        }
    }
    let ctrl_code = conn.keycode(XK_CONTROL_L);
    let Some((v_code, v_shift)) = keycode_for(conn, u64::from(b'v')) else {
        return fail(refused(RefusalCode::BackgroundUnavailable, "keyboard has no 'v' keycode for Ctrl+V paste"));
    };
    if ctrl_code == 0 || v_shift {
        return fail(refused(
            RefusalCode::BackgroundUnavailable,
            "keyboard lacks Control_L or unshifted 'v' for Ctrl+V paste",
        ));
    }
    let atoms = ClipboardAtoms::intern(conn);
    let Some((names, bytes)) = crate::clipboard::x11_payload(payload) else {
        return fail(refused(RefusalCode::InvalidAction, "invalid clipboard payload"));
    };
    let data: SelectionData = names.into_iter().map(|name| {
        let atom = conn.intern_atom(name);
        (atom, atom, bytes.clone())
    }).collect();
    if atoms.clipboard == 0 || atoms.targets == 0 || data.iter().any(|d| d.0 == 0) {
        return fail(refused(RefusalCode::BackgroundUnavailable, "failed to intern X11 CLIPBOARD atoms"));
    }
    let Some(win) = conn.create_helper_window_raw() else {
        return fail(refused(RefusalCode::BackgroundUnavailable, "failed to create X11 clipboard helper window"));
    };
    let helper = MutHelperWindow { conn, window: win };

    // 1. Fail-closed backup of any existing clipboard contents before touching CLIPBOARD.
    let prior_owner = helper.conn.selection_owner(atoms.clipboard);
    let backup = match backup_clipboard(helper.conn, &atoms, helper.window) {
        Ok(b) => b,
        Err(eff) => return fail(eff),
    };

    if let Err(eff) = fence.check() {
        return fail(eff);
    }
    // Re-verify PID & focus after clipboard backup (which may have waited up to 600ms) before
    // mutating CLIPBOARD ownership.
    if helper.conn.window_pid(xid) != Some(pid) {
        return fail(refused(RefusalCode::SurfaceIdentityUnproven, "X11 window is no longer owned by the leased PID"));
    }
    if !helper.conn.focus_is_owned_or_transient_popup(xid, pid) {
        return fail(refused(
            RefusalCode::CoveredTarget,
            "keyboard focus left the target X11 window during clipboard backup",
        ));
    }

    // 2. Claim CLIPBOARD ownership, then re-verify PID, focus, and fence right BEFORE Ctrl+V.
    if helper.conn.selection_owner(atoms.clipboard) != prior_owner {
        return fail(refused(RefusalCode::UserActive, "clipboard changed during backup"));
    }
    if !helper.conn.set_selection_owner(atoms.clipboard, helper.window)
        || helper.conn.selection_owner(atoms.clipboard) != helper.window
    {
        return fail(refused(RefusalCode::BackgroundUnavailable, "failed to claim X11 CLIPBOARD ownership"));
    }

    let pre_paste_err = if let Err(eff) = fence.check() {
        Some(eff)
    } else if helper.conn.window_pid(xid) != Some(pid) {
        Some(refused(RefusalCode::SurfaceIdentityUnproven, "X11 window is no longer owned by the leased PID"))
    } else if !helper.conn.focus_is_owned_or_transient_popup(xid, pid) {
        Some(refused(RefusalCode::CoveredTarget, "keyboard focus left the target X11 window before Ctrl+V paste"))
    } else {
        field.and_then(|field| field.check().err())
    };
    if let Some(eff) = pre_paste_err {
        let restore_holder = finish_clipboard_restore(&helper, &atoms, display, require_xvfb, backup, false);
        return PasteOutcome { effect: eff, restore_holder };
    }

    let paste_send = {
        let target = XTarget { conn: helper.conn, xid, pid, fence, escape_gate: None, field: None };
        let mut held = Held::new(target.conn);
        post(&target, || held.key_down(ctrl_code)).and_then(|()| post(&target, || held.key_down(v_code))).map(|()| {
            held.key_up(v_code);
            drop(held);
            target.conn.flush();
        })
    };
    if let Err(eff) = paste_send {
        let restore_holder = finish_clipboard_restore(&helper, &atoms, display, require_xvfb, backup, false);
        return PasteOutcome { effect: eff, restore_holder };
    }

    // 3. Serve SelectionRequest events for the prepared payload until transferred or deadline expires.
    let mut transferred = false;
    let mut ownership_lost = false;
    let mut deadline = Instant::now() + CLIPBOARD_SERVE_TIMEOUT;
    while !helper.conn.is_dead() && !fence.is_revoked() {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        let Some(ev) = helper.conn.poll_selection_event(rem.min(Duration::from_millis(25))) else {
            continue;
        };
        match ev {
            SelectionEvent::Clear { window, selection } if window == helper.window && selection == atoms.clipboard => {
                ownership_lost = true;
                break;
            }
            SelectionEvent::Request { owner, requestor, selection, target, property, time }
                if owner == helper.window && selection == atoms.clipboard =>
            {
                let req = SelectionReq { requestor, selection, target, property, time };
                let sent = serve_request(helper.conn, &atoms, req, &data);
                if sent && !transferred {
                    transferred = true;
                    let grace = Instant::now() + CLIPBOARD_POST_TRANSFER_GRACE;
                    if grace < deadline {
                        deadline = grace;
                    }
                }
            }
            _ => {}
        }
    }

    // 4. Atomically hand off restored clipboard while `helper.window` is STILL alive (only if
    //    ownership remained ours). `helper` drops afterwards, destroying `temp_win` cleanly.
    let restore_holder = finish_clipboard_restore(&helper, &atoms, display, require_xvfb, backup, ownership_lost);

    let effect = if fence.is_revoked() {
        refused(RefusalCode::LeaseRevoked, "foreground lock was revoked during X11 paste")
    } else if transferred {
        ActionEffect::unverifiable(format!("X11 foreground paste delivered {} bytes via CLIPBOARD", bytes.len()))
    } else {
        ActionEffect::suspected_noop("target application did not request X11 CLIPBOARD data after Ctrl+V")
    };
    PasteOutcome { effect, restore_holder }
}

#[cfg(test)]
mod tests {
    use super::{
        background_insert_offset, default_click_action_priority,
        is_background_popup_trigger_role, is_context_menu_action, is_web_document_role,
        scroll_action_names_for_direction, scroll_action_repeat_count, splice_at_offset,
    };
    use crate::protocol::ScrollDirection;

    #[test]
    fn a_covered_area_is_given_in_window_coordinates() {
        let rect = |x, y, width, height| crate::protocol::Rect { x, y, width, height };
        let text = super::covered_area(rect(445.0, 300.0, 380.0, 240.0), rect(65.0, 109.0, 760.0, 540.0));
        assert!(text.contains("x 380 to 760, y 191 to 431 of this window"), "{text}");
    }

    #[test]
    fn unfocused_background_typing_appends_unless_caret_was_placed() {
        // GTK3 parks an unfocused entry's caret at 0 after set_text: typing must append, not prepend.
        assert_eq!(background_insert_offset(false, Some(0), None, 5), 5);
        assert_eq!(background_insert_offset(false, None, None, 5), 5);
        // A caret the agent placed with select_text (and still live) is honored.
        assert_eq!(background_insert_offset(false, Some(0), Some(0), 5), 0);
        assert_eq!(background_insert_offset(false, Some(2), Some(3), 5), 5);
        // A focused field's caret is a real insertion point; out-of-range carets fall back to the end.
        assert_eq!(background_insert_offset(true, Some(2), None, 5), 2);
        assert_eq!(background_insert_offset(true, Some(9), None, 5), 5);
        assert_eq!(background_insert_offset(true, Some(-1), None, 5), 5);
    }

    #[test]
    fn splice_at_offset_counts_scalars_or_utf16_units() {
        assert_eq!(splice_at_offset("Alice", 5, false, " Smith").as_deref(), Some("Alice Smith"));
        assert_eq!(splice_at_offset("Alice", 0, false, ">").as_deref(), Some(">Alice"));
        assert_eq!(splice_at_offset("a😀b", 2, false, "-").as_deref(), Some("a😀-b"));
        assert_eq!(splice_at_offset("a😀b", 3, true, "-").as_deref(), Some("a😀-b"));
        assert_eq!(splice_at_offset("a😀b", 2, true, "-"), None);
        assert_eq!(splice_at_offset("ab", 3, false, "-"), None);
    }

    #[test]
    fn scroll_action_names_cover_all_four_directions() {
        assert_eq!(scroll_action_names_for_direction(ScrollDirection::Down), &["scrollDown", "scrollForward"]);
        assert_eq!(scroll_action_names_for_direction(ScrollDirection::Up), &["scrollUp", "scrollBackward"]);
        assert_eq!(scroll_action_names_for_direction(ScrollDirection::Right), &["scrollRight"]);
        assert_eq!(scroll_action_names_for_direction(ScrollDirection::Left), &["scrollLeft"]);
    }

    #[test]
    fn scroll_action_repeat_count_is_bounded_and_handles_non_finite() {
        assert_eq!(scroll_action_repeat_count(1.0), 1);
        assert_eq!(scroll_action_repeat_count(3.0), 1);
        assert_eq!(scroll_action_repeat_count(6.0), 2);
        assert_eq!(scroll_action_repeat_count(100.0), 5);
        assert_eq!(scroll_action_repeat_count(-9.0), 3);
        assert_eq!(scroll_action_repeat_count(f64::NAN), 1);
        assert_eq!(scroll_action_repeat_count(f64::INFINITY), 1);
    }

    #[test]
    fn background_popup_trigger_and_click_action_priority_exclude_context_menus() {
        assert!(is_background_popup_trigger_role("combo box"));
        assert!(is_background_popup_trigger_role("Combo Box"));
        assert!(!is_background_popup_trigger_role("push button"));
        assert!(!is_background_popup_trigger_role("menu item"));

        let prio = default_click_action_priority();
        assert!(prio.contains(&"clickancestor"));
        assert!(prio.contains(&"dodefault"));
        assert!(prio.iter().all(|a| !is_context_menu_action(a)));
        assert!(is_context_menu_action("showContextMenu"));
        assert!(!is_context_menu_action("clickAncestor"));
        assert!(is_web_document_role("document web"));
        assert!(is_web_document_role("document frame"));
        assert!(!is_web_document_role("frame"));
    }
}
