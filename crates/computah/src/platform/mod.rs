//! Platform driver selection and single-boundary startup environment snapshot.

pub mod foreground_lease;
pub mod planner;
pub mod png;

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(target_os = "linux")]
pub mod linux;

use std::path::PathBuf;
use std::sync::Arc;

use crate::driver::SurfaceDriver;
use crate::platform::foreground_lease::{DEFAULT_FOREGROUND_LOCK_WAIT_MS, ForegroundLeaseConfig};
use crate::platform::planner::LinuxEnvSnapshot;

/// Startup environment values read exactly once at the helper entry boundary.
#[derive(Debug, Clone, Default)]
pub struct StartupEnv {
    pub journal_dir: Option<PathBuf>,
    pub foreground_lock_path: Option<PathBuf>,
    pub foreground_lock_wait_ms: Option<u64>,
    pub ocr_timeout_ms: Option<u64>,
    pub idle_exit_secs: Option<u64>,
    pub shared_daemon_disabled: bool,
    pub agent_cursor: bool,
    pub home_dir: Option<PathBuf>,
    pub xdg_state_home: Option<PathBuf>,
    pub local_app_data: Option<PathBuf>,
    pub user_profile: Option<PathBuf>,
    pub linux: LinuxEnvSnapshot,
}

impl StartupEnv {
    /// Capture process environment variables in one single startup boundary function.
    ///
    /// Does NOT read spoofable test flags.
    #[must_use]
    #[allow(clippy::disallowed_methods, reason = "single startup environment boundary")]
    pub fn capture() -> Self {
        let display = std::env::var("DISPLAY").ok();
        let wayland_display = std::env::var("WAYLAND_DISPLAY").ok();
        let xdg_session_type = std::env::var("XDG_SESSION_TYPE").ok();
        let xdg_current_desktop = std::env::var("XDG_CURRENT_DESKTOP").ok();
        let at_spi_bus_address = std::env::var("AT_SPI_BUS_ADDRESS").ok();

        let non_empty = |key: &str| std::env::var(key).ok().filter(|s| !s.trim().is_empty());
        let journal_dir = non_empty("COMPUTAH_JOURNAL_DIR").map(PathBuf::from);
        let foreground_lock_path = non_empty("COMPUTAH_FOREGROUND_LOCK").map(PathBuf::from);
        let foreground_lock_wait_ms = non_empty("COMPUTAH_FOREGROUND_WAIT_MS").and_then(|s| s.parse::<u64>().ok());
        let ocr_timeout_ms = non_empty("COMPUTAH_OCR_TIMEOUT_MS").and_then(|s| s.parse::<u64>().ok());
        let idle_exit_secs = non_empty("COMPUTAH_IDLE_EXIT_SECS").and_then(|s| s.parse::<u64>().ok());
        let shared_daemon_disabled = non_empty("COMPUTAH_SHARED_DAEMON").as_deref() == Some("0");
        let agent_cursor = non_empty("COMPUTAH_AGENT_CURSOR")
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
        let enable_screen_reader = non_empty("COMPUTAH_LINUX_SCREEN_READER").as_deref() == Some("1");
        let owned_virtual = non_empty("COMPUTAH_XVFB_PRIVATE").as_deref() == Some("1");
        let home_dir = std::env::var("HOME").ok().filter(|s| !s.trim().is_empty()).map(PathBuf::from);
        let xdg_state_home = std::env::var("XDG_STATE_HOME").ok().filter(|s| !s.trim().is_empty()).map(PathBuf::from);
        let local_app_data = std::env::var("LOCALAPPDATA").ok().filter(|s| !s.trim().is_empty()).map(PathBuf::from);
        let user_profile = std::env::var("USERPROFILE").ok().filter(|s| !s.trim().is_empty()).map(PathBuf::from);

        Self {
            journal_dir,
            foreground_lock_path,
            foreground_lock_wait_ms,
            ocr_timeout_ms,
            idle_exit_secs,
            shared_daemon_disabled,
            agent_cursor,
            home_dir,
            xdg_state_home,
            local_app_data,
            user_profile,
            linux: LinuxEnvSnapshot {
                display,
                wayland_display,
                xdg_session_type,
                xdg_current_desktop,
                at_spi_bus_address,
                enable_screen_reader,
                is_xvfb: false,
                is_weston_headless: false,
                owned_virtual,
                has_xcomposite: false,
                has_libei: false,
                has_remote_desktop_portal: false,
                has_screencast_portal: false,
            },
        }
    }

    /// Resolve a real persistent OS state directory for the crash-safe write-ahead journal.
    #[must_use]
    pub fn resolve_journal_dir(&self) -> PathBuf {
        if let Some(dir) = &self.journal_dir {
            return dir.clone();
        }
        #[cfg(target_os = "macos")]
        if let Some(home) = &self.home_dir {
            return home.join("Library").join("Application Support").join("Computah").join("journal");
        }
        #[cfg(target_os = "linux")]
        {
            if let Some(xdg) = &self.xdg_state_home {
                return xdg.join("computah").join("journal");
            }
            if let Some(home) = &self.home_dir {
                return home.join(".local").join("state").join("computah").join("journal");
            }
        }
        #[cfg(target_os = "windows")]
        {
            if let Some(local) = &self.local_app_data {
                return local.join("Computah").join("journal");
            }
            if let Some(profile) = &self.user_profile {
                return profile.join("AppData").join("Local").join("Computah").join("journal");
            }
        }
        std::env::temp_dir().join("computah-journal")
    }

    /// Resolve the shared user-scoped OS lockfile path for cross-agent foreground coordination.
    #[must_use]
    pub fn foreground_lease_config(&self) -> ForegroundLeaseConfig {
        let lock_path = if let Some(path) = &self.foreground_lock_path {
            path.clone()
        } else {
            self.default_foreground_lock_path()
        };
        ForegroundLeaseConfig {
            lock_path,
            wait_ms: self.foreground_lock_wait_ms.unwrap_or(DEFAULT_FOREGROUND_LOCK_WAIT_MS),
        }
    }

    fn default_foreground_lock_path(&self) -> PathBuf {
        #[cfg(target_os = "macos")]
        if let Some(home) = &self.home_dir {
            return home.join("Library").join("Application Support").join("Computah").join("foreground.lock");
        }
        #[cfg(target_os = "linux")]
        {
            if let Some(xdg) = &self.xdg_state_home {
                return xdg.join("computah").join("foreground.lock");
            }
            if let Some(home) = &self.home_dir {
                return home.join(".local").join("state").join("computah").join("foreground.lock");
            }
        }
        #[cfg(target_os = "windows")]
        {
            if let Some(local) = &self.local_app_data {
                return local.join("Computah").join("foreground.lock");
            }
            if let Some(profile) = &self.user_profile {
                return profile.join("AppData").join("Local").join("Computah").join("foreground.lock");
            }
        }
        std::env::temp_dir().join("computah-foreground.lock")
    }
}

/// Instantiate the native `SurfaceDriver` for the current target operating system.
#[must_use]
pub fn create_native_driver(env: &StartupEnv) -> Arc<dyn SurfaceDriver> {
    #[cfg(target_os = "macos")]
    {
        Arc::new(macos::MacOsDriver::new(env))
    }
    #[cfg(target_os = "windows")]
    {
        Arc::new(windows::WindowsDriver::new(env))
    }
    #[cfg(target_os = "linux")]
    {
        Arc::new(linux::LinuxDriver::new(env))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        compile_error!("unsupported target OS for computah")
    }
}
