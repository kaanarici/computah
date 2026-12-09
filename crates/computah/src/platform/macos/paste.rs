//! Clean-room macOS lazy clipboard paste (`NSPasteboardItemDataProvider`) with capped snapshot /
//! change-count-guarded restore armed only from `clearContents`' own count, all fallible setup done
//! before the clipboard is touched, a pre-Cmd+V ownership check, transient+concealed item marking,
//! 1.0 s provider pull confirmation, <= 3.0 s `AXValue` read-back, a 500 ms minimum post-pull hold
//! (3.0 s after Cmd+V when never pulled), and a 110 ms restore guard.

#![allow(unsafe_code, reason = "isolated macOS AppKit NSPasteboard FFI")]

use std::collections::HashMap;
use std::ffi::{CString, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::platform::planner::clipboard_restore_allowed;
use crate::protocol::{DeliveryMode, ElementSummary, Rect};
use crate::receipt::{ActionEffect, ReadbackEvidence, RefusalCode};

use super::ax::copy_ax_string;
use super::cf_helpers::{cf_string, cf_string_to_rust};
use super::fence::check_fence;
use super::ffi::{
    CFDataGetBytePtr, CFDataGetLength, CFRunLoopRunInMode, CfRef, K_CG_EVENT_FLAG_MASK_COMMAND, kCFRunLoopDefaultMode,
};
use super::focus::MakeKeyState;
use super::keyboard::{acquire_keyboard_target, post_key_pair, reverify_keyboard_target};
use super::objc_rt::{
    AutoreleasePool, add_protocol, class_addMethod, ensure_appkit_loaded, objc_allocateClassPair, objc_class,
    objc_msgSend, objc_registerClassPair, objc_sel,
};

const PASTE_PROVIDER_TIMEOUT: Duration = Duration::from_secs(1);
const PASTE_READBACK_TIMEOUT: Duration = Duration::from_secs(3);
const PASTE_MIN_POST_PULL_HOLD: Duration = Duration::from_millis(500);
const PASTE_RESTORE_GUARD: Duration = Duration::from_millis(110);
const PASTE_POLL_SLICE: Duration = Duration::from_millis(10);
const READBACK_POLL_SLICE: Duration = Duration::from_millis(50);
const MAX_PASTEBOARD_BACKUP_BYTES: usize = 16 * 1024 * 1024;
const KEYCODE_V: u16 = 9;
const PASTEBOARD_TYPE_UTF8: &str = "public.utf8-plain-text";
/// nspasteboard.org markers asking clipboard managers not to record this agent-owned item.
const PASTEBOARD_PRIVACY_TYPES: [&str; 2] = ["org.nspasteboard.TransientType", "org.nspasteboard.ConcealedType"];

struct LazyProviderEntry {
    text: String,
    pulled: AtomicBool,
}

fn provider_registry() -> &'static Mutex<HashMap<usize, Arc<LazyProviderEntry>>> {
    static REG: OnceLock<Mutex<HashMap<usize, Arc<LazyProviderEntry>>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

fn pasteboard_mutex() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Registry slot for one provider object; removed on drop, including every early-return path.
struct ProviderRegistration {
    key: usize,
    _provider: CfRef,
}

impl ProviderRegistration {
    fn register(provider: CfRef, entry: Arc<LazyProviderEntry>) -> Option<Self> {
        let key = provider.as_mut_ptr() as usize;
        provider_registry().lock().ok()?.insert(key, entry);
        Some(Self { key, _provider: provider })
    }
}

impl Drop for ProviderRegistration {
    fn drop(&mut self) {
        if let Ok(mut reg) = provider_registry().lock() {
            reg.remove(&self.key);
        }
    }
}

extern "C" fn provide_data_for_type_imp(
    this: *mut c_void,
    _cmd: *mut c_void,
    _pasteboard: *mut c_void,
    item: *mut c_void,
    data_type: *mut c_void,
) {
    let _pool = AutoreleasePool::new();
    let entry = provider_registry().lock().ok().and_then(|g| g.get(&(this as usize)).cloned());
    let Some(entry) = entry else {
        return;
    };
    if item.is_null() || data_type.is_null() {
        return;
    }
    let Some(cf_text) = cf_string(&entry.text) else {
        return;
    };
    // SAFETY: `item` is a live `NSPasteboardItem`, `cf_text` is a toll-free bridged NSString,
    // and `data_type` is the requested pasteboard type UTI.
    let stored = unsafe {
        objc_sel("setString:forType:").is_some_and(|sel_set_str| {
            let send: extern "C" fn(*mut c_void, *mut c_void, *const c_void, *mut c_void) -> u8 =
                std::mem::transmute(objc_msgSend as *const c_void);
            send(item, sel_set_str, cf_text.as_ptr(), data_type) != 0
        })
    };
    if stored {
        entry.pulled.store(true, Ordering::Release);
    }
}

fn lazy_provider_class() -> Option<*mut c_void> {
    static CLS: OnceLock<usize> = OnceLock::new();
    let ptr = *CLS.get_or_init(|| {
        if !ensure_appkit_loaded() {
            return 0;
        }
        // SAFETY: Registers a unique NSObject subclass conforming to `NSPasteboardItemDataProvider`.
        unsafe {
            let Some(super_cls) = objc_class("NSObject") else {
                return 0;
            };
            let Ok(cls_name) = CString::new("ComputahLazyPasteProvider") else {
                return 0;
            };
            let existing = super::objc_rt::objc_getClass(cls_name.as_ptr());
            if !existing.is_null() {
                return existing as usize;
            }
            let cls = objc_allocateClassPair(super_cls, cls_name.as_ptr(), 0);
            if cls.is_null() {
                return 0;
            }
            let _ = add_protocol(cls, "NSPasteboardItemDataProvider");
            if let (Some(sel), Ok(types)) = (objc_sel("pasteboard:item:provideDataForType:"), CString::new("v@:@@@")) {
                let _ = class_addMethod(cls, sel, provide_data_for_type_imp as *const c_void, types.as_ptr());
            }
            objc_registerClassPair(cls);
            cls as usize
        }
    });
    (ptr != 0).then_some(ptr as *mut c_void)
}

type SavedPasteboardItems = Vec<Vec<(String, Vec<u8>)>>;

/// Restores the user's clipboard on drop, unless someone else wrote to it meanwhile.
struct PasteboardRestoreGuard {
    saved: SavedPasteboardItems,
    change_count: isize,
    registration: Option<ProviderRegistration>,
    hold_until: Option<Instant>,
}

impl Drop for PasteboardRestoreGuard {
    fn drop(&mut self) {
        if let Some(until) = self.hold_until {
            while Instant::now() < until {
                let slice = until.saturating_duration_since(Instant::now()).min(PASTE_POLL_SLICE);
                // SAFETY: Pumps current thread's CFRunLoop during the hold window so late
                // NSPasteboardItemDataProvider callbacks can still fulfill pasteboard pulls.
                unsafe {
                    let _ = CFRunLoopRunInMode(kCFRunLoopDefaultMode, slice.as_secs_f64(), 1);
                }
            }
        }
        drop(self.registration.take());
        // A moved change count means the user (or another app) copied during the wait: never clobber it.
        if clipboard_restore_allowed(self.change_count, pasteboard_change_count()) {
            let _ = restore_general_pasteboard_items(&self.saved, self.change_count);
        }
        thread::sleep(PASTE_RESTORE_GUARD);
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
fn snapshot_pasteboard_items() -> Result<SavedPasteboardItems, ActionEffect> {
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
        snapshot_pasteboard_items_on(pb)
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
    let mut skipped_nil_utis: Vec<String> = Vec::new();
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
                        format!(
                            "clipboard format `{uti_name}` could not be backed up; paste refused so the user's clipboard is not lost"
                        ),
                    ));
                }
                skipped_nil_utis.push(uti_name);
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
    let has_usable_entry = if skipped_nil_utis.is_empty() {
        !item_entries.is_empty()
    } else {
        item_entries.iter().any(|(uti, _)| !PASTEBOARD_PRIVACY_TYPES.contains(&uti.as_str()))
    };
    if total_utis > 0 && !has_usable_entry {
        let detail = if skipped_nil_utis.is_empty() {
            "zero representations could be read".to_string()
        } else {
            format!("no readable data for {} advertised UTI(s): {}", total_utis, skipped_nil_utis.join(", "))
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

unsafe fn snapshot_pasteboard_items_on(pb: *mut c_void) -> Result<SavedPasteboardItems, ActionEffect> {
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
            return Ok(out);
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
            if !item_entries.is_empty() {
                out.push(item_entries);
            }
        }
    }
    Ok(out)
}

/// Restore previously snapshotted user pasteboard items onto `NSPasteboard.generalPasteboard`.
fn restore_general_pasteboard_items(saved: &SavedPasteboardItems, expected_count: isize) -> bool {
    let _pool = AutoreleasePool::new();
    if !ensure_appkit_loaded() {
        return false;
    }
    // SAFETY: Builds restored items before clearing and rechecks `changeCount` right before clear & write.
    unsafe {
        let Some(pb) = general_pasteboard() else {
            return false;
        };
        restore_pasteboard_items_on(pb, saved, expected_count)
    }
}

unsafe fn restore_pasteboard_items_on(pb: *mut c_void, saved: &SavedPasteboardItems, expected_count: isize) -> bool {
    // SAFETY: Caller passes a live `NSPasteboard *` under an autorelease pool.
    unsafe {
        let (
            Some(sel_clear),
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
            Some(sel_write),
        ) = (
            objc_sel("clearContents"),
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
            objc_sel("writeObjects:"),
        )
        else {
            return false;
        };
        let send_isize: extern "C" fn(*mut c_void, *mut c_void) -> isize =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_id: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_void_id: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_data: extern "C" fn(*mut c_void, *mut c_void, *const c_void, usize) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_set_data: extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *const c_void) -> u8 =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_write: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> u8 =
            std::mem::transmute(objc_msgSend as *const c_void);

        // Prebuild all restored items BEFORE clearing so `clearContents` -> `writeObjects:` is minimal.
        let mut owned_items = Vec::with_capacity(saved.len());
        let arr = if saved.is_empty() {
            std::ptr::null_mut()
        } else {
            let arr = send_id(cls_marray, sel_array);
            if arr.is_null() {
                return false;
            }
            for item_entries in saved {
                let item_alloc = send_id(cls_item, sel_alloc);
                let Some(item) = CfRef::from_owned(send_id(item_alloc, sel_init).cast_const()) else {
                    return false;
                };
                for (uti, bytes) in item_entries {
                    let Some(cf_uti) = cf_string(uti) else {
                        return false;
                    };
                    let ns_data = if bytes.is_empty() {
                        send_id(cls_data, sel_data)
                    } else {
                        send_data(cls_data, sel_data_bytes, bytes.as_ptr().cast(), bytes.len())
                    };
                    if ns_data.is_null()
                        || send_set_data(item.as_mut_ptr(), sel_set_data, ns_data, cf_uti.as_ptr()) == 0
                    {
                        return false;
                    }
                }
                send_void_id(arr, sel_add_obj, item.as_mut_ptr());
                owned_items.push(item);
            }
            arr
        };

        // Re-check ownership immediately before clearing, then verify clear's count before writing.
        if !clipboard_restore_allowed(expected_count, pasteboard_change_count_on(pb)) {
            return false;
        }
        let post_clear = send_isize(pb, sel_clear);
        if saved.is_empty() {
            return true;
        }
        if pasteboard_change_count_on(pb) != Some(post_clear) {
            return false;
        }
        let ok = send_write(pb, sel_write, arr) != 0;
        drop(owned_items);
        ok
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

/// Dispatch lazy clipboard paste with snapshot/restore, provider pull confirmation, and optional
/// `AXValue` read-back. Works in both background and foreground modes, and supports both pinned
/// element targets and authorized target-less focused inputs (always re-verifying focus & security
/// right before Cmd+V is posted).
#[allow(clippy::too_many_arguments)]
pub(super) fn perform_lazy_paste(
    pid: u32,
    window_id: u64,
    win_bounds: Rect,
    text: &str,
    mode: DeliveryMode,
    last_self_input: &Mutex<Option<Instant>>,
    make_key: &MakeKeyState,
    readback_target: Option<(&CfRef, &ElementSummary)>,
) -> ActionEffect {
    if mode == DeliveryMode::Background {
        return ActionEffect::refused(
            RefusalCode::BackgroundUnavailable,
            "background paste is refused so the user's clipboard is never touched; use type_text or call foreground() first",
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
    let Some(initial_count) = pasteboard_change_count() else {
        return ActionEffect::refused(RefusalCode::BackgroundUnavailable, "NSPasteboard changeCount unavailable");
    };
    let saved = match snapshot_pasteboard_items() {
        Ok(saved) => saved,
        Err(eff) => return eff,
    };
    // Every fallible step and NSArray allocation happens before the user's clipboard is touched,
    // so a failure or concurrent copy never needs (or performs) a restore that could clobber it.
    let Some(lazy) = LazyItem::prepare(text) else {
        return ActionEffect::refused(
            RefusalCode::BackgroundUnavailable,
            "failed to prepare lazy NSPasteboardItemDataProvider",
        );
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
    let entry = Arc::clone(&lazy.entry);
    let mut restore =
        PasteboardRestoreGuard { saved, change_count, registration: Some(lazy.registration), hold_until: None };
    if let Err(eff) = check_fence() {
        return eff;
    }
    if pasteboard_change_count() != Some(change_count) {
        return ActionEffect::refused(
            RefusalCode::UserActive,
            "the clipboard changed before publishing the paste item; Cmd+V was not posted",
        );
    }
    if !write_lazy_items(&lazy.items_arr) {
        return ActionEffect::refused(RefusalCode::BackgroundUnavailable, "failed to publish lazy pasteboard item");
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

    // Pump runloop in 10 ms slices up to 1.0 s so NSPasteboardItemDataProvider promises fulfill promptly.
    let deadline = Instant::now() + PASTE_PROVIDER_TIMEOUT;
    while !entry.pulled.load(Ordering::Acquire) && Instant::now() < deadline {
        // SAFETY: Pumps current thread's CFRunLoop briefly so pasteboard data-provider callbacks fire.
        unsafe {
            let _ = CFRunLoopRunInMode(kCFRunLoopDefaultMode, PASTE_POLL_SLICE.as_secs_f64(), 1);
        }
    }
    if !entry.pulled.load(Ordering::Acquire) {
        // The keydown may still be queued: keep our item until 3.0 s after Cmd+V so a late Cmd+V
        // can never paste the user's restored clipboard.
        restore.hold_until = Some(posted_at + PASTE_READBACK_TIMEOUT);
        return ActionEffect::unverifiable("target app did not pull lazy pasteboard payload within 1.0s");
    }
    // A fast clipboard reader may have pulled first: keep the promise alive until read-back proves the
    // target consumed it, or at least 500 ms.
    restore.hold_until = Some(Instant::now() + PASTE_MIN_POST_PULL_HOLD);

    let Some((el, summary)) = readback_target else {
        return ActionEffect::unverifiable(
            "target app pulled lazy pasteboard payload into focused input; observe to inspect updated state",
        );
    };

    let rb_deadline = Instant::now() + PASTE_READBACK_TIMEOUT;
    loop {
        if let Some(after) = copy_ax_string(el.as_ptr(), "AXValue")
            && before_val.as_deref() != Some(after.as_str())
            && after.contains(text)
        {
            restore.hold_until = None;
            return ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
                element_id: summary.element_id,
                observed_value: after,
                expected_value: Some(text.to_string()),
            });
        }
        if check_fence().is_err() {
            return ActionEffect::unverifiable(
                "target app pulled lazy pasteboard payload, but lease was revoked before AXValue read-back confirmed",
            );
        }
        let remaining = rb_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let slice = remaining.min(READBACK_POLL_SLICE);
        let slice_start = Instant::now();
        // SAFETY: Pumps current thread's CFRunLoop in short 50 ms slices so multi-pull consumers
        // (Chromium/Electron/Safari/cross-platform toolkits) can still receive lazy data during AXValue readback.
        unsafe {
            let _ = CFRunLoopRunInMode(kCFRunLoopDefaultMode, slice.as_secs_f64(), 0);
        }
        // Guard against busy-spinning if the current thread's runloop has no sources and returns early.
        let leftover = slice.saturating_sub(slice_start.elapsed());
        if !leftover.is_zero() {
            thread::sleep(leftover);
        }
    }
    ActionEffect::unverifiable(
        "target app pulled lazy pasteboard payload, but AXValue read-back did not confirm within 3.0s",
    )
}

/// A fully built lazy UTF-8 promise item (transient + concealed) and its prebuilt `NSArray`,
/// not yet on the pasteboard.
struct LazyItem {
    registration: ProviderRegistration,
    entry: Arc<LazyProviderEntry>,
    _item: CfRef,
    items_arr: CfRef,
}

impl LazyItem {
    /// Allocate the provider, its registry slot (removed on drop), the marked item, and its single-item
    /// `NSArray`. Touches nothing on the general pasteboard.
    fn prepare(text: &str) -> Option<Self> {
        let _pool = AutoreleasePool::new();
        let cls_provider = lazy_provider_class()?;
        // SAFETY: Allocates `ComputahLazyPasteProvider` & `NSPasteboardItem` and configures the promise.
        unsafe {
            let cls_item = objc_class("NSPasteboardItem")?;
            let cls_array = objc_class("NSArray")?;
            let cls_data = objc_class("NSData")?;
            let sel_alloc = objc_sel("alloc")?;
            let sel_init = objc_sel("init")?;
            let sel_data = objc_sel("data")?;
            let sel_array_with_obj = objc_sel("arrayWithObject:")?;
            let sel_set_provider = objc_sel("setDataProvider:forTypes:")?;
            let sel_set_data = objc_sel("setData:forType:")?;

            let send_id: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
                std::mem::transmute(objc_msgSend as *const c_void);
            let send_array_with: extern "C" fn(*mut c_void, *mut c_void, *const c_void) -> *mut c_void =
                std::mem::transmute(objc_msgSend as *const c_void);
            let send_two: extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *const c_void) -> u8 =
                std::mem::transmute(objc_msgSend as *const c_void);

            let prov = CfRef::from_owned(send_id(send_id(cls_provider, sel_alloc), sel_init).cast_const())?;
            let entry = Arc::new(LazyProviderEntry { text: text.to_string(), pulled: AtomicBool::new(false) });
            let registration = ProviderRegistration::register(prov.clone(), Arc::clone(&entry))?;

            let item = CfRef::from_owned(send_id(send_id(cls_item, sel_alloc), sel_init).cast_const())?;
            let uti = cf_string(PASTEBOARD_TYPE_UTF8)?;
            let types_arr = send_array_with(cls_array, sel_array_with_obj, uti.as_ptr());
            if types_arr.is_null() || send_two(item.as_mut_ptr(), sel_set_provider, prov.as_mut_ptr(), types_arr) == 0 {
                return None;
            }
            let empty = send_id(cls_data, sel_data);
            for marker in PASTEBOARD_PRIVACY_TYPES {
                let marker_uti = cf_string(marker)?;
                if empty.is_null() || send_two(item.as_mut_ptr(), sel_set_data, empty, marker_uti.as_ptr()) == 0 {
                    return None;
                }
            }
            let raw_items_arr = send_array_with(cls_array, sel_array_with_obj, item.as_ptr());
            let items_arr = CfRef::retain_borrowed(raw_items_arr.cast_const())?;
            Some(Self { registration, entry, _item: item, items_arr })
        }
    }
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
fn write_lazy_items(items_arr: &CfRef) -> bool {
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
            // 1. Seed a secret item carrying zero-byte privacy markers, snapshot it, then overwrite with LazyItem.
            let seeded: SavedPasteboardItems = vec![vec![
                (PASTEBOARD_TYPE_UTF8.to_string(), b"hunter2".to_vec()),
                (PASTEBOARD_PRIVACY_TYPES[0].to_string(), Vec::new()),
                (PASTEBOARD_PRIVACY_TYPES[1].to_string(), Vec::new()),
            ]];
            let base_count = pasteboard_change_count_on(pb).ok_or("changeCount missing")?;
            if !restore_pasteboard_items_on(pb, &seeded, base_count) {
                return Err("failed to seed private pasteboard".to_string());
            }
            let snap = snapshot_pasteboard_items_on(pb).map_err(|e| format!("snapshot failed: {e:?}"))?;
            let lazy = LazyItem::prepare("agent payload").ok_or("LazyItem::prepare failed")?;
            let after_clear = send_isize(pb, sel_clear);
            if send_write(pb, sel_write, lazy.items_arr.as_mut_ptr()) == 0 {
                return Err("writeObjects failed on private pasteboard".to_string());
            }
            let after_write = pasteboard_change_count_on(pb).ok_or("changeCount after write missing")?;
            // 2. Restore the snapshotted secret item and verify both zero-byte privacy markers survived.
            if !restore_pasteboard_items_on(pb, &snap, after_clear) {
                return Err("restore failed on private pasteboard".to_string());
            }
            let restored = snapshot_pasteboard_items_on(pb).map_err(|e| format!("re-snapshot failed: {e:?}"))?;
            let markers_preserved = restored.first().is_some_and(|entries| {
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
    fn nil_material_format_refuses_even_with_plain_text_fallback() {
        let mut total = 0usize;
        let reps = vec![
            (Some("com.apple.pasteboard.promised-file-url".to_string()), UtiRead::NilData),
            (Some(PASTEBOARD_TYPE_UTF8.to_string()), UtiRead::Data(b"report.pdf".to_vec())),
        ];
        let err = collect_snapshot_item_representations(reps.len(), reps, &mut total, MAX_PASTEBOARD_BACKUP_BYTES)
            .err()
            .and_then(|e| e.refusal_code());
        assert_eq!(err, Some(RefusalCode::BackgroundUnavailable));
    }

    #[test]
    fn all_nil_uti_item_fails_closed() {
        let mut total = 0usize;
        let reps = vec![
            (Some("com.apple.file-promise-url".to_string()), UtiRead::NilData),
            (Some("public.tiff".to_string()), UtiRead::NilData),
        ];
        let err = collect_snapshot_item_representations(reps.len(), reps, &mut total, MAX_PASTEBOARD_BACKUP_BYTES)
            .err()
            .and_then(|e| e.refusal_code());
        assert_eq!(err, Some(RefusalCode::BackgroundUnavailable));
    }

    #[test]
    fn privacy_marker_only_with_nil_payload_fails_closed() {
        let mut total = 0usize;
        let reps = vec![
            (Some(PASTEBOARD_PRIVACY_TYPES[1].to_string()), UtiRead::Data(Vec::new())),
            (Some(PASTEBOARD_TYPE_UTF8.to_string()), UtiRead::NilData),
        ];
        let err = collect_snapshot_item_representations(reps.len(), reps, &mut total, MAX_PASTEBOARD_BACKUP_BYTES)
            .err()
            .and_then(|e| e.refusal_code());
        assert_eq!(err, Some(RefusalCode::BackgroundUnavailable));
    }

    #[test]
    fn backup_cap_is_enforced() {
        let mut total = 0usize;
        let reps = vec![(Some(PASTEBOARD_TYPE_UTF8.to_string()), UtiRead::Data(vec![b'x'; 32]))];
        let err = collect_snapshot_item_representations(reps.len(), reps, &mut total, 16)
            .err()
            .and_then(|e| e.refusal_code());
        assert_eq!(err, Some(RefusalCode::BackgroundUnavailable));
    }

    #[test]
    fn empty_advertised_item_succeeds() -> Result<(), String> {
        let mut total = 0usize;
        let kept = collect_snapshot_item_representations(0, Vec::new(), &mut total, MAX_PASTEBOARD_BACKUP_BYTES)
            .map_err(|e| format!("{e:?}"))?;
        assert!(kept.is_empty());
        Ok(())
    }
}
