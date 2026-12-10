use std::mem::size_of;
use std::ptr::{NonNull, addr_of};

use windows::Win32::System::Com::{SAFEARRAY, SAFEARRAYBOUND};
use windows::Win32::System::Ole::{SafeArrayAccessData, SafeArrayDestroy, SafeArrayGetVartype, SafeArrayUnaccessData};
use windows::Win32::System::Variant::{VARENUM, VARIANT, VT_ARRAY, VT_I4};
use windows::Win32::UI::Accessibility::{IUIAutomationElement, UIA_RuntimeIdPropertyId};

struct RuntimeArray(NonNull<SAFEARRAY>);

impl Drop for RuntimeArray {
    fn drop(&mut self) {
        // SAFETY: Owns the SAFEARRAY returned by GetRuntimeId or SafeArrayCreateVector.
        let _destroyed = unsafe { SafeArrayDestroy(self.0.as_ptr()) };
    }
}

struct DataLock(NonNull<SAFEARRAY>);

impl Drop for DataLock {
    fn drop(&mut self) {
        // SAFETY: Matches one successful SafeArrayAccessData while the array is still owned.
        let _unlocked = unsafe { SafeArrayUnaccessData(self.0.as_ptr()) };
    }
}

fn copy_i4(ptr: NonNull<SAFEARRAY>) -> Option<Vec<i32>> {
    // SAFETY: Both callers hold a live, OS-provided SAFEARRAY. Do not read bounds before validating rank.
    unsafe {
        let array = ptr.as_ptr();
        if addr_of!((*array).cDims).read() != 1 || addr_of!((*array).cbElements).read() != size_of::<i32>() as u32 {
            return None;
        }
        let len = addr_of!((*array).rgsabound).cast::<SAFEARRAYBOUND>().read().cElements as usize;
        if !(1..=256).contains(&len) || SafeArrayGetVartype(array).ok() != Some(VT_I4) {
            return None;
        }
        let mut data = std::ptr::null_mut();
        SafeArrayAccessData(array, &mut data).ok()?;
        let _lock = DataLock(ptr);
        let data = NonNull::new(data.cast::<u8>())?;
        let bytes = std::slice::from_raw_parts(data.as_ptr(), len * size_of::<i32>());
        let (chunks, _) = bytes.as_chunks::<4>();
        Some(chunks.iter().copied().map(i32::from_ne_bytes).collect())
    }
}

pub(super) fn live(el: &IUIAutomationElement) -> Option<Vec<i32>> {
    // SAFETY: A successful GetRuntimeId transfers ownership of the returned SAFEARRAY.
    let owned = RuntimeArray(NonNull::new(unsafe { el.GetRuntimeId().ok()? })?);
    copy_i4(owned.0)
}

pub(super) fn cached(el: &IUIAutomationElement) -> Option<Vec<i32>> {
    // SAFETY: Generated windows-rs COM binding; VARIANT owns its SAFEARRAY and calls VariantClear on drop.
    let variant: VARIANT = unsafe { el.GetCachedPropertyValue(UIA_RuntimeIdPropertyId).ok()? };
    if variant.vt() != VARENUM(VT_ARRAY.0 | VT_I4.0) {
        return None;
    }
    // SAFETY: `vt == VT_ARRAY | VT_I4` guarantees the `parray` union arm is active.
    let parray = unsafe { variant.Anonymous.Anonymous.Anonymous.parray };
    NonNull::new(parray).and_then(copy_i4)
}
