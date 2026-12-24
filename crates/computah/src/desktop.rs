//! Whole-desktop observations. Only native semantic actions on pinned shell items are allowed.
use crate::driver::DriverError;
use crate::protocol::{CapturedImage, DisplayInfo, Rect};
use crate::receipt::RefusalCode;
use serde::{Deserialize, Serialize};

#[derive(Default, Deserialize)]
pub struct DesktopRequest {
    #[serde(default)]
    pub screenshot: bool,
    pub target: Option<Item>,
    pub lease_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub pid: u32,
    pub owner: String,
    pub kind: String,
    pub role: String,
    pub label: String,
    pub bounds: Option<Rect>,
    pub action: Option<String>,
    pub anchor: String,
}

#[derive(Default, Serialize)]
pub struct Desktop {
    pub displays: Vec<DisplayInfo>,
    pub items: Vec<Item>,
    pub screenshot: Option<CapturedImage>,
    pub evidence: Option<String>,
}

pub(crate) fn extent(displays: &[DisplayInfo]) -> Result<Rect, DriverError> {
    let area = displays
        .iter()
        .map(|d| d.bounds)
        .reduce(|a, b| {
            let x = a.x.min(b.x);
            let y = a.y.min(b.y);
            Rect {
                x,
                y,
                width: (a.x + a.width).max(b.x + b.width) - x,
                height: (a.y + a.height).max(b.y + b.height) - y,
            }
        })
        .ok_or_else(|| DriverError::new("No connected displays"))?;
    if !(1.0..=32768.0).contains(&area.width)
        || !(1.0..=32768.0).contains(&area.height)
        || area.width * area.height > 64_000_000.0
    {
        return Err(DriverError::new("Desktop extent exceeds capture limits"));
    }
    Ok(area)
}

pub(crate) fn stale() -> DriverError {
    DriverError::refused(RefusalCode::StaleElement, "Desktop item changed or is read-only. Read the desktop again.")
}

impl Item {
    pub(crate) fn actionable(&self) -> bool {
        self.action.is_some()
            && matches!(self.kind.as_str(), "dock" | "desktop" | "extra" | "notification" | "taskbar" | "tray")
            && !self.label.is_empty()
            && !self.label.contains("[redacted card]")
            && !crate::policy::is_password_node(&self.role, false)
            && !sensitive(&self.label)
    }
}

pub(crate) fn sensitive(label: &str) -> bool {
    let lower = label.to_lowercase();
    crate::policy::is_sensitive_field_label(label)
        || [
            "password",
            "passcode",
            "sign in",
            "log in",
            "authentication",
            "verify your",
            "permission",
            "authorize",
            "verification code",
            "approve",
            "allow access",
            "touch id",
            "passkey",
        ]
        .iter()
        .any(|s| lower.contains(s))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn includes_left_and_upper_monitors() -> Result<(), DriverError> {
        let display = |x, y| {
            let bounds = Rect { x, y, width: 800., height: 600. };
            DisplayInfo { display_id: 1, bounds, visible_bounds: bounds, scale: 1., is_main: false }
        };
        assert_eq!(
            extent(&[display(0., 0.), display(-800., -200.), display(300., -600.)])?,
            Rect { x: -800., y: -600., width: 1900., height: 1200. }
        );
        assert!(extent(&[]).is_err());
        Ok(())
    }

    #[test]
    fn dialog_and_auth_never_actionable() {
        let mut item = Item {
            pid: 1,
            owner: "Shell".into(),
            kind: "dialog".into(),
            role: "button".into(),
            label: "OK".into(),
            bounds: None,
            action: Some("press".into()),
            anchor: String::new(),
        };
        assert!(!item.actionable());
        for kind in ["dock", "taskbar", "tray", "notification", "extra", "desktop"] {
            item.kind = kind.into();
            item.label = "Editor".into();
            assert!(item.actionable());
            assert_eq!(title_matches(&item, "Document - Editor"), matches!(kind, "desktop" | "taskbar"));
            assert!(!title_matches(&item, "Editor Plus"));
            item.label = "Approve sign in".into();
            assert!(!item.actionable());
        }
    }
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn windows_kind(class: &str, exe: &str) -> Option<&'static str> {
    let exe = exe.to_ascii_lowercase();
    match class {
        "#32770" => Some("dialog"),
        "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" if exe.ends_with(r"\explorer.exe") => Some("taskbar"),
        "NotifyIconOverflowWindow" | "TopLevelWindowForOverflowXamlIsland" if exe.ends_with(r"\explorer.exe") => {
            Some("tray")
        }
        "Progman" | "WorkerW" if exe.ends_with(r"\explorer.exe") => Some("desktop"),
        "Windows.UI.Core.CoreWindow" | "Windows.UI.Composition.DesktopWindowContentBridge"
            if exe.ends_with(r"\shellexperiencehost.exe") =>
        {
            Some("notification")
        }
        _ => None,
    }
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn linux_kind(role: &str, exe: &str) -> Option<&'static str> {
    if matches!(role, "dialog" | "alert" | "file chooser") {
        return Some("dialog");
    }
    match exe.rsplit('/').next()? {
        "xfce4-notifyd" | "notification-daemon" | "dunst" | "mate-notification-daemon" => Some("notification"),
        "xfdesktop" | "nemo-desktop" | "caja-desktop" => Some("desktop"),
        "gnome-shell" | "plasmashell" | "xfce4-panel" | "mate-panel" | "lxpanel" | "tint2" => Some(match role {
            "notification" => "notification",
            "desktop frame" => "desktop",
            "status bar" => "tray",
            _ => "taskbar",
        }),
        _ => None,
    }
}

#[cfg(any(target_os = "linux", target_os = "windows", test))]
pub(crate) fn title_matches(item: &Item, title: &str) -> bool {
    matches!(item.kind.as_str(), "desktop" | "taskbar")
        && !item.label.trim().is_empty()
        && title.split(" - ").any(|part| part.eq_ignore_ascii_case(&item.label))
}

#[cfg(test)]
mod classification {
    use super::*;
    #[test]
    fn windows_shell_classes_require_their_owner() {
        let explorer = r"C:\Windows\Explorer.EXE";
        assert_eq!(windows_kind("Shell_SecondaryTrayWnd", explorer), Some("taskbar"));
        assert_eq!(windows_kind("NotifyIconOverflowWindow", explorer), Some("tray"));
        assert_eq!(windows_kind("WorkerW", explorer), Some("desktop"));
        assert_eq!(windows_kind("#32770", explorer), Some("dialog"));
        assert_eq!(windows_kind("Shell_TrayWnd", r"C:\Viewer.exe"), None);
        assert_eq!(
            windows_kind("Windows.UI.Core.CoreWindow", r"C:\Windows\ShellExperienceHost.exe"),
            Some("notification")
        );
    }
    #[test]
    fn linux_modal_takes_priority_over_shell() {
        assert_eq!(linux_kind("dialog", "/usr/bin/gnome-shell"), Some("dialog"));
        assert_eq!(linux_kind("notification", "/usr/bin/gnome-shell"), Some("notification"));
        assert_eq!(linux_kind("panel", "/usr/bin/xfce4-panel"), Some("taskbar"));
        assert_eq!(linux_kind("status bar", "/usr/bin/plasmashell"), Some("tray"));
        assert_eq!(linux_kind("frame", "/usr/bin/xfdesktop"), Some("desktop"));
        assert_eq!(linux_kind("panel", "/usr/bin/editor"), None);
    }
}
