use std::ffi::c_void;
use std::mem::size_of_val;

use windows::core::BOOL;

use crate::driver::DriverError;
use crate::receipt::RefusalCode;

#[link(name = "user32")]
unsafe extern "system" {
    fn OpenInputDesktop(flags: u32, inherit: BOOL, access: u32) -> *mut c_void;
    fn GetUserObjectInformationW(
        object: *mut c_void,
        index: i32,
        info: *mut c_void,
        bytes: u32,
        needed: *mut u32,
    ) -> BOOL;
    fn CloseDesktop(desktop: *mut c_void) -> BOOL;
}

struct InputDesktop(std::ptr::NonNull<c_void>);

impl Drop for InputDesktop {
    fn drop(&mut self) {
        // SAFETY: This is the handle returned by OpenInputDesktop, owned solely by this guard.
        let _closed = unsafe { CloseDesktop(self.0.as_ptr()) };
    }
}

pub(super) fn screen_locked() -> bool {
    const DESKTOP_READOBJECTS: u32 = 1;
    const UOI_NAME: i32 = 2;
    // SAFETY: Opens a non-inheritable, read-only handle in the current window station.
    let Some(desktop) = std::ptr::NonNull::new(unsafe { OpenInputDesktop(0, BOOL(0), DESKTOP_READOBJECTS) }) else {
        return true;
    };
    let desktop = InputDesktop(desktop);
    let mut name = [0u16; 256];
    let mut needed = 0;
    // SAFETY: The active desktop is owned by the guard and the output is a writable UTF-16 buffer.
    let read = unsafe {
        GetUserObjectInformationW(
            desktop.0.as_ptr(),
            UOI_NAME,
            name.as_mut_ptr().cast(),
            size_of_val(&name) as u32,
            &mut needed,
        )
    };
    let desktop_name = name.split(|&unit| unit == 0).next();
    !read.as_bool() || !desktop_name.is_some_and(|units| units.iter().copied().eq("Default".encode_utf16()))
}

pub(super) fn require_unlocked() -> Result<(), DriverError> {
    if screen_locked() {
        Err(DriverError::refused(RefusalCode::ScreenLocked, "the active Windows input desktop is not Default"))
    } else {
        Ok(())
    }
}
