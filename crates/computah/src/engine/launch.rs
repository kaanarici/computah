//! `start { launch_if_closed: true, open_paths: [...] }`: launch a closed, non-blocked app by
//! bundle ID strictly in the background (optionally opening validated document paths), then wait
//! (bounded, shutdown-aware) for it to appear before leasing it.

use std::path::Path;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use crate::driver::DriverError;
use crate::policy::blocked_app_reason;
use crate::protocol::{AppInfo, StartRequest};
use crate::receipt::RefusalCode;

use super::ComputerEngine;
use super::validate::resolve_app;

const LAUNCH_WAIT: Duration = Duration::from_secs(12);
const LAUNCH_POLL: Duration = Duration::from_millis(150);

/// Launchable cross-OS app identifier shape: reverse-DNS bundle ID (`com.apple.TextEdit`),
/// Linux freedesktop `.desktop` stem (`org.mozilla.firefox`, `firefox`, `libreoffice-calc`),
/// Windows executable name (`notepad.exe`), or Windows AUMID (`Microsoft.WindowsNotepad_8wekyb3d8bbwe!App`).
/// Rejects leading flags (`-`), whitespace, path traversal, and shell metacharacters.
fn is_launchable_bundle_id(id: &str) -> bool {
    let dot_ok = !cfg!(target_os = "macos") || id.contains('.');
    !id.is_empty()
        && id.len() <= 255
        && dot_ok
        && !id.contains("..")
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '!'))
}

const BLOCKED_OPEN_EXTS: &[&str] = &[
    "app", "command", "terminal", "workflow", "pkg", "mpkg", "dmg", "scpt", "applescript", "action", "sh", "bat",
    "cmd", "exe", "msi", "ps1", "vbs", "desktop",
];

/// Strip Windows `\\?\` verbatim prefixes from `Path::canonicalize` when standard Win32 paths fit.
fn strip_windows_verbatim_prefix(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    match path.strip_prefix(r"\\?\") {
        Some(rest) if rest.len() < 260 && matches!(rest.as_bytes(), [b'A'..=b'Z' | b'a'..=b'z', b':', ..]) => rest.into(),
        _ => path.into(),
    }
}

/// Validate every document path is absolute, non-executable, exists, and canonicalizes to UTF-8.
fn canonicalize_open_paths(paths: &[String]) -> Result<Vec<String>, DriverError> {
    let mut out = Vec::with_capacity(paths.len());
    for raw in paths {
        let p = Path::new(raw);
        if raw.trim().is_empty() || !p.is_absolute() {
            return Err(DriverError::refused(RefusalCode::InvalidAction, "open_paths entries must be absolute paths"));
        }
        let check_ext = |path: &Path| {
            path.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| BLOCKED_OPEN_EXTS.iter().any(|b| b.eq_ignore_ascii_case(e)))
        };
        let canonical = p.canonicalize().map_err(|err| {
            DriverError::refused(RefusalCode::InvalidAction, format!("open_paths \"{raw}\" unavailable: {err}"))
        })?;
        if check_ext(p) || check_ext(&canonical) {
            return Err(DriverError::refused(
                RefusalCode::BlockedApp,
                format!("open_paths refuses executable or bundle path \"{raw}\""),
            ));
        }
        let utf8 = canonical.into_os_string().into_string().map_err(|_| {
            DriverError::refused(RefusalCode::InvalidAction, format!("open_paths \"{raw}\" is not valid UTF-8"))
        })?;
        out.push(strip_windows_verbatim_prefix(&utf8));
    }
    Ok(out)
}

impl ComputerEngine {
    fn preflight_launch(&self, bundle_id: &str, open_paths: &[String]) -> Result<Vec<String>, DriverError> {
        if self.inner.shutting_down.load(Ordering::Acquire) {
            return Err(DriverError::refused(RefusalCode::LeaseRevoked, "helper is shutting down"));
        }
        if let Some(reason) = blocked_app_reason(bundle_id) {
            return Err(DriverError::refused(RefusalCode::BlockedApp, format!("{bundle_id} is blocked: {reason}")));
        }
        if !is_launchable_bundle_id(bundle_id) {
            return Err(DriverError::refused(
                RefusalCode::InvalidAction,
                format!("\"{bundle_id}\" is not a launchable bundle identifier"),
            ));
        }
        if self.inner.driver.session_security().0 {
            return Err(DriverError::refused(RefusalCode::ScreenLocked, "screen is locked"));
        }
        canonicalize_open_paths(open_paths)
    }

    /// Launch a closed, non-blocked app in the background (with optional `req.open_paths`) and wait
    /// up to 12 s for it to appear.
    pub(super) fn launch_closed_app(
        &self,
        req: &StartRequest,
        not_running: DriverError,
    ) -> Result<AppInfo, DriverError> {
        let Some(bundle_id) = req.app_id.as_deref().filter(|_| req.launch_if_closed || !req.open_paths.is_empty())
        else {
            return Err(not_running);
        };
        if !req.reset_user_stop && self.lock_leases()?.is_user_stopped(&req.session_id, bundle_id) {
            return Err(DriverError::refused(
                RefusalCode::LeaseRevoked,
                format!("user stopped automated control of {bundle_id}; wait for the next user turn"),
            ));
        }
        let canonical_paths = self.preflight_launch(bundle_id, &req.open_paths)?;
        let deadline = Instant::now() + LAUNCH_WAIT;
        if canonical_paths.is_empty() {
            self.inner.driver.launch_app_background(bundle_id, deadline, &self.inner.shutting_down)?;
        } else {
            self.inner.driver.open_documents_background(
                bundle_id,
                &canonical_paths,
                deadline,
                &self.inner.shutting_down,
            )?;
        }
        let ids: Vec<String> =
            std::iter::once(bundle_id.to_string()).chain(self.inner.driver.launched_app_aliases(bundle_id)).collect();
        loop {
            if self.inner.shutting_down.load(Ordering::Acquire) {
                return Err(DriverError::refused(RefusalCode::LeaseRevoked, "helper is shutting down"));
            }
            if let Ok(apps) = self.inner.driver.list_apps()
                && let Some(app) = ids.iter().find_map(|id| resolve_app(&apps, Some(id), None).ok())
            {
                if self.inner.shutting_down.load(Ordering::Acquire) {
                    return Err(DriverError::refused(RefusalCode::LeaseRevoked, "helper is shutting down"));
                }
                return Ok(app);
            }
            if Instant::now() >= deadline {
                return Err(DriverError::new(format!(
                    "launched {bundle_id} in the background but it did not appear within {} s",
                    LAUNCH_WAIT.as_secs()
                )));
            }
            thread::sleep(LAUNCH_POLL.min(deadline.saturating_duration_since(Instant::now())));
        }
    }

    /// Open `req.open_paths` in an already-running, leased app without activating it. On macOS an app often runs with
    /// no window at all; a launch then asks it to reopen, as clicking its Dock icon does, and it shows one.
    pub(super) fn open_paths_in_running_app(&self, req: &StartRequest, app: &AppInfo) -> Result<(), DriverError> {
        if req.open_paths.is_empty() {
            if cfg!(target_os = "macos")
                && req.launch_if_closed
                && !self.inner.driver.list_windows(Some(app.pid))?.iter().any(|win| win.pid == app.pid && win.selectable)
            {
                let bundle_id = super::validate::strip_pid_suffix(&app.app_id);
                self.preflight_launch(bundle_id, &[])?;
                let deadline = Instant::now() + LAUNCH_WAIT;
                self.inner.driver.launch_app_background(bundle_id, deadline, &self.inner.shutting_down)?;
            }
            return Ok(());
        }
        let bundle_id = super::validate::strip_pid_suffix(&app.app_id);
        let canonical_paths = self.preflight_launch(bundle_id, &req.open_paths)?;
        let deadline = Instant::now() + LAUNCH_WAIT;
        self.inner.driver.open_documents_background(bundle_id, &canonical_paths, deadline, &self.inner.shutting_down)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{canonicalize_open_paths, is_launchable_bundle_id, strip_windows_verbatim_prefix};
    use crate::receipt::RefusalCode;

    #[test]
    fn canonicalize_open_paths_validates_and_rejects_relative_missing_or_executable() {
        assert_eq!(canonicalize_open_paths(&[]), Ok(Vec::new()));
        assert_eq!(
            canonicalize_open_paths(&["relative.txt".to_string()]).err().and_then(|e| e.refusal),
            Some(RefusalCode::InvalidAction)
        );
        assert_eq!(
            canonicalize_open_paths(&["/tmp/computah-definitely-missing-doc-987654.txt".to_string()])
                .err()
                .and_then(|e| e.refusal),
            Some(RefusalCode::InvalidAction)
        );
        // Not the source folder: a cross-built test runs on machines that do not have it.
        let folder = std::env::temp_dir().to_string_lossy().into_owned();
        assert!(
            canonicalize_open_paths(&[folder])
                .is_ok_and(|paths| paths.len() == 1 && Path::new(&paths[0]).is_absolute())
        );
    }

    #[test]
    fn strip_windows_verbatim_prefix_normalizes_drive_and_unc_paths() {
        assert_eq!(strip_windows_verbatim_prefix(r"\\?\C:\Users\doc.ods"), r"C:\Users\doc.ods");
        assert_eq!(strip_windows_verbatim_prefix(r"\\?\UNC\srv\share\doc.ods"), r"\\srv\share\doc.ods");
        assert_eq!(strip_windows_verbatim_prefix("/tmp/doc.ods"), "/tmp/doc.ods");
        let long = format!(r"\\?\C:\{}", "a".repeat(260));
        assert_eq!(strip_windows_verbatim_prefix(&long), long);
        assert!(is_launchable_bundle_id("com.example.App"));
        assert!(is_launchable_bundle_id("Microsoft.WindowsNotepad_8wekyb3d8bbwe!App"));
        assert!(!is_launchable_bundle_id("-flag"));
        assert!(!is_launchable_bundle_id("bad;cmd"));
    }
}
