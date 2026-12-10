//! macOS TCC self-disclaim helper (`responsibility_spawnattrs_setdisclaim` + `POSIX_SPAWN_SETEXEC`).
//!
//! Replacing the current process image in-place with `POSIX_SPAWN_SETEXEC` preserves the helper's
//! PID so supervisor `SIGTERM`/`SIGKILL` terminates the disclaimed helper with zero orphan process,
//! while macOS attributes Accessibility and Screen Recording grants directly to the helper binary.

#![allow(unsafe_code, reason = "isolated posix_spawn(POSIX_SPAWN_SETEXEC) + responsibility_spawnattrs_setdisclaim FFI")]

use std::ffi::{CString, c_char};
use std::ptr;

use super::cf_helpers::optional_spis;

/// Darwin `POSIX_SPAWN_SETEXEC` flag from `<sys/spawn.h>` (replaces current process in-place).
const POSIX_SPAWN_SETEXEC: libc::c_short = 0x0040;

#[must_use]
pub fn self_disclaim_available() -> bool {
    optional_spis().responsibility_setdisclaim.is_some()
}

/// Replace the current process image in-place with a TCC-disclaimed copy of the current executable.
///
/// Only returns `Err(reason)` if disclaim or `posix_spawn(POSIX_SPAWN_SETEXEC)` fails; on success
/// the current process image is replaced immediately without creating a wrapper/child process.
pub fn exec_self_disclaimed(args: &[String]) -> Result<(), String> {
    let Some(setdisclaim) = optional_spis().responsibility_setdisclaim else {
        return Err("responsibility_spawnattrs_setdisclaim is unavailable on this macOS".into());
    };
    let exe = std::env::current_exe().map_err(|err| format!("failed to locate current executable: {err}"))?;
    let exe_str = exe.to_str().ok_or_else(|| "executable path is not valid UTF-8".to_string())?;
    let exe_c = CString::new(exe_str).map_err(|err| format!("invalid executable path: {err}"))?;

    let mut argv_storage: Vec<CString> = Vec::with_capacity(args.len() + 1);
    argv_storage.push(exe_c.clone());
    for arg in args {
        argv_storage.push(CString::new(arg.as_str()).map_err(|err| format!("invalid arg: {err}"))?);
    }
    let mut argv_ptrs: Vec<*mut c_char> = argv_storage.iter().map(|s| s.as_ptr().cast_mut()).collect();
    argv_ptrs.push(ptr::null_mut());

    let env_storage: Vec<CString> =
        std::env::vars().filter_map(|(k, v)| CString::new(format!("{k}={v}")).ok()).collect();
    let mut env_ptrs: Vec<*mut c_char> = env_storage.iter().map(|s| s.as_ptr().cast_mut()).collect();
    env_ptrs.push(ptr::null_mut());

    // SAFETY: `attr` is initialized by `posix_spawnattr_init`, configured with `POSIX_SPAWN_SETEXEC`
    // and `responsibility_spawnattrs_setdisclaim`, and passed to `posix_spawn` with NUL-terminated
    // `argv_ptrs` and `env_ptrs`. On error `attr` is destroyed before returning.
    unsafe {
        let mut attr: libc::posix_spawnattr_t = ptr::null_mut();
        if libc::posix_spawnattr_init(&mut attr) != 0 {
            return Err("posix_spawnattr_init failed".to_string());
        }
        if libc::posix_spawnattr_setflags(&mut attr, POSIX_SPAWN_SETEXEC) != 0 {
            let _ = libc::posix_spawnattr_destroy(&mut attr);
            return Err("posix_spawnattr_setflags(POSIX_SPAWN_SETEXEC) failed".to_string());
        }
        let disclaim_rc = setdisclaim((&raw mut attr).cast(), 1);
        if disclaim_rc != 0 {
            let _ = libc::posix_spawnattr_destroy(&mut attr);
            return Err(format!("responsibility_spawnattrs_setdisclaim failed with code {disclaim_rc}"));
        }

        let mut pid_out: libc::pid_t = 0;
        let spawn_rc =
            libc::posix_spawn(&mut pid_out, exe_c.as_ptr(), ptr::null(), &attr, argv_ptrs.as_ptr(), env_ptrs.as_ptr());
        let _ = libc::posix_spawnattr_destroy(&mut attr);
        Err(format!("posix_spawn(POSIX_SPAWN_SETEXEC) failed with errno {spawn_rc}"))
    }
}
