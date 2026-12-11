//! `start { launch_if_closed: true }`: launch a closed, non-blocked app by bundle ID strictly in
//! the background, then wait (bounded, shutdown-aware) for it to appear before leasing it.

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
    let dot_ok = cfg!(target_os = "linux") || id.contains('.');
    !id.is_empty()
        && id.len() <= 255
        && dot_ok
        && !id.contains("..")
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '!'))
}

impl ComputerEngine {
    /// Resolve a not-running `req.app_id` by launching it in the background. Shutdown, screen lock,
    /// user-stop, blocked-app, and ID checks all run BEFORE spawning; one 4 s deadline bounds both
    /// the spawn itself and app discovery.
    pub(super) fn launch_closed_app(
        &self,
        req: &StartRequest,
        not_running: DriverError,
    ) -> Result<AppInfo, DriverError> {
        let Some(bundle_id) = req.app_id.as_deref().filter(|_| req.launch_if_closed) else {
            return Err(not_running);
        };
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
        if !req.reset_user_stop && self.lock_leases()?.is_user_stopped(&req.session_id, bundle_id) {
            return Err(DriverError::refused(
                RefusalCode::LeaseRevoked,
                format!("user stopped automated control of {bundle_id}; wait for the next user turn"),
            ));
        }
        let deadline = Instant::now() + LAUNCH_WAIT;
        self.inner.driver.launch_app_background(bundle_id, deadline, &self.inner.shutting_down)?;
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
            let remaining = deadline.saturating_duration_since(Instant::now());
            thread::sleep(LAUNCH_POLL.min(remaining));
        }
    }
}
