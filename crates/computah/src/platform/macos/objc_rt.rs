//! Shared Objective-C runtime, Block ABI, autorelease pool, and framework loading helpers
//! used across ScreenCaptureKit capture, sharing indicator, focus events, and lazy pasteboard.

#![allow(unsafe_code, reason = "isolated macOS Objective-C runtime and Block ABI bindings")]

use std::collections::HashMap;
use std::ffi::{CString, c_char, c_void};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::time::Duration;

use super::ffi::{CGRect, CfRef};
#[cfg(target_arch = "x86_64")]
use super::ffi::{CGPoint, CGSize};

#[repr(C)]
pub(super) struct BlockDescriptor {
    pub(super) reserved: usize,
    pub(super) size: usize,
    pub(super) copy_helper: extern "C" fn(*mut c_void, *const c_void),
    pub(super) dispose_helper: extern "C" fn(*mut c_void),
}

#[repr(C)]
pub(super) struct ObjCBlock<T> {
    pub(super) isa: *const c_void,
    pub(super) flags: i32,
    pub(super) reserved: i32,
    pub(super) invoke: *const c_void,
    pub(super) descriptor: *const BlockDescriptor,
    pub(super) state: *const T,
}

pub(super) const BLOCK_HAS_COPY_DISPOSE: i32 = 1 << 25;

#[link(name = "objc", kind = "dylib")]
unsafe extern "C" {
    pub(super) fn objc_getClass(name: *const c_char) -> *mut c_void;
    pub(super) fn sel_registerName(name: *const c_char) -> *mut c_void;
    pub(super) fn objc_msgSend();
    pub(super) fn objc_allocateClassPair(
        superclass: *mut c_void,
        name: *const c_char,
        extra_bytes: usize,
    ) -> *mut c_void;
    pub(super) fn objc_registerClassPair(cls: *mut c_void);
    pub(super) fn class_addMethod(cls: *mut c_void, sel: *mut c_void, imp: *const c_void, types: *const c_char) -> u8;
    pub(super) fn objc_getProtocol(name: *const c_char) -> *mut c_void;
    pub(super) fn class_addProtocol(cls: *mut c_void, protocol: *mut c_void) -> u8;
    pub(super) fn objc_autoreleasePoolPush() -> *mut c_void;
    pub(super) fn objc_autoreleasePoolPop(pool: *mut c_void);
}

unsafe extern "C" {
    pub(super) static _NSConcreteStackBlock: c_void;
}

/// RAII Objective-C autorelease pool guard preventing temporary ObjC objects from leaking.
pub(super) struct AutoreleasePool(*mut c_void);

impl AutoreleasePool {
    pub(super) fn new() -> Self {
        // SAFETY: Balanced with `objc_autoreleasePoolPop` on drop.
        Self(unsafe { objc_autoreleasePoolPush() })
    }
}

impl Drop for AutoreleasePool {
    fn drop(&mut self) {
        // SAFETY: Releases the pool pushed by `AutoreleasePool::new`.
        unsafe { objc_autoreleasePoolPop(self.0) };
    }
}

pub(super) fn ensure_framework_loaded(path: &str) -> bool {
    let Ok(cpath) = CString::new(path) else {
        return false;
    };
    // SAFETY: `cpath` is a valid NUL-terminated dynamic library path.
    !unsafe { libc::dlopen(cpath.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) }.is_null()
}

pub(super) fn ensure_sck_loaded() -> bool {
    static LOADED: OnceLock<bool> = OnceLock::new();
    *LOADED.get_or_init(|| {
        ensure_framework_loaded("/System/Library/Frameworks/ScreenCaptureKit.framework/ScreenCaptureKit")
    })
}

pub(super) fn ensure_appkit_loaded() -> bool {
    static LOADED: OnceLock<bool> = OnceLock::new();
    *LOADED.get_or_init(|| ensure_framework_loaded("/System/Library/Frameworks/AppKit.framework/AppKit"))
}

#[derive(Clone, Copy)]
struct CachedObjcPtr(*mut c_void);

// SAFETY: Resolved Objective-C `Class` and `SEL` pointers are immutable for the process lifetime.
unsafe impl Send for CachedObjcPtr {}
// SAFETY: Resolved Objective-C `Class` and `SEL` pointers are safe to share across threads.
unsafe impl Sync for CachedObjcPtr {}

pub(super) unsafe fn objc_class(name: &str) -> Option<*mut c_void> {
    static CACHE: OnceLock<RwLock<HashMap<Box<str>, CachedObjcPtr>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| RwLock::new(HashMap::new()));
    if let Ok(guard) = cache.read()
        && let Some(&cached) = guard.get(name)
    {
        return Some(cached.0);
    }
    let c = CString::new(name).ok()?;
    // SAFETY: `c` is a valid NUL-terminated class name.
    let ptr = unsafe { objc_getClass(c.as_ptr()) };
    if ptr.is_null() {
        // Never cache null: optional frameworks (AppKit, ScreenCaptureKit) may be dlopened later.
        return None;
    }
    if let Ok(mut guard) = cache.write() {
        guard.insert(name.into(), CachedObjcPtr(ptr));
    }
    Some(ptr)
}

pub(super) unsafe fn objc_sel(name: &str) -> Option<*mut c_void> {
    static CACHE: OnceLock<RwLock<HashMap<Box<str>, CachedObjcPtr>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| RwLock::new(HashMap::new()));
    if let Ok(guard) = cache.read()
        && let Some(&cached) = guard.get(name)
    {
        return Some(cached.0);
    }
    let c = CString::new(name).ok()?;
    // SAFETY: `c` is a valid NUL-terminated selector name.
    let ptr = unsafe { sel_registerName(c.as_ptr()) };
    if ptr.is_null() {
        return None;
    }
    if let Ok(mut guard) = cache.write() {
        guard.insert(name.into(), CachedObjcPtr(ptr));
    }
    Some(ptr)
}

/// Declare conformance to a runtime protocol (e.g. `SCStreamDelegate`) on a class being built.
pub(super) unsafe fn add_protocol(cls: *mut c_void, name: &str) -> bool {
    let Ok(c) = CString::new(name) else {
        return false;
    };
    // SAFETY: `cls` is an unregistered class pair; `c` is a valid NUL-terminated protocol name.
    unsafe {
        let proto = objc_getProtocol(c.as_ptr());
        !proto.is_null() && class_addProtocol(cls, proto) != 0
    }
}

#[cfg(target_arch = "x86_64")]
#[link(name = "objc", kind = "dylib")]
unsafe extern "C" {
    fn objc_msgSend_stret();
}

/// Send a 0-argument Objective-C message returning `CGRect` (32 bytes), using `objc_msgSend_stret`
/// on x86_64 (where structs > 16 bytes use the hidden sret pointer ABI) and plain `objc_msgSend`
/// elsewhere (arm64).
#[inline]
pub(super) unsafe fn msg_send_rect(obj: *mut c_void, sel: *mut c_void) -> CGRect {
    #[cfg(target_arch = "x86_64")]
    {
        let mut rect = CGRect { origin: CGPoint { x: 0.0, y: 0.0 }, size: CGSize { width: 0.0, height: 0.0 } };
        // SAFETY: `CGRect` (32 bytes) uses struct-return ABI (`objc_msgSend_stret`) on x86_64.
        let f: unsafe extern "C" fn(*mut CGRect, *mut c_void, *mut c_void) =
            unsafe { std::mem::transmute(objc_msgSend_stret as *const ()) };
        // SAFETY: Caller guarantees `obj` is a valid ObjC object and `sel` returns `CGRect`.
        unsafe { f(&mut rect, obj, sel) };
        rect
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        // SAFETY: `CGRect` is returned by value via `objc_msgSend` on arm64.
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> CGRect =
            unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        // SAFETY: Caller guarantees `obj` is a valid ObjC object and `sel` returns `CGRect`.
        unsafe { f(obj, sel) }
    }
}

/// Safe `-[obj respondsToSelector:sel]` check so optional OS selectors never throw ObjC exceptions.
pub(super) unsafe fn responds_to_selector(obj: *mut c_void, sel: *mut c_void) -> bool {
    if obj.is_null() || sel.is_null() {
        return false;
    }
    // SAFETY: Caller guarantees `obj` is a valid Objective-C object and `sel` is a valid selector.
    unsafe {
        let Some(sel_resp) = objc_sel("respondsToSelector:") else {
            return false;
        };
        let send: extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> u8 =
            std::mem::transmute(objc_msgSend as *const c_void);
        send(obj, sel_resp, sel) != 0
    }
}

pub(super) enum WaitOutcome {
    Completed(Option<CfRef>),
    TimedOut,
}

pub(super) struct CompletionState {
    pair: Mutex<(bool, Option<CfRef>)>,
    cvar: Condvar,
}

impl CompletionState {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self { pair: Mutex::new((false, None)), cvar: Condvar::new() })
    }

    pub(super) fn complete(&self, item: Option<CfRef>) {
        if let Ok(mut guard) = self.pair.lock() {
            guard.0 = true;
            guard.1 = item;
            self.cvar.notify_all();
        }
    }

    pub(super) fn wait(&self, timeout: Duration) -> Option<CfRef> {
        match self.wait_outcome(timeout) {
            WaitOutcome::Completed(item) => item,
            WaitOutcome::TimedOut => None,
        }
    }

    /// Wait for the completion handler, distinguishing "completed with nil" from "never completed".
    pub(super) fn wait_outcome(&self, timeout: Duration) -> WaitOutcome {
        let Ok(guard) = self.pair.lock() else {
            return WaitOutcome::TimedOut;
        };
        match self.cvar.wait_timeout_while(guard, timeout, |state| !state.0) {
            Ok((mut guard, _)) if guard.0 => WaitOutcome::Completed(guard.1.take()),
            _ => WaitOutcome::TimedOut,
        }
    }
}

extern "C" fn block_copy_state(dst: *mut c_void, src: *const c_void) {
    // SAFETY: Both `dst` and `src` are `ObjCBlock<CompletionState>` managed by Apple's Block runtime.
    unsafe {
        let src_blk = &*(src.cast::<ObjCBlock<CompletionState>>());
        let dst_blk = &mut *(dst.cast::<ObjCBlock<CompletionState>>());
        if !src_blk.state.is_null() {
            Arc::increment_strong_count(src_blk.state);
            dst_blk.state = src_blk.state;
        }
    }
}

extern "C" fn block_dispose_state(block: *mut c_void) {
    // SAFETY: `block` is an `ObjCBlock<CompletionState>` owning one Arc strong count.
    unsafe {
        let blk = &*(block.cast::<ObjCBlock<CompletionState>>());
        if !blk.state.is_null() {
            drop(Arc::from_raw(blk.state));
        }
    }
}

pub(super) static COMPLETION_DESC: BlockDescriptor = BlockDescriptor {
    reserved: 0,
    size: std::mem::size_of::<ObjCBlock<CompletionState>>(),
    copy_helper: block_copy_state,
    dispose_helper: block_dispose_state,
};

pub(super) extern "C" fn sc_object_cb(block: *const ObjCBlock<CompletionState>, obj: *mut c_void, _err: *mut c_void) {
    let _pool = AutoreleasePool::new();
    // SAFETY: `block` is live during invocation; `obj` is retained via CFRetain if non-null.
    unsafe {
        let state = &*(*block).state;
        let retained = CfRef::retain_borrowed(obj.cast_const());
        state.complete(retained);
    }
}

pub(super) extern "C" fn sc_error_only_cb(block: *const ObjCBlock<CompletionState>, err: *mut c_void) {
    let _pool = AutoreleasePool::new();
    // SAFETY: `block` is live during invocation; non-null `err` indicates failure.
    unsafe {
        let state = &*(*block).state;
        let retained = CfRef::retain_borrowed(err.cast_const());
        state.complete(retained);
    }
}

#[cfg(test)]
mod tests {
    use super::{objc_class, objc_sel};

    #[test]
    fn objc_class_and_selector_lookups_are_cached() -> Result<(), &'static str> {
        // SAFETY: `NSObject` and `init` exist in the Objective-C runtime on every macOS process.
        unsafe {
            let cls1 = objc_class("NSObject").ok_or("NSObject class missing")?;
            let cls2 = objc_class("NSObject").ok_or("NSObject class missing on second lookup")?;
            assert_eq!(cls1, cls2);
            assert!(objc_class("ComputahNonexistentClassForCacheTest").is_none());

            let sel1 = objc_sel("init").ok_or("init selector missing")?;
            let sel2 = objc_sel("init").ok_or("init selector missing on second lookup")?;
            assert_eq!(sel1, sel2);
        }
        Ok(())
    }
}
