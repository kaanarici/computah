//! Raw Xlib/XTest/XComposite ABI: `#[repr(C)]` mirrors of the X11 headers, `dlopen`/`dlsym` loading of
//! `libX11.so.6`, `libXtst.so.6`, and `libXcomposite.so.1`, and the process-wide X error trap.

#![allow(unsafe_code, reason = "isolated Xlib FFI boundary; every unsafe block documents its invariant")]

use std::ffi::{CStr, CString, c_char, c_int, c_long, c_uchar, c_uint, c_ulong, c_void};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};

pub(crate) type Window = c_ulong;
pub(crate) type KeySym = c_ulong;
pub(super) type Atom = c_ulong;
pub(super) type XId = c_ulong;

#[repr(C)]
pub(crate) struct XDisplay {
    pub(super) _opaque: [u8; 0],
}

pub(super) type ErrorHandler = Option<unsafe extern "C" fn(*mut XDisplay, *mut XErrorEvent) -> c_int>;
pub(super) type IOErrorHandler = Option<unsafe extern "C" fn(*mut XDisplay) -> c_int>;
pub(super) type IOErrorExitHandler = Option<unsafe extern "C" fn(*mut XDisplay, *mut c_void)>;

pub(super) const ANY_PROPERTY_TYPE: Atom = 0;
pub(super) const XA_CARDINAL: Atom = 6;
pub(super) const XA_STRING: Atom = 31;
pub(super) const XA_WINDOW: Atom = 33;
pub(super) const XA_WM_NAME: Atom = 39;
pub(super) const XA_WM_CLASS: Atom = 67;
pub(super) const XA_WM_TRANSIENT_FOR: Atom = 68;
pub(super) const XA_ATOM: Atom = 4;
pub(super) const IS_VIEWABLE: c_int = 2;
pub(super) const INPUT_OUTPUT: c_int = 1;
pub(super) const TRUE_COLOR: c_int = 4;
pub(super) const DIRECT_COLOR: c_int = 5;
pub(super) const Z_PIXMAP: c_int = 2;
pub(super) const MSB_FIRST: c_int = 1;
pub(super) const ALL_PLANES: c_ulong = !0;
pub(super) const POINTER_ROOT: Window = 1;
pub(super) const REVERT_TO_PARENT: c_int = 2;
pub(super) const FOCUS_IN: c_int = 9;
pub(super) const NOTIFY_GRAB: c_int = 1;
pub(super) const EXPOSE: c_int = 12;
pub(super) const VISIBILITY_NOTIFY: c_int = 15;
pub(super) const CREATE_NOTIFY: c_int = 16;
pub(super) const DESTROY_NOTIFY: c_int = 17;
pub(super) const MAP_NOTIFY: c_int = 19;
pub(super) const REPARENT_NOTIFY: c_int = 21;
pub(super) const CONFIGURE_NOTIFY: c_int = 22;
pub(super) const PROPERTY_NOTIFY: c_int = 28;
pub(super) const SELECTION_CLEAR: c_int = 29;
pub(super) const SELECTION_REQUEST: c_int = 30;
pub(super) const SELECTION_NOTIFY: c_int = 31;
pub(super) const CLIENT_MESSAGE: c_int = 33;
pub(super) const GENERIC_EVENT: c_int = 35;
pub(super) const PROP_MODE_REPLACE: c_int = 0;
pub(super) const BAD_WINDOW: u8 = 3;
pub(super) const EXPOSURE_MASK: c_long = 1 << 15;
pub(super) const VISIBILITY_CHANGE_MASK: c_long = 1 << 16;
pub(super) const VISIBILITY_UNOBSCURED: c_int = 0;
pub(super) const STRUCTURE_NOTIFY_MASK: c_long = 1 << 17;
pub(super) const SUBSTRUCTURE_MASKS: c_long = (1 << 19) | (1 << 20);
pub(super) const SUBSTRUCTURE_NOTIFY_MASK: c_long = 1 << 19;
pub(super) const FOCUS_CHANGE_MASK: c_long = 1 << 21;
pub(super) const PROPERTY_CHANGE_MASK: c_long = 1 << 22;
pub(super) const COMPOSITE_REDIRECT_AUTOMATIC: c_int = 0;
pub(super) const ICONIC_STATE: u64 = 3;
pub(super) const MAX_PROPERTY_LONGS: c_long = 1 << 16;
pub(super) const XRES_CLIENT_ID_PID_MASK: c_uint = 2;
pub(super) const XDAMAGE_REPORT_RAW_RECTANGLES: c_int = 0;
pub(super) const XDAMAGE_REPORT_NON_EMPTY: c_int = 3;
pub(super) const XI_ALL_MASTER_DEVICES: c_int = 1;
pub(super) const XI_RAW_KEY_PRESS: c_int = 13;
pub(super) const XI_RAW_BUTTON_PRESS: c_int = 15;
pub(super) const CW_SIBLING: c_uint = 1 << 5;
pub(super) const CW_STACK_MODE: c_uint = 1 << 6;
pub(super) const STACK_BELOW: c_int = 1;
/// Pointer buttons 1 to 5 in the X key-button mask.
pub(super) const BUTTONS: c_uint = 0x1f00;
/// Control, Mod1 (Alt), Mod3 and Mod4 (Super): held, they make a key press a shortcut, which the window manager may
/// turn into a focus change. Shift, Lock, Mod2 (Num Lock) and Mod5 (AltGr on most layouts) only change what is typed.
pub(super) const SHORTCUT_MODIFIERS: c_uint = 0x04 | 0x08 | 0x20 | 0x40;
pub(super) const XKB_USE_CORE_KBD: c_uint = 0x0100;

#[repr(C)]
pub(super) struct XErrorEvent {
    pub(super) kind: c_int,
    pub(super) display: *mut XDisplay,
    pub(super) resource_id: XId,
    pub(super) serial: c_ulong,
    pub(super) error_code: c_uchar,
    pub(super) request_code: c_uchar,
    pub(super) minor_code: c_uchar,
}

#[repr(C)]
pub(super) struct XWindowAttributes {
    pub(super) x: c_int,
    pub(super) y: c_int,
    pub(super) width: c_int,
    pub(super) height: c_int,
    pub(super) border_width: c_int,
    pub(super) depth: c_int,
    pub(super) visual: *mut XVisual,
    pub(super) root: Window,
    pub(super) class: c_int,
    pub(super) bit_gravity: c_int,
    pub(super) win_gravity: c_int,
    pub(super) backing_store: c_int,
    pub(super) backing_planes: c_ulong,
    pub(super) backing_pixel: c_ulong,
    pub(super) save_under: c_int,
    pub(super) colormap: XId,
    pub(super) map_installed: c_int,
    pub(super) map_state: c_int,
    pub(super) all_event_masks: c_long,
    pub(super) your_event_mask: c_long,
    pub(super) do_not_propagate_mask: c_long,
    pub(super) override_redirect: c_int,
    pub(super) screen: *mut c_void,
}

#[repr(C)]
pub(super) struct XVisual {
    pub(super) ext_data: *mut c_void,
    pub(super) visual_id: XId,
    pub(super) class: c_int,
    pub(super) red_mask: c_ulong,
    pub(super) green_mask: c_ulong,
    pub(super) blue_mask: c_ulong,
    pub(super) bits_per_rgb: c_int,
    pub(super) map_entries: c_int,
}

#[repr(C)]
pub(super) struct XImageFuncs {
    pub(super) create_image: *const c_void,
    pub(super) destroy_image: Option<unsafe extern "C" fn(*mut XImage) -> c_int>,
    pub(super) get_pixel: *const c_void,
    pub(super) put_pixel: *const c_void,
    pub(super) sub_image: *const c_void,
    pub(super) add_pixel: *const c_void,
}

#[repr(C)]
pub(super) struct XImage {
    pub(super) width: c_int,
    pub(super) height: c_int,
    pub(super) xoffset: c_int,
    pub(super) format: c_int,
    pub(super) data: *mut c_char,
    pub(super) byte_order: c_int,
    pub(super) bitmap_unit: c_int,
    pub(super) bitmap_bit_order: c_int,
    pub(super) bitmap_pad: c_int,
    pub(super) depth: c_int,
    pub(super) bytes_per_line: c_int,
    pub(super) bits_per_pixel: c_int,
    pub(super) red_mask: c_ulong,
    pub(super) green_mask: c_ulong,
    pub(super) blue_mask: c_ulong,
    pub(super) obdata: *mut c_char,
    pub(super) funcs: XImageFuncs,
}

/// `XWindowChanges`, for a stacking request relative to a sibling.
#[repr(C)]
#[derive(Default)]
pub(super) struct XWindowChanges {
    pub(super) x: c_int,
    pub(super) y: c_int,
    pub(super) width: c_int,
    pub(super) height: c_int,
    pub(super) border_width: c_int,
    pub(super) sibling: Window,
    pub(super) stack_mode: c_int,
}

/// Storage for any `XEvent` (the C union is 24 longs).
#[repr(C)]
pub(super) struct XEvent {
    pub(super) words: [c_long; 24],
}

#[repr(C)]
pub(super) struct XClientMessageEvent {
    pub(super) kind: c_int,
    pub(super) serial: c_ulong,
    pub(super) send_event: c_int,
    pub(super) display: *mut XDisplay,
    pub(super) window: Window,
    pub(super) message_type: Atom,
    pub(super) format: c_int,
    pub(super) data: [c_long; 5],
}

/// Common prefix of `XConfigureEvent` / `XMapEvent` (`window` shares the same offset).
#[repr(C)]
pub(super) struct XStructureEvent {
    pub(super) kind: c_int,
    pub(super) serial: c_ulong,
    pub(super) send_event: c_int,
    pub(super) display: *mut XDisplay,
    pub(super) event: Window,
    pub(super) window: Window,
    pub(super) x: c_int,
    pub(super) y: c_int,
    pub(super) width: c_int,
    pub(super) height: c_int,
}

#[repr(C)]
pub(super) struct XCreateWindowEvent {
    pub(super) kind: c_int,
    pub(super) serial: c_ulong,
    pub(super) send_event: c_int,
    pub(super) display: *mut XDisplay,
    pub(super) parent: Window,
    pub(super) window: Window,
    pub(super) x: c_int,
    pub(super) y: c_int,
    pub(super) width: c_int,
    pub(super) height: c_int,
    pub(super) border_width: c_int,
    pub(super) override_redirect: c_int,
}

#[repr(C)]
pub(super) struct XPropertyEvent {
    pub(super) kind: c_int,
    pub(super) serial: c_ulong,
    pub(super) send_event: c_int,
    pub(super) display: *mut XDisplay,
    pub(super) window: Window,
    pub(super) atom: Atom,
    pub(super) time: c_ulong,
    pub(super) state: c_int,
}

#[repr(C)]
pub(super) struct XResClientIdSpec {
    pub(super) client: XId,
    pub(super) mask: c_uint,
}

#[repr(C)]
pub(super) struct XResClientIdValue {
    pub(super) spec: XResClientIdSpec,
    pub(super) length: c_long,
    pub(super) value: *mut c_void,
}

#[repr(C)]
pub(super) struct XMotionEvent {
    pub(super) kind: c_int,
    pub(super) serial: c_ulong,
    pub(super) send_event: c_int,
    pub(super) display: *mut XDisplay,
    pub(super) window: Window,
    pub(super) root: Window,
    pub(super) subwindow: Window,
    pub(super) time: c_ulong,
    pub(super) x: c_int,
    pub(super) y: c_int,
    pub(super) x_root: c_int,
    pub(super) y_root: c_int,
    pub(super) state: c_uint,
    pub(super) is_hint: c_char,
    pub(super) same_screen: c_int,
}

#[repr(C)]
pub(super) struct XExposeEvent {
    pub(super) kind: c_int,
    pub(super) serial: c_ulong,
    pub(super) send_event: c_int,
    pub(super) display: *mut XDisplay,
    pub(super) window: Window,
    pub(super) x: c_int,
    pub(super) y: c_int,
    pub(super) width: c_int,
    pub(super) height: c_int,
    pub(super) count: c_int,
}

#[repr(C)]
pub(super) struct XFocusChangeEvent {
    pub(super) kind: c_int,
    pub(super) serial: c_ulong,
    pub(super) send_event: c_int,
    pub(super) display: *mut XDisplay,
    pub(super) window: Window,
    pub(super) mode: c_int,
    pub(super) detail: c_int,
}

#[repr(C)]
pub(super) struct XVisibilityEvent {
    pub(super) kind: c_int,
    pub(super) serial: c_ulong,
    pub(super) send_event: c_int,
    pub(super) display: *mut XDisplay,
    pub(super) window: Window,
    pub(super) state: c_int,
}

#[repr(C)]
pub(super) struct XDamageNotifyEvent {
    pub(super) kind: c_int,
    pub(super) serial: c_ulong,
    pub(super) send_event: c_int,
    pub(super) display: *mut XDisplay,
    pub(super) drawable: XId,
    pub(super) damage: XId,
}

#[repr(C)]
pub(super) struct XGenericEventCookie {
    pub(super) kind: c_int,
    pub(super) serial: c_ulong,
    pub(super) send_event: c_int,
    pub(super) display: *mut XDisplay,
    pub(super) extension: c_int,
    pub(super) evtype: c_int,
    pub(super) cookie: c_uint,
    pub(super) data: *mut c_void,
}

#[repr(C)]
pub(super) struct XIEventMask {
    pub(super) deviceid: c_int,
    pub(super) mask_len: c_int,
    pub(super) mask: *mut c_uchar,
}

pub(super) const XI_ALL_DEVICES: c_int = 0;
pub(super) const XI_ADD_MASTER: c_int = 1;
pub(super) const XI_REMOVE_MASTER: c_int = 2;
pub(super) const XI_FLOATING: c_int = 2;
pub(super) const XI_MASTER_POINTER: c_int = 1;
pub(super) const XI_SLAVE_POINTER: c_int = 3;
pub(super) const XI_SLAVE_KEYBOARD: c_int = 4;

pub(super) const CW_OVERRIDE_REDIRECT: c_ulong = 1 << 9;

#[repr(C)]
#[derive(Default)]
pub(super) struct XSetWindowAttributes {
    pub(super) _backgrounds_and_borders: [c_ulong; 4],
    pub(super) _gravities_and_store: [c_int; 3],
    pub(super) _backing: [c_ulong; 2],
    pub(super) _save_under: c_int,
    pub(super) _event_masks: [c_long; 2],
    pub(super) override_redirect: c_int,
    pub(super) _colormap_and_cursor: [c_ulong; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct XIAddMasterInfo {
    pub(super) kind: c_int,
    pub(super) name: *mut c_char,
    pub(super) send_core: c_int,
    pub(super) enable: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct XIRemoveMasterInfo {
    pub(super) kind: c_int,
    pub(super) deviceid: c_int,
    pub(super) return_mode: c_int,
    pub(super) return_pointer: c_int,
    pub(super) return_keyboard: c_int,
}

/// `XIAnyHierarchyChangeInfo`, whose largest member used here is also its largest in the header.
#[repr(C)]
pub(super) union XIHierarchyChange {
    pub(super) add: XIAddMasterInfo,
    pub(super) remove: XIRemoveMasterInfo,
}

#[repr(C)]
pub(super) struct XIDeviceInfo {
    pub(super) deviceid: c_int,
    pub(super) name: *mut c_char,
    pub(super) kind: c_int,
    pub(super) attachment: c_int,
    pub(super) enabled: c_int,
    pub(super) num_classes: c_int,
    pub(super) classes: *mut *mut c_void,
}

#[repr(C)]
pub(super) struct XIButtonState {
    pub(super) mask_len: c_int,
    pub(super) mask: *mut c_uchar,
}

/// `XIModifierState` and `XIGroupState`: base, latched, locked, effective.
pub(super) type XIModifierState = [c_int; 4];

#[repr(C)]
pub(super) struct XDevice {
    _device_id: c_ulong,
    _num_classes: c_int,
    _classes: *mut c_void,
}

/// Prefix of `XIRawEvent` from `<X11/extensions/XInput2.h>` through `detail` (keycode).
#[repr(C)]
pub(super) struct XIRawEventHeader {
    pub(super) kind: c_int,
    pub(super) serial: c_ulong,
    pub(super) send_event: c_int,
    pub(super) display: *mut XDisplay,
    pub(super) extension: c_int,
    pub(super) evtype: c_int,
    pub(super) time: c_ulong,
    pub(super) deviceid: c_int,
    pub(super) sourceid: c_int,
    pub(super) detail: c_int,
}

#[repr(C)]
pub(super) struct XRRMonitorInfo {
    pub(super) name: Atom,
    pub(super) primary: c_int,
    pub(super) automatic: c_int,
    pub(super) noutput: c_int,
    pub(super) x: c_int,
    pub(super) y: c_int,
    pub(super) width: c_int,
    pub(super) height: c_int,
    pub(super) mwidth: c_int,
    pub(super) mheight: c_int,
    pub(super) outputs: *mut XId,
}

#[repr(C)]
pub(super) struct XkbStateRec {
    pub(super) group: c_uchar,
    pub(super) locked_group: c_uchar,
    pub(super) base_group: u16,
    pub(super) latched_group: u16,
    pub(super) mods: c_uchar,
    pub(super) base_mods: c_uchar,
    pub(super) latched_mods: c_uchar,
    pub(super) locked_mods: c_uchar,
    pub(super) compat_state: c_uchar,
    pub(super) grab_mods: c_uchar,
    pub(super) compat_grab_mods: c_uchar,
    pub(super) lookup_mods: c_uchar,
    pub(super) compat_lookup_mods: c_uchar,
    pub(super) ptr_buttons: u16,
}

#[repr(C)]
pub(super) struct XSelectionClearEvent {
    pub(super) kind: c_int,
    pub(super) serial: c_ulong,
    pub(super) send_event: c_int,
    pub(super) display: *mut XDisplay,
    pub(super) window: Window,
    pub(super) selection: Atom,
    pub(super) time: c_ulong,
}

#[repr(C)]
pub(super) struct XSelectionRequestEvent {
    pub(super) kind: c_int,
    pub(super) serial: c_ulong,
    pub(super) send_event: c_int,
    pub(super) display: *mut XDisplay,
    pub(super) owner: Window,
    pub(super) requestor: Window,
    pub(super) selection: Atom,
    pub(super) target: Atom,
    pub(super) property: Atom,
    pub(super) time: c_ulong,
}

#[repr(C)]
pub(super) struct XSelectionEvent {
    pub(super) kind: c_int,
    pub(super) serial: c_ulong,
    pub(super) send_event: c_int,
    pub(super) display: *mut XDisplay,
    pub(super) requestor: Window,
    pub(super) selection: Atom,
    pub(super) target: Atom,
    pub(super) property: Atom,
    pub(super) time: c_ulong,
}

macro_rules! x_api {
    ($name:ident from $lib:literal { $($field:ident = $sym:literal : fn($($arg:ty),*) $(-> $ret:ty)?;)* }) => {
        pub(super) struct $name {
            $(pub(super) $field: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)*
        }

        impl $name {
            fn load_from_handle(lib: *mut c_void) -> Result<Self, String> {
                Ok(Self {
                    $($field: {
                        let sym = symbol(lib, $lib, concat!($sym, "\0"))?;
                        // SAFETY: `sym` is the non-null address of the C function exported under this name by
                        // `$lib`, whose ABI is exactly the declared `extern "C"` signature from the X11 headers.
                        unsafe { std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($arg),*) $(-> $ret)?>(sym) }
                    },)*
                })
            }

            #[allow(dead_code, reason = "XApi loads via load_from_handle to share its dlopen handle")]
            fn load() -> Result<Self, String> {
                let lib = open_library($lib)?;
                Self::load_from_handle(lib)
            }
        }
    };
}

x_api!(XApi from "libX11.so.6" {
    init_threads = "XInitThreads": fn() -> c_int;
    set_error_handler = "XSetErrorHandler": fn(ErrorHandler) -> ErrorHandler;
    set_io_error_handler = "XSetIOErrorHandler": fn(IOErrorHandler) -> IOErrorHandler;
    open_display = "XOpenDisplay": fn(*const c_char) -> *mut XDisplay;
    close_display = "XCloseDisplay": fn(*mut XDisplay) -> c_int;
    connection_number = "XConnectionNumber": fn(*mut XDisplay) -> c_int;
    default_root_window = "XDefaultRootWindow": fn(*mut XDisplay) -> Window;
    default_screen = "XDefaultScreen": fn(*mut XDisplay) -> c_int;
    intern_atom = "XInternAtom": fn(*mut XDisplay, *const c_char, c_int) -> Atom;
    get_atom_name = "XGetAtomName": fn(*mut XDisplay, Atom) -> *mut c_char;
    get_window_property = "XGetWindowProperty": fn(*mut XDisplay, Window, Atom, c_long, c_long, c_int, Atom,
        *mut Atom, *mut c_int, *mut c_ulong, *mut c_ulong, *mut *mut c_uchar) -> c_int;
    change_property = "XChangeProperty": fn(*mut XDisplay, Window, Atom, Atom, c_int, c_int, *const c_uchar, c_int) -> c_int;
    delete_property = "XDeleteProperty": fn(*mut XDisplay, Window, Atom) -> c_int;
    free = "XFree": fn(*mut c_void) -> c_int;
    query_tree = "XQueryTree": fn(*mut XDisplay, Window, *mut Window, *mut Window, *mut *mut Window, *mut c_uint)
        -> c_int;
    get_window_attributes = "XGetWindowAttributes": fn(*mut XDisplay, Window, *mut XWindowAttributes) -> c_int;
    translate_coordinates = "XTranslateCoordinates": fn(*mut XDisplay, Window, Window, c_int, c_int, *mut c_int,
        *mut c_int, *mut Window) -> c_int;
    get_input_focus = "XGetInputFocus": fn(*mut XDisplay, *mut Window, *mut c_int) -> c_int;
    set_input_focus = "XSetInputFocus": fn(*mut XDisplay, Window, c_int, c_ulong) -> c_int;
    query_pointer = "XQueryPointer": fn(*mut XDisplay, Window, *mut Window, *mut Window, *mut c_int, *mut c_int,
        *mut c_int, *mut c_int, *mut c_uint) -> c_int;
    create_simple_window = "XCreateSimpleWindow": fn(*mut XDisplay, Window, c_int, c_int, c_uint, c_uint, c_uint, c_ulong, c_ulong) -> Window;
    change_window_attributes = "XChangeWindowAttributes": fn(*mut XDisplay, Window, c_ulong, *mut XSetWindowAttributes) -> c_int;
    destroy_window = "XDestroyWindow": fn(*mut XDisplay, Window) -> c_int;
    raise_window = "XRaiseWindow": fn(*mut XDisplay, Window) -> c_int;
    reconfigure_wm_window = "XReconfigureWMWindow": fn(*mut XDisplay, Window, c_int, c_uint, *mut XWindowChanges) -> c_int;
    map_window = "XMapWindow": fn(*mut XDisplay, Window) -> c_int;
    unmap_window = "XUnmapWindow": fn(*mut XDisplay, Window) -> c_int;
    move_resize_window = "XMoveResizeWindow": fn(*mut XDisplay, Window, c_int, c_int, c_uint, c_uint) -> c_int;
    iconify_window = "XIconifyWindow": fn(*mut XDisplay, Window, c_int) -> c_int;
    send_event = "XSendEvent": fn(*mut XDisplay, Window, c_int, c_long, *mut XEvent) -> c_int;
    select_input = "XSelectInput": fn(*mut XDisplay, Window, c_long) -> c_int;
    pending = "XPending": fn(*mut XDisplay) -> c_int;
    next_event = "XNextEvent": fn(*mut XDisplay, *mut XEvent) -> c_int;
    flush = "XFlush": fn(*mut XDisplay) -> c_int;
    sync = "XSync": fn(*mut XDisplay, c_int) -> c_int;
    get_image = "XGetImage": fn(*mut XDisplay, XId, c_int, c_int, c_uint, c_uint, c_ulong, c_int) -> *mut XImage;
    free_pixmap = "XFreePixmap": fn(*mut XDisplay, XId) -> c_int;
    keysym_to_keycode = "XKeysymToKeycode": fn(*mut XDisplay, KeySym) -> c_uchar;
    display_keycodes = "XDisplayKeycodes": fn(*mut XDisplay, *mut c_int, *mut c_int) -> c_int;
    get_keyboard_mapping = "XGetKeyboardMapping": fn(*mut XDisplay, c_uchar, c_int, *mut c_int) -> *mut KeySym;
    change_keyboard_mapping = "XChangeKeyboardMapping": fn(*mut XDisplay, c_int, c_int, *mut KeySym, c_int) -> c_int;
    get_selection_owner = "XGetSelectionOwner": fn(*mut XDisplay, Atom) -> Window;
    set_selection_owner = "XSetSelectionOwner": fn(*mut XDisplay, Atom, Window, c_ulong) -> c_int;
    convert_selection = "XConvertSelection": fn(*mut XDisplay, Atom, Atom, Atom, Window, c_ulong) -> c_int;
    query_extension = "XQueryExtension": fn(*mut XDisplay, *const c_char, *mut c_int, *mut c_int, *mut c_int) -> c_int;
    get_event_data = "XGetEventData": fn(*mut XDisplay, *mut XGenericEventCookie) -> c_int;
    free_event_data = "XFreeEventData": fn(*mut XDisplay, *mut XGenericEventCookie);
    query_keymap = "XQueryKeymap": fn(*mut XDisplay, *mut c_char) -> c_int;
    grab_server = "XGrabServer": fn(*mut XDisplay) -> c_int;
    ungrab_server = "XUngrabServer": fn(*mut XDisplay) -> c_int;
});

x_api!(XInput2Api from "libXi.so.6" {
    query_version = "XIQueryVersion": fn(*mut XDisplay, *mut c_int, *mut c_int) -> c_int;
    select_events = "XISelectEvents": fn(*mut XDisplay, Window, *mut XIEventMask, c_int) -> c_int;
    change_hierarchy = "XIChangeHierarchy": fn(*mut XDisplay, *mut XIHierarchyChange, c_int) -> c_int;
    query_device = "XIQueryDevice": fn(*mut XDisplay, c_int, *mut c_int) -> *mut XIDeviceInfo;
    free_device_info = "XIFreeDeviceInfo": fn(*mut XIDeviceInfo) -> ();
    set_focus = "XISetFocus": fn(*mut XDisplay, c_int, Window, c_ulong) -> c_int;
    warp_pointer = "XIWarpPointer": fn(*mut XDisplay, c_int, Window, Window, f64, f64, c_uint, c_uint, f64, f64) -> c_int;
    query_pointer = "XIQueryPointer": fn(*mut XDisplay, c_int, Window, *mut Window, *mut Window, *mut f64, *mut f64, *mut f64, *mut f64, *mut XIButtonState, *mut XIModifierState, *mut XIModifierState) -> c_int;
    open_device = "XOpenDevice": fn(*mut XDisplay, c_ulong) -> *mut XDevice;
    close_device = "XCloseDevice": fn(*mut XDisplay, *mut XDevice) -> c_int;
});

x_api!(XTestApi from "libXtst.so.6" {
    query_extension = "XTestQueryExtension": fn(*mut XDisplay, *mut c_int, *mut c_int, *mut c_int, *mut c_int) -> c_int;
    fake_motion = "XTestFakeMotionEvent": fn(*mut XDisplay, c_int, c_int, c_int, c_ulong) -> c_int;
    fake_button = "XTestFakeButtonEvent": fn(*mut XDisplay, c_uint, c_int, c_ulong) -> c_int;
    fake_key = "XTestFakeKeyEvent": fn(*mut XDisplay, c_uint, c_int, c_ulong) -> c_int;
    fake_device_button = "XTestFakeDeviceButtonEvent": fn(*mut XDisplay, *mut XDevice, c_uint, c_int, *mut c_int, c_int, c_ulong) -> c_int;
    fake_device_key = "XTestFakeDeviceKeyEvent": fn(*mut XDisplay, *mut XDevice, c_uint, c_int, *mut c_int, c_int, c_ulong) -> c_int;
});

x_api!(XCompositeApi from "libXcomposite.so.1" {
    query_extension = "XCompositeQueryExtension": fn(*mut XDisplay, *mut c_int, *mut c_int) -> c_int;
    query_version = "XCompositeQueryVersion": fn(*mut XDisplay, *mut c_int, *mut c_int) -> c_int;
    redirect_window = "XCompositeRedirectWindow": fn(*mut XDisplay, Window, c_int);
    unredirect_window = "XCompositeUnredirectWindow": fn(*mut XDisplay, Window, c_int);
    name_window_pixmap = "XCompositeNameWindowPixmap": fn(*mut XDisplay, Window) -> XId;
});

x_api!(XResApi from "libXRes.so.1" {
    query_extension = "XResQueryExtension": fn(*mut XDisplay, *mut c_int, *mut c_int) -> c_int;
    query_version = "XResQueryVersion": fn(*mut XDisplay, *mut c_int, *mut c_int) -> c_int;
    query_client_ids = "XResQueryClientIds": fn(*mut XDisplay, c_long, *mut XResClientIdSpec, *mut c_long, *mut *mut XResClientIdValue) -> c_int;
    client_ids_destroy = "XResClientIdsDestroy": fn(c_long, *mut XResClientIdValue);
});

x_api!(XDamageApi from "libXdamage.so.1" {
    query_extension = "XDamageQueryExtension": fn(*mut XDisplay, *mut c_int, *mut c_int) -> c_int;
    create = "XDamageCreate": fn(*mut XDisplay, XId, c_int) -> XId;
    subtract = "XDamageSubtract": fn(*mut XDisplay, XId, XId, XId);
    destroy = "XDamageDestroy": fn(*mut XDisplay, XId);
});

x_api!(XRandRApi from "libXrandr.so.2" {
    query_extension = "XRRQueryExtension": fn(*mut XDisplay, *mut c_int, *mut c_int) -> c_int;
    query_version = "XRRQueryVersion": fn(*mut XDisplay, *mut c_int, *mut c_int) -> c_int;
    get_monitors = "XRRGetMonitors": fn(*mut XDisplay, Window, c_int, *mut c_int) -> *mut XRRMonitorInfo;
    free_monitors = "XRRFreeMonitors": fn(*mut XRRMonitorInfo);
});

fn open_library(soname: &str) -> Result<*mut c_void, String> {
    let name = CString::new(soname).map_err(|_| format!("invalid library name {soname}"))?;
    // SAFETY: `name` is NUL-terminated. The handle is intentionally never closed so every resolved symbol
    // stays valid for the life of the process.
    let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if handle.is_null() { Err(format!("{soname} could not be loaded: {}", dl_error())) } else { Ok(handle) }
}

fn symbol(lib: *mut c_void, soname: &str, name: &'static str) -> Result<*mut c_void, String> {
    // SAFETY: `lib` is a live `dlopen` handle and `name` is a NUL-terminated literal.
    let sym = unsafe { libc::dlsym(lib, name.as_ptr().cast()) };
    if sym.is_null() { Err(format!("{soname} lacks {}", name.trim_end_matches('\0'))) } else { Ok(sym) }
}

fn dl_error() -> String {
    // SAFETY: `dlerror` returns null or a thread-local NUL-terminated string valid until the next dl* call.
    let msg = unsafe { libc::dlerror() };
    if msg.is_null() {
        return "unknown dynamic loader error".to_string();
    }
    // SAFETY: `msg` is non-null and NUL-terminated (see above); it is copied out immediately.
    unsafe { CStr::from_ptr(msg) }.to_string_lossy().into_owned()
}

pub(super) struct XLibs {
    pub(super) x: XApi,
    /// Dynamically resolved libX11 >= 1.7.0 per-display I/O error exit handler registrar.
    /// Unlike `XSetIOErrorHandler`, returning from this callback prevents libX11 from calling `exit(1)`.
    pub(super) set_io_error_exit_handler: Option<unsafe extern "C" fn(*mut XDisplay, IOErrorExitHandler, *mut c_void)>,
    pub(super) xkb_get_state: Option<unsafe extern "C" fn(*mut XDisplay, c_uint, *mut XkbStateRec) -> c_int>,
    pub(super) xkb_keycode_to_keysym: Option<unsafe extern "C" fn(*mut XDisplay, c_uchar, c_int, c_int) -> KeySym>,
    pub(super) xtest: Option<XTestApi>,
    pub(super) composite: Option<XCompositeApi>,
    pub(super) xres: Option<XResApi>,
    pub(super) damage: Option<XDamageApi>,
    pub(super) xi2: Option<XInput2Api>,
    pub(super) xrandr: Option<XRandRApi>,
}

static LIBS: OnceLock<Result<XLibs, String>> = OnceLock::new();
pub(super) static X_ERROR_SEQ: AtomicU64 = AtomicU64::new(0);
pub(super) static X_LAST_ERROR: AtomicU8 = AtomicU8::new(0);
pub(super) static X_IO_ERROR_SEQ: AtomicU64 = AtomicU64::new(0);

const DISPLAY_ERROR_SLOTS: usize = 32;
static DISPLAY_ERRORS: [(AtomicUsize, AtomicU64); DISPLAY_ERROR_SLOTS] =
    [const { (AtomicUsize::new(0), AtomicU64::new(0)) }; DISPLAY_ERROR_SLOTS];

fn find_display_slot(addr: usize) -> Option<&'static (AtomicUsize, AtomicU64)> {
    (addr != 0).then(|| DISPLAY_ERRORS.iter().find(|(d, _)| d.load(Ordering::Acquire) == addr)).flatten()
}

pub(super) fn register_display_errors(dpy: *mut XDisplay) {
    let addr = dpy as usize;
    if addr != 0 {
        let _ = DISPLAY_ERRORS.iter().any(|(d, _)| d.compare_exchange(0, addr, Ordering::AcqRel, Ordering::Acquire).is_ok());
    }
}

pub(super) fn unregister_display_errors(dpy: *mut XDisplay) {
    if let Some((d, _)) = find_display_slot(dpy as usize) {
        d.compare_exchange(dpy as usize, 0, Ordering::AcqRel, Ordering::Acquire).ok();
    }
}

pub(super) fn display_error_seq(dpy: *mut XDisplay) -> u64 {
    find_display_slot(dpy as usize).map_or_else(|| X_ERROR_SEQ.load(Ordering::SeqCst), |(_, s)| s.load(Ordering::SeqCst))
}

pub(super) fn libs() -> Result<&'static XLibs, String> {
    LIBS.get_or_init(|| {
        let lib_x11 = open_library("libX11.so.6")?;
        let x = XApi::load_from_handle(lib_x11)?;
        macro_rules! opt_x11_sym {
            ($name:literal, $ty:ty) => {
                symbol(lib_x11, "libX11.so.6", concat!($name, "\0")).ok().map(|sym| {
                    // SAFETY: `sym` is resolved from `libX11.so.6` with matching C signature `$ty`.
                    unsafe { std::mem::transmute::<*mut c_void, $ty>(sym) }
                })
            };
        }
        let set_io_error_exit_handler = opt_x11_sym!("XSetIOErrorExitHandler", unsafe extern "C" fn(*mut XDisplay, IOErrorExitHandler, *mut c_void));
        let xkb_get_state = opt_x11_sym!("XkbGetState", unsafe extern "C" fn(*mut XDisplay, c_uint, *mut XkbStateRec) -> c_int);
        let xkb_keycode_to_keysym = opt_x11_sym!("XkbKeycodeToKeysym", unsafe extern "C" fn(*mut XDisplay, c_uchar, c_int, c_int) -> KeySym);
        // SAFETY: runs once, before this process opens any Display, as `XInitThreads` requires.
        unsafe { (x.init_threads)() };
        // SAFETY: `record_x_error` never calls back into Xlib and never unwinds across the FFI boundary.
        unsafe { (x.set_error_handler)(Some(record_x_error)) };
        // SAFETY: `record_x_io_error` never calls back into Xlib and never unwinds across the FFI boundary;
        // installing it also suppresses `_XDefaultIOError` stderr spam before `XSetIOErrorExitHandler` runs.
        unsafe { (x.set_io_error_handler)(Some(record_x_io_error)) };
        Ok(XLibs {
            x,
            set_io_error_exit_handler,
            xkb_get_state,
            xkb_keycode_to_keysym,
            xtest: XTestApi::load().ok(),
            composite: XCompositeApi::load().ok(),
            xres: XResApi::load().ok(),
            damage: XDamageApi::load().ok(),
            xi2: XInput2Api::load().ok(),
            xrandr: XRandRApi::load().ok(),
        })
    })
    .as_ref()
    .map_err(Clone::clone)
}

/// Records protocol errors (e.g. `BadWindow` for a window that closed mid-query) instead of exiting.
unsafe extern "C" fn record_x_error(display: *mut XDisplay, event: *mut XErrorEvent) -> c_int {
    // SAFETY: Xlib passes a valid `XErrorEvent` for the duration of this callback; null is tolerated.
    let ev = unsafe { event.as_ref() };
    X_LAST_ERROR.store(ev.map_or(0, |e| e.error_code), Ordering::SeqCst);
    let dpy = if !display.is_null() { display } else { ev.map_or(std::ptr::null_mut(), |e| e.display) };
    if let Some((_, seq)) = find_display_slot(dpy as usize) {
        seq.fetch_add(1, Ordering::SeqCst);
    } else {
        X_ERROR_SEQ.fetch_add(1, Ordering::SeqCst);
    }
    0
}

/// Records fatal Xlib I/O errors without printing/exiting before the per-display exit handler runs.
unsafe extern "C" fn record_x_io_error(_display: *mut XDisplay) -> c_int {
    X_IO_ERROR_SEQ.fetch_add(1, Ordering::SeqCst);
    0
}

/// Per-display `XSetIOErrorExitHandler` callback: marks `io_failed` on the owning `XConn` and returns
/// cleanly instead of letting libX11 terminate the process with `exit(1)`.
pub(super) unsafe extern "C" fn record_x_io_exit(_display: *mut XDisplay, user_data: *mut c_void) {
    X_IO_ERROR_SEQ.fetch_add(1, Ordering::SeqCst);
    if !user_data.is_null() {
        // SAFETY: `user_data` is an `Arc<AtomicBool>` raw pointer kept alive by `XConn` until after `XCloseDisplay`.
        let flag = unsafe { &*(user_data.cast::<AtomicBool>()) };
        flag.store(true, Ordering::SeqCst);
    }
}

/// Last trapped X protocol error code (diagnostics only).
pub(crate) fn last_x_error() -> u8 {
    X_LAST_ERROR.load(Ordering::SeqCst)
}

/// Queries the server-verified owning PID of X11 window `w` via `XResQueryClientIds`.
pub(super) fn query_xres_pid(dpy: *mut XDisplay, x: &XApi, res: &XResApi, w: Window) -> Option<u32> {
    let mut spec = XResClientIdSpec { client: w, mask: XRES_CLIENT_ID_PID_MASK };
    let mut num_ids: c_long = 0;
    let mut ids: *mut XResClientIdValue = std::ptr::null_mut();
    let before = display_error_seq(dpy);
    // SAFETY: `spec`, `num_ids`, and `ids` are valid stack locals; `dpy` is live.
    let status = unsafe { (res.query_client_ids)(dpy, 1, &mut spec, &mut num_ids, &mut ids) };
    // SAFETY: `dpy` is live.
    unsafe { (x.sync)(dpy, 0) };
    let clean = display_error_seq(dpy) == before;
    struct XResIdsGuard<'a>(&'a XResApi, c_long, *mut XResClientIdValue);
    impl Drop for XResIdsGuard<'_> {
        fn drop(&mut self) {
            if !self.2.is_null() {
                // SAFETY: `ids` was allocated by `XResQueryClientIds` and freed once here.
                unsafe { (self.0.client_ids_destroy)(self.1, self.2) };
            }
        }
    }
    let _guard = XResIdsGuard(res, num_ids, ids);
    if !clean || status != 0 || ids.is_null() || num_ids <= 0 {
        return None;
    }
    let count = usize::try_from(num_ids).ok()?;
    // SAFETY: `ids` points to `count` valid `XResClientIdValue` entries until `_guard` drops.
    let slice = unsafe { std::slice::from_raw_parts(ids, count) };
    for entry in slice {
        if (entry.spec.mask & XRES_CLIENT_ID_PID_MASK) != 0 && entry.length == 4 && !entry.value.is_null() {
            // SAFETY: `entry.value` holds 4 valid bytes representing the server-verified `u32` PID.
            let pid = unsafe { std::ptr::read_unaligned(entry.value.cast::<u32>()) };
            if pid > 0 {
                return Some(pid);
            }
        }
    }
    None
}
