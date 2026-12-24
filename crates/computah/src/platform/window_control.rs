//! Windows and X11 have no universal graceful application quit. Ask each original
//! document window once, in order. Never close a dialog that appears in response.
use crate::protocol::WindowOperation;
use crate::receipt::{ActionEffect, ReadbackEvidence};
use std::time::{Duration, Instant};

#[cfg(any(target_os = "windows", test))]
pub(super) fn windows_activates(op: &WindowOperation) -> bool {
    matches!(op, WindowOperation::Raise | WindowOperation::Restore | WindowOperation::Maximize)
}

// ApplicationFrameHost groups unrelated apps under one process. Its own PID
// is never a valid quit target, even when the caller supplied a window ID.
#[cfg(any(target_os = "windows", test))]
pub(super) fn windows_app_pid(
    frame_pid: u32,
    shared_host: bool,
    expected_title: &str,
    frame_title: &str,
    core_pid: Option<u32>,
) -> Option<u32> {
    if shared_host {
        core_pid.filter(|&pid| pid != frame_pid && !expected_title.is_empty() && expected_title == frame_title)
    } else {
        Some(frame_pid)
    }
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn x11_needs_foreground(op: &WindowOperation, private_display: bool) -> bool {
    !private_display && matches!(op, WindowOperation::Raise | WindowOperation::Restore)
}

pub(super) fn close_windows(
    window_id: u64,
    targets: &[u64],
    request: impl Fn(u64) -> Result<(), ActionEffect>,
    closed: impl Fn(u64) -> bool,
    exited: Option<&dyn Fn() -> bool>,
) -> ActionEffect {
    let deadline = Instant::now() + Duration::from_millis(1800);
    let confirmed = |state: &str| {
        ActionEffect::confirmed_one(ReadbackEvidence::WindowStateChanged { window_id, state: state.to_owned() })
    };
    let pending = || ActionEffect::unverifiable("check for a save prompt or remaining windows before retrying");
    let wait = |done: &dyn Fn() -> bool| {
        while !done() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        true
    };
    for (index, &target) in targets.iter().enumerate() {
        if index > 0 && closed(target) {
            continue;
        }
        if let Err(effect) = request(target) {
            return if index == 0 { effect } else { pending() };
        }
        if !wait(&|| closed(target)) {
            return pending();
        }
    }
    match exited {
        None => confirmed("closed"),
        Some(done) if wait(done) => confirmed("quit"),
        Some(_) => ActionEffect::unverifiable("every window closed, but the app is still shutting down. Wait before opening it again"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::receipt::RefusalCode;
    use std::cell::RefCell;

    #[test]
    fn windows_shared_host_never_targets_a_sibling_or_the_frame_process() {
        assert_eq!(windows_app_pid(17, false, "Editor", "Doc", None), Some(17));
        assert_eq!(windows_app_pid(17, true, "Editor", "Other", Some(23)), None);
        assert_eq!(windows_app_pid(17, true, "Editor", "Editor", None), None);
        assert_eq!(windows_app_pid(17, true, "Editor", "Editor", Some(17)), None);
        assert_eq!(windows_app_pid(17, true, "Editor", "Editor", Some(23)), Some(23));
    }

    #[test]
    fn windows_requires_foreground_for_activating_show_commands() {
        use WindowOperation::*;
        for op in [Minimize, Hide, Show, Close, Quit] {
            assert!(!windows_activates(&op));
        }
        for op in [Raise, Restore, Maximize] {
            assert!(windows_activates(&op));
        }
    }

    #[test]
    fn x11_only_allows_activation_on_a_private_background_display() {
        use WindowOperation::*;
        for op in [Minimize, Hide, Show, Maximize, Close, Quit] {
            assert!(!x11_needs_foreground(&op, false));
        }
        for op in [Raise, Restore] {
            assert!(x11_needs_foreground(&op, false));
            assert!(!x11_needs_foreground(&op, true));
        }
    }

    #[test]
    fn quit_stops_at_dialog_and_does_not_close_later_documents() {
        let sent = RefCell::new(Vec::new());
        let effect = close_windows(
            1,
            &[1, 2, 3],
            |id| {
                sent.borrow_mut().push(id);
                if id == 2 { Err(ActionEffect::refused(RefusalCode::CoveredTarget, "dialog")) } else { Ok(()) }
            },
            |id| id == 1,
            Some(&|| false),
        );
        assert_eq!(sent.into_inner(), [1, 2]);
        assert!(matches!(effect, ActionEffect::Unverifiable { .. }));
    }

    #[test]
    fn quit_requires_exit_even_after_all_windows_are_destroyed() {
        let effect = close_windows(1, &[1], |_| Ok(()), |_| true, Some(&|| false));
        assert!(matches!(effect, ActionEffect::Unverifiable { .. }));
        let effect = close_windows(1, &[1], |_| Ok(()), |_| true, Some(&|| true));
        assert!(matches!(effect, ActionEffect::Confirmed { .. }));
    }
}
