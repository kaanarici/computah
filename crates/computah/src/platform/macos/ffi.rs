//! Thin raw macOS C/Framework `extern "C"` declarations, structs, constants, and RAII `CfRef`.

#![allow(unsafe_code, reason = "isolated macOS native framework FFI declarations")]

use std::ffi::{c_int, c_void};
use std::ptr::NonNull;

use crate::protocol::Rect;

pub type CFTypeRef = *const c_void;
pub type CFStringRef = *const c_void;
pub type CFArrayRef = *const c_void;
pub type CFDictionaryRef = *const c_void;
pub type CFNumberRef = *const c_void;
pub type CFDataRef = *const c_void;
pub type CFMutableDataRef = *mut c_void;
pub type CFURLRef = *const c_void;
pub type CFBundleRef = *const c_void;
pub type CFMachPortRef = *mut c_void;
pub type CFRunLoopRef = *mut c_void;
pub type CFRunLoopSourceRef = *mut c_void;
pub type AXUIElementRef = *const c_void;
pub type AXObserverRef = *mut c_void;
pub type AXValueRef = *const c_void;
pub type CGEventRef = *mut c_void;
pub type CGEventSourceRef = *mut c_void;
pub type CGImageRef = *mut c_void;
pub type CGColorSpaceRef = *mut c_void;
pub type CGContextRef = *mut c_void;
pub type CGImageDestinationRef = *mut c_void;
pub type CGImageSourceRef = *const c_void;
pub type SecCodeRef = *const c_void;

pub const K_SEC_CS_SIGNING_INFORMATION: u32 = 1 << 1;
pub const K_SEC_CS_DYNAMIC_INFORMATION: u32 = 1 << 3;
pub const K_CS_VALID: i64 = 0x0000_0001;

pub const PROC_PIDTBSDINFO: c_int = 3;

pub const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
pub const K_CF_NUMBER_SINT32_TYPE: isize = 3;
pub const K_CF_NUMBER_SINT64_TYPE: isize = 4;
pub const K_CF_NUMBER_FLOAT64_TYPE: isize = 6;

pub const K_AX_ERROR_SUCCESS: i32 = 0;
pub const K_AX_ERROR_FAILURE: i32 = -25200;
pub const K_AX_ERROR_INVALID_UI_ELEMENT: i32 = -25202;
pub const K_AX_ERROR_ATTRIBUTE_UNSUPPORTED: i32 = -25205;
pub const K_AX_ERROR_ACTION_UNSUPPORTED: i32 = -25206;
pub const K_AX_ERROR_NOT_IMPLEMENTED: i32 = -25208;
pub const K_AX_ERROR_CANNOT_COMPLETE: i32 = -25204;
pub const K_AX_ERROR_NO_VALUE: i32 = -25212;
pub const K_AX_VALUE_CGPOINT_TYPE: u32 = 1;
pub const K_AX_VALUE_CGSIZE_TYPE: u32 = 2;
pub const K_AX_VALUE_CFRANGE_TYPE: u32 = 4;
pub const K_AX_VALUE_AXERROR_TYPE: u32 = 5;

pub const K_CG_WINDOW_LIST_OPTION_ALL: u32 = 0;
pub const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: u32 = 1 << 0;
pub const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ABOVE_WINDOW: u32 = 1 << 1;
pub const K_CG_WINDOW_LIST_OPTION_INCLUDING_WINDOW: u32 = 1 << 3;
pub const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;
pub const K_CG_WINDOW_IMAGE_BOUNDS_IGNORE_FRAMING: u32 = 1 << 0;
pub const K_CG_WINDOW_IMAGE_BEST_RESOLUTION: u32 = 1 << 3;
pub const K_SLS_HW_CAPTURE_OPTIONS: u32 = 0x0800;

pub const K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION: i32 = 0;
pub const K_CG_EVENT_SOURCE_STATE_HID_SYSTEM: i32 = 1;
pub const K_CG_HID_EVENT_TAP: u32 = 0;
pub const K_CG_EVENT_TAP_OPTION_LISTEN_ONLY: u32 = 1;
pub const K_CG_ANNOTATED_SESSION_EVENT_TAP: u32 = 2;
pub const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
pub const K_CG_TAIL_APPEND_EVENT_TAP: u32 = 1;
pub const K_CG_EVENT_TAP_OPTION_DEFAULT: u32 = 0;
pub const K_CG_ANY_INPUT_EVENT_TYPE: u32 = u32::MAX;

pub const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
pub const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
pub const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
pub const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
pub const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
pub const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
pub const K_CG_EVENT_MOUSE_ENTERED: u32 = 8;
pub const K_CG_EVENT_KEY_DOWN: u32 = 10;
pub const K_CG_EVENT_KEY_UP: u32 = 11;
pub const K_CG_EVENT_FLAGS_CHANGED: u32 = 12;
pub const K_CG_EVENT_APPKIT_DEFINED: u32 = 13;
pub const K_CG_EVENT_FOCUS_CHANGE: u32 = 21;
pub const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
pub const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;
pub const K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
pub const K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

pub const K_CG_MOUSE_BUTTON_LEFT: u32 = 0;
pub const K_CG_MOUSE_BUTTON_RIGHT: u32 = 1;
pub const K_CG_MOUSE_BUTTON_CENTER: u32 = 2;

pub const K_CG_SCROLL_EVENT_UNIT_PIXEL: u32 = 0;

/// Public `kCGMouseEventNumber` (`CGEventTypes.h`).
pub const K_CG_MOUSE_EVENT_NUMBER: u32 = 0;
pub const K_CG_MOUSE_EVENT_CLICK_STATE: u32 = 1;
pub const K_CG_MOUSE_EVENT_BUTTON_NUMBER: u32 = 3;
pub const K_CG_MOUSE_EVENT_DELTA_X: u32 = 4;
pub const K_CG_MOUSE_EVENT_DELTA_Y: u32 = 5;
pub const K_CG_MOUSE_EVENT_SUBTYPE: u32 = 7;
pub const K_CG_MOUSE_SUBTYPE_TOUCH: i64 = 3;
pub const K_CG_KEYBOARD_EVENT_KEYCODE: u32 = 9;
pub const K_CG_EVENT_SOURCE_UNIX_PROCESS_ID: u32 = 41;
/// `kCGEventSourceUserData` (`CGEventTypes.h`): shared magic identifying synthetic `computah`
/// events across sibling helper processes so parallel agents never mistake each other for human input.
pub const K_CG_EVENT_SOURCE_USER_DATA: u32 = 42;
pub const COMPUTAH_SYNTHETIC_EVENT_MAGIC: i64 = 0x434D_5054_4148_5359;
/// `kCGEventTargetUnixProcessID` (`CGEventTypes.h`); `45` is `kCGEventSourceStateID`.
pub const K_CG_EVENT_TARGET_UNIX_PROCESS_ID: u32 = 40;
pub const K_CG_EVENT_WINDOW_ID: u32 = 51;
/// Undocumented WindowServer field pairing a mouse down/drag/up sequence (mirrors the public field `0`).
pub const K_CG_MOUSE_EVENT_PAIR_NUMBER: u32 = 58;
pub const K_CG_EVENT_COMPOUND_SUBTYPE: u32 = 64;
pub const K_CG_EVENT_KEY_FOCUS_CLAIM: u32 = 71;
pub const K_CG_EVENT_FOCUS_CAUSING_PID: u32 = 73;
pub const K_CG_MOUSE_EVENT_WINDOW_UNDER_POINTER: u32 = 91;
pub const K_CG_MOUSE_EVENT_WINDOW_UNDER_POINTER_CAN_HANDLE: u32 = 92;

pub const SUBTYPE_APP_ACTIVATED: i16 = 1;
pub const SUBTYPE_APP_DEACTIVATED: i16 = 2;
pub const SUBTYPE_FOCUS_WINDOW_LOST: u16 = 0x1000;
pub const SUBTYPE_FOCUS_LOST: u16 = 0x4000;
pub const SUBTYPE_FOCUS_GAINED: u16 = 0x8000;
pub const SUBTYPE_KEY_FOCUS_CLAIM: u16 = 0xf102;
pub const K_VK_TAB: i64 = 0x30;

pub const K_CG_EVENT_FLAG_MASK_SHIFT: u64 = 0x0002_0000;
pub const K_CG_EVENT_FLAG_MASK_CONTROL: u64 = 0x0004_0000;
pub const K_CG_EVENT_FLAG_MASK_ALTERNATE: u64 = 0x0008_0000;
pub const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;

pub const K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST: u32 = 1;
pub const K_CG_INTERPOLATION_HIGH: i32 = 3;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct CGPoint {
    pub x: f64,
    pub y: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct CGSize {
    pub width: f64,
    pub height: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct CGRect {
    pub origin: CGPoint,
    pub size: CGSize,
}

impl CGRect {
    pub const NULL: Self =
        Self { origin: CGPoint { x: f64::INFINITY, y: f64::INFINITY }, size: CGSize { width: 0.0, height: 0.0 } };

    #[must_use]
    pub fn from_rect(r: Rect) -> Self {
        Self { origin: CGPoint { x: r.x, y: r.y }, size: CGSize { width: r.width, height: r.height } }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct CFRange {
    pub location: isize,
    pub length: isize,
}

/// Public Quartz `CGEventTapInformation` (`CGEventTypes.h`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct CGEventTapInformation {
    pub event_tap_id: u32,
    pub tap_point: u32,
    pub options: u32,
    pub events_of_interest: u64,
    pub tapping_process: i32,
    pub process_being_tapped: i32,
    pub enabled: u8,
    pub min_usec_latency: f32,
    pub avg_usec_latency: f32,
    pub max_usec_latency: f32,
}

const _: () = assert!(std::mem::size_of::<CGEventTapInformation>() == 48);

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct ProcessSerialNumber {
    pub high_long_of_psn: u32,
    pub low_long_of_psn: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ProcBsdInfo {
    pub _head: [u8; 120],
    pub pbi_start_tvsec: u64,
    pub pbi_start_tvusec: u64,
}

const _: () = assert!(std::mem::size_of::<ProcBsdInfo>() == 136);

#[repr(C)]
pub struct OpaqueCallbacks {
    _private: [u8; 0],
}

pub type CGEventTapCallBack =
    extern "C" fn(proxy: *mut c_void, event_type: u32, event: CGEventRef, user_info: *mut c_void) -> CGEventRef;
pub type AXObserverCallback =
    extern "C" fn(observer: AXObserverRef, element: AXUIElementRef, notification: CFStringRef, refcon: *mut c_void);

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    pub static kCFBooleanTrue: CFTypeRef;
    pub static kCFBooleanFalse: CFTypeRef;
    pub static kCFRunLoopDefaultMode: CFStringRef;
    pub static kCFTypeArrayCallBacks: OpaqueCallbacks;
    pub static kCFTypeDictionaryKeyCallBacks: OpaqueCallbacks;
    pub static kCFTypeDictionaryValueCallBacks: OpaqueCallbacks;

    pub fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    pub fn CFRelease(cf: CFTypeRef);
    pub fn CFGetTypeID(cf: CFTypeRef) -> usize;
    pub fn CFEqual(cf1: CFTypeRef, cf2: CFTypeRef) -> u8;
    pub fn CFHash(cf: CFTypeRef) -> usize;

    pub fn CFStringGetTypeID() -> usize;
    pub fn CFStringCreateWithBytes(
        alloc: CFTypeRef,
        bytes: *const u8,
        num_bytes: isize,
        encoding: u32,
        is_external_representation: u8,
    ) -> CFStringRef;
    pub fn CFStringGetLength(s: CFStringRef) -> isize;
    pub fn CFStringGetBytes(
        s: CFStringRef,
        range: CFRange,
        encoding: u32,
        loss_byte: u8,
        is_external_representation: u8,
        buffer: *mut u8,
        max_buf_len: isize,
        used_buf_len: *mut isize,
    ) -> isize;

    pub fn CFBooleanGetTypeID() -> usize;
    pub fn CFBooleanGetValue(b: CFTypeRef) -> u8;

    pub fn CFNumberGetTypeID() -> usize;
    pub fn CFNumberCreate(alloc: CFTypeRef, kind: isize, value_ptr: *const c_void) -> CFNumberRef;
    pub fn CFNumberGetValue(num: CFNumberRef, kind: isize, value_ptr: *mut c_void) -> u8;

    pub fn CFArrayGetTypeID() -> usize;
    pub fn CFArrayCreate(
        alloc: CFTypeRef,
        values: *const CFTypeRef,
        num_values: isize,
        callbacks: *const OpaqueCallbacks,
    ) -> CFArrayRef;
    pub fn CFArrayGetCount(arr: CFArrayRef) -> isize;
    pub fn CFArrayGetValueAtIndex(arr: CFArrayRef, idx: isize) -> CFTypeRef;

    pub fn CFDictionaryCreate(
        alloc: CFTypeRef,
        keys: *const CFTypeRef,
        values: *const CFTypeRef,
        num_values: isize,
        key_callbacks: *const OpaqueCallbacks,
        value_callbacks: *const OpaqueCallbacks,
    ) -> CFDictionaryRef;
    pub fn CFDictionaryGetValue(dict: CFDictionaryRef, key: CFTypeRef) -> CFTypeRef;

    pub fn CFDataGetTypeID() -> usize;
    pub fn CFNullGetTypeID() -> usize;
    pub fn CFDataCreate(alloc: CFTypeRef, bytes: *const u8, length: isize) -> CFDataRef;
    pub fn CFDataCreateMutable(alloc: CFTypeRef, capacity: isize) -> CFMutableDataRef;
    pub fn CFDataGetLength(data: CFDataRef) -> isize;
    pub fn CFDataGetBytePtr(data: CFDataRef) -> *const u8;

    pub fn CFURLCreateFromFileSystemRepresentation(
        alloc: CFTypeRef,
        buffer: *const u8,
        buf_len: isize,
        is_directory: u8,
    ) -> CFURLRef;
    pub fn CFBundleCreate(alloc: CFTypeRef, url: CFURLRef) -> CFBundleRef;
    pub fn CFBundleGetIdentifier(bundle: CFBundleRef) -> CFStringRef;

    pub fn CFMachPortCreateRunLoopSource(alloc: CFTypeRef, port: CFMachPortRef, order: isize) -> CFRunLoopSourceRef;
    pub fn CFMachPortInvalidate(port: CFMachPortRef);
    pub fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    pub fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    pub fn CFRunLoopRemoveSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    pub fn CFRunLoopRunInMode(mode: CFStringRef, seconds: f64, return_after_source_handled: u8) -> i32;
    pub fn CFRunLoopStop(rl: CFRunLoopRef);
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    pub fn AXIsProcessTrusted() -> u8;
    pub fn AXUIElementCreateSystemWide() -> AXUIElementRef;
    pub fn AXUIElementCreateApplication(pid: i32) -> AXUIElementRef;
    pub fn AXUIElementGetPid(element: AXUIElementRef, pid: *mut i32) -> i32;
    pub fn AXUIElementCopyAttributeValue(element: AXUIElementRef, attribute: CFStringRef, value: *mut CFTypeRef)
    -> i32;
    pub fn AXUIElementCopyAttributeValues(
        element: AXUIElementRef,
        attribute: CFStringRef,
        index: isize,
        max_values: isize,
        values: *mut CFArrayRef,
    ) -> i32;
    pub fn AXUIElementCopyMultipleAttributeValues(
        element: AXUIElementRef,
        attributes: CFArrayRef,
        options: u32,
        values: *mut CFArrayRef,
    ) -> i32;
    pub fn AXUIElementCopyParameterizedAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        parameter: CFTypeRef,
        result: *mut CFTypeRef,
    ) -> i32;
    pub fn AXUIElementSetAttributeValue(element: AXUIElementRef, attribute: CFStringRef, value: CFTypeRef) -> i32;
    pub fn AXUIElementIsAttributeSettable(element: AXUIElementRef, attribute: CFStringRef, settable: *mut u8) -> i32;
    pub fn AXUIElementCopyActionNames(element: AXUIElementRef, names: *mut CFArrayRef) -> i32;
    pub fn AXUIElementPerformAction(element: AXUIElementRef, action: CFStringRef) -> i32;
    pub fn AXUIElementCopyElementAtPosition(
        application: AXUIElementRef,
        x: f32,
        y: f32,
        element: *mut AXUIElementRef,
    ) -> i32;
    pub fn AXUIElementSetMessagingTimeout(element: AXUIElementRef, timeout_in_seconds: f32) -> i32;
    pub fn AXUIElementGetTypeID() -> usize;
    pub fn AXValueGetTypeID() -> usize;
    pub fn AXValueGetType(value: AXValueRef) -> u32;
    pub fn AXValueGetValue(value: AXValueRef, kind: u32, out_ptr: *mut c_void) -> u8;
    pub fn AXValueCreate(kind: u32, value_ptr: *const c_void) -> AXValueRef;
    pub fn AXObserverCreate(application: i32, callback: AXObserverCallback, out_observer: *mut AXObserverRef) -> i32;
    pub fn AXObserverAddNotification(
        observer: AXObserverRef,
        element: AXUIElementRef,
        notification: CFStringRef,
        refcon: *mut c_void,
    ) -> i32;
    pub fn AXObserverRemoveNotification(
        observer: AXObserverRef,
        element: AXUIElementRef,
        notification: CFStringRef,
    ) -> i32;
    pub fn AXObserverGetRunLoopSource(observer: AXObserverRef) -> CFRunLoopSourceRef;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    pub fn CGPreflightScreenCaptureAccess() -> u8;
    pub fn CGPreflightListenEventAccess() -> u8;
    pub fn CGSessionCopyCurrentDictionary() -> CFDictionaryRef;
    pub fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> CFArrayRef;
    pub fn CGGetDisplaysWithPoint(point: CGPoint, max_displays: u32, displays: *mut u32, count: *mut u32) -> i32;
    pub fn CGGetActiveDisplayList(max_displays: u32, active_displays: *mut u32, display_count: *mut u32) -> i32;
    pub fn CGMainDisplayID() -> u32;
    pub fn CGDisplayBounds(display: u32) -> CGRect;
    pub fn CGDisplayCopyDisplayMode(display: u32) -> CFTypeRef;
    pub fn CGDisplayModeGetPixelWidth(mode: CFTypeRef) -> usize;
    pub fn CGDisplayModeGetWidth(mode: CFTypeRef) -> usize;

    pub fn CGEventSourceCreate(state_id: i32) -> CGEventSourceRef;
    pub fn CGEventSourceCounterForEventType(state_id: i32, event_type: u32) -> u32;
    pub fn CGEventSourceSecondsSinceLastEventType(state_id: i32, event_type: u32) -> f64;
    pub fn CGEventSourceButtonState(state_id: i32, button: u32) -> u8;
    pub fn CGEventCreate(source: CGEventSourceRef) -> CGEventRef;
    pub fn CGEventCreateCopy(event: CGEventRef) -> CGEventRef;
    pub fn CGEventSetType(event: CGEventRef, event_type: u32);
    pub fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
    pub fn CGEventCreateMouseEvent(
        source: CGEventSourceRef,
        mouse_type: u32,
        mouse_cursor_position: CGPoint,
        mouse_button: u32,
    ) -> CGEventRef;
    pub fn CGEventCreateKeyboardEvent(source: CGEventSourceRef, virtual_key: u16, key_down: u8) -> CGEventRef;
    pub fn CGEventCreateScrollWheelEvent2(
        source: CGEventSourceRef,
        units: u32,
        wheel_count: u32,
        wheel1: i32,
        wheel2: i32,
        wheel3: i32,
    ) -> CGEventRef;
    pub fn CGEventKeyboardSetUnicodeString(event: CGEventRef, string_length: usize, unicode_string: *const u16);
    pub fn CGEventGetFlags(event: CGEventRef) -> u64;
    pub fn CGEventSetFlags(event: CGEventRef, flags: u64);
    pub fn CGEventSetLocation(event: CGEventRef, location: CGPoint);
    pub fn CGEventSetDoubleValueField(event: CGEventRef, field: u32, value: f64);
    pub fn CGEventSetIntegerValueField(event: CGEventRef, field: u32, value: i64);
    pub fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
    pub fn CGEventPost(tap: u32, event: CGEventRef);
    pub fn CGEventGetType(event: CGEventRef) -> u32;
    pub fn CGEventPostToPid(pid: i32, event: CGEventRef);

    pub fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: CGEventTapCallBack,
        user_info: *mut c_void,
    ) -> CFMachPortRef;
    pub fn CGEventTapCreateForPid(
        pid: i32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: CGEventTapCallBack,
        user_info: *mut c_void,
    ) -> CFMachPortRef;
    pub fn CGEventTapEnable(tap: CFMachPortRef, enable: u8);
    pub fn CGGetEventTapList(max_taps: u32, tap_list: *mut CGEventTapInformation, tap_count: *mut u32) -> i32;
    pub fn CGWarpMouseCursorPosition(new_cursor_position: CGPoint) -> i32;
    pub fn CGAssociateMouseAndMouseCursorPosition(connected: u8) -> i32;

    pub static kCGColorSpaceSRGB: CFStringRef;
    pub fn CGImageGetTypeID() -> usize;
    pub fn CGImageGetWidth(image: CGImageRef) -> usize;
    pub fn CGImageGetHeight(image: CGImageRef) -> usize;
    pub fn CGImageCreateWithImageInRect(image: CGImageRef, rect: CGRect) -> CGImageRef;
    pub fn CGColorSpaceCreateWithName(name: CFStringRef) -> CGColorSpaceRef;
    pub fn CGColorSpaceCreateDeviceRGB() -> CGColorSpaceRef;
    pub fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bits_per_component: usize,
        bytes_per_row: usize,
        space: CGColorSpaceRef,
        bitmap_info: u32,
    ) -> CGContextRef;
    pub fn CGContextSetInterpolationQuality(ctx: CGContextRef, quality: i32);
    pub fn CGContextDrawImage(ctx: CGContextRef, rect: CGRect, image: CGImageRef);
    pub fn CGBitmapContextCreateImage(ctx: CGContextRef) -> CGImageRef;
}

#[link(name = "ImageIO", kind = "framework")]
unsafe extern "C" {
    pub static kCGImageDestinationLossyCompressionQuality: CFStringRef;
    pub fn CGImageDestinationCreateWithData(
        data: CFMutableDataRef,
        uti_type: CFStringRef,
        count: usize,
        options: CFDictionaryRef,
    ) -> CGImageDestinationRef;
    pub fn CGImageDestinationAddImage(dest: CGImageDestinationRef, image: CGImageRef, properties: CFDictionaryRef);
    pub fn CGImageDestinationFinalize(dest: CGImageDestinationRef) -> u8;
    pub fn CGImageSourceCreateWithData(data: CFDataRef, options: CFDictionaryRef) -> CGImageSourceRef;
    pub fn CGImageSourceCreateImageAtIndex(
        source: CGImageSourceRef,
        index: usize,
        options: CFDictionaryRef,
    ) -> CGImageRef;
}

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    pub static kSecGuestAttributePid: CFStringRef;
    pub static kSecCodeInfoTeamIdentifier: CFStringRef;
    pub static kSecCodeInfoUnique: CFStringRef;
    pub static kSecCodeInfoIdentifier: CFStringRef;
    pub static kSecCodeInfoStatus: CFStringRef;
    pub fn SecCodeCopyGuestWithAttributes(
        host: SecCodeRef,
        attributes: CFDictionaryRef,
        flags: u32,
        guest: *mut SecCodeRef,
    ) -> i32;
    pub fn SecCodeCheckValidity(code: SecCodeRef, flags: u32, requirement: CFTypeRef) -> i32;
    pub fn SecCodeCopySigningInformation(code: SecCodeRef, flags: u32, information: *mut CFDictionaryRef) -> i32;
}

unsafe extern "C" {
    pub fn GetProcessForPID(pid: i32, psn: *mut ProcessSerialNumber) -> i32;
    pub fn proc_pidpath(pid: c_int, buffer: *mut c_void, buffersize: u32) -> c_int;
    pub fn proc_pidinfo(pid: c_int, flavor: c_int, arg: u64, buffer: *mut c_void, buffersize: c_int) -> c_int;
}

/// RAII wrapper around any retained CoreFoundation object (`CFRelease` on drop).
pub(super) struct CfRef(NonNull<c_void>);

// SAFETY: CoreFoundation immutable values and AXUIElementRef IPC handles are safe across threads.
unsafe impl Send for CfRef {}
// SAFETY: Shared references only call thread-safe CoreFoundation/AX getters.
unsafe impl Sync for CfRef {}

impl CfRef {
    #[must_use]
    pub(super) fn from_owned(ptr: CFTypeRef) -> Option<Self> {
        NonNull::new(ptr.cast_mut()).map(Self)
    }

    #[must_use]
    pub(super) fn retain_borrowed(ptr: CFTypeRef) -> Option<Self> {
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` is a non-null CoreFoundation object returned under the Get rule.
        let retained = unsafe { CFRetain(ptr) };
        NonNull::new(retained.cast_mut()).map(Self)
    }

    #[must_use]
    pub(super) fn as_ptr(&self) -> CFTypeRef {
        self.0.as_ptr().cast_const()
    }

    #[must_use]
    pub(super) fn as_mut_ptr(&self) -> *mut c_void {
        self.0.as_ptr()
    }
}

impl Clone for CfRef {
    fn clone(&self) -> Self {
        // SAFETY: `self.0` holds a live CoreFoundation object.
        let retained = unsafe { CFRetain(self.as_ptr()) };
        Self(NonNull::new(retained.cast_mut()).unwrap_or(self.0))
    }
}

impl Drop for CfRef {
    fn drop(&mut self) {
        // SAFETY: Releases the balanced +1 retain owned by this `CfRef`.
        unsafe { CFRelease(self.as_ptr()) };
    }
}

// Regression guard (`CGEventTypes.h`): target PID is field 40 (45 is `kCGEventSourceStateID`),
// source PID is 41, public mouse event number is field 0, and mouse delta X/Y are fields 4/5.
const _: () = assert!(
    K_CG_EVENT_TARGET_UNIX_PROCESS_ID == 40
        && K_CG_EVENT_SOURCE_UNIX_PROCESS_ID == 41
        && K_CG_MOUSE_EVENT_NUMBER == 0
        && K_CG_MOUSE_EVENT_DELTA_X == 4
        && K_CG_MOUSE_EVENT_DELTA_Y == 5
);
