use std::collections::{HashMap, HashSet};

use crate::DeliveryMode;
use crate::policy::{normalize_key_chord, refused_key_chord_in_mode};
use crate::receipt::{ActionEffect, ReadbackEvidence, RefusalCode};

/// Minimum supported Windows build: Windows 10 1903 (May 2019 Update), where Per-Monitor V2 DPI,
/// UI Automation, and `PrintWindow(PW_RENDERFULLCONTENT)` are consistently supported.
pub(crate) const MIN_WINDOWS_BUILD: u32 = 18_362;
pub(crate) const MIN_WINDOWS_OS_VERSION: &str = "10.0.18362";

pub(crate) fn is_supported_windows_build(major: u32, build: u32) -> bool {
    major > 10 || (major == 10 && build >= MIN_WINDOWS_BUILD)
}

/// Maps a physical virtual-desktop pixel onto Microsoft's `MOUSEEVENTF_ABSOLUTE |
/// MOUSEEVENTF_VIRTUALDESK` 65,536-bin grid (`ceil(offset * 65536 / span)`), matching Windows'
/// kernel/WPF inverse `(normalized * span) >> 16 == offset` for every representable span <= 65,536.
pub(crate) fn absolute_axis(pixel: i32, origin: i32, span: i32) -> Option<i32> {
    let span = i64::from(span);
    if !(1..=65_536).contains(&span) {
        return None;
    }
    let offset = i64::from(pixel) - i64::from(origin);
    if !(0..span).contains(&offset) {
        return None;
    }
    let normalized = (offset * 65_536 + span - 1) / span;
    Some(normalized.clamp(0, 65_535) as i32)
}

/// Physical-pixel cursor tolerance accounting for `SendInput` 16-bit absolute coordinate
/// quantization on high-DPI and multi-monitor virtual desktops.
pub(crate) const CURSOR_TOLERANCE_PX: u32 = 1;

pub(crate) fn cursor_within_tolerance(cursor: (i32, i32), target: (i32, i32)) -> bool {
    cursor.0.abs_diff(target.0) <= CURSOR_TOLERANCE_PX && cursor.1.abs_diff(target.1) <= CURSOR_TOLERANCE_PX
}

/// Maximum total byte budget preserved across all clipboard formats before refusing paste.
pub(crate) const CLIPBOARD_TOTAL_BUDGET_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClipboardFormatKind {
    /// Standard or registered clipboard format backed by an `HGLOBAL` memory block.
    HGlobal,
    /// Non-`HGLOBAL` GDI/object/owner/private handle or undocumented format: must fail closed.
    Unsupported,
}

/// Classify a Win32 clipboard format ID as safely copyable via `GlobalSize`/`GlobalLock` or
/// unsupported (GDI object handles, owner-drawn, private ranges).
pub(crate) fn classify_clipboard_format(format: u32) -> ClipboardFormatKind {
    match format {
        // Standard HGLOBAL-backed formats:
        // 1=CF_TEXT, 4=CF_SYLK, 5=CF_DIF, 6=CF_TIFF, 7=CF_OEMTEXT, 8=CF_DIB,
        // 10=CF_PENDATA, 11=CF_RIFF, 12=CF_WAVE, 13=CF_UNICODETEXT,
        // 15=CF_HDROP, 16=CF_LOCALE, 17=CF_DIBV5, 0x0081=CF_DSPTEXT
        1 | 4 | 5 | 6 | 7 | 8 | 10 | 11 | 12 | 13 | 15 | 16 | 17 | 0x0081 => ClipboardFormatKind::HGlobal,
        // Registered clipboard formats (RegisterClipboardFormatW returns 0xC000..=0xFFFF):
        // HTML Format, Rich Text Format, UniformResourceLocatorW, Shell IDList Array, etc.
        0xC000..=0xFFFF => ClipboardFormatKind::HGlobal,
        // Non-HGLOBAL GDI/object/owner/private handles:
        // 2=CF_BITMAP, 3=CF_METAFILEPICT, 9=CF_PALETTE, 14=CF_ENHMETAFILE,
        // 0x80=CF_OWNERDISPLAY, 0x82=CF_DSPBITMAP, 0x83=CF_DSPMETAFILEPICT,
        // 0x8E=CF_DSPENHMETAFILE, 0x200..=0x2FF=CF_PRIVATE*, 0x300..=0x3FF=CF_GDIOBJ*, etc.
        _ => ClipboardFormatKind::Unsupported,
    }
}

/// Returns true when an HRESULT indicates a disconnected/dead COM/RPC UIA server requiring a fresh
/// `CUIAutomation8` instance.
pub(crate) fn is_disconnected_hresult(code: i32) -> bool {
    const RPC_E_DISCONNECTED: i32 = 0x8001_0108_u32 as i32;
    const RPC_E_SERVER_DIED: i32 = 0x8001_0007_u32 as i32;
    const RPC_E_SERVER_DIED_DNE: i32 = 0x8001_0012_u32 as i32;
    const CO_E_OBJNOTCONNECTED: i32 = 0x8004_01FD_u32 as i32;
    const RPC_S_SERVER_UNAVAILABLE_HR: i32 = 0x8007_06BA_u32 as i32;
    matches!(
        code,
        RPC_E_DISCONNECTED
            | RPC_E_SERVER_DIED
            | RPC_E_SERVER_DIED_DNE
            | CO_E_OBJNOTCONNECTED
            | RPC_S_SERVER_UNAVAILABLE_HR
    )
}

/// Returns true when a COM/UIA HRESULT indicates a stale, detached, or transient UIA element
/// (such as a re-rendered Electron/Chromium DOM node) that may safely trigger one-shot rebind
/// before any mutation has been dispatched.
#[allow(dead_code, reason = "consumed by windows/uia.rs on target_os = windows and tested cross-platform")]
pub(crate) fn is_stale_uia_hresult(code: i32) -> bool {
    const UIA_E_ELEMENTNOTAVAILABLE: i32 = 0x8004_0201_u32 as i32;
    const E_FAIL: i32 = 0x8000_4005_u32 as i32;
    const UIA_E_INVALIDOPERATION: i32 = 0x8013_1509_u32 as i32;
    is_disconnected_hresult(code)
        || matches!(code, UIA_E_ELEMENTNOTAVAILABLE | E_FAIL | UIA_E_INVALIDOPERATION)
}

/// Cycle detector keyed by UIA `runtime_id` preventing infinite loops on malformed/cyclic UIA trees.
#[derive(Debug, Default)]
pub(crate) struct CycleGuard {
    visited: HashSet<Vec<i32>>,
}

impl CycleGuard {
    /// Returns `true` if the node has not been visited yet (or lacks a runtime ID), `false` on a cycle.
    pub(crate) fn enter(&mut self, runtime_id: Option<&[i32]>) -> bool {
        match runtime_id {
            Some(rid) if !rid.is_empty() => self.visited.insert(rid.to_vec()),
            _ => true,
        }
    }
}

pub(crate) const MAX_PERSISTENT_IDS_PER_WINDOW: usize = 1_500;
pub(crate) const HARD_MAX_PERSISTENT_IDS_PER_WINDOW: usize = 3_000;

#[derive(Debug, Clone, Copy)]
struct IdTableEntry {
    id: u32,
    last_seen: u64,
}

/// Persistent per-window `(UIA runtime_id -> u32)` identity table matching macOS's
/// `WindowElementIdTable` so unchanged elements keep stable `[N]` IDs across `read` and
/// `screenshot` calls, LRU-pruned past 3,000 entries while protecting retained snapshot IDs.
#[derive(Debug)]
pub(crate) struct WindowElementIdTable {
    next_id: u32,
    access_seq: u64,
    by_runtime_id: HashMap<Vec<i32>, IdTableEntry>,
}

impl Default for WindowElementIdTable {
    fn default() -> Self {
        Self { next_id: 1, access_seq: 0, by_runtime_id: HashMap::new() }
    }
}

impl WindowElementIdTable {
    pub(crate) fn is_empty(&self) -> bool {
        self.by_runtime_id.is_empty()
    }

    pub(crate) fn id_for(&mut self, runtime_id: Option<&[i32]>, used_in_walk: &mut HashSet<u32>) -> u32 {
        if let Some(rid) = runtime_id
            && !rid.is_empty()
            && let Some(entry) = self.by_runtime_id.get_mut(rid)
            && used_in_walk.insert(entry.id)
        {
            self.access_seq = self.access_seq.saturating_add(1);
            entry.last_seen = self.access_seq;
            return entry.id;
        }
        let mut id = self.next_id.max(1);
        while id == 0 || !used_in_walk.insert(id) {
            id = id.wrapping_add(1).max(1);
        }
        self.next_id = id.wrapping_add(1).max(1);
        self.access_seq = self.access_seq.saturating_add(1);
        if let Some(rid) = runtime_id
            && !rid.is_empty()
        {
            self.by_runtime_id.insert(rid.to_vec(), IdTableEntry { id, last_seen: self.access_seq });
        }
        id
    }

    pub(crate) fn prune_after_walk(
        &mut self,
        live_ids: &HashSet<u32>,
        retained_ids: &HashSet<u32>,
        complete_window_walk: bool,
    ) {
        if complete_window_walk && self.by_runtime_id.len() > MAX_PERSISTENT_IDS_PER_WINDOW {
            self.by_runtime_id.retain(|_, entry| live_ids.contains(&entry.id) || retained_ids.contains(&entry.id));
        }
        if self.by_runtime_id.len() > HARD_MAX_PERSISTENT_IDS_PER_WINDOW {
            let mut evictable: Vec<(u64, Vec<i32>)> = self
                .by_runtime_id
                .iter()
                .filter(|(_, entry)| !live_ids.contains(&entry.id) && !retained_ids.contains(&entry.id))
                .map(|(rid, entry)| (entry.last_seen, rid.clone()))
                .collect();
            evictable.sort_unstable_by_key(|(last_seen, _)| *last_seen);
            let to_remove = self.by_runtime_id.len().saturating_sub(HARD_MAX_PERSISTENT_IDS_PER_WINDOW);
            for (_, rid) in evictable.into_iter().take(to_remove) {
                self.by_runtime_id.remove(&rid);
            }
            // Hard cap invariant: if retained snapshots still keep the table above the hard cap,
            // evict the oldest non-live entries so the table can never grow unboundedly.
            if self.by_runtime_id.len() > HARD_MAX_PERSISTENT_IDS_PER_WINDOW {
                let mut overflow: Vec<(u64, Vec<i32>)> = self
                    .by_runtime_id
                    .iter()
                    .filter(|(_, entry)| !live_ids.contains(&entry.id))
                    .map(|(rid, entry)| (entry.last_seen, rid.clone()))
                    .collect();
                overflow.sort_unstable_by_key(|(last_seen, _)| *last_seen);
                let extra = self.by_runtime_id.len().saturating_sub(HARD_MAX_PERSISTENT_IDS_PER_WINDOW);
                for (_, rid) in overflow.into_iter().take(extra) {
                    self.by_runtime_id.remove(&rid);
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.by_runtime_id.len()
    }
}

fn normalize_windows_chord(raw: &str) -> Result<String, String> {
    let (modifiers, key) = raw.rsplit_once('+').unwrap_or(("", raw));
    if !key.trim().eq_ignore_ascii_case("insert") {
        return normalize_key_chord(raw);
    }
    if modifiers.is_empty() && !raw.contains('+') {
        return Ok("insert".into());
    }
    let mut normalized = normalize_key_chord(&format!("{modifiers}+0"))?;
    normalized.pop();
    normalized.push_str("insert");
    Ok(normalized)
}

pub(crate) fn refused_windows_chord(raw: &str, mode: DeliveryMode) -> Option<String> {
    let chord = normalize_windows_chord(raw).ok()?;
    let (mods, key) = chord.rsplit_once('+').unwrap_or(("", chord.as_str()));
    let has = |modifier| mods.split('+').any(|m| m == modifier);
    if has("cmd")
        || (has("alt") && matches!(key, "tab" | "escape" | "space" | "f4"))
        || (has("ctrl") && (key == "escape" || (has("alt") && key == "delete")))
    {
        return Some("Windows system, shell, and session shortcuts are refused".into());
    }
    if mode == DeliveryMode::Background
        && ((has("ctrl") && matches!(key, "c" | "x" | "v" | "insert"))
            || (has("shift") && matches!(key, "insert" | "delete")))
    {
        return Some("Windows clipboard shortcuts are refused in background mode".into());
    }
    if key == "insert" { None } else { refused_key_chord_in_mode(raw, mode) }
}

pub(crate) fn chord_to_vk(raw: &str) -> Result<Vec<u16>, String> {
    let chord = normalize_windows_chord(raw)?;
    chord
        .split('+')
        .map(|key| {
            Ok(match key {
                "ctrl" => 0x11,
                "alt" => 0x12,
                "shift" => 0x10,
                "cmd" => 0x5b,
                "backspace" => 0x08,
                "tab" => 0x09,
                "return" => 0x0d,
                "escape" => 0x1b,
                "space" => 0x20,
                "pageup" => 0x21,
                "pagedown" => 0x22,
                "end" => 0x23,
                "home" => 0x24,
                "left" => 0x25,
                "up" => 0x26,
                "right" => 0x27,
                "down" => 0x28,
                "insert" => 0x2d,
                "delete" => 0x2e,
                ";" => 0xba,
                "=" => 0xbb,
                "," => 0xbc,
                "-" => 0xbd,
                "." => 0xbe,
                "/" => 0xbf,
                "`" => 0xc0,
                "[" => 0xdb,
                "\\" => 0xdc,
                "]" => 0xdd,
                "'" => 0xde,
                letter if letter.len() == 1 && letter.as_bytes()[0].is_ascii_alphanumeric() => {
                    u16::from(letter.as_bytes()[0].to_ascii_uppercase())
                }
                f if f.starts_with('f') => 0x6f + f[1..].parse::<u16>().map_err(|e| e.to_string())?,
                _ => return Err(format!("{key} has no supported Windows virtual key")),
            })
        })
        .collect()
}

/// Specification for a plain navigation/submit key that can be posted safely in background mode
/// via `PostMessageW(WM_KEYDOWN / WM_CHAR / WM_KEYUP)` without modifiers or focus steal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code, reason = "consumed by windows/input.rs on target_os = windows and tested cross-platform")]
pub(crate) struct BackgroundKeySpec {
    pub(crate) vk: u16,
    pub(crate) char_code: Option<u16>,
    pub(crate) extended: bool,
}

/// Map a plain modifier-free navigation/submit key chord to its Win32 `PostMessageW` key spec.
/// Returns `None` for any modifier chord, printable typing key, function key, or unknown key.
#[allow(dead_code, reason = "consumed by windows/input.rs and mod.rs on target_os = windows")]
pub(crate) fn background_key_spec(raw: &str) -> Option<BackgroundKeySpec> {
    let chord = normalize_windows_chord(raw).ok()?;
    if chord.contains('+') {
        return None;
    }
    Some(match chord.as_str() {
        "return" => BackgroundKeySpec { vk: 0x0d, char_code: Some(0x0d), extended: false },
        "tab" => BackgroundKeySpec { vk: 0x09, char_code: Some(0x09), extended: false },
        "escape" => BackgroundKeySpec { vk: 0x1b, char_code: Some(0x1b), extended: false },
        "space" => BackgroundKeySpec { vk: 0x20, char_code: Some(0x20), extended: false },
        "backspace" => BackgroundKeySpec { vk: 0x08, char_code: Some(0x08), extended: false },
        "delete" => BackgroundKeySpec { vk: 0x2e, char_code: None, extended: true },
        "left" => BackgroundKeySpec { vk: 0x25, char_code: None, extended: true },
        "up" => BackgroundKeySpec { vk: 0x26, char_code: None, extended: true },
        "right" => BackgroundKeySpec { vk: 0x27, char_code: None, extended: true },
        "down" => BackgroundKeySpec { vk: 0x28, char_code: None, extended: true },
        "home" => BackgroundKeySpec { vk: 0x24, char_code: None, extended: true },
        "end" => BackgroundKeySpec { vk: 0x23, char_code: None, extended: true },
        "pageup" => BackgroundKeySpec { vk: 0x21, char_code: None, extended: true },
        "pagedown" => BackgroundKeySpec { vk: 0x22, char_code: None, extended: true },
        _ => return None,
    })
}

/// True when `raw` is a plain navigation/submit key deliverable via background `PostMessageW`.
#[allow(dead_code, reason = "consumed by windows/mod.rs and input.rs on target_os = windows")]
pub(crate) fn is_background_postable_key(raw: &str) -> bool {
    background_key_spec(raw).is_some()
}

/// Construct the standard Win32 `lParam` bitfield for `WM_KEYDOWN` / `WM_CHAR` / `WM_KEYUP`.
#[allow(dead_code, reason = "consumed by windows/input.rs on target_os = windows and tested cross-platform")]
pub(crate) fn win32_key_lparam(scan_code: u8, extended: bool, is_up: bool) -> isize {
    let mut bits: u32 = 1; // repeat count = 1
    bits |= u32::from(scan_code) << 16;
    if extended {
        bits |= 1 << 24;
    }
    if is_up {
        bits |= (1 << 30) | (1 << 31);
    }
    bits as usize as isize
}

#[derive(Clone, Copy)]
pub(crate) enum BinaryState {
    Checked,
    Expanded,
}

impl BinaryState {
    fn label(self, on: bool) -> &'static str {
        match (self, on) {
            (Self::Checked, true) => "checked",
            (Self::Checked, false) => "unchecked",
            (Self::Expanded, true) => "expanded",
            (Self::Expanded, false) => "collapsed",
        }
    }
}

pub(crate) fn set_binary_state(
    element_id: u32,
    state: BinaryState,
    before: Option<bool>,
    desired: bool,
    mutate: impl FnOnce() -> Result<Option<bool>, ActionEffect>,
) -> ActionEffect {
    let expected = state.label(desired);
    let Some(before) = before else {
        return ActionEffect::refused(
            RefusalCode::BackgroundUnavailable,
            format!("cannot set {expected}: UIA did not report a binary state"),
        );
    };
    let readback = || {
        ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
            element_id,
            observed_value: expected.to_string(),
            expected_value: Some(expected.to_string()),
        })
    };
    if before == desired {
        return readback();
    }
    match mutate() {
        Ok(Some(after)) if after == desired => match state {
            BinaryState::Checked => {
                ActionEffect::confirmed_one(ReadbackEvidence::CheckedFlipped { element_id, before, after })
            }
            BinaryState::Expanded => readback(),
        },
        Ok(Some(_)) => ActionEffect::suspected_noop(format!("UIA read-back did not become {expected}")),
        Ok(None) => ActionEffect::unverifiable(format!("UIA dispatched {expected}, but no binary state was read back")),
        Err(effect) => effect,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        WindowElementIdTable, background_key_spec, is_background_postable_key, is_stale_uia_hresult, win32_key_lparam,
    };
    use std::collections::HashSet;

    #[test]
    fn id_table_tracks_length() {
        let mut table = WindowElementIdTable::default();
        assert_eq!(table.len(), 0);
        let mut used = HashSet::new();
        let first = table.id_for(Some(&[1, 2]), &mut used);
        used.clear();
        assert_eq!(table.id_for(Some(&[1, 2]), &mut used), first);
        assert_eq!(table.len(), 1);
    }

    #[test]
    fn background_key_spec_accepts_plain_navigation_keys_and_rejects_modifiers_and_text() {
        for (raw, vk, char_code, extended) in [
            ("Enter", 0x0d, Some(0x0d), false),
            ("Return", 0x0d, Some(0x0d), false),
            ("Tab", 0x09, Some(0x09), false),
            ("Escape", 0x1b, Some(0x1b), false),
            ("Space", 0x20, Some(0x20), false),
            ("Backspace", 0x08, Some(0x08), false),
            ("Delete", 0x2e, None, true),
            ("Left", 0x25, None, true),
            ("ArrowRight", 0x27, None, true),
            ("Up", 0x26, None, true),
            ("Down", 0x28, None, true),
            ("Home", 0x24, None, true),
            ("End", 0x23, None, true),
            ("PageUp", 0x21, None, true),
            ("PageDown", 0x22, None, true),
        ] {
            assert!(is_background_postable_key(raw), "expected {raw} to be background-postable");
            let Some(spec) = background_key_spec(raw) else { panic!("missing spec for {raw}") };
            assert_eq!((spec.vk, spec.char_code, spec.extended), (vk, char_code, extended), "{raw}");
        }
        for rejected in ["ctrl+c", "ctrl+v", "ctrl+a", "alt+tab", "shift+enter", "shift+tab", "a", "1", "f5", ""] {
            assert!(!is_background_postable_key(rejected), "expected {rejected} to stay foreground-only");
        }
        let down = win32_key_lparam(0x1c, false, false);
        let up = win32_key_lparam(0x1c, false, true);
        let ext_down = win32_key_lparam(0x4d, true, false);
        assert_eq!(down, 0x001c_0001);
        assert_eq!(up, 0xc01c_0001_u32 as usize as isize);
        assert_eq!(ext_down, 0x014d_0001);
    }

    #[test]
    fn stale_uia_hresult_detects_detached_and_disconnected_only() {
        assert!(is_stale_uia_hresult(0x8004_0201_u32 as i32)); // UIA_E_ELEMENTNOTAVAILABLE
        assert!(is_stale_uia_hresult(0x8000_4005_u32 as i32)); // E_FAIL
        assert!(is_stale_uia_hresult(0x8013_1509_u32 as i32)); // UIA_E_INVALIDOPERATION
        assert!(is_stale_uia_hresult(0x8001_0108_u32 as i32)); // RPC_E_DISCONNECTED
        assert!(!is_stale_uia_hresult(0)); // S_OK
        assert!(!is_stale_uia_hresult(0x8007_0005_u32 as i32)); // E_ACCESSDENIED
        assert!(!is_stale_uia_hresult(0x8004_0200_u32 as i32)); // UIA_E_ELEMENTNOTENABLED
    }
}
