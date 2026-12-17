//! CoreFoundation conversions, runtime `dlsym` optional SPI probes, and macOS Security pinning.

#![allow(unsafe_code, reason = "isolated macOS CoreFoundation/Security/dlsym FFI helpers")]

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_int, c_void};
use std::ptr;
use std::sync::{Mutex, OnceLock};

use super::ffi::{
    AXUIElementCopyAttributeValue, AXUIElementCreateSystemWide, AXUIElementGetPid, AXUIElementRef, AXValueCreate,
    AXValueGetType, AXValueGetTypeID, AXValueGetValue, CFArrayCreate, CFArrayGetCount, CFArrayGetTypeID,
    CFArrayGetValueAtIndex, CFArrayRef, CFBooleanGetTypeID,
    CFBooleanGetValue, CFBundleCreate, CFBundleGetIdentifier, CFDataGetBytePtr, CFDataGetLength, CFDataGetTypeID,
    CFDictionaryCreate, CFDictionaryGetValue, CFDictionaryRef, CFGetTypeID, CFNullGetTypeID, CFNumberCreate,
    CFNumberGetTypeID, CFNumberGetValue, CFRange, CFStringCreateWithBytes, CFStringGetBytes, CFStringGetLength,
    CFStringGetTypeID, CFTypeRef, CFURLCreateFromFileSystemRepresentation, CGEventRef, CGImageRef, CGPoint, CGRect,
    CGSessionCopyCurrentDictionary, CGSize, CfRef, K_AX_ERROR_SUCCESS, K_AX_VALUE_AXERROR_TYPE,
    K_AX_VALUE_CFRANGE_TYPE, K_AX_VALUE_CGPOINT_TYPE, K_AX_VALUE_CGSIZE_TYPE, K_CF_NUMBER_FLOAT64_TYPE,
    K_CF_NUMBER_SINT32_TYPE, K_CF_NUMBER_SINT64_TYPE, K_CF_STRING_ENCODING_UTF8, K_CS_VALID,
    K_SEC_CS_DYNAMIC_INFORMATION, K_SEC_CS_SIGNING_INFORMATION, PROC_PIDTBSDINFO, ProcBsdInfo, ProcessSerialNumber,
    SecCodeCheckValidity, SecCodeCopyGuestWithAttributes, SecCodeCopySigningInformation, SecCodeRef,
    kCFTypeArrayCallBacks, kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks, kSecCodeInfoIdentifier,
    kSecCodeInfoStatus, kSecCodeInfoTeamIdentifier, kSecCodeInfoUnique, kSecGuestAttributePid, proc_pidinfo,
    proc_pidpath,
};

use super::objc_rt::{AutoreleasePool, ensure_appkit_loaded, objc_class, objc_msgSend, objc_sel};

/// Runtime `dlsym`-gated optional private SPIs and dynamically loaded macOS symbols.
pub(super) struct OptionalSpis {
    pub ax_get_window: Option<unsafe extern "C" fn(AXUIElementRef, *mut u32) -> i32>,
    pub cg_event_set_window_location: Option<unsafe extern "C" fn(CGEventRef, CGPoint)>,
    pub cg_window_list_create_image: Option<unsafe extern "C" fn(CGRect, u32, u32, u32) -> CGImageRef>,
    pub cps_get_front_process: Option<unsafe extern "C" fn(*mut ProcessSerialNumber) -> i32>,
    pub get_process_pid: Option<unsafe extern "C" fn(*const ProcessSerialNumber, *mut i32) -> i32>,
    pub get_next_process: Option<unsafe extern "C" fn(*mut ProcessSerialNumber) -> i32>,
    pub set_front_process_with_options: Option<unsafe extern "C" fn(*const ProcessSerialNumber, u32) -> i32>,
    pub cps_release_key_focus: Option<unsafe extern "C" fn(*const ProcessSerialNumber) -> i32>,
    pub is_secure_event_input_enabled: Option<unsafe extern "C" fn() -> u8>,
    pub sls_main_connection_id: Option<unsafe extern "C" fn() -> u32>,
    pub sls_get_on_screen_window_list: Option<unsafe extern "C" fn(u32, u32, i32, *mut u32, *mut i32) -> i32>,
    pub slps_set_front_process_with_options: Option<unsafe extern "C" fn(*const ProcessSerialNumber, u32, u32) -> i32>,
    pub sls_hw_capture_window_list: Option<unsafe extern "C" fn(u32, *const u32, i32, u32, CGRect) -> CFArrayRef>,
    pub sls_copy_spaces_for_windows: Option<unsafe extern "C" fn(u32, i32, CFArrayRef) -> CFArrayRef>,
    pub sls_copy_managed_display_spaces: Option<unsafe extern "C" fn(u32) -> CFArrayRef>,
    pub responsibility_setdisclaim: Option<unsafe extern "C" fn(*mut c_void, c_int) -> c_int>,
    pub responsibility_get_pid: Option<unsafe extern "C" fn(c_int) -> c_int>,
}

// SAFETY: Loaded dylib function pointers remain valid for the entire process lifetime.
unsafe impl Send for OptionalSpis {}
// SAFETY: Function pointers are immutable after `OnceLock` initialization.
unsafe impl Sync for OptionalSpis {}

pub(super) fn optional_spis() -> &'static OptionalSpis {
    static SPIS: OnceLock<OptionalSpis> = OnceLock::new();
    SPIS.get_or_init(|| {
        let app_svc = dlopen_lazy("/System/Library/Frameworks/ApplicationServices.framework/ApplicationServices");
        let cg = dlopen_lazy("/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics");
        let carbon = dlopen_lazy("/System/Library/Frameworks/Carbon.framework/Carbon");
        let skylight = dlopen_lazy("/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight");
        let libsys = dlopen_lazy("/usr/lib/libSystem.B.dylib");

        // SAFETY: Each symbol is resolved by exact macOS C name and cast only to its verified ABI.
        unsafe {
            OptionalSpis {
                ax_get_window: dlsym_fn(app_svc, "_AXUIElementGetWindow"),
                cg_event_set_window_location: dlsym_fn(cg, "CGEventSetWindowLocation"),
                cg_window_list_create_image: dlsym_fn(cg, "CGWindowListCreateImage"),
                cps_get_front_process: dlsym_fn(app_svc, "CPSGetFrontProcess"),
                get_process_pid: dlsym_fn(app_svc, "GetProcessPID"),
                get_next_process: dlsym_fn(app_svc, "GetNextProcess"),
                set_front_process_with_options: dlsym_fn(app_svc, "SetFrontProcessWithOptions"),
                cps_release_key_focus: dlsym_fn(app_svc, "CPSReleaseKeyFocus"),
                is_secure_event_input_enabled: dlsym_fn(carbon, "IsSecureEventInputEnabled"),
                sls_main_connection_id: dlsym_fn(skylight, "SLSMainConnectionID"),
                sls_get_on_screen_window_list: dlsym_fn(skylight, "SLSGetOnScreenWindowList"),
                slps_set_front_process_with_options: dlsym_fn(skylight, "_SLPSSetFrontProcessWithOptions"),
                sls_hw_capture_window_list: dlsym_fn(skylight, "SLSHWCaptureWindowListInRect"),
                sls_copy_spaces_for_windows: dlsym_fn(skylight, "SLSCopySpacesForWindows"),
                sls_copy_managed_display_spaces: dlsym_fn(skylight, "SLSCopyManagedDisplaySpaces"),
                responsibility_setdisclaim: dlsym_fn(libsys, "responsibility_spawnattrs_setdisclaim"),
                responsibility_get_pid: dlsym_fn(libsys, "responsibility_get_pid_responsible_for_pid"),
            }
        }
    })
}

/// Active macOS Space IDs across all managed displays via `SLSCopyManagedDisplaySpaces`.
#[must_use]
pub(super) fn active_space_ids() -> Option<Vec<i64>> {
    let spis = optional_spis();
    let (cid, copy) = (spis.sls_main_connection_id?, spis.sls_copy_managed_display_spaces?);
    // SAFETY: Returns an owned CFArray of display CFDictionary records or NULL.
    let arr = CfRef::from_owned(unsafe { copy(cid()) })?;
    let mut out = Vec::new();
    // SAFETY: Iterates owned CFArrayRef of CFDictionaryRef display space descriptions.
    unsafe {
        if CFGetTypeID(arr.as_ptr()) != CFArrayGetTypeID() {
            return None;
        }
        for i in 0..CFArrayGetCount(arr.as_ptr()) {
            let disp = CFArrayGetValueAtIndex(arr.as_ptr(), i);
            let cur = cf_dict_get(disp, "Current Space");
            if let Some(id) = cf_number_i64(cf_dict_get(cur, "ManagedSpaceID")) {
                out.push(id);
            }
        }
    }
    (!out.is_empty()).then_some(out)
}

/// `Some(true)` when `window_id` lives on at least one Space NOT in `active_spaces`, `Some(false)`
/// when it belongs only to active Space(s) or no Space (i.e. closed/ordered-out on macOS 15–27),
/// and `None` when the SkyLight SPI is unavailable.
#[must_use]
pub(super) fn window_is_on_inactive_space(window_id: u64, active_spaces: &[i64]) -> Option<bool> {
    let spis = optional_spis();
    let (cid, copy) = (spis.sls_main_connection_id?, spis.sls_copy_spaces_for_windows?);
    let num = i32::try_from(window_id).ok().and_then(cf_number_from_i32)?;
    let ids = cf_array_from_refs(&[num.as_ptr()])?;
    // SAFETY: SkyLight SPI returning an owned CFArray of Space ID CFNumbers or NULL.
    let spaces = CfRef::from_owned(unsafe { copy(cid(), 7, ids.as_ptr()) })?;
    // SAFETY: `spaces` is a live owned CFArrayRef.
    unsafe {
        if CFGetTypeID(spaces.as_ptr()) != CFArrayGetTypeID() {
            return None;
        }
        let mut on_inactive = false;
        for i in 0..CFArrayGetCount(spaces.as_ptr()) {
            if let Some(sid) = cf_number_i64(CFArrayGetValueAtIndex(spaces.as_ptr(), i))
                && !active_spaces.contains(&sid)
            {
                on_inactive = true;
                break;
            }
        }
        Some(on_inactive)
    }
}

/// True when WindowServer places `window_id` on no Space at all: the app closed or ordered it out
/// but kept the window object. Minimized, hidden-app and other-Space windows all keep a Space.
/// `false` when the SPI is unavailable.
#[must_use]
pub(super) fn window_is_ordered_out(window_id: u64) -> bool {
    let spis = optional_spis();
    let (Some(cid), Some(copy)) = (spis.sls_main_connection_id, spis.sls_copy_spaces_for_windows) else {
        return false;
    };
    let Some(num) = i32::try_from(window_id).ok().and_then(cf_number_from_i32) else {
        return false;
    };
    let Some(ids) = cf_array_from_refs(&[num.as_ptr()]) else {
        return false;
    };
    // SAFETY: SkyLight SPI taking the main connection, the all-Spaces mask (7) and a CFArray of
    // CFNumber window ids; returns an owned CFArray of Space ids or NULL.
    let Some(spaces) = CfRef::from_owned(unsafe { copy(cid(), 7, ids.as_ptr()) }) else {
        return false;
    };
    // SAFETY: `spaces` is a live CFArrayRef.
    unsafe { CFGetTypeID(spaces.as_ptr()) == CFArrayGetTypeID() && CFArrayGetCount(spaces.as_ptr()) == 0 }
}

/// Query the kernel-recorded responsible PID for `pid` (used to verify XPC view services such as
/// `com.apple.appkit.xpc.openAndSavePanelService` acting on behalf of a leased host application).
#[must_use]
pub(super) fn responsible_pid_for(pid: u32) -> Option<u32> {
    let get_resp = optional_spis().responsibility_get_pid?;
    let pid_i32 = c_int::try_from(pid).ok()?;
    // SAFETY: Pure read-only kernel query taking a process ID.
    let responsible = unsafe { get_resp(pid_i32) };
    (responsible > 0).then(|| u32::try_from(responsible).ok()).flatten()
}

/// Kernel-verified check that macOS attributes TCC grants directly to this process (not a parent).
#[must_use]
pub(super) fn is_responsible_self() -> bool {
    responsible_pid_for(std::process::id()) == Some(std::process::id())
}

fn dlopen_lazy(path: &str) -> *mut c_void {
    let Ok(cpath) = CString::new(path) else {
        return ptr::null_mut();
    };
    // SAFETY: `cpath` is a valid NUL-terminated path.
    unsafe { libc::dlopen(cpath.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) }
}

unsafe fn dlsym_fn<T: Copy>(handle: *mut c_void, symbol: &str) -> Option<T> {
    if handle.is_null() {
        return None;
    }
    let Ok(csym) = CString::new(symbol) else {
        return None;
    };
    // SAFETY: `handle` is non-null from `dlopen` and `csym` is NUL-terminated.
    let raw = unsafe { libc::dlsym(handle, csym.as_ptr()) };
    if raw.is_null() {
        return None;
    }
    // SAFETY: Caller guarantees `T` is a C function pointer matching `symbol`.
    Some(unsafe { std::mem::transmute_copy(&raw) })
}

/// Hot static CoreGraphics / Accessibility / ImageIO dictionary and attribute keys interned once
/// for the process lifetime so hot loops never allocate/release transient `CFString`s.
const INTERNED_CF_STRINGS: &[&str] = &[
    // CGWindowList & CGRect bounds dictionary keys
    "kCGWindowOwnerPID",
    "kCGWindowNumber",
    "kCGWindowLayer",
    "kCGWindowBounds",
    "kCGWindowName",
    "kCGWindowIsOnscreen",
    "kCGWindowAlpha",
    "X",
    "Y",
    "Width",
    "Height",
    // CGSession security dictionary keys
    "CGSSessionScreenIsLocked",
    "kCGSSessionSecureInputPID",
    // ImageIO UTI
    "public.jpeg",
    // Hot Accessibility attribute / action / predicate keys
    "AXActivationPoint",
    "AXAnyTypeSearchKey",
    "AXChildren",
    "AXConfirm",
    "AXDescription",
    "AXDirection",
    "AXDirectionNext",
    "AXElementBusy",
    "AXEnabled",
    "AXEnhancedUserInterface",
    "AXExpanded",
    "AXFocused",
    "AXFocusedApplication",
    "AXFocusedUIElement",
    "AXFocusedWindow",
    "AXFrontmost",
    "AXHelp",
    "AXHidden",
    "AXHorizontalScrollBar",
    "AXIdentifier",
    "AXImmediateDescendantsOnly",
    "AXLoaded",
    "AXMain",
    "AXMainWindow",
    "AXManualAccessibility",
    "AXMenuBar",
    "AXMenuItemCmdChar",
    "AXMenuItemCmdGlyph",
    "AXMenuItemCmdModifiers",
    "AXMenuItemCmdVirtualKey",
    "AXMinimized",
    "AXNumberOfCharacters",
    "AXParent",
    "AXPick",
    "AXPlaceholderValue",
    "AXPosition",
    "AXPress",
    "AXRaise",
    "AXResultsLimit",
    "AXRole",
    "AXRoleDescription",
    "AXRows",
    "AXScrollDownByPage",
    "AXScrollLeftByPage",
    "AXScrollRightByPage",
    "AXScrollUpByPage",
    "AXSearchKey",
    "AXSelected",
    "AXSheets",
    "AXShowMenu",
    "AXSize",
    "AXStringForRange",
    "AXSubrole",
    "AXTitle",
    "AXUIElementsForSearchPredicate",
    "AXValue",
    "AXVerticalScrollBar",
    "AXVisibleCharacterRange",
    "AXVisibleChildren",
    "AXVisibleColumns",
    "AXVisibleRows",
    "AXWindow",
    "AXWindows",
];

fn cf_string_alloc(s: &str) -> Option<CfRef> {
    let len = isize::try_from(s.len()).ok()?;
    // SAFETY: `s.as_ptr()` is valid UTF-8 for `len` bytes.
    let raw = unsafe { CFStringCreateWithBytes(ptr::null(), s.as_ptr(), len, K_CF_STRING_ENCODING_UTF8, 0) };
    CfRef::from_owned(raw)
}

/// Borrow a process-lifetime interned `CFStringRef` for known hot keys without locking or allocating.
#[must_use]
pub(super) fn interned_cf_string(s: &str) -> Option<CFTypeRef> {
    static INTERNED: OnceLock<HashMap<&'static str, CfRef>> = OnceLock::new();
    let map = INTERNED.get_or_init(|| {
        let mut table = HashMap::with_capacity(INTERNED_CF_STRINGS.len());
        for &key in INTERNED_CF_STRINGS {
            if let Some(cf) = cf_string_alloc(key) {
                table.insert(key, cf);
            }
        }
        table
    });
    map.get(s).map(CfRef::as_ptr)
}

#[must_use]
pub(super) fn cf_string(s: &str) -> Option<CfRef> {
    if let Some(cached) = interned_cf_string(s) {
        return CfRef::retain_borrowed(cached);
    }
    cf_string_alloc(s)
}

#[must_use]
pub(super) fn cf_string_to_rust(cf: CFTypeRef) -> Option<String> {
    if cf.is_null() {
        return None;
    }
    // SAFETY: Verifies CFString type ID before reading UTF-8 bytes.
    unsafe {
        if CFGetTypeID(cf) != CFStringGetTypeID() {
            return None;
        }
        let len = CFStringGetLength(cf);
        if len <= 0 {
            return Some(String::new());
        }
        let range = CFRange { location: 0, length: len };
        let mut needed: isize = 0;
        let converted = CFStringGetBytes(cf, range, K_CF_STRING_ENCODING_UTF8, 0, 0, ptr::null_mut(), 0, &mut needed);
        if converted != len || needed <= 0 {
            return None;
        }
        let buf_len = usize::try_from(needed).ok()?;
        let mut buf = vec![0u8; buf_len];
        let mut written: isize = 0;
        let converted2 =
            CFStringGetBytes(cf, range, K_CF_STRING_ENCODING_UTF8, 0, 0, buf.as_mut_ptr(), needed, &mut written);
        if converted2 != len || written != needed {
            return None;
        }
        String::from_utf8(buf).ok()
    }
}

#[must_use]
pub(super) fn cf_bool(cf: CFTypeRef) -> Option<bool> {
    if cf.is_null() {
        return None;
    }
    // SAFETY: Verifies CFBoolean type ID before dereferencing.
    unsafe { (CFGetTypeID(cf) == CFBooleanGetTypeID()).then(|| CFBooleanGetValue(cf) != 0) }
}

#[must_use]
pub(super) fn cf_number_i64(cf: CFTypeRef) -> Option<i64> {
    if cf.is_null() {
        return None;
    }
    // SAFETY: Verifies CFNumber type ID before copying into `out`.
    unsafe {
        if CFGetTypeID(cf) != CFNumberGetTypeID() {
            return None;
        }
        let mut out: i64 = 0;
        (CFNumberGetValue(cf, K_CF_NUMBER_SINT64_TYPE, (&raw mut out).cast()) != 0).then_some(out)
    }
}

#[must_use]
pub(super) fn cf_number_f64(cf: CFTypeRef) -> Option<f64> {
    if cf.is_null() {
        return None;
    }
    // SAFETY: Verifies CFNumber type ID before copying into `out`.
    unsafe {
        if CFGetTypeID(cf) != CFNumberGetTypeID() {
            return None;
        }
        let mut out: f64 = 0.0;
        (CFNumberGetValue(cf, K_CF_NUMBER_FLOAT64_TYPE, (&raw mut out).cast()) != 0).then_some(out)
    }
}

#[must_use]
pub(super) fn cf_number_from_i32(val: i32) -> Option<CfRef> {
    // SAFETY: `val` is a valid stack i32 matching K_CF_NUMBER_SINT32_TYPE.
    CfRef::from_owned(unsafe { CFNumberCreate(ptr::null(), K_CF_NUMBER_SINT32_TYPE, (&raw const val).cast()) })
}

#[must_use]
pub(super) fn cf_number_from_f64(val: f64) -> Option<CfRef> {
    // SAFETY: `val` is a valid stack f64 matching K_CF_NUMBER_FLOAT64_TYPE.
    CfRef::from_owned(unsafe { CFNumberCreate(ptr::null(), K_CF_NUMBER_FLOAT64_TYPE, (&raw const val).cast()) })
}

#[must_use]
pub(super) fn cf_dict_get(dict: CFDictionaryRef, key: &str) -> CFTypeRef {
    if dict.is_null() {
        return ptr::null();
    }
    if let Some(cf_key) = interned_cf_string(key) {
        // SAFETY: `dict` is non-null and `cf_key` is a static process-lifetime CFString.
        return unsafe { CFDictionaryGetValue(dict, cf_key) };
    }
    let Some(cf_key) = cf_string_alloc(key) else {
        return ptr::null();
    };
    // SAFETY: `dict` is non-null and `cf_key` is a live CFString.
    unsafe { CFDictionaryGetValue(dict, cf_key.as_ptr()) }
}

#[must_use]
pub(super) fn cf_array_from_refs(items: &[CFTypeRef]) -> Option<CfRef> {
    let len = isize::try_from(items.len()).ok()?;
    // SAFETY: `items` holds `len` valid CFTypeRef pointers.
    CfRef::from_owned(unsafe { CFArrayCreate(ptr::null(), items.as_ptr(), len, &raw const kCFTypeArrayCallBacks) })
}

#[must_use]
pub(super) fn cf_is_null(cf: CFTypeRef) -> bool {
    if cf.is_null() {
        return true;
    }
    // SAFETY: `cf` is non-null.
    unsafe { CFGetTypeID(cf) == CFNullGetTypeID() }
}

/// Extract the wrapped `AXError` code when `cf` is an `AXValue` error sentinel from a batched read.
#[must_use]
pub(super) fn ax_error_code(cf: CFTypeRef) -> Option<i32> {
    if cf.is_null() {
        return None;
    }
    // SAFETY: Checks AXValue type ID and kind before reading the `i32` AXError payload.
    unsafe {
        if CFGetTypeID(cf) != AXValueGetTypeID() || AXValueGetType(cf) != K_AX_VALUE_AXERROR_TYPE {
            return None;
        }
        let mut code: i32 = 0;
        (AXValueGetValue(cf, K_AX_VALUE_AXERROR_TYPE, (&raw mut code).cast()) != 0).then_some(code)
    }
}

#[must_use]
pub(super) fn ax_is_error_sentinel(cf: CFTypeRef) -> bool {
    cf_is_null(cf) || ax_error_code(cf).is_some()
}

#[must_use]
pub(super) fn ax_value_point(cf: CFTypeRef) -> Option<CGPoint> {
    if cf.is_null() {
        return None;
    }
    // SAFETY: Verifies AXValue type equals CGPoint before reading into `pt`.
    unsafe {
        if CFGetTypeID(cf) != AXValueGetTypeID() || AXValueGetType(cf) != K_AX_VALUE_CGPOINT_TYPE {
            return None;
        }
        let mut pt = CGPoint::default();
        (AXValueGetValue(cf, K_AX_VALUE_CGPOINT_TYPE, (&raw mut pt).cast()) != 0).then_some(pt)
    }
}

#[must_use]
pub(super) fn ax_value_size(cf: CFTypeRef) -> Option<CGSize> {
    if cf.is_null() {
        return None;
    }
    // SAFETY: Verifies AXValue type equals CGSize before reading into `sz`.
    unsafe {
        if CFGetTypeID(cf) != AXValueGetTypeID() || AXValueGetType(cf) != K_AX_VALUE_CGSIZE_TYPE {
            return None;
        }
        let mut sz = CGSize::default();
        (AXValueGetValue(cf, K_AX_VALUE_CGSIZE_TYPE, (&raw mut sz).cast()) != 0).then_some(sz)
    }
}

#[must_use]
pub(super) fn ax_value_range(cf: CFTypeRef) -> Option<CFRange> {
    if cf.is_null() {
        return None;
    }
    // SAFETY: Verifies AXValue type equals CFRange before reading into `range`.
    unsafe {
        if CFGetTypeID(cf) != AXValueGetTypeID() || AXValueGetType(cf) != K_AX_VALUE_CFRANGE_TYPE {
            return None;
        }
        let mut range = CFRange::default();
        (AXValueGetValue(cf, K_AX_VALUE_CFRANGE_TYPE, (&raw mut range).cast()) != 0).then_some(range)
    }
}

#[must_use]
pub(super) fn ax_create_range(range: CFRange) -> Option<CfRef> {
    // SAFETY: `range` is a valid stack CFRange matching K_AX_VALUE_CFRANGE_TYPE.
    CfRef::from_owned(unsafe { AXValueCreate(K_AX_VALUE_CFRANGE_TYPE, (&raw const range).cast()) })
}

#[must_use]
pub(super) fn ax_create_point(pt: CGPoint) -> Option<CfRef> {
    // SAFETY: `pt` is a valid stack CGPoint matching K_AX_VALUE_CGPOINT_TYPE.
    CfRef::from_owned(unsafe { AXValueCreate(K_AX_VALUE_CGPOINT_TYPE, (&raw const pt).cast()) })
}

#[must_use]
pub(super) fn ax_create_size(sz: CGSize) -> Option<CfRef> {
    // SAFETY: `sz` is a valid stack CGSize matching K_AX_VALUE_CGSIZE_TYPE.
    CfRef::from_owned(unsafe { AXValueCreate(K_AX_VALUE_CGSIZE_TYPE, (&raw const sz).cast()) })
}

pub(super) fn workspace_pids(front_only: bool) -> Option<Vec<u32>> {
    let _pool = AutoreleasePool::new();
    if !ensure_appkit_loaded() {
        return None;
    }
    // SAFETY: Pure read-only AppKit query inside an active autorelease pool.
    unsafe {
        let cls = objc_class("NSWorkspace")?;
        let sel_shared = objc_sel("sharedWorkspace")?;
        let sel_pid = objc_sel("processIdentifier")?;
        let send_id: extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const c_void);
        let send_i32: extern "C" fn(*mut c_void, *mut c_void) -> i32 =
            std::mem::transmute(objc_msgSend as *const c_void);
        let ws = send_id(cls, sel_shared);
        let pid = |app| u32::try_from(send_i32(app, sel_pid)).ok().filter(|&pid| pid != 0);
        if front_only {
            return Some(vec![pid(send_id(ws, objc_sel("frontmostApplication")?))?]);
        }
        let spis = optional_spis();
        let (next, get_pid) = (spis.get_next_process?, spis.get_process_pid?);
        let running = objc_class("NSRunningApplication")?;
        let lookup = objc_sel("runningApplicationWithProcessIdentifier:")?;
        let find: extern "C" fn(*mut c_void, *mut c_void, i32) -> *mut c_void = std::mem::transmute(objc_msgSend as *const c_void);
        let policy = objc_sel("activationPolicy")?;
        let send_policy: extern "C" fn(*mut c_void, *mut c_void) -> isize = std::mem::transmute(objc_msgSend as *const c_void);
        let mut psn = ProcessSerialNumber::default();
        let mut pids = Vec::new();
        for _ in 0..2048 {
            if next(&mut psn) != 0 { break; }
            let mut raw = 0;
            if get_pid(&psn, &mut raw) != 0 || raw <= 0 { continue; }
            let app = find(running, lookup, raw);
            if !app.is_null() && send_policy(app, policy) == 0 { pids.push(raw as u32); }
        }
        Some(pids)
    }
}

/// Read the frontmost application's live PID directly from WindowServer (`CPSGetFrontProcess` +
/// `GetProcessPID`) first, then system-wide `AXFocusedApplication`, falling back to
/// `NSWorkspace.sharedWorkspace.frontmostApplication` only if both live IPC queries return `None`.
///
/// Crucially, `NSWorkspace.frontmostApplication` MUST NOT be queried first: in a headless helper
/// daemon without a ticking main `NSRunLoop`, AppKit caches the first observed frontmost app
/// forever and never processes `NSWorkspaceDidActivateApplicationNotification`, causing every
/// foreground input check after an app switch to see a stale PID.
#[must_use]
pub(super) fn frontmost_application_pid() -> Option<u32> {
    let spis = optional_spis();
    if let (Some(get_front), Some(get_pid)) = (spis.cps_get_front_process, spis.get_process_pid) {
        let mut psn = ProcessSerialNumber::default();
        // SAFETY: Pure read-only CoreProcessServer query into stack `ProcessSerialNumber`.
        if unsafe { get_front(&mut psn) } == 0 && (psn.high_long_of_psn != 0 || psn.low_long_of_psn != 0) {
            let mut pid: i32 = 0;
            // SAFETY: Translates the returned live PSN to its Unix PID.
            if unsafe { get_pid(&psn, &mut pid) } == 0 && pid > 0 {
                return u32::try_from(pid).ok();
            }
        }
    }
    // SAFETY: AXUIElementCreateSystemWide returns an owned (+1) AXUIElementRef.
    if let Some(sys) = CfRef::from_owned(unsafe { AXUIElementCreateSystemWide() })
        && let Some(attr) = cf_string("AXFocusedApplication")
    {
        let mut app_raw: CFTypeRef = ptr::null();
        // SAFETY: `sys` and `attr` are live CF objects.
        let rc = unsafe { AXUIElementCopyAttributeValue(sys.as_ptr(), attr.as_ptr(), &mut app_raw) };
        if rc == K_AX_ERROR_SUCCESS
            && let Some(app) = CfRef::from_owned(app_raw)
        {
            let mut pid: i32 = 0;
            // SAFETY: `app` is a live AXUIElementRef.
            if unsafe { AXUIElementGetPid(app.as_ptr(), &mut pid) } == K_AX_ERROR_SUCCESS && pid > 0 {
                return u32::try_from(pid).ok();
            }
        }
    }
    workspace_pids(true)?.pop()
}

/// Read the kernel-recorded start timestamp `(sec, usec)` of `pid` to key caches safely against PID reuse.
#[must_use]
pub(super) fn process_start_time(pid: u32) -> Option<(u64, u64)> {
    let pid_i32 = c_int::try_from(pid).ok()?;
    let mut info = ProcBsdInfo { _head: [0u8; 120], pbi_start_tvsec: 0, pbi_start_tvusec: 0 };
    let size = c_int::try_from(std::mem::size_of::<ProcBsdInfo>()).ok()?;
    // SAFETY: `info` matches `struct proc_bsdinfo` (136 bytes) for `PROC_PIDTBSDINFO`.
    let rc = unsafe { proc_pidinfo(pid_i32, PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    (rc == size).then_some((info.pbi_start_tvsec, info.pbi_start_tvusec))
}

#[must_use]
pub(super) fn ax_window_id(el: AXUIElementRef) -> Option<u64> {
    let func = optional_spis().ax_get_window?;
    let mut wid: u32 = 0;
    // SAFETY: `_AXUIElementGetWindow` writes CGWindowID for a live AXUIElementRef.
    let rc = unsafe { func(el, &mut wid) };
    (rc == K_AX_ERROR_SUCCESS && wid != 0).then_some(u64::from(wid))
}

#[must_use]
pub(super) fn process_path(pid: u32) -> Option<String> {
    let pid_i32 = c_int::try_from(pid).ok()?;
    let mut buf = [0u8; 4096];
    // SAFETY: `buf` is 4096 writable bytes; `proc_pidpath` respects `buffersize`.
    let ret = unsafe { proc_pidpath(pid_i32, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if ret <= 0 {
        return None;
    }
    CStr::from_bytes_until_nul(&buf).ok().and_then(|s| s.to_str().ok()).map(ToString::to_string)
}

#[must_use]
pub(super) fn bundle_root_from_exec(exec_path: &str) -> Option<String> {
    let idx = exec_path.find(".app/")?;
    Some(exec_path[..idx + 4].to_string())
}

#[must_use]
pub(super) fn bundle_identifier_for_path(bundle_path: &str) -> Option<String> {
    let bytes = bundle_path.as_bytes();
    let len = isize::try_from(bytes.len()).ok()?;
    // SAFETY: `bytes` is valid for `len` bytes.
    let url =
        CfRef::from_owned(unsafe { CFURLCreateFromFileSystemRepresentation(ptr::null(), bytes.as_ptr(), len, 1) })?;
    // SAFETY: `url` is a live CFURLRef.
    let bundle = CfRef::from_owned(unsafe { CFBundleCreate(ptr::null(), url.as_ptr()) })?;
    // SAFETY: `bundle` is a live CFBundleRef.
    cf_string_to_rust(unsafe { CFBundleGetIdentifier(bundle.as_ptr()) })
}

/// Validated running-process code signing identity & signing identifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PidCodeIdentity {
    pub signing_id: String,
    pub code_identity: String,
}

type PidIdentityCache = Mutex<HashMap<(u32, u64, u64), PidCodeIdentity>>;

/// Look up or compute a validated code identity keyed by `(pid, start_sec, start_usec)`.
///
/// Only positive `Some(identity)` results are inserted into the cache; transient `None` failures
/// (e.g. during cold app launch before `SecCodeCopyGuestWithAttributes` succeeds) are never
/// negatively cached and will be re-queried on the next call.
fn cached_pid_code_identity(
    cache: &PidIdentityCache,
    key: (u32, u64, u64),
    compute: impl FnOnce() -> Option<PidCodeIdentity>,
) -> Option<PidCodeIdentity> {
    if let Ok(guard) = cache.lock()
        && let Some(hit) = guard.get(&key)
    {
        return Some(hit.clone());
    }
    let computed = compute()?;
    if let Ok(mut guard) = cache.lock() {
        if guard.len() > 512 {
            guard.clear();
        }
        guard.insert(key, computed.clone());
    }
    Some(computed)
}

/// Fast PID-based dynamic code signing lookup cached per `(pid, start_time)`.
///
/// Checks live kernel `CS_VALID` dynamic status via `SecCodeCopyGuestWithAttributes` +
/// `SecCodeCopySigningInformation(kSecCSSigningInformation | kSecCSDynamicInformation)` without
/// scanning bundle disk resources, and fails closed (`None`) if invalid (without negative caching).
#[must_use]
pub(super) fn pid_code_identity(pid: u32) -> Option<PidCodeIdentity> {
    static CACHE: OnceLock<PidIdentityCache> = OnceLock::new();
    let start = process_start_time(pid)?;
    let key = (pid, start.0, start.1);
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    cached_pid_code_identity(cache, key, || query_pid_code_identity_uncached(pid, false))
}

/// Strict PID-based dynamic validity check (`SecCodeCheckValidity`) cached per `(pid, start_time)`.
#[must_use]
pub(super) fn verify_pid_code_identity(pid: u32) -> Option<PidCodeIdentity> {
    static VERIFIED_CACHE: OnceLock<PidIdentityCache> = OnceLock::new();
    let start = process_start_time(pid)?;
    let key = (pid, start.0, start.1);
    let cache = VERIFIED_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    cached_pid_code_identity(cache, key, || query_pid_code_identity_uncached(pid, true))
}

fn query_pid_code_identity_uncached(pid: u32, check_validity: bool) -> Option<PidCodeIdentity> {
    let pid_i32 = i32::try_from(pid).ok()?;
    let pid_num = cf_number_from_i32(pid_i32)?;
    // SAFETY: Constructs a 1-entry CFDictionary `{ kSecGuestAttributePid: pid_num }`, queries the
    // running guest code object, checks dynamic validity (`CS_VALID` + optional `SecCodeCheckValidity`),
    // and extracts team/signing identifier/CDHash.
    unsafe {
        let keys = [kSecGuestAttributePid];
        let vals = [pid_num.as_ptr()];
        let attrs = CfRef::from_owned(CFDictionaryCreate(
            ptr::null(),
            keys.as_ptr(),
            vals.as_ptr(),
            1,
            &raw const kCFTypeDictionaryKeyCallBacks,
            &raw const kCFTypeDictionaryValueCallBacks,
        ))?;
        let mut guest_raw: SecCodeRef = ptr::null();
        if SecCodeCopyGuestWithAttributes(ptr::null(), attrs.as_ptr(), 0, &mut guest_raw) != 0 {
            return None;
        }
        let guest = CfRef::from_owned(guest_raw)?;
        if check_validity && SecCodeCheckValidity(guest.as_ptr(), 0, ptr::null()) != 0 {
            return None;
        }
        let mut info_ptr: CFDictionaryRef = ptr::null();
        let flags = K_SEC_CS_SIGNING_INFORMATION | K_SEC_CS_DYNAMIC_INFORMATION;
        if SecCodeCopySigningInformation(guest.as_ptr(), flags, &mut info_ptr) != 0 {
            return None;
        }
        let info = CfRef::from_owned(info_ptr)?;
        let cs_status = cf_number_i64(CFDictionaryGetValue(info.as_ptr(), kSecCodeInfoStatus))?;
        if (cs_status & K_CS_VALID) == 0 {
            return None;
        }
        let team = cf_string_to_rust(CFDictionaryGetValue(info.as_ptr(), kSecCodeInfoTeamIdentifier))
            .unwrap_or_else(|| "apple-or-adhoc".to_string());
        let signing_id =
            cf_string_to_rust(CFDictionaryGetValue(info.as_ptr(), kSecCodeInfoIdentifier)).unwrap_or_default();
        let cdhash = cf_data_hex(CFDictionaryGetValue(info.as_ptr(), kSecCodeInfoUnique)).unwrap_or_default();
        if signing_id.is_empty() && cdhash.is_empty() {
            return None;
        }
        let code_identity = format!("{team}:{signing_id}:{cdhash}");
        Some(PidCodeIdentity { signing_id, code_identity })
    }
}

fn cf_data_hex(cf: CFTypeRef) -> Option<String> {
    if cf.is_null() {
        return None;
    }
    // SAFETY: Checks CFData type ID before creating byte slice.
    unsafe {
        if CFGetTypeID(cf) != CFDataGetTypeID() {
            return None;
        }
        let len = usize::try_from(CFDataGetLength(cf)).ok()?;
        let ptr = CFDataGetBytePtr(cf);
        if ptr.is_null() || len == 0 {
            return None;
        }
        let slice = std::slice::from_raw_parts(ptr, len.min(32));
        let mut hex = String::with_capacity(slice.len() * 2);
        for b in slice {
            hex.push_str(&format!("{b:02x}"));
        }
        Some(hex)
    }
}

#[must_use]
pub(super) fn query_session_security() -> (bool, bool) {
    let mut locked = false;
    let mut secure_input = false;
    // SAFETY: CGSessionCopyCurrentDictionary returns an owned CFDictionaryRef or NULL.
    if let Some(dict) = CfRef::from_owned(unsafe { CGSessionCopyCurrentDictionary() }) {
        if let Some(is_locked) = cf_bool(cf_dict_get(dict.as_ptr(), "CGSSessionScreenIsLocked")) {
            locked = is_locked;
        }
        if let Some(sec_pid) = cf_number_i64(cf_dict_get(dict.as_ptr(), "kCGSSessionSecureInputPID"))
            && sec_pid > 0
        {
            secure_input = true;
        }
    }
    if let Some(func) = optional_spis().is_secure_event_input_enabled {
        // SAFETY: `IsSecureEventInputEnabled` takes no parameters.
        if unsafe { func() != 0 } {
            secure_input = true;
        }
    }
    (locked, secure_input)
}

#[must_use]
pub(super) fn macos_product_version() -> (u32, String) {
    let Ok(name) = CString::new("kern.osproductversion") else {
        return (0, "unknown".to_string());
    };
    let mut buf = [0u8; 64];
    let mut size = buf.len();
    // SAFETY: `name` is NUL-terminated and `buf` is writable for `size` bytes.
    let rc = unsafe { libc::sysctlbyname(name.as_ptr(), buf.as_mut_ptr().cast(), &mut size, ptr::null_mut(), 0) };
    if rc != 0 {
        return (0, "unknown".to_string());
    }
    let version = CStr::from_bytes_until_nul(&buf).ok().and_then(|s| s.to_str().ok()).unwrap_or("unknown").to_string();
    let major = version.split('.').next().and_then(|m| m.parse::<u32>().ok()).unwrap_or(0);
    (major, version)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::{PidCodeIdentity, cached_pid_code_identity, frontmost_application_pid, optional_spis};

    #[test]
    fn code_identity_cache_never_caches_none_and_caches_some() -> Result<(), &'static str> {
        let cache = Mutex::new(HashMap::new());
        let key = (4242, 1_700_000_000, 123_456);
        let calls = Cell::new(0);

        // Transient cold-launch failure returns None and must NOT populate the cache.
        let first = cached_pid_code_identity(&cache, key, || {
            calls.set(calls.get() + 1);
            None
        });
        assert_eq!(first, None);
        assert_eq!(calls.get(), 1);
        assert!(cache.lock().map_err(|_| "cache lock")?.is_empty());

        // Second lookup for the same (pid, start_time) re-queries and caches Some(id).
        let expected = PidCodeIdentity {
            signing_id: "com.example.App".to_string(),
            code_identity: "TEAM123:com.example.App:deadbeef".to_string(),
        };
        let second = cached_pid_code_identity(&cache, key, || {
            calls.set(calls.get() + 1);
            Some(expected.clone())
        });
        assert_eq!(second, Some(expected.clone()));
        assert_eq!(calls.get(), 2);

        // Third lookup hits the positive cache without re-querying.
        let third = cached_pid_code_identity(&cache, key, || {
            calls.set(calls.get() + 1);
            None
        });
        assert_eq!(third, Some(expected));
        assert_eq!(calls.get(), 2);

        // A recycled PID with a different start time misses the cache.
        let other_key = (4242, 1_700_000_001, 0);
        let fourth = cached_pid_code_identity(&cache, other_key, || {
            calls.set(calls.get() + 1);
            None
        });
        assert_eq!(fourth, None);
        assert_eq!(calls.get(), 3);
        Ok(())
    }

    #[test]
    fn frontmost_pid_queries_and_cps_spis_resolve_cleanly() {
        let spis = optional_spis();
        assert!(spis.cps_get_front_process.is_some(), "CPSGetFrontProcess should resolve on macOS");
        assert!(spis.get_process_pid.is_some(), "GetProcessPID should resolve on macOS");
        // Pure read-only query; in headless SSH without a GUI session it may be None, otherwise positive PID.
        if let Some(pid) = frontmost_application_pid() {
            assert!(pid > 0);
        }
    }
}
