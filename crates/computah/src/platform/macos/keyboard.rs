//! macOS background & foreground keyboard injection (`CGEventKeyboardSetUnicodeString`,
//! virtual keycodes, modifier masks, target-element focus verification, and foreground guardrails).

#![allow(unsafe_code, reason = "isolated macOS CoreGraphics keyboard FFI")]

use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use crate::protocol::{DeliveryMode, ElementSummary, NewlineMode, Rect};
use crate::receipt::{ActionEffect, ReadbackEvidence, RefusalCode, TextWant, text_readback};

use super::ax::{copy_ax_bool_or_int, copy_ax_string, set_ax_timeout_secs};
use super::ax_security::{MenuShortcutLookup, check_background_typing_element, find_background_menu_shortcut_item};
use super::cf_helpers::{cf_string, frontmost_application_pid, optional_spis};
use super::fence::check_fence;
use super::ffi::{
    AXUIElementCreateApplication, AXUIElementPerformAction, CGEventCreateKeyboardEvent,
    CGEventKeyboardSetUnicodeString, CGEventPostToPid, CGEventSetFlags, CGEventSetIntegerValueField, CfRef,
    COMPUTAH_SYNTHETIC_EVENT_MAGIC,
    K_AX_ERROR_ACTION_UNSUPPORTED, K_AX_ERROR_ATTRIBUTE_UNSUPPORTED, K_AX_ERROR_SUCCESS,
    K_CG_EVENT_FLAG_MASK_ALTERNATE, K_CG_EVENT_FLAG_MASK_COMMAND, K_CG_EVENT_FLAG_MASK_CONTROL,
    K_CG_EVENT_FLAG_MASK_SHIFT, K_CG_EVENT_SOURCE_UNIX_PROCESS_ID, K_CG_EVENT_SOURCE_USER_DATA, K_CG_EVENT_WINDOW_ID,
};
use super::focus::{BackgroundFocusScope, MakeKeyState};
use super::input::{create_synthetic_event_source, post_single_background_click};
use super::verify::{
    ensure_background_keyboard_target, ensure_foreground_keyboard_target, recheck_keyboard_recipient,
    values_format_equivalent,
};

const UNICODE_CHUNK_UNITS: usize = 20;
const FG_RECHECK_INTERVAL: usize = 8;
const BG_LIVE_CHECK_INTERVAL: usize = 24;
const BG_CHAR_DELAY: Duration = Duration::from_millis(1);
const FG_CHAR_DELAY: Duration = Duration::from_micros(2_500);
const NAV_SETTLE_DELAY: Duration = Duration::from_millis(30);

#[must_use]
pub(super) fn background_key_focus_available() -> bool {
    let spis = optional_spis();
    spis.cps_get_front_process.is_some() && spis.cps_release_key_focus.is_some()
}

/// Prepare keyboard delivery to `(pid, window_id)`. Background: enter the focus guard and run
/// `make_key` FIRST (propagating click failures), then verify the focused element. Foreground:
/// activate and verify. Either way the PID, exact window, element identity, and fail-closed secure
/// classification are re-verified after activation, immediately before posting. Hold the returned
/// focus guard for the whole delivery.
#[allow(clippy::too_many_arguments)]
pub(super) fn acquire_keyboard_target(
    pid: u32,
    window_id: u64,
    win_bounds: Rect,
    mode: DeliveryMode,
    last_self_input: &Mutex<Option<Instant>>,
    make_key: &MakeKeyState,
    target_el: Option<&CfRef>,
    what: &str,
) -> Result<Option<BackgroundFocusScope>, ActionEffect> {
    check_fence()?;
    if mode == DeliveryMode::Foreground {
        ensure_foreground_keyboard_target(pid, window_id, target_el, Some((win_bounds, last_self_input)))?;
        return Ok(None);
    }
    if !background_key_focus_available() {
        return Err(ActionEffect::refused(
            RefusalCode::BackgroundUnavailable,
            format!("this macOS build cannot preserve user keyboard focus for background {what}"),
        ));
    }
    let scope = BackgroundFocusScope::enter(pid, window_id, true)?;
    make_key.make_key_window(pid, window_id, win_bounds, true, |pt, button, count| {
        post_single_background_click(pid, window_id, win_bounds, pt, button, count, last_self_input)
    })?;
    ensure_background_keyboard_target(pid, window_id, target_el, Some((win_bounds, last_self_input)))?;
    Ok(Some(scope))
}

/// Re-verify the keyboard target right before a deferred post (e.g. after pasteboard setup).
pub(super) fn reverify_keyboard_target(
    pid: u32,
    window_id: u64,
    mode: DeliveryMode,
    target_el: Option<&CfRef>,
) -> Result<(), ActionEffect> {
    check_fence()?;
    match mode {
        DeliveryMode::Foreground => ensure_foreground_keyboard_target(pid, window_id, target_el, None),
        DeliveryMode::Background => ensure_background_keyboard_target(pid, window_id, target_el, None),
    }
}

/// Build a synthetic keyboard down/up pair isolated from physical HID modifier state, always
/// stamping `flags` unconditionally (including `0`) and field 41 = self PID.
pub(super) fn build_keyboard_event_pair(
    keycode: u16,
    flags: u64,
    unicode: Option<&[u16]>,
) -> Result<(CfRef, CfRef), ActionEffect> {
    // SAFETY: Creates keyboard CGEvents from an isolated synthetic source; all handles are `CfRef`-owned.
    unsafe {
        let src = create_synthetic_event_source()
            .ok_or_else(|| ActionEffect::refused(RefusalCode::PermissionDenied, "CGEventSourceCreate failed"))?;
        let (Some(down), Some(up)) = (
            CfRef::from_owned(CGEventCreateKeyboardEvent(src.as_mut_ptr(), keycode, 1).cast_const()),
            CfRef::from_owned(CGEventCreateKeyboardEvent(src.as_mut_ptr(), keycode, 0).cast_const()),
        ) else {
            return Err(ActionEffect::refused(RefusalCode::InvalidAction, "CGEventCreateKeyboardEvent failed"));
        };
        for ev in [&down, &up] {
            if let Some(chunk) = unicode {
                CGEventKeyboardSetUnicodeString(ev.as_mut_ptr(), chunk.len(), chunk.as_ptr());
            }
            // Always stamp flags unconditionally (including `0`) so physically held modifiers in
            // another app can never leak onto zero-modifier synthetic keystrokes.
            CGEventSetFlags(ev.as_mut_ptr(), flags);
            CGEventSetIntegerValueField(
                ev.as_mut_ptr(),
                K_CG_EVENT_SOURCE_UNIX_PROCESS_ID,
                i64::from(std::process::id()),
            );
            CGEventSetIntegerValueField(
                ev.as_mut_ptr(),
                K_CG_EVENT_SOURCE_USER_DATA,
                COMPUTAH_SYNTHETIC_EVENT_MAGIC,
            );
        }
        Ok((down, up))
    }
}

/// Post a keyboard down/up pair stamped with field 41 = self PID (and field 51 = `window_id` in
/// background mode so AppKit/GTK3 always resolves `[nsevent window]` cleanly). The fence is checked
/// before the key-down; once it is posted the matching key-up is always sent.
pub(super) fn post_key_pair(
    pid: u32,
    window_id: u64,
    mode: DeliveryMode,
    keycode: u16,
    flags: u64,
    unicode: Option<&[u16]>,
) -> Result<(), ActionEffect> {
    let Ok(pid_i32) = i32::try_from(pid) else {
        return Err(ActionEffect::refused(RefusalCode::InvalidAction, "invalid pid"));
    };
    let (down, up) = build_keyboard_event_pair(keycode, flags, unicode)?;
    check_fence()?;
    super::foreground::record_self_input();
    let wid_i64 = i64::try_from(window_id).unwrap_or(0);
    // SAFETY: `down`/`up` are owned live CGEventRefs.
    unsafe {
        for ev in [&down, &up] {
            if mode == DeliveryMode::Background {
                CGEventSetIntegerValueField(ev.as_mut_ptr(), K_CG_EVENT_WINDOW_ID, wid_i64);
                CGEventPostToPid(pid_i32, ev.as_mut_ptr());
            } else {
                super::foreground::post_hid(ev);
            }
        }
    }
    // A combo box can still report its editor as focused just after Return.
    // Let the commit land before the next action pins that outgoing editor.
    if keycode == 36 && flags == 0
        && let Some(editor) = super::verify::keyboard_focus(pid, mode)
        && let Some(parent) = super::ax_filters::copy_ax_ui_element(editor.as_ptr(), "AXParent")
        && copy_ax_string(parent.as_ptr(), "AXRole").as_deref() == Some("AXComboBox")
    {
        thread::sleep(NAV_SETTLE_DELAY);
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TextSegment {
    Ascii(String),
    Unicode(Vec<u16>),
    ControlKey(u16, u64),
}

/// Map a printable ASCII character (`0x20..=0x7E`) to its US-ANSI macOS virtual keycode and
/// shift flag so GTK3/Quartz, Qt, cross-platform toolkits, and Cocoa all receive real
/// hardware keycodes alongside the Unicode string instead of hardcoded `keycode = 0` (`kVK_ANSI_A`).
fn macos_ascii_key(ch: char) -> Option<(u16, u64)> {
    let shift = K_CG_EVENT_FLAG_MASK_SHIFT;
    let mapped = match ch {
        'a' => (0, 0),
        'A' => (0, shift),
        's' => (1, 0),
        'S' => (1, shift),
        'd' => (2, 0),
        'D' => (2, shift),
        'f' => (3, 0),
        'F' => (3, shift),
        'h' => (4, 0),
        'H' => (4, shift),
        'g' => (5, 0),
        'G' => (5, shift),
        'z' => (6, 0),
        'Z' => (6, shift),
        'x' => (7, 0),
        'X' => (7, shift),
        'c' => (8, 0),
        'C' => (8, shift),
        'v' => (9, 0),
        'V' => (9, shift),
        'b' => (11, 0),
        'B' => (11, shift),
        'q' => (12, 0),
        'Q' => (12, shift),
        'w' => (13, 0),
        'W' => (13, shift),
        'e' => (14, 0),
        'E' => (14, shift),
        'r' => (15, 0),
        'R' => (15, shift),
        'y' => (16, 0),
        'Y' => (16, shift),
        't' => (17, 0),
        'T' => (17, shift),
        '1' => (18, 0),
        '!' => (18, shift),
        '2' => (19, 0),
        '@' => (19, shift),
        '3' => (20, 0),
        '#' => (20, shift),
        '4' => (21, 0),
        '$' => (21, shift),
        '6' => (22, 0),
        '^' => (22, shift),
        '5' => (23, 0),
        '%' => (23, shift),
        '=' => (24, 0),
        '+' => (24, shift),
        '9' => (25, 0),
        '(' => (25, shift),
        '7' => (26, 0),
        '&' => (26, shift),
        '-' => (27, 0),
        '_' => (27, shift),
        '8' => (28, 0),
        '*' => (28, shift),
        '0' => (29, 0),
        ')' => (29, shift),
        ']' => (30, 0),
        '}' => (30, shift),
        'o' => (31, 0),
        'O' => (31, shift),
        'u' => (32, 0),
        'U' => (32, shift),
        '[' => (33, 0),
        '{' => (33, shift),
        'i' => (34, 0),
        'I' => (34, shift),
        'p' => (35, 0),
        'P' => (35, shift),
        'l' => (37, 0),
        'L' => (37, shift),
        'j' => (38, 0),
        'J' => (38, shift),
        '\'' => (39, 0),
        '"' => (39, shift),
        'k' => (40, 0),
        'K' => (40, shift),
        ';' => (41, 0),
        ':' => (41, shift),
        '\\' => (42, 0),
        '|' => (42, shift),
        ',' => (43, 0),
        '<' => (43, shift),
        '/' => (44, 0),
        '?' => (44, shift),
        'n' => (45, 0),
        'N' => (45, shift),
        'm' => (46, 0),
        'M' => (46, shift),
        '.' => (47, 0),
        '>' => (47, shift),
        ' ' => (49, 0),
        '`' => (50, 0),
        '~' => (50, shift),
        _ => return None,
    };
    Some(mapped)
}

/// Post a single printable character (ASCII ANSI keycode + shift or UTF-16 Unicode) via `post_key_pair`.
pub(super) fn post_text_char(pid: u32, window_id: u64, mode: DeliveryMode, ch: char) -> Result<(), ActionEffect> {
    if let Some((keycode, flags)) = macos_ascii_key(ch) {
        post_key_pair(pid, window_id, mode, keycode, flags, Some(&[ch as u16]))
    } else {
        let mut buf = [0u16; 2];
        let units = ch.encode_utf16(&mut buf);
        post_key_pair(pid, window_id, mode, 0, 0, Some(units))
    }
}

/// Split typed text so `\r\n`, `\r`, `\n` become real Return (`36`) key events, `\t` becomes a
/// real Tab (`48`) key event, printable ASCII runs use real ANSI virtual keycodes + shift flags,
/// and non-ASCII characters use Unicode string injection.
fn split_text_segments(text: &str, newline_mode: NewlineMode) -> Vec<TextSegment> {
    let mut out = Vec::new();
    let mut ascii_buf = String::new();
    let mut uni_buf: Vec<u16> = Vec::new();
    let flush = |out: &mut Vec<TextSegment>, ascii: &mut String, uni: &mut Vec<u16>| {
        if !ascii.is_empty() {
            out.push(TextSegment::Ascii(std::mem::take(ascii)));
        }
        if !uni.is_empty() {
            out.push(TextSegment::Unicode(std::mem::take(uni)));
        }
    };
    let newline_flags = match newline_mode {
        NewlineMode::Auto | NewlineMode::Enter => 0,
        NewlineMode::ShiftEnter => K_CG_EVENT_FLAG_MASK_SHIFT,
    };
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        let control = match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                Some((36u16, newline_flags))
            }
            '\n' => Some((36u16, newline_flags)),
            '\t' => Some((48u16, 0)),
            _ => None,
        };
        if let Some((kc, flags)) = control {
            flush(&mut out, &mut ascii_buf, &mut uni_buf);
            out.push(TextSegment::ControlKey(kc, flags));
        } else if macos_ascii_key(ch).is_some() {
            if !uni_buf.is_empty() {
                out.push(TextSegment::Unicode(std::mem::take(&mut uni_buf)));
            }
            ascii_buf.push(ch);
        } else {
            if !ascii_buf.is_empty() || uni_buf.len() + ch.len_utf16() > UNICODE_CHUNK_UNITS {
                flush(&mut out, &mut ascii_buf, &mut uni_buf);
            }
            let mut tmp = [0u16; 2];
            uni_buf.extend_from_slice(ch.encode_utf16(&mut tmp));
        }
    }
    flush(&mut out, &mut ascii_buf, &mut uni_buf);
    out
}

/// What was typed since the last Tab or Return.
fn text_since_control(segments: &[TextSegment]) -> String {
    let start = segments.iter().rposition(|s| matches!(s, TextSegment::ControlKey(..))).map_or(0, |i| i + 1);
    segments[start..].iter().map(|segment| match segment {
        TextSegment::Ascii(text) => text.clone(),
        TextSegment::Unicode(units) => String::from_utf16_lossy(units),
        TextSegment::ControlKey(..) => String::new(),
    }).collect()
}

/// Web editors store a typed space as a non-breaking one where a plain space would collapse.
pub(super) fn plain_spaces(observed: String, typed: &str) -> String {
    if typed.contains('\u{a0}') { observed } else { observed.replace('\u{a0}', " ") }
}

/// How long the next key waits for the last one to show in the field. A key sent while an earlier one is still on its
/// way takes that one's late echo for its own, and every key after runs one ahead, into whatever field the app moves to.
/// So wait as long as the field keeps answering with changes. A field that never shows one (a mask, a filter) costs
/// `KEY_ECHO_PATIENCE` once per text.
const KEY_ECHO: Duration = Duration::from_millis(35);
const KEY_ECHO_PATIENCE: Duration = Duration::from_secs(1);

/// AX ranges count UTF-16 units. Reject offsets inside a surrogate pair instead of rounding.
fn expected_edit(value: &str, location: isize, length: isize, text: &str) -> Option<String> {
    let start = usize::try_from(location).ok()?;
    let end = start.checked_add(usize::try_from(length).ok()?)?;
    let mut units = value.encode_utf16().collect::<Vec<_>>();
    if end > units.len() {
        return None;
    }
    units.splice(start..end, text.encode_utf16());
    String::from_utf16(&units).ok()
}

fn expected_field_value(el: &CfRef, before: &str, text: &str) -> Option<String> {
    if before.is_empty() {
        return Some(text.to_owned());
    }
    let selection = super::ax::copy_ax_element(el.as_ptr(), "AXSelectedTextRange")?;
    let range = super::cf_helpers::ax_value_range(selection.as_ptr())?;
    expected_edit(before, range.location, range.length, text)
}

/// A spreadsheet completes what is typed from the cells above and stores that when the cell is left, so "Total" becomes
/// "Total for May". Clear the suggestion, which the cell editor shows as a selection from the end of the typed text to
/// the end of the cell. Only there: elsewhere, such as in an address field, people type for the suggestion.
fn clear_cell_suggestion(pid: u32, window_id: u64, mode: DeliveryMode, typed: &str) -> Result<(), ActionEffect> {
    const DELETE_FORWARD: u16 = 117;
    let typed = typed.trim_start_matches('\'');
    let deadline = Instant::now() + Duration::from_millis(200);
    let mut cleared = false;
    while Instant::now() < deadline {
        check_fence()?;
        let Some(focus) = super::verify::keyboard_focus(pid, mode) else { return Ok(()) };
        match cell_edit(&focus) {
            Some((text, true)) if text.trim_start_matches('\'') == typed && !cleared => {
                post_key_pair(pid, window_id, mode, DELETE_FORWARD, 0, None)?;
                cleared = true;
            }
            Some((text, false)) if text.trim_start_matches('\'') == typed => return Ok(()),
            // The last keys, or the Delete, are still on their way.
            Some(_) => {}
            None if super::verify::element_inside_virtual_table(&focus) => {}
            None => return Ok(()),
        }
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

/// The text in an open spreadsheet cell without its suggestion, and whether it shows one.
fn cell_edit(editor: &CfRef) -> Option<(String, bool)> {
    let cell = super::ax_filters::copy_ax_ui_element(editor.as_ptr(), "AXParent")?;
    let name = copy_ax_string(cell.as_ptr(), "AXTitle")?;
    let address = name.rsplit(' ').next()?;
    let row = address.trim_start_matches(|c: char| c.is_ascii_uppercase());
    if row.is_empty() || row.len() == address.len() || !row.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let value = copy_ax_string(editor.as_ptr(), "AXValue")?;
    let selection = super::ax::copy_ax_element(editor.as_ptr(), "AXSelectedTextRange")?;
    let range = super::cf_helpers::ax_value_range(selection.as_ptr())?;
    let to_the_end = usize::try_from(range.location.checked_add(range.length)?).ok()? == value.encode_utf16().count();
    if range.length > 0 && to_the_end {
        return Some((expected_edit(&value, range.location, range.length, "")?, true));
    }
    Some((value, false))
}

/// Deliver ASCII hardware-keycode text, Unicode text, and control keys onto an already-acquired
/// and verified keyboard target. Caller must hold any active `BackgroundFocusScope` across the call.
#[allow(clippy::too_many_arguments)]
pub(super) fn post_unicode_text_acquired(
    pid: u32,
    window_id: u64,
    text: &str,
    newline_mode: NewlineMode,
    mode: DeliveryMode,
    last_self_input: &Mutex<Option<Instant>>,
    readback_target: Option<(&CfRef, &ElementSummary)>,
) -> ActionEffect {
    let segments = split_text_segments(text, newline_mode);
    if segments.is_empty() {
        return ActionEffect::suspected_noop("type_text received empty string");
    }
    let folded = text.contains("\r\n").then(|| text.replace("\r\n", "\n"));
    let normalized = folded.as_deref().unwrap_or(text);
    let total_units = u32::try_from(normalized.encode_utf16().count()).unwrap_or(u32::MAX);
    // A click followed by type(text) carries no explicit element. A field can auto-advance
    // without a window change. Keep its AX identity until an intentional Tab or Return.
    let implicit = if readback_target.is_none() {
        super::verify::keyboard_focus(pid, mode).filter(|field| {
            copy_ax_string(field.as_ptr(), "AXRole").is_some_and(|role| crate::policy::is_text_input_role(&role))
                && !super::verify::element_inside_virtual_table(field)
        })
    } else {
        None
    };
    let target_el = readback_target.map(|(el, _)| el).or(implicit.as_ref());
    let read = |el: &CfRef| copy_ax_string(el.as_ptr(), "AXValue").map(|value| plain_spaces(value, text));
    let before_val = readback_target.and_then(|(el, _)| read(el));
    let kept = readback_target.and_then(|(el, _)| kept_chars(el, before_val.as_deref()));
    let background = mode == DeliveryMode::Background;
    let in_virtual_table = target_el.is_some_and(super::verify::element_inside_virtual_table);
    let pin_field = background
        && !in_virtual_table
        && readback_target.is_some_and(|(_, summary)| crate::policy::is_text_input_role(&summary.role));
    let expected = readback_target.filter(|_| !in_virtual_table && !text.contains(['\t', '\r', '\n']))
        .and_then(|(el, _)| expected_field_value(el, before_val.as_deref()?, text));
    let mut prior = before_val.as_ref().filter(|v| pin_field && v.len() <= 4096).cloned();
    if let Err(eff) = recheck_keyboard_recipient(pid, window_id, background, target_el) {
        return eff;
    }

    // AX focus can still point at the previous field while its keystroke is queued.
    // For implicit background edits, wait for progress without reading field contents.
    let field_length = || implicit.as_ref().filter(|_| background)
        .and_then(|field| super::ax::copy_ax_i64(field.as_ptr(), "AXNumberOfCharacters"));
    let mut prior_length = field_length();
    let mut patience = KEY_ECHO_PATIENCE;
    let char_delay = if !background {
        FG_CHAR_DELAY
    } else if target_el.is_some() {
        Duration::from_millis(3)
    } else {
        BG_CHAR_DELAY
    };
    // A multi-line box never passes the caret on by itself, so its keys can go in small groups.
    let multi_line = !in_virtual_table && readback_target.is_some_and(|(_, summary)| summary.role == "AXTextArea");
    let echo_every = if background && multi_line { 8 } else { 1 };
    let mut delivered: u32 = 0;
    let mut since_check: usize = 0;
    let mut stopped: Option<ActionEffect> = None;
    let mut navigated = false;
    let check_mid_stream = |force: bool, count: &mut usize| -> Result<(), ActionEffect> {
        let interval = if background { BG_LIVE_CHECK_INTERVAL } else { FG_RECHECK_INTERVAL };
        if !force && *count < interval {
            return Ok(());
        }
        *count = 0;
        if !background {
            if frontmost_application_pid() != Some(pid) {
                return Err(ActionEffect::refused(
                    RefusalCode::CoveredTarget,
                    "frontmost application changed mid-typing; stopped to avoid typing into the wrong app",
                ));
            }
        } else if let Some(el) = target_el {
            check_background_typing_element(el.as_ptr(), || {
                recheck_keyboard_recipient(pid, window_id, true, Some(el))
            })?;
        }
        Ok(())
    };

    for (seg_idx, seg) in segments.iter().enumerate() {
        let recipient = target_el.filter(|_| !navigated && !in_virtual_table);
        let recheck = || {
            if target_el.is_some() {
                recheck_keyboard_recipient(pid, window_id, background, recipient)?;
            }
            Ok::<_, ActionEffect>(())
        };
        let result: Result<(), ActionEffect> = match seg {
            TextSegment::Ascii(ascii) => ascii.bytes().try_for_each(|byte| {
                check_mid_stream(false, &mut since_check)?;
                if delivered > 1 && !delivered.is_multiple_of(echo_every) {
                    thread::sleep(char_delay);
                } else if delivered > 0 {
                    if let (Some(el), Some(last)) = (target_el.filter(|_| !navigated), prior.as_ref()) {
                        let deadline = Instant::now() + KEY_ECHO + patience;
                        loop {
                            check_fence()?;
                            // No answer is a stalled app, not a change.
                            let current = read(el);
                            let changed = current.as_ref().is_some_and(|v| v != last);
                            if changed || Instant::now() >= deadline {
                                patience = if changed { KEY_ECHO_PATIENCE } else { Duration::ZERO };
                                prior = current.filter(|v| changed && v.len() <= 4096);
                                break;
                            }
                            thread::sleep(Duration::from_millis(1));
                        }
                    } else if let Some(last) = prior_length.filter(|_| !navigated) {
                        thread::sleep(char_delay);
                        let deadline = Instant::now() + KEY_ECHO + patience;
                        loop {
                            check_fence()?;
                            let length = field_length();
                            let changed = length.is_some_and(|n| n != last);
                            if changed || Instant::now() >= deadline {
                                patience = if changed { KEY_ECHO_PATIENCE } else { Duration::ZERO };
                                prior_length = length;
                                break;
                            }
                            thread::sleep(Duration::from_millis(1));
                        }
                    } else {
                        thread::sleep(char_delay);
                    }
                    recheck()?;
                }
                let (keycode, flags) = macos_ascii_key(char::from(byte)).unwrap_or((0, 0));
                post_key_pair(pid, window_id, mode, keycode, flags, Some(&[u16::from(byte)]))?;
                delivered = delivered.saturating_add(1);
                since_check += 1;
                Ok(())
            }),
            TextSegment::Unicode(units) => (|| {
                check_mid_stream(true, &mut since_check)?;
                if delivered > 0 {
                    thread::sleep(char_delay);
                    recheck()?;
                }
                post_key_pair(pid, window_id, mode, 0, 0, Some(units))?;
                delivered = delivered.saturating_add(units.len() as u32);
                Ok(())
            })(),
            TextSegment::ControlKey(keycode, flags) => (|| {
                check_mid_stream(true, &mut since_check)?;
                if delivered > 0 {
                    thread::sleep(char_delay);
                    recheck()?;
                }
                let typed = text_since_control(&segments[..seg_idx]);
                if !typed.is_empty() {
                    clear_cell_suggestion(pid, window_id, mode, &typed)?;
                }
                post_key_pair(pid, window_id, mode, *keycode, *flags, None)?;
                delivered = delivered.saturating_add(1);
                navigated = true;
                if seg_idx + 1 < segments.len() {
                    thread::sleep(NAV_SETTLE_DELAY);
                    recheck_keyboard_recipient(pid, window_id, background, None)?;
                }
                Ok(())
            })(),
        };
        if let Err(effect) = result {
            stopped = Some(effect);
            break;
        }
    }
    if let Ok(mut guard) = last_self_input.lock() {
        *guard = Some(Instant::now());
    }

    if delivered > 0 && delivered < total_units {
        let why = stopped.map_or_else(String::new, |e| format!(" ({e:?})"));
        return ActionEffect::partial(
            delivered,
            format!("delivered {delivered} of {total_units} UTF-16 code units{why}"),
        )
        .unwrap_or_else(|_| ActionEffect::unverifiable("partial text delivery"));
    }
    if let Some(eff) = stopped {
        return eff;
    }
    if let (Some((el, summary)), Some(kept), false) = (readback_target, kept, navigated) {
        let want = TextWant::Inserted { kept, text };
        let equiv = |s: &str| in_virtual_table && before_val.as_deref() != Some(s) && values_format_equivalent(text, s);
        // Replacing a selection with identical text can look successful before the first key lands.
        let matches = |s: &str| {
            before_val.as_deref() != Some(s)
                && expected.as_deref().map_or_else(|| want.holds(s) || equiv(s), |v| s == v)
        };
        let mut after = poll_typed_value(
            || {
                let raw = super::ax_filters::copy_ax_raw(el.as_ptr(), "AXValue")?;
                Ok(raw.and_then(|v| super::cf_helpers::cf_string_to_rust(v.as_ptr())).map(|value| plain_spaces(value, text)))
            },
            matches,
        );
        // WebKit can publish the keystroke before the page's input handler rewrites it.
        if !in_virtual_table && after.as_deref().is_some_and(matches) {
            thread::sleep(Duration::from_millis(25));
            after = check_fence().ok().and_then(|()| read(el));
        }
        if let Some(observed) = after.as_deref() {
            if before_val.as_deref() == Some(observed) {
                return ActionEffect::suspected_noop(
                    "The field did not change. Check the selection before retrying.",
                );
            }
            if let Some(expected) = expected.as_deref() {
                if observed == expected {
                    return text_readback(summary.element_id, &TextWant::Exact(expected), before_val.as_deref(), after);
                }
                if want.holds(observed) {
                    return ActionEffect::suspected_noop(
                        "Text differs at the original selection. Read the field and select the intended range before retrying.",
                    );
                }
            } else if equiv(observed) {
                return ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
                    element_id: summary.element_id,
                    observed_value: observed.to_owned(),
                    expected_value: Some(text.to_owned()),
                });
            }
        }
        return text_readback(summary.element_id, &want, before_val.as_deref(), after);
    }
    if readback_target.is_some() && !navigated && !in_virtual_table {
        return ActionEffect::Unverifiable {
            reason: "Could not verify the original field value. Inspect the field before retrying.".into(),
            delivery_uncertain: true,
        };
    }
    if let Some((el, summary)) = readback_target {
        // Bounded settle poll (<= 250 ms) so asynchronous Chromium/Electron text inputs finish
        // applying all keystrokes before classifying or returning a partial read-back string.
        let settle_deadline = Instant::now() + Duration::from_millis(250);
        let mut prev_sample: Option<String> = None;
        let mut stable_ticks = 0u8;
        thread::sleep(Duration::from_millis(20));
        let expected_trimmed = text.trim_end_matches(['\r', '\n', '\t']);
        let min_len = before_val.as_ref().map_or(0, String::len) + text.len();
        let landed = |value: &str| value.len() >= min_len && value.contains(text);
        let equiv = |value: &str| before_val.as_deref() != Some(value) && values_format_equivalent(expected_trimmed, value);
        let after_val = loop {
            let sample = copy_ax_string(el.as_ptr(), "AXValue");
            stable_ticks = if sample.is_some() && sample == prev_sample { stable_ticks.saturating_add(1) } else { 0 };
            if sample.as_deref().is_some_and(|s| landed(s) || equiv(s))
                || (stable_ticks >= 2 && sample != before_val)
                || Instant::now() >= settle_deadline
                || check_fence().is_err()
            {
                break sample;
            }
            prev_sample = sample;
            thread::sleep(Duration::from_millis(25));
        };
        return match after_val {
            Some(after) if before_val.as_ref() == Some(&after) && !navigated => {
                ActionEffect::suspected_noop("AXValue did not change after typing")
            }
            Some(after) if before_val.as_ref().map_or(after == text, |_| landed(&after)) || equiv(&after) => {
                ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
                    element_id: summary.element_id,
                    observed_value: after,
                    expected_value: Some(text.to_string()),
                })
            }
            Some(after) => ActionEffect::unverifiable(format!(
                "sent {delivered} UTF-16 code units; read-back value was \"{after}\""
            )),
            None => ActionEffect::unverifiable("keys sent; verify the text in a screenshot"),
        };
    }
    // Apps take the last letters a moment after the keys are sent, and a read that follows would miss them.
    let deadline = Instant::now() + Duration::from_millis(150);
    while !navigated && check_fence().is_ok() && Instant::now() < deadline
        && super::verify::keyboard_focus(pid, mode)
            .filter(|el| super::ax::copy_ax_i64(el.as_ptr(), "AXNumberOfCharacters").is_none_or(|n| n <= super::ax::LONG_TEXT_THRESHOLD))
            .and_then(|el| super::ax_filters::copy_ax_value_text(el.as_ptr()))
            .is_some_and(|value| !plain_spaces(value, text).contains(text))
    {
        thread::sleep(Duration::from_millis(15));
    }
    ActionEffect::unverifiable("keys sent; verify the text in a screenshot")
}

fn poll_typed_value(
    mut read: impl FnMut() -> Result<Option<String>, i32>,
    matches: impl Fn(&str) -> bool,
) -> Option<String> {
    let start = Instant::now();
    let mut deadline = start + Duration::from_millis(400);
    loop {
        check_fence().ok()?;
        let sample = match read() {
            Ok(value) => value,
            // A busy AppKit field can time out twice (250 ms each) on the last key.
            // Give that same handle one second total, without sending any more keys.
            Err(super::ffi::K_AX_ERROR_CANNOT_COMPLETE) => {
                deadline = start + Duration::from_secs(1);
                None
            }
            Err(_) => return None,
        };
        if sample.as_deref().is_some_and(&matches) || Instant::now() >= deadline {
            return sample;
        }
        thread::sleep(Duration::from_millis(25));
    }
}

/// How many characters of the field's `value` typing at the caret keeps: all but its selection.
pub(super) fn kept_chars(el: &CfRef, value: Option<&str>) -> Option<usize> {
    let selected = copy_ax_string(el.as_ptr(), "AXSelectedText").map_or(0, |s| s.chars().count());
    Some(value?.chars().count().saturating_sub(selected))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn post_unicode_text(
    pid: u32,
    window_id: u64,
    win_bounds: Rect,
    text: &str,
    newline_mode: NewlineMode,
    mode: DeliveryMode,
    last_self_input: &Mutex<Option<Instant>>,
    make_key: &MakeKeyState,
    readback_target: Option<(&CfRef, &ElementSummary)>,
) -> ActionEffect {
    if text.is_empty() {
        return ActionEffect::suspected_noop("type_text received empty string");
    }
    let target_el = readback_target.map(|(el, _)| el);
    let _target =
        match acquire_keyboard_target(pid, window_id, win_bounds, mode, last_self_input, make_key, target_el, "typing")
        {
            Ok(t) => t,
            Err(eff) => return eff,
        };
    post_unicode_text_acquired(pid, window_id, text, newline_mode, mode, last_self_input, readback_target)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn post_key_chord(
    pid: u32,
    window_id: u64,
    win_bounds: Rect,
    normalized: &str,
    mode: DeliveryMode,
    last_self_input: &Mutex<Option<Instant>>,
    make_key: &MakeKeyState,
    target_el: Option<&CfRef>,
) -> ActionEffect {
    let parts: Vec<&str> = normalized.split('+').collect();
    let Some((key, mods)) = parts.split_last() else {
        return ActionEffect::refused(RefusalCode::InvalidAction, "empty key chord");
    };
    let Some(keycode) = macos_virtual_keycode(key) else {
        return ActionEffect::refused(RefusalCode::InvalidAction, format!("no macOS virtual keycode for \"{key}\""));
    };
    let mod_strings: Vec<String> = mods.iter().map(|s| (*s).to_string()).collect();
    let flags = modifiers_to_cg_flags(&mod_strings);
    let unicode_unit = chord_unicode_unit(key, flags);
    let unicode_slice = unicode_unit.as_ref().map(std::slice::from_ref);
    let _target = match acquire_keyboard_target(
        pid,
        window_id,
        win_bounds,
        mode,
        last_self_input,
        make_key,
        target_el,
        "key chords",
    ) {
        Ok(t) => t,
        Err(eff)
            if target_el.is_some()
                && chord_allows_window_level_fallback(key, flags)
                && matches!(eff.refusal_code(), Some(RefusalCode::CoveredTarget | RefusalCode::StaleElement)) =>
        {
            match acquire_keyboard_target(pid, window_id, win_bounds, mode, last_self_input, make_key, None, "key chords")
            {
                Ok(t) => t,
                Err(fallback_eff) => return fallback_eff,
            }
        }
        Err(eff) => return eff,
    };
    if mode == DeliveryMode::Background
        && should_try_background_menu_shortcut(normalized, flags)
        && let Some(effect) = try_dispatch_background_menu_shortcut(pid, normalized, mode, last_self_input)
    {
        return effect;
    }
    if mode == DeliveryMode::Background && app_is_hidden(pid) {
        return ActionEffect::refused(
            RefusalCode::BackgroundUnavailable,
            format!(
                "app is hidden, so background key chord \"{normalized}\" would be dropped; show the app's \
                 window or call foreground() first"
            ),
        );
    }
    if let Err(eff) = post_key_pair(pid, window_id, mode, keycode, flags, unicode_slice) {
        return eff;
    }
    let has_shortcut_mod =
        (flags & (K_CG_EVENT_FLAG_MASK_COMMAND | K_CG_EVENT_FLAG_MASK_CONTROL | K_CG_EVENT_FLAG_MASK_ALTERNATE)) != 0;
    if mode == DeliveryMode::Background && has_shortcut_mod && check_fence().is_ok() {
        // Keep the background focus guard alive briefly so async run loops (AppKit, VCL, GTK3)
        // dispatch Cmd/Ctrl/Alt shortcuts before `BackgroundFocusScope::drop` releases key focus.
        thread::sleep(Duration::from_millis(15));
    }
    if let Ok(mut guard) = last_self_input.lock() {
        *guard = Some(Instant::now());
    }
    ActionEffect::unverifiable(format!("key chord \"{normalized}\" delivered"))
}

/// Live `AXHidden` (Cmd+H): AppKit drops posted key events for a hidden app.
fn app_is_hidden(pid: u32) -> bool {
    let Ok(pid_i32) = i32::try_from(pid) else {
        return false;
    };
    // SAFETY: Creates an owned AX application handle for `pid`.
    let Some(app_el) = CfRef::from_owned(unsafe { AXUIElementCreateApplication(pid_i32) }) else {
        return false;
    };
    set_ax_timeout_secs(app_el.as_ptr(), 0.25);
    copy_ax_bool_or_int(app_el.as_ptr(), "AXHidden") == Some(true)
}

/// Command shortcuts other than focused-field select/clipboard chords (`cmd+a`/`c`/`v`/`x`)
/// can be dispatched directly through an enabled `AXMenuItem` in background mode so non-Cocoa
/// toolkits whose `[NSMenu performKeyEquivalent:]` ignores background `CGEventPostToPid`
/// (e.g. LibreOffice VCL) still execute Save/Undo/View shortcuts without stealing focus.
#[must_use]
fn should_try_background_menu_shortcut(normalized: &str, flags: u64) -> bool {
    (flags & K_CG_EVENT_FLAG_MASK_COMMAND) != 0
        && !matches!(normalized, "cmd+a" | "cmd+c" | "cmd+v" | "cmd+x")
}

fn try_dispatch_background_menu_shortcut(
    pid: u32,
    normalized: &str,
    mode: DeliveryMode,
    last_self_input: &Mutex<Option<Instant>>,
) -> Option<ActionEffect> {
    let (item, title) = match find_background_menu_shortcut_item(pid, normalized, mode) {
        MenuShortcutLookup::Found { element, title } => (element, title),
        MenuShortcutLookup::Blocked(reason) => return Some(ActionEffect::refused(RefusalCode::BlockedKeyChord, reason)),
        MenuShortcutLookup::None => return None,
    };
    let trimmed = title.trim();
    if trimmed.ends_with('…') || trimmed.ends_with("...") {
        return Some(ActionEffect::refused(
            RefusalCode::BackgroundUnavailable,
            format!(
                "menu shortcut \"{normalized}\" (\"{trimmed}\") opens a dialog that can steal keyboard focus; call foreground() first"
            ),
        ));
    }
    if let Err(eff) = check_fence() {
        return Some(eff);
    }
    let act = cf_string("AXPress")?;
    super::foreground::record_self_input();
    // SAFETY: `item` and `act` are live CF objects verified to belong to `pid`.
    let rc = unsafe { AXUIElementPerformAction(item.as_ptr(), act.as_ptr()) };
    if rc == K_AX_ERROR_SUCCESS {
        if check_fence().is_ok() {
            thread::sleep(Duration::from_millis(15));
        }
        if let Ok(mut guard) = last_self_input.lock() {
            *guard = Some(Instant::now());
        }
        return Some(ActionEffect::unverifiable(format!(
            "key chord \"{normalized}\" dispatched via AXMenuItem \"{title}\""
        )));
    }
    if matches!(rc, K_AX_ERROR_ACTION_UNSUPPORTED | K_AX_ERROR_ATTRIBUTE_UNSUPPORTED) {
        return None;
    }
    if let Ok(mut guard) = last_self_input.lock() {
        *guard = Some(Instant::now());
    }
    Some(ActionEffect::unverifiable(format!(
        "key chord \"{normalized}\" AXPress on AXMenuItem \"{title}\" returned AXError {rc}; skipping raw key fallback to avoid double-trigger"
    )))
}

/// Command/control/alt shortcuts and navigation/commit keys (`Return`, `Escape`, `Tab`, arrows)
/// routinely target a window container (such as a spreadsheet `AXTable` or dialog) while live
/// `AXFocusedUIElement` sits on an inner cell or sibling control in the same leased window.
fn chord_allows_window_level_fallback(key: &str, flags: u64) -> bool {
    let has_shortcut_mod =
        (flags & (K_CG_EVENT_FLAG_MASK_COMMAND | K_CG_EVENT_FLAG_MASK_CONTROL | K_CG_EVENT_FLAG_MASK_ALTERNATE)) != 0;
    has_shortcut_mod
        || matches!(
            key,
            "return" | "escape" | "tab" | "up" | "down" | "left" | "right" | "pageup" | "pagedown" | "home" | "end"
        )
}

/// Return the UTF-16 character to stamp onto a plain or Shift-only printable `press()` chord so
/// non-Cocoa toolkits (GTK3/Quartz, SDL, custom canvases) that inspect `NSEvent.characters`
/// receive the character alongside the ANSI virtual keycode. Command/Control/Option shortcuts keep
/// `None` so native shortcut dispatch is unchanged.
fn chord_unicode_unit(key: &str, flags: u64) -> Option<u16> {
    let non_shift = K_CG_EVENT_FLAG_MASK_COMMAND | K_CG_EVENT_FLAG_MASK_CONTROL | K_CG_EVENT_FLAG_MASK_ALTERNATE;
    if (flags & non_shift) != 0 {
        return None;
    }
    let shift = (flags & K_CG_EVENT_FLAG_MASK_SHIFT) != 0;
    let ch = match key {
        "space" => ' ',
        s if s.len() == 1 => {
            let c = s.chars().next()?;
            if !c.is_ascii_graphic() {
                return None;
            }
            if shift {
                match c {
                    'a'..='z' => c.to_ascii_uppercase(),
                    '1' => '!',
                    '2' => '@',
                    '3' => '#',
                    '4' => '$',
                    '5' => '%',
                    '6' => '^',
                    '7' => '&',
                    '8' => '*',
                    '9' => '(',
                    '0' => ')',
                    '-' => '_',
                    '=' => '+',
                    '[' => '{',
                    ']' => '}',
                    '\\' => '|',
                    ';' => ':',
                    '\'' => '"',
                    ',' => '<',
                    '.' => '>',
                    '/' => '?',
                    '`' => '~',
                    other => other,
                }
            } else {
                c
            }
        }
        _ => return None,
    };
    Some(ch as u16)
}

#[must_use]
pub(super) fn modifiers_to_cg_flags(mods: &[String]) -> u64 {
    let mut flags = 0u64;
    for m in mods {
        match m.to_ascii_lowercase().as_str() {
            "shift" | "shift_l" | "shift_r" => flags |= K_CG_EVENT_FLAG_MASK_SHIFT,
            "ctrl" | "control" | "control_l" | "control_r" => flags |= K_CG_EVENT_FLAG_MASK_CONTROL,
            "alt" | "option" | "alt_l" | "alt_r" => flags |= K_CG_EVENT_FLAG_MASK_ALTERNATE,
            "cmd" | "command" | "meta" | "super" | "super_l" | "super_r" => {
                flags |= K_CG_EVENT_FLAG_MASK_COMMAND;
            }
            _ => {}
        }
    }
    flags
}

pub(super) fn macos_virtual_keycode(key: &str) -> Option<u16> {
    let code = match key {
        "a" => 0,
        "s" => 1,
        "d" => 2,
        "f" => 3,
        "h" => 4,
        "g" => 5,
        "z" => 6,
        "x" => 7,
        "c" => 8,
        "v" => 9,
        "b" => 11,
        "q" => 12,
        "w" => 13,
        "e" => 14,
        "r" => 15,
        "y" => 16,
        "t" => 17,
        "1" => 18,
        "2" => 19,
        "3" => 20,
        "4" => 21,
        "6" => 22,
        "5" => 23,
        "=" => 24,
        "9" => 25,
        "7" => 26,
        "-" => 27,
        "8" => 28,
        "0" => 29,
        "]" => 30,
        "o" => 31,
        "u" => 32,
        "[" => 33,
        "i" => 34,
        "p" => 35,
        "return" => 36,
        "l" => 37,
        "j" => 38,
        "'" => 39,
        "k" => 40,
        ";" => 41,
        "\\" => 42,
        "," => 43,
        "/" => 44,
        "n" => 45,
        "m" => 46,
        "." => 47,
        "tab" => 48,
        "space" => 49,
        "`" => 50,
        "backspace" => 51,
        "escape" => 53,
        "f5" => 96,
        "f6" => 97,
        "f7" => 98,
        "f3" => 99,
        "f8" => 100,
        "f9" => 101,
        "f11" => 103,
        "f10" => 109,
        "f12" => 111,
        "home" => 115,
        "pageup" => 116,
        "delete" => 117,
        "f4" => 118,
        "end" => 119,
        "f2" => 120,
        "pagedown" => 121,
        "f1" => 122,
        "left" => 123,
        "right" => 124,
        "down" => 125,
        "up" => 126,
        _ => return None,
    };
    Some(code)
}

#[cfg(test)]
mod tests {
    use super::super::ffi::{
        CGEventRef, K_CG_EVENT_FLAG_MASK_ALTERNATE, K_CG_EVENT_FLAG_MASK_COMMAND, K_CG_EVENT_FLAG_MASK_CONTROL,
        K_CG_EVENT_FLAG_MASK_SHIFT,
    };
    use super::{
        TextSegment, build_keyboard_event_pair, chord_allows_window_level_fallback, macos_ascii_key,
        macos_virtual_keycode, split_text_segments,
    };

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventGetFlags(event: CGEventRef) -> u64;
    }

    const MODIFIER_MASK: u64 = K_CG_EVENT_FLAG_MASK_SHIFT
        | K_CG_EVENT_FLAG_MASK_CONTROL
        | K_CG_EVENT_FLAG_MASK_ALTERNATE
        | K_CG_EVENT_FLAG_MASK_COMMAND;

    #[test]
    fn keyboard_events_unconditionally_stamp_zero_and_explicit_modifier_flags() -> Result<(), String> {
        let (down_zero, up_zero) = build_keyboard_event_pair(13, 0, None).map_err(|e| format!("{e:?}"))?;
        for ev in [&down_zero, &up_zero] {
            // SAFETY: `ev` is a live owned CGEventRef.
            let got = unsafe { CGEventGetFlags(ev.as_mut_ptr()) };
            assert_eq!(got & MODIFIER_MASK, 0, "zero-modifier key event must not inherit physical modifiers");
            assert_eq!(got, 0, "CGEventSetFlags(ev, 0) must clear flags explicitly");
        }

        let explicit = K_CG_EVENT_FLAG_MASK_COMMAND | K_CG_EVENT_FLAG_MASK_SHIFT;
        let (down_mod, up_mod) = build_keyboard_event_pair(8, explicit, None).map_err(|e| format!("{e:?}"))?;
        for ev in [&down_mod, &up_mod] {
            // SAFETY: `ev` is a live owned CGEventRef.
            let got = unsafe { CGEventGetFlags(ev.as_mut_ptr()) };
            assert_eq!(got & MODIFIER_MASK, explicit, "explicit requested modifiers must be preserved");
        }
        Ok(())
    }

    #[test]
    fn selection_edit_uses_utf16_offsets_and_preserves_combining_marks() {
        let field = "🙂e\u{301}古いع";
        assert_eq!(super::expected_edit(field, 4, 2, "新📦").as_deref(), Some("🙂e\u{301}新📦ع"));
        assert_eq!(super::expected_edit(field, 1, 0, "x"), None);
        assert_eq!(super::expected_edit(field, 0, 1, "x"), None);
        assert_eq!(super::expected_edit(field, -1, 0, "x"), None);
        assert_eq!(super::expected_edit(field, 8, 0, "x"), None);
    }

    #[test]
    fn typed_value_retries_missing_and_incomplete_samples() {
        let text = "Order 東📦東京!";
        let want = super::TextWant::Inserted { kept: 0, text };
        let timeout = Err(super::super::ffi::K_AX_ERROR_CANNOT_COMPLETE);
        let mut samples = [timeout, Ok(Some("Order 東")), Ok(None), Ok(Some(text))].into_iter();
        let after = super::poll_typed_value(
            || samples.next().unwrap_or(Ok(None)).map(|v| v.map(str::to_owned)),
            |s| want.holds(s),
        );
        assert_eq!(after.as_deref(), Some(text));
    }

    #[test]
    fn wrong_unicode_is_rejected_at_readback() {
        let text = "Order 東📦東京!";
        let want = super::TextWant::Inserted { kept: 0, text };
        let wrong = "Order 東📦東京?";
        let after = super::poll_typed_value(|| Ok(Some(wrong.into())), |s| want.holds(s));
        assert!(matches!(
            super::text_readback(1, &want, Some(""), after),
            super::ActionEffect::SuspectedNoop { .. }
        ));
    }

    #[test]
    fn typed_value_stays_unverifiable_when_never_readable() {
        let want = super::TextWant::Inserted { kept: 0, text: "東📦" };
        let after = super::poll_typed_value(|| Ok(None), |s| want.holds(s));
        assert!(matches!(
            super::text_readback(1, &want, Some(""), after),
            super::ActionEffect::Unverifiable { delivery_uncertain: true, .. }
        ));
    }

    #[test]
    fn text_segments_split_ascii_unicode_and_control_keys() {
        let prefix = "東".repeat(super::UNICODE_CHUNK_UNITS - 1);
        assert_eq!(
            split_text_segments(&format!("{prefix}📦"), crate::protocol::NewlineMode::Enter),
            [TextSegment::Unicode(prefix.encode_utf16().collect()), TextSegment::Unicode("📦".encode_utf16().collect())]
        );
        let segs = split_text_segments("a\nb\r\nc\td—é", crate::protocol::NewlineMode::Enter);
        assert_eq!(
            segs,
            vec![
                TextSegment::Ascii("a".to_string()),
                TextSegment::ControlKey(36, 0),
                TextSegment::Ascii("b".to_string()),
                TextSegment::ControlKey(36, 0),
                TextSegment::Ascii("c".to_string()),
                TextSegment::ControlKey(48, 0),
                TextSegment::Ascii("d".to_string()),
                TextSegment::Unicode("—é".encode_utf16().collect()),
            ]
        );
        let shift_segs = split_text_segments("x\ny", crate::protocol::NewlineMode::ShiftEnter);
        assert_eq!(
            shift_segs,
            vec![
                TextSegment::Ascii("x".to_string()),
                TextSegment::ControlKey(36, super::K_CG_EVENT_FLAG_MASK_SHIFT),
                TextSegment::Ascii("y".to_string()),
            ]
        );
    }

    #[test]
    fn all_printable_ascii_chars_map_to_real_ansi_keycodes() {
        for b in 0x20u8..=0x7eu8 {
            let ch = char::from(b);
            let mapped = macos_ascii_key(ch);
            assert!(mapped.is_some(), "missing ANSI keycode for ASCII char {ch:?} (0x{b:02x})");
        }
        assert_eq!(macos_ascii_key('y'), Some((16, 0)));
        assert_eq!(macos_ascii_key('Y'), Some((16, K_CG_EVENT_FLAG_MASK_SHIFT)));
        assert_eq!(macos_ascii_key('*'), Some((28, K_CG_EVENT_FLAG_MASK_SHIFT)));
        assert_eq!(macos_ascii_key(' '), Some((49, 0)));
        assert_eq!(macos_ascii_key('é'), None);
        // Chord keys use a second table; its punctuation must agree with the typing table.
        for ch in ",./-=[]\\;'`".chars() {
            assert_eq!(macos_virtual_keycode(&ch.to_string()), macos_ascii_key(ch).map(|(code, _)| code), "{ch:?}");
        }
    }

    #[test]
    fn printable_chords_stamp_unicode_while_shortcuts_and_control_keys_stay_none() {
        assert_eq!(super::chord_unicode_unit("space", 0), Some(' ' as u16));
        assert_eq!(super::chord_unicode_unit("y", 0), Some('y' as u16));
        assert_eq!(super::chord_unicode_unit("y", K_CG_EVENT_FLAG_MASK_SHIFT), Some('Y' as u16));
        assert_eq!(super::chord_unicode_unit("1", K_CG_EVENT_FLAG_MASK_SHIFT), Some('!' as u16));
        assert_eq!(super::chord_unicode_unit("c", super::K_CG_EVENT_FLAG_MASK_COMMAND), None);
        assert_eq!(super::chord_unicode_unit("a", super::K_CG_EVENT_FLAG_MASK_CONTROL), None);
        assert_eq!(super::chord_unicode_unit("return", 0), None);
        assert_eq!(super::chord_unicode_unit("escape", 0), None);
    }

    #[test]
    fn window_level_chord_fallback_allows_shortcuts_and_nav_keys_only() {
        assert!(chord_allows_window_level_fallback("s", K_CG_EVENT_FLAG_MASK_COMMAND));
        assert!(chord_allows_window_level_fallback("s", K_CG_EVENT_FLAG_MASK_CONTROL));
        assert!(chord_allows_window_level_fallback("return", 0));
        assert!(chord_allows_window_level_fallback("escape", 0));
        assert!(chord_allows_window_level_fallback("tab", 0));
        assert!(chord_allows_window_level_fallback("down", 0));
        assert!(!chord_allows_window_level_fallback("a", 0));
        assert!(!chord_allows_window_level_fallback("a", K_CG_EVENT_FLAG_MASK_SHIFT));
        assert!(!chord_allows_window_level_fallback("backspace", 0));
    }

    #[test]
    fn background_menu_shortcut_filter_keeps_field_clipboard_on_cgevent() {
        assert!(super::should_try_background_menu_shortcut("cmd+s", K_CG_EVENT_FLAG_MASK_COMMAND));
        assert!(super::should_try_background_menu_shortcut("cmd+z", K_CG_EVENT_FLAG_MASK_COMMAND));
        assert!(super::should_try_background_menu_shortcut(
            "shift+cmd+z",
            K_CG_EVENT_FLAG_MASK_COMMAND | K_CG_EVENT_FLAG_MASK_SHIFT
        ));
        assert!(super::should_try_background_menu_shortcut("cmd+2", K_CG_EVENT_FLAG_MASK_COMMAND));
        assert!(!super::should_try_background_menu_shortcut("cmd+a", K_CG_EVENT_FLAG_MASK_COMMAND));
        assert!(!super::should_try_background_menu_shortcut("cmd+c", K_CG_EVENT_FLAG_MASK_COMMAND));
        assert!(!super::should_try_background_menu_shortcut("cmd+v", K_CG_EVENT_FLAG_MASK_COMMAND));
        assert!(!super::should_try_background_menu_shortcut("cmd+x", K_CG_EVENT_FLAG_MASK_COMMAND));
        assert!(!super::should_try_background_menu_shortcut("ctrl+s", K_CG_EVENT_FLAG_MASK_CONTROL));
        assert!(!super::should_try_background_menu_shortcut("return", 0));
    }
}
