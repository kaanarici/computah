//! Crash-proof OS-level cross-agent foreground lease.
//!
//! Background automation runs concurrently across independent agent processes without touching
//! this lock. Only explicit `enter_foreground()` acquires it, serializing foreground screen
//! control across multiple agents sharing one desktop without requiring a separate daemon:
//! - Unix (macOS / Linux): `File::try_lock()` (`flock(LOCK_EX | LOCK_NB)`) on a user-private
//!   lockfile (`0600`).
//! - Windows: `File::try_lock()` (`LockFileEx(LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY)`)
//!   bound to the file handle (safe to release from any thread, unlike Win32 mutexes).
//!
//! If the holding process dies (`SIGKILL` / `TerminateProcess` / crash), the OS kernel releases
//! the lock immediately.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use crate::driver::DriverError;
use crate::receipt::RefusalCode;

/// Default queue wait before refusing with `RefusalCode::ForegroundBusy` when another agent holds
/// foreground screen control.
pub const DEFAULT_FOREGROUND_LOCK_WAIT_MS: u64 = 2_000;

/// Configuration captured once at helper startup.
#[derive(Debug, Clone)]
pub struct ForegroundLeaseConfig {
    pub lock_path: PathBuf,
    pub wait_ms: u64,
}

impl Default for ForegroundLeaseConfig {
    fn default() -> Self {
        Self {
            lock_path: std::env::temp_dir().join("computah-foreground.lock"),
            wait_ms: DEFAULT_FOREGROUND_LOCK_WAIT_MS,
        }
    }
}

impl ForegroundLeaseConfig {
    #[must_use]
    pub fn wait_duration(&self) -> Duration {
        Duration::from_millis(self.wait_ms)
    }
}

/// Exclusive OS file lock held for the lifetime of an active foreground reservation.
pub struct CrossAgentForegroundLease {
    file: File,
}

fn open_lockfile(path: &Path) -> Result<File, DriverError> {
    if let Some(parent) = path.parent() {
        drop(std::fs::create_dir_all(parent));
    }
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path).map_err(|err| {
        DriverError::new(format!("failed to open foreground lease lockfile {}: {err}", path.display()))
    })
}

/// Whether any agent on this desktop, in this process or another, holds the foreground now.
#[cfg(target_os = "macos")]
pub fn foreground_is_held(lock_path: &Path) -> bool {
    open_lockfile(lock_path).is_ok_and(|file| matches!(file.try_lock_shared(), Err(TryLockError::WouldBlock)))
}

fn read_holder_hint(file: &mut File) -> String {
    let mut buf = String::new();
    if file.seek(SeekFrom::Start(0)).is_ok() && file.read_to_string(&mut buf).is_ok() {
        let trimmed = buf.trim();
        if !trimmed.is_empty() && trimmed.len() <= 200 {
            return format!(" ({trimmed})");
        }
    }
    String::new()
}

impl CrossAgentForegroundLease {
    pub fn acquire_with_config(cfg: &ForegroundLeaseConfig, foreground_id: &str) -> Result<Self, DriverError> {
        Self::acquire(&cfg.lock_path, cfg.wait_duration(), foreground_id)
    }

    pub fn acquire(lock_path: &Path, wait: Duration, foreground_id: &str) -> Result<Self, DriverError> {
        let mut file = open_lockfile(lock_path)?;
        let deadline = Instant::now() + wait;
        loop {
            match file.try_lock() {
                Ok(()) => {
                    drop(file.set_len(0));
                    drop(file.seek(SeekFrom::Start(0)));
                    drop(writeln!(file, "pid={} foreground_id={}", std::process::id(), foreground_id));
                    drop(file.flush());
                    return Ok(Self { file });
                }
                Err(TryLockError::WouldBlock) => {
                    let now = Instant::now();
                    if now >= deadline {
                        let hint = read_holder_hint(&mut file);
                        return Err(DriverError::refused(
                            RefusalCode::ForegroundBusy,
                            format!(
                                "another agent holds foreground screen control{hint}; retry shortly or continue in background mode"
                            ),
                        ));
                    }
                    thread::sleep((deadline - now).min(Duration::from_millis(25)));
                }
                Err(TryLockError::Error(err)) => {
                    return Err(DriverError::new(format!("foreground lease lock failed: {err}")));
                }
            }
        }
    }
}

impl Drop for CrossAgentForegroundLease {
    fn drop(&mut self) {
        drop(self.file.set_len(0));
        drop(self.file.unlock());
    }
}

/// Who holds the foreground at one poll. `Nobody`: the gap between two holders, before the new one activates a window.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ForegroundNow { Target, Nobody, Other }

/// Another window can take the foreground straight back (an elevated app), so activation counts only when the target
/// holds it `checks` polls in a row, `step` apart. `None`: it never moved; a retry may help. `Some(false)`: it moved (to
/// the target or the gap before it), then another window took it; retrying only flashes the target until a grab lasts.
pub fn foreground_held(checks: u32, step: Duration, now: impl Fn() -> ForegroundNow) -> Option<bool> {
    let (mut moved, mut held) = (false, 0);
    for _ in 0..checks * 2 {
        match now() {
            ForegroundNow::Target => held += 1,
            ForegroundNow::Nobody => held = 0,
            ForegroundNow::Other => return moved.then_some(false),
        }
        moved = true;
        if held == checks {
            return Some(true);
        }
        std::thread::sleep(step);
    }
    None
}

#[cfg(test)]
mod tests {
    use std::thread;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use crate::receipt::RefusalCode;

    use super::{CrossAgentForegroundLease, ForegroundLeaseConfig};

    fn unique_lock_path(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        std::env::temp_dir().join(format!("computah-fg-lease-test-{tag}-{}-{nanos}.lock", std::process::id()))
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_held_foreground_is_seen_and_looking_does_not_take_it() -> Result<(), String> {
        let path = unique_lock_path("seen");
        assert!(!super::foreground_is_held(&path));
        let lease = CrossAgentForegroundLease::acquire(&path, Duration::ZERO, "fg-1").map_err(|e| e.message)?;
        assert!(super::foreground_is_held(&path));
        drop(lease);
        assert!(!super::foreground_is_held(&path));
        CrossAgentForegroundLease::acquire(&path, Duration::ZERO, "fg-2").map(drop).map_err(|e| e.message)
    }

    #[test]
    fn foreground_lease_blocks_second_holder_then_grants_after_release() -> Result<(), String> {
        let path = unique_lock_path("contend");
        let cfg_short = ForegroundLeaseConfig { lock_path: path.clone(), wait_ms: 40 };
        let cfg_wait = ForegroundLeaseConfig { lock_path: path.clone(), wait_ms: 2_500 };

        let first = CrossAgentForegroundLease::acquire_with_config(&cfg_short, "fg-1").map_err(|e| e.message)?;

        // Immediate contender times out with ForegroundBusy.
        let busy = CrossAgentForegroundLease::acquire_with_config(&cfg_short, "fg-2");
        assert_eq!(busy.err().and_then(|e| e.refusal), Some(RefusalCode::ForegroundBusy));

        // Release first holder from another thread after 60 ms; queued contender must succeed.
        let releaser = thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            drop(first);
        });
        let second = CrossAgentForegroundLease::acquire_with_config(&cfg_wait, "fg-3").map_err(|e| e.message)?;
        drop(second);
        drop(releaser.join());
        drop(std::fs::remove_file(&path));
        Ok(())
    }
}
