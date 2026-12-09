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
    pub idle_exit_secs: Option<u64>,
    pub home_dir: Option<PathBuf>,
    pub xdg_state_home: Option<PathBuf>,
    pub local_app_data: Option<PathBuf>,
    pub user_profile: Option<PathBuf>,
    pub linux: LinuxEnvSnapshot,
}

impl StartupEnv {
    /// Capture process environment variables in one single startup boundary function.
    ///
    /// Does NOT read spoofable test flags (`LUMEN_XVFB`, `LUMEN_WESTON_HEADLESS`,
    /// `LUMEN_XCOMPOSITE`, `LUMEN_LIBEI`, or `LUMEN_COMPUTER_DISCLAIMED`).
    #[must_use]
    #[allow(clippy::disallowed_methods, reason = "single startup environment boundary")]
    pub fn capture() -> Self {
        let display = std::env::var("DISPLAY").ok();
        let wayland_display = std::env::var("WAYLAND_DISPLAY").ok();
        let xdg_session_type = std::env::var("XDG_SESSION_TYPE").ok();
        let xdg_current_desktop = std::env::var("XDG_CURRENT_DESKTOP").ok();
        let at_spi_bus_address = std::env::var("AT_SPI_BUS_ADDRESS").ok();

        let journal_dir =
            std::env::var("LUMEN_COMPUTER_JOURNAL_DIR").ok().filter(|s| !s.trim().is_empty()).map(PathBuf::from);
        let foreground_lock_path =
            std::env::var("LUMEN_COMPUTER_FOREGROUND_LOCK").ok().filter(|s| !s.trim().is_empty()).map(PathBuf::from);
        let foreground_lock_wait_ms =
            std::env::var("LUMEN_COMPUTER_FOREGROUND_WAIT_MS").ok().and_then(|s| s.parse::<u64>().ok());
        let idle_exit_secs = std::env::var("LUMEN_COMPUTER_IDLE_EXIT_SECS").ok().and_then(|s| s.parse::<u64>().ok());
        let home_dir = std::env::var("HOME").ok().filter(|s| !s.trim().is_empty()).map(PathBuf::from);
        let xdg_state_home = std::env::var("XDG_STATE_HOME").ok().filter(|s| !s.trim().is_empty()).map(PathBuf::from);
        let local_app_data = std::env::var("LOCALAPPDATA").ok().filter(|s| !s.trim().is_empty()).map(PathBuf::from);
        let user_profile = std::env::var("USERPROFILE").ok().filter(|s| !s.trim().is_empty()).map(PathBuf::from);

        Self {
            journal_dir,
            foreground_lock_path,
            foreground_lock_wait_ms,
            idle_exit_secs,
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
                is_xvfb: false,
                is_weston_headless: false,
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
            return home.join("Library").join("Application Support").join("Lumen").join("computer-journal");
        }
        #[cfg(target_os = "linux")]
        {
            if let Some(xdg) = &self.xdg_state_home {
                return xdg.join("lumen").join("computer-journal");
            }
            if let Some(home) = &self.home_dir {
                return home.join(".local").join("state").join("lumen").join("computer-journal");
            }
        }
        #[cfg(target_os = "windows")]
        {
            if let Some(local) = &self.local_app_data {
                return local.join("Lumen").join("computer-journal");
            }
            if let Some(profile) = &self.user_profile {
                return profile.join("AppData").join("Local").join("Lumen").join("computer-journal");
            }
        }
        std::env::temp_dir().join("lumen-computer-journal")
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
            return home.join("Library").join("Application Support").join("Lumen").join("computer-foreground.lock");
        }
        #[cfg(target_os = "linux")]
        {
            if let Some(xdg) = &self.xdg_state_home {
                return xdg.join("lumen").join("computer-foreground.lock");
            }
            if let Some(home) = &self.home_dir {
                return home.join(".local").join("state").join("lumen").join("computer-foreground.lock");
            }
        }
        #[cfg(target_os = "windows")]
        {
            if let Some(local) = &self.local_app_data {
                return local.join("Lumen").join("computer-foreground.lock");
            }
            if let Some(profile) = &self.user_profile {
                return profile.join("AppData").join("Local").join("Lumen").join("computer-foreground.lock");
            }
        }
        std::env::temp_dir().join("lumen-computer-foreground.lock")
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
        compile_error!("unsupported target OS for lumen-computer")
    }
}
