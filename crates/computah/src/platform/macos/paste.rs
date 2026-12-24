//! Prepare concrete NSData before clearing, pin the keyboard target and restore
//! every representation while the general pasteboard is still ours.

#![allow(unsafe_code, reason = "isolated macOS AppKit NSPasteboard FFI")]

use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::platform::planner::clipboard_restore_allowed;
use crate::protocol::{DeliveryMode, ElementSummary, Rect};
use crate::receipt::{ActionEffect, ReadbackEvidence, RefusalCode, TextWant, text_readback};
use crate::{ClipboardFormat, ClipboardItem, DriverError, PastePayload};

use super::ax::copy_ax_string;
use super::cf_helpers::{cf_string, cf_string_to_rust};
use super::fence::check_fence;
use super::ffi::{CFDataGetBytePtr, CFDataGetLength, CfRef, K_CG_EVENT_FLAG_MASK_COMMAND};
use super::focus::MakeKeyState;
use super::keyboard::{acquire_keyboard_target, kept_chars, post_key_pair, reverify_keyboard_target};
use super::objc_rt::{AutoreleasePool, ensure_appkit_loaded, objc_class, objc_msgSend, objc_sel};

const PASTE_READBACK_TIMEOUT: Duration = Duration::from_secs(3);
const PASTE_RESTORE_GUARD: Duration = Duration::from_millis(110);
const READBACK_POLL_SLICE: Duration = Duration::from_millis(50);
const MAX_PASTEBOARD_BACKUP_BYTES: usize = 16 * 1024 * 1024;
const KEYCODE_V: u16 = 9;
const PASTEBOARD_TYPE_UTF8: &str = "public.utf8-plain-text";
/// nspasteboard.org markers asking clipboard managers not to record this agent-owned item.
const PASTEBOARD_PRIVACY_TYPES: [&str; 2] = ["org.nspasteboard.TransientType", "org.nspasteboard.ConcealedType"];

const FORMATS: [(ClipboardFormat, &str); 7] = [
    (ClipboardFormat::Text, PASTEBOARD_TYPE_UTF8),
    (ClipboardFormat::Html, "public.html"),
    (ClipboardFormat::Markdown, "net.daringfireball.markdown"),
    (ClipboardFormat::Png, "public.png"),
    (ClipboardFormat::Jpeg, "public.jpeg"),
    (ClipboardFormat::Tiff, "public.tiff"),
    (ClipboardFormat::FileUrl, "public.file-url"),
];

pub(super) fn read_clipboard() -> Result<Vec<ClipboardItem>, DriverError> {
    let unavailable = || DriverError::new("clipboard unavailable or unreadable");
    let _lock = pasteboard_mutex().lock().map_err(|_| unavailable())?;
    let count = pasteboard_change_count().ok_or_else(unavailable)?;
    let items = snapshot_pasteboard_items(false).map_err(|_| unavailable())?;
    if pasteboard_change_count() != Some(count) {
        return Err(unavailable());
    }
    let mut result = Vec::new();
    for (uti, bytes) in items.into_iter().flatten() {
        if uti == "org.nspasteboard.ConcealedType" {
            return Err(DriverError::refused(RefusalCode::SensitiveField, "concealed clipboard"));
        }
        if let Some((format, _)) = FORMATS.iter().find(|(_, name)| *name == uti) {
            result.push(ClipboardItem::from_bytes(*format, bytes).ok_or_else(unavailable)?);
        }
    }
    Ok(result)
}

fn pasteboard_mutex() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

type SavedPasteboardItems = Vec<Vec<(String, Vec<u8>)>>;

/// Restores the user's clipboard on drop, unless someone else wrote to it meanwhile.
struct PasteboardRestoreGuard {
    saved: Option<CfRef>,
    change_count: isize,
    hold_until: Option<Instant>,
    finished: bool,
}

impl PasteboardRestoreGuard {
    fn restore(&mut self) -> bool {
        self.finished = true;
        if let Some(until) = self.hold_until {
            thread::sleep(until.saturating_duration_since(Instant::now()));
        }
        let _pool = AutoreleasePool::new();
        // SAFETY: AppKit was loaded before the snapshot and both arrays are retained.
        unsafe {
            let Some(pb) = general_pasteboard() else { return false };
            let Some(now) = pasteboard_change_count_on(pb) else { return false };
            if now != self.change_count {
                return true;
            } // A newer copy belongs to the user.
            let restored = replace_items_on(pb, self.saved.as_ref(), self.change_count);
            thread::sleep(PASTE_RESTORE_GUARD);
            restored
        }
    }
}

impl Drop for PasteboardRestoreGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.restore();
        }
    }
}

#[must_use]
pub fn pasteboard_change_count() -> Option<isize> {
    if !ensure_appkit_loaded() {
        return None;
    }
    let _pool = AutoreleasePool::new();
    // SAFETY: `[NSPasteboard.generalPasteboard changeCount]` returns `NSInteger`.
    unsafe { pasteboard_change_count_on(general_pasteboard()?) }
}

/// Rises each time any app starts a native drag, which writes its items to the shared drag pasteboard. Reads no items.
pub(super) fn drag_pasteboard_change_count() -> Option<isize> {
    if !ensure_appkit_loaded() {
        return None;
    }
    let _pool = AutoreleasePool::new();
    let name = cf_string("Apple CFPasteboard drag")?;
    // SAFETY: `+[NSPasteboard pasteboardWithName:]` takes an NSString, toll-free bridged from the live CFString.
    unsafe {
        let (cls, sel) = (objc_class("NSPasteboard")?, objc_sel("pasteboardWithName:")?);
        let send: extern "C" fn(*mut c_void, *mut c_void, *const c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        let pb = send(cls, sel, name.as_ptr());
        if pb.is_null() { None } else { pasteboard_change_count_on(pb) }
    }
}

unsafe fn pasteboard_change_count_on(pb: *mut c_void) -> Option<isize> {
    // SAFETY: Caller passes a valid `NSPasteboard *` under an autorelease pool.
    unsafe {
        let sel = objc_sel("changeCount")?;
        let send: extern "C" fn(*mut c_void, *mut c_void) -> isize = std::mem::transmute(objc_msgSend as *const c_void);
        Some(send(pb, sel))
    }
}

/// Snapshot the user's current `NSPasteboard.generalPasteboard` items into owned Rust bytes,
/// preserving zero-byte marker types (e.g. `ConcealedType`/`TransientType`) and refusing any
/// unreadable item or clipboard larger than the 16 MiB backup cap.
fn snapshot_pasteboard_items(backup: bool) -> Result<SavedPasteboardItems, ActionEffect> {
    let _pool = AutoreleasePool::new();
    if !ensure_appkit_loaded() {
        return Err(ActionEffect::refused(
            RefusalCode::BackgroundUnavailable,
            "AppKit unavailable; cannot back up the user's clipboard before paste",
        ));
    }
    // SAFETY: Reads general pasteboard items & NSData payloads under an autorelease pool.
    unsafe {
        let Some(pb) = general_pasteboard() else {
            return Err(ActionEffect::refused(
                RefusalCode::BackgroundUnavailable,
                "NSPasteboard generalPasteboard unavailable; paste refused",
            ));
        };
        snapshot_pasteboard_items_on(pb, backup)
    }
}

/// Outcome of reading a single advertised pasteboard UTI representation during backup.
enum UtiRead {
    /// Concrete data bytes (may be empty, e.g. empty string or zero-byte privacy marker).
    Data(Vec<u8>),
    /// `dataForType:` returned `nil` (lazy/promised/dynamic auxiliary UTI unavailable eagerly).
    NilData,
    /// Reading this UTI would exceed the global backup cap before allocating its buffer.
    ExceedsCap,
    /// Hard failure (e.g. negative length or null byte pointer on non-empty `NSData`).
    HardError(String),
}

/// Auxiliary/metadata pasteboard UTIs that commonly return `nil` from `dataForType:` and carry no
/// user-visible payload of their own. Material formats (file promises, images, RTF, HTML, plain
/// text) MUST fail closed if unreadable so paste never silently downgrades the user's clipboard.
fn is_disposable_nil_uti(uti: &str) -> bool {
    uti.starts_with("dyn.")
        || matches!(
            uti,
            "org.nspasteboard.source"
                | "com.apple.pasteboard.source"
                | "com.apple.is-remote-clipboard"
                | "org.nspasteboard.AutoGeneratedType"
                | "org.nspasteboard.TransientType"
        )
}

/// Collect all readable UTI representations for a single pasteboard item while enforcing `max_bytes`.
///
/// Only explicitly disposable/metadata UTIs (e.g. `dyn.*`, `org.nspasteboard.source`) may return
/// `NilData` when another concrete representation for the item was captured. Unreadable material
/// payload UTIs (file promises, images, RTF, HTML, plain text) fail closed so we never silently
/// lose or downgrade the user's clipboard.
fn collect_snapshot_item_representations<I>(
    total_utis: usize,
    representations: I,
    total_bytes: &mut usize,
    max_bytes: usize,
) -> Result<Vec<(String, Vec<u8>)>, ActionEffect>
where
    I: IntoIterator<Item = (Option<String>, UtiRead)>,
{
    let mut item_entries = Vec::with_capacity(total_utis);
    let mut skipped_nil = false;
    for (uti_name, read) in representations {
        let Some(uti_name) = uti_name else {
            return Err(ActionEffect::refused(
                RefusalCode::BackgroundUnavailable,
                "clipboard item has an unreadable UTI name; paste refused so the user's clipboard is not lost",
            ));
        };
        match read {
            UtiRead::Data(bytes) => {
                *total_bytes = total_bytes.saturating_add(bytes.len());
                if *total_bytes > max_bytes {
                    return Err(ActionEffect::refused(
                        RefusalCode::BackgroundUnavailable,
                        "clipboard exceeds the 16 MiB backup cap; paste refused so the user's clipboard is not lost",
                    ));
                }
                item_entries.push((uti_name, bytes));
            }
            UtiRead::NilData => {
                if !is_disposable_nil_uti(&uti_name) {
                    return Err(ActionEffect::refused(
                        RefusalCode::BackgroundUnavailable,
                        "clipboard format unavailable; paste refused to preserve the clipboard",
                    ));
                }
                skipped_nil = true;
            }
            UtiRead::ExceedsCap => {
                return Err(ActionEffect::refused(
                    RefusalCode::BackgroundUnavailable,
                    "clipboard exceeds the 16 MiB backup cap; paste refused so the user's clipboard is not lost",
                ));
            }
            UtiRead::HardError(msg) => {
                return Err(ActionEffect::refused(RefusalCode::BackgroundUnavailable, msg));
            }
        }
    }
    let has_usable_entry = if !skipped_nil {
        !item_entries.is_empty()
    } else {
        item_entries.iter().any(|(uti, _)| !PASTEBOARD_PRIVACY_TYPES.contains(&uti.as_str()))
    };
    if total_utis > 0 && !has_usable_entry {
        let detail = if !skipped_nil {
            "zero representations could be read".to_string()
        } else {
            format!("no readable data for {total_utis} advertised types")
        };
        return Err(ActionEffect::refused(
            RefusalCode::BackgroundUnavailable,
            format!(
                "clipboard item could not be backed up ({detail}); paste refused so the user's clipboard is not lost"
            ),
        ));
    }
    Ok(item_entries)
}

unsafe fn snapshot_pasteboard_items_on(pb: *mut c_void, backup: bool) -> Result<SavedPasteboardItems, ActionEffect> {
    let mut out = Vec::new();
    let mut total_bytes = 0usize;
    // SAFETY: Caller passes a live `NSPasteboard *` under an autorelease pool.
    unsafe {
        let (Some(sel_items), Some(sel_count), Some(sel_at), Some(sel_types), Some(sel_data)) = (
            objc_sel("pasteboardItems"),
            objc_sel("count"),
            objc_sel("objectAtIndex:"),
            objc_sel("types"),
            objc_sel("dataForType:"),
        ) else {
            return Err(ActionEffect::refused(
                RefusalCode::BackgroundUnavailable,
                "NSPasteboard selectors unavailable; cannot back up the user's clipboard",
            ));
        };
        let send_id: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_usize: extern "C" fn(*mut c_void, *mut c_void) -> usize =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_at: extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_id_arg: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);

        let items = send_id(pb, sel_items);
        if items.is_null() {
            return Err(ActionEffect::refused(RefusalCode::BackgroundUnavailable, "pasteboard items unavailable"));
        }
        let item_count = send_usize(items, sel_count);
        for i in 0..item_count {
            let item = send_at(items, sel_at, i);
            if item.is_null() {
                return Err(ActionEffect::refused(
                    RefusalCode::BackgroundUnavailable,
                    "clipboard item could not be read; paste refused so the user's clipboard is not lost",
                ));
            }
            let types = send_id(item, sel_types);
            if types.is_null() {
                return Err(ActionEffect::refused(
                    RefusalCode::BackgroundUnavailable,
                    "clipboard item types could not be read; paste refused so the user's clipboard is not lost",
                ));
            }
            let type_count = send_usize(types, sel_count);
            let mut running_bytes = total_bytes;
            let reads = (0..type_count).map(|j| {
                let uti = send_at(types, sel_at, j);
                let uti_name = cf_string_to_rust(uti.cast_const());
                let Some(uti_name) = uti_name else {
                    return (None, UtiRead::NilData);
                };
                let ns_data = send_id_arg(item, sel_data, uti);
                if ns_data.is_null() {
                    return (Some(uti_name), UtiRead::NilData);
                }
                let raw_len = CFDataGetLength(ns_data.cast_const());
                let Ok(len) = usize::try_from(raw_len) else {
                    return (
                        Some(uti_name),
                        UtiRead::HardError("clipboard item reported an invalid length; paste refused".to_string()),
                    );
                };
                running_bytes = running_bytes.saturating_add(len);
                if running_bytes > MAX_PASTEBOARD_BACKUP_BYTES {
                    return (Some(uti_name), UtiRead::ExceedsCap);
                }
                if len == 0 {
                    // Preserve zero-byte privacy markers (`ConcealedType`, `TransientType`, etc.).
                    return (Some(uti_name), UtiRead::Data(Vec::new()));
                }
                let ptr = CFDataGetBytePtr(ns_data.cast_const());
                if ptr.is_null() {
                    return (
                        Some(uti_name),
                        UtiRead::HardError(
                            "clipboard item data pointer was null; paste refused to avoid partial restore".to_string(),
                        ),
                    );
                }
                (Some(uti_name), UtiRead::Data(std::slice::from_raw_parts(ptr, len).to_vec()))
            });
            let item_entries = collect_snapshot_item_representations(
                type_count,
                reads,
                &mut total_bytes,
                MAX_PASTEBOARD_BACKUP_BYTES,
            )?;
            if backup && (item_entries.len() != type_count || item_entries.is_empty()) {
                return Err(ActionEffect::refused(RefusalCode::BackgroundUnavailable, "incomplete clipboard backup"));
            }
            out.push(item_entries);
        }
    }
    Ok(out)
}

fn prepare_items(saved: &SavedPasteboardItems) -> Option<CfRef> {
    let _pool = AutoreleasePool::new();
    // SAFETY: Build retained NSPasteboardItems backed by copied NSData under the pool.
    unsafe {
        let (
            Some(cls_item),
            Some(cls_data),
            Some(cls_marray),
            Some(sel_alloc),
            Some(sel_init),
            Some(sel_array),
            Some(sel_add_obj),
            Some(sel_data),
            Some(sel_data_bytes),
            Some(sel_set_data),
        ) = (
            objc_class("NSPasteboardItem"),
            objc_class("NSData"),
            objc_class("NSMutableArray"),
            objc_sel("alloc"),
            objc_sel("init"),
            objc_sel("array"),
            objc_sel("addObject:"),
            objc_sel("data"),
            objc_sel("dataWithBytes:length:"),
            objc_sel("setData:forType:"),
        )
        else {
            return None;
        };
        let send_id: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_void_id: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_data: extern "C" fn(*mut c_void, *mut c_void, *const c_void, usize) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_set_data: extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *const c_void) -> u8 =
            std::mem::transmute(objc_msgSend as *const c_void);

        let arr = send_id(cls_marray, sel_array);
        if arr.is_null() {
            return None;
        }
        for item_entries in saved {
            let item_alloc = send_id(cls_item, sel_alloc);
            let item = CfRef::from_owned(send_id(item_alloc, sel_init).cast_const())?;
            for (uti, bytes) in item_entries {
                let cf_uti = cf_string(uti)?;
                let ns_data = if bytes.is_empty() {
                    send_id(cls_data, sel_data)
                } else {
                    send_data(cls_data, sel_data_bytes, bytes.as_ptr().cast(), bytes.len())
                };
                if ns_data.is_null() || send_set_data(item.as_mut_ptr(), sel_set_data, ns_data, cf_uti.as_ptr()) == 0 {
                    return None;
                }
            }
            send_void_id(arr, sel_add_obj, item.as_mut_ptr());
        }
        CfRef::retain_borrowed(arr.cast_const())
    }
}

unsafe fn replace_items_on(pb: *mut c_void, items: Option<&CfRef>, expected_count: isize) -> bool {
    // SAFETY: Caller supplies a live pasteboard and retained, prebuilt items.
    unsafe {
        let (Some(sel_clear), Some(sel_write)) = (objc_sel("clearContents"), objc_sel("writeObjects:")) else {
            return false;
        };
        let send_isize: extern "C" fn(*mut c_void, *mut c_void) -> isize =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_write: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> u8 =
            std::mem::transmute(objc_msgSend as *const c_void);
        // Re-check ownership immediately before clearing, then verify clear's count before writing.
        if !clipboard_restore_allowed(expected_count, pasteboard_change_count_on(pb)) {
            return false;
        }
        let post_clear = send_isize(pb, sel_clear);
        let Some(items) = items else { return true };
        pasteboard_change_count_on(pb) == Some(post_clear) && send_write(pb, sel_write, items.as_mut_ptr()) != 0
    }
}

unsafe fn general_pasteboard() -> Option<*mut c_void> {
    // SAFETY: Caller has ensured AppKit is loaded and an autorelease pool is active.
    unsafe {
        let cls = objc_class("NSPasteboard")?;
        let sel = objc_sel("generalPasteboard")?;
        let send: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        let pb = send(cls, sel);
        (!pb.is_null()).then_some(pb)
    }
}

fn agent_items(format: ClipboardFormat, text: &str) -> Option<CfRef> {
    let name = FORMATS.iter().find(|(f, _)| *f == format)?.1;
    let mut reps = vec![(name.to_string(), format.bytes(text)?)];
    if format == ClipboardFormat::Markdown {
        reps.push((PASTEBOARD_TYPE_UTF8.to_string(), text.as_bytes().to_vec()));
    }
    reps.extend(PASTEBOARD_PRIVACY_TYPES.map(|name| (name.to_string(), Vec::new())));
    prepare_items(&vec![reps])
}

#[allow(clippy::too_many_arguments)]
pub(super) fn perform_paste(
    pid: u32,
    window_id: u64,
    win_bounds: Rect,
    payload: &PastePayload,
    mode: DeliveryMode,
    last_self_input: &Mutex<Option<Instant>>,
    make_key: &MakeKeyState,
    readback_target: Option<(&CfRef, &ElementSummary)>,
) -> ActionEffect {
    let (format, text) = payload.parts();
    if mode == DeliveryMode::Background && readback_target.is_none() {
        return ActionEffect::refused(
            RefusalCode::BackgroundUnavailable,
            "background paste requires a retained field ref",
        );
    }
    if text.is_empty() {
        return ActionEffect::suspected_noop("paste received empty text payload");
    }
    let target_el = readback_target.map(|(el, _)| el);
    let Ok(_pb_lock) = pasteboard_mutex().lock() else {
        return ActionEffect::refused(RefusalCode::InvalidAction, "pasteboard mutex poisoned");
    };
    let _target = match acquire_keyboard_target(
        pid,
        window_id,
        win_bounds,
        mode,
        last_self_input,
        make_key,
        target_el,
        "paste",
    ) {
        Ok(t) => t,
        Err(eff) => return eff,
    };

    let before_val = target_el.and_then(|el| copy_ax_string(el.as_ptr(), "AXValue"));
    let kept = target_el.and_then(|el| kept_chars(el, before_val.as_deref()));
    let Some(initial_count) = pasteboard_change_count() else {
        return ActionEffect::refused(RefusalCode::BackgroundUnavailable, "NSPasteboard changeCount unavailable");
    };
    let saved = match snapshot_pasteboard_items(true) {
        Ok(saved) => saved,
        Err(eff) => return eff,
    };
    // Every fallible step and NSArray allocation happens before the user's clipboard is touched,
    // so a failure or concurrent copy never needs (or performs) a restore that could clobber it.
    let saved = if saved.is_empty() {
        None
    } else {
        let Some(backup) = prepare_items(&saved) else {
            return ActionEffect::refused(RefusalCode::BackgroundUnavailable, "cannot prepare clipboard restore");
        };
        Some(backup)
    };
    let Some(items) = agent_items(format, text) else {
        return ActionEffect::refused(RefusalCode::BackgroundUnavailable, "cannot prepare clipboard item");
    };
    if let Err(eff) = check_fence() {
        return eff;
    }
    if pasteboard_change_count() != Some(initial_count) {
        return ActionEffect::refused(
            RefusalCode::UserActive,
            "the clipboard changed during backup; paste refused before modifying the clipboard",
        );
    }
    let Some(change_count) = clear_general_pasteboard() else {
        return ActionEffect::refused(RefusalCode::BackgroundUnavailable, "NSPasteboard clearContents unavailable");
    };
    // The clipboard is ours from here: roll back only while `changeCount` is still clearContents' own.
    let mut restore = PasteboardRestoreGuard { saved, change_count, hold_until: None, finished: false };
    let result = (|| {
        if let Err(eff) = check_fence() {
            return eff;
        }
        if pasteboard_change_count() != Some(change_count) {
            return ActionEffect::refused(
                RefusalCode::UserActive,
                "the clipboard changed before publishing the paste item; Cmd+V was not posted",
            );
        }
        if !write_items(&items) {
            return ActionEffect::refused(RefusalCode::BackgroundUnavailable, "failed to publish pasteboard item");
        }

        if let Err(eff) = reverify_keyboard_target(pid, window_id, mode, target_el) {
            return eff;
        }
        // The user may have copied during re-verification: never paste (or restore over) their copy.
        if pasteboard_change_count() != Some(change_count) {
            return ActionEffect::refused(
                RefusalCode::UserActive,
                "the clipboard changed while the paste was being prepared; Cmd+V was not posted",
            );
        }
        if let Err(eff) = post_key_pair(pid, window_id, mode, KEYCODE_V, K_CG_EVENT_FLAG_MASK_COMMAND, None) {
            return eff;
        }
        let posted_at = Instant::now();
        if let Ok(mut guard) = last_self_input.lock() {
            *guard = Some(posted_at);
        }

        // Leave the item available for asynchronous consumers until readback confirms delivery.
        restore.hold_until = Some(posted_at + PASTE_READBACK_TIMEOUT);
        if !matches!(format, ClipboardFormat::Text | ClipboardFormat::Markdown) {
            return ActionEffect::unverifiable("paste posted; inspect the destination to verify rich content");
        }
        let Some((el, summary)) = readback_target else {
            return ActionEffect::unverifiable("paste posted into focused input; observe to inspect updated state");
        };

        // The pasted text must land among what the field kept (all but its selection). Text with \r may be normalised,
        // so it only has to change the field and appear in it.
        let want = kept.filter(|_| !text.contains('\r')).map(|kept| TextWant::Inserted { kept, text });
        let rb_deadline = Instant::now() + PASTE_READBACK_TIMEOUT;
        let mut last = None;
        loop {
            let after = copy_ax_string(el.as_ptr(), "AXValue");
            let landed = after.as_deref().is_some_and(|a| match &want {
                Some(want) => want.holds(a),
                None => before_val.as_deref() != Some(a) && a.contains(text),
            });
            if landed {
                restore.hold_until = None;
                return match &want {
                    Some(want) => text_readback(summary.element_id, want, before_val.as_deref(), after),
                    None => ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
                        element_id: summary.element_id,
                        observed_value: after.unwrap_or_default(),
                        expected_value: Some(text.to_string()),
                    }),
                };
            }
            last = after.or(last);
            if check_fence().is_err() {
                return ActionEffect::unverifiable(
                    "paste posted, but lease was revoked before AXValue read-back confirmed",
                );
            }
            let remaining = rb_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            thread::sleep(remaining.min(READBACK_POLL_SLICE));
        }
        match (want, last) {
            (Some(want), Some(last)) => text_readback(summary.element_id, &want, before_val.as_deref(), Some(last)),
            _ => ActionEffect::unverifiable("paste posted, but AXValue read-back did not confirm within 3.0s"),
        }
    })();
    if !restore.restore() {
        return ActionEffect::unverifiable("clipboard restoration failed; inspect the clipboard before continuing");
    }
    result
}

/// `clearContents`, returning the change count it reports (the only count rollback may trust).
fn clear_general_pasteboard() -> Option<isize> {
    let _pool = AutoreleasePool::new();
    // SAFETY: `[NSPasteboard.generalPasteboard clearContents]` returns the new `NSInteger` count.
    unsafe {
        let pb = general_pasteboard()?;
        let sel_clear = objc_sel("clearContents")?;
        let send_isize: extern "C" fn(*mut c_void, *mut c_void) -> isize =
            std::mem::transmute(objc_msgSend as *const c_void);
        Some(send_isize(pb, sel_clear))
    }
}

/// Publish the prebuilt `NSArray` onto the (already cleared) general pasteboard with zero allocation.
fn write_items(items_arr: &CfRef) -> bool {
    let _pool = AutoreleasePool::new();
    // SAFETY: Calls `writeObjects:` on `generalPasteboard` with the prebuilt `NSArray`.
    unsafe {
        let (Some(pb), Some(sel_write)) = (general_pasteboard(), objc_sel("writeObjects:")) else {
            return false;
        };
        let send_write: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> u8 =
            std::mem::transmute(objc_msgSend as *const c_void);
        send_write(pb, sel_write, items_arr.as_mut_ptr()) != 0
    }
}

/// Live qualification helper on a private `[NSPasteboard pasteboardWithUniqueName]` (never touches
/// the user's general pasteboard): verifies that `clearContents` -> `writeObjects:` leaves
/// `changeCount` unchanged and that zero-byte privacy markers (`ConcealedType`, `TransientType`)
/// survive snapshot + restore intact.
pub fn qualify_private_pasteboard_for_test() -> Result<(isize, isize, bool), String> {
    let _pool = AutoreleasePool::new();
    if !ensure_appkit_loaded() {
        return Err("AppKit failed to load".to_string());
    }
    // SAFETY: Creates and releases a process-private `NSPasteboard`, never touching generalPasteboard.
    unsafe {
        let cls_pb = objc_class("NSPasteboard").ok_or("NSPasteboard missing")?;
        let sel_unique = objc_sel("pasteboardWithUniqueName").ok_or("pasteboardWithUniqueName missing")?;
        let sel_release = objc_sel("releaseGlobally").ok_or("releaseGlobally missing")?;
        let sel_clear = objc_sel("clearContents").ok_or("clearContents missing")?;
        let sel_write = objc_sel("writeObjects:").ok_or("writeObjects: missing")?;
        let send_id: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_void: extern "C" fn(*mut c_void, *mut c_void) = std::mem::transmute(objc_msgSend as *const c_void);
        let send_isize: extern "C" fn(*mut c_void, *mut c_void) -> isize =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_write: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> u8 =
            std::mem::transmute(objc_msgSend as *const c_void);

        let pb = send_id(cls_pb, sel_unique);
        if pb.is_null() {
            return Err("pasteboardWithUniqueName returned null".to_string());
        }
        let outcome = (|| -> Result<(isize, isize, bool), String> {
            // 1. Seed a secret item carrying zero-byte privacy markers, snapshot it, then overwrite with the agent item.
            let seeded: SavedPasteboardItems = vec![vec![
                (PASTEBOARD_TYPE_UTF8.to_string(), b"hunter2".to_vec()),
                ("public.png".to_string(), vec![137, 80, 78, 71, 13, 10, 26, 10, 0, 255]),
                ("com.example.opaque".to_string(), vec![0, 255, 0, 77]),
                (PASTEBOARD_PRIVACY_TYPES[0].to_string(), Vec::new()),
                (PASTEBOARD_PRIVACY_TYPES[1].to_string(), Vec::new()),
            ]];
            let base_count = pasteboard_change_count_on(pb).ok_or("changeCount missing")?;
            if !replace_items_on(pb, Some(&prepare_items(&seeded).ok_or("prepare seed")?), base_count) {
                return Err("failed to seed private pasteboard".to_string());
            }
            let snap = snapshot_pasteboard_items_on(pb, true).map_err(|e| format!("snapshot failed: {e:?}"))?;
            let agent = agent_items(ClipboardFormat::Text, "agent payload").ok_or("prepare agent")?;
            let after_clear = send_isize(pb, sel_clear);
            if send_write(pb, sel_write, agent.as_mut_ptr()) == 0 {
                return Err("writeObjects failed on private pasteboard".to_string());
            }
            let after_write = pasteboard_change_count_on(pb).ok_or("changeCount after write missing")?;
            // 2. Restore the snapshotted secret item and verify both zero-byte privacy markers survived.
            if !replace_items_on(pb, Some(&prepare_items(&snap).ok_or("prepare restore")?), after_clear) {
                return Err("restore failed on private pasteboard".to_string());
            }
            let restored = snapshot_pasteboard_items_on(pb, true).map_err(|e| format!("re-snapshot failed: {e:?}"))?;
            let markers_preserved = seeded == restored
                && restored.first().is_some_and(|entries| {
                    entries.iter().any(|(t, b)| t == PASTEBOARD_TYPE_UTF8 && b == b"hunter2")
                        && PASTEBOARD_PRIVACY_TYPES.iter().all(|m| entries.iter().any(|(t, b)| t == m && b.is_empty()))
                });
            Ok((after_clear, after_write, markers_preserved))
        })();
        send_void(pb, sel_release);
        outcome
    }
}

#[cfg(test)]
mod tests {
    use crate::receipt::RefusalCode;

    use super::{
        MAX_PASTEBOARD_BACKUP_BYTES, PASTEBOARD_PRIVACY_TYPES, PASTEBOARD_TYPE_UTF8, UtiRead,
        collect_snapshot_item_representations,
    };

    #[test]
    fn partial_nil_uti_item_preserves_valid_representations() -> Result<(), String> {
        let mut total = 0usize;
        let reps = vec![
            (Some("org.nspasteboard.source".to_string()), UtiRead::NilData),
            (Some(PASTEBOARD_TYPE_UTF8.to_string()), UtiRead::Data(b"hello world".to_vec())),
            (Some("dyn.ah62d4rv4ge80c55uru".to_string()), UtiRead::NilData),
            (Some(PASTEBOARD_PRIVACY_TYPES[0].to_string()), UtiRead::Data(Vec::new())),
        ];
        let kept = collect_snapshot_item_representations(reps.len(), reps, &mut total, MAX_PASTEBOARD_BACKUP_BYTES)
            .map_err(|e| format!("{e:?}"))?;
        assert_eq!(
            kept,
            vec![
                (PASTEBOARD_TYPE_UTF8.to_string(), b"hello world".to_vec()),
                (PASTEBOARD_PRIVACY_TYPES[0].to_string(), Vec::new()),
            ]
        );
        assert_eq!(total, b"hello world".len());
        Ok(())
    }

    #[test]
    fn unrestorable_items_refuse_background_paste() {
        let rep = |uti: &str, read: UtiRead| (Some(uti.to_string()), read);
        let cases = [
            // A nil material format refuses even with a plain-text fallback.
            (
                vec![
                    rep("com.apple.pasteboard.promised-file-url", UtiRead::NilData),
                    rep(PASTEBOARD_TYPE_UTF8, UtiRead::Data(b"report.pdf".to_vec())),
                ],
                MAX_PASTEBOARD_BACKUP_BYTES,
            ),
            (
                vec![rep("com.apple.file-promise-url", UtiRead::NilData), rep("public.tiff", UtiRead::NilData)],
                MAX_PASTEBOARD_BACKUP_BYTES,
            ),
            // Privacy marker only, nil payload.
            (
                vec![
                    rep(PASTEBOARD_PRIVACY_TYPES[1], UtiRead::Data(Vec::new())),
                    rep(PASTEBOARD_TYPE_UTF8, UtiRead::NilData),
                ],
                MAX_PASTEBOARD_BACKUP_BYTES,
            ),
            // Backup cap.
            (vec![rep(PASTEBOARD_TYPE_UTF8, UtiRead::Data(vec![b'x'; 32]))], 16),
        ];
        for (reps, cap) in cases {
            let mut total = 0usize;
            let err = collect_snapshot_item_representations(reps.len(), reps, &mut total, cap).err();
            assert_eq!(err.and_then(|e| e.refusal_code()), Some(RefusalCode::BackgroundUnavailable));
        }
    }
}
