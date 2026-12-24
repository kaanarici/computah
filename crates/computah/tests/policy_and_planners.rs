//! Tests for security policy and portable Windows 11 / Linux cross-OS planners.

mod common;

use computah::platform::planner::{
    LinuxCaptureMethod, LinuxDispatchPlan, LinuxDisplayBackend, LinuxEnvSnapshot, LinuxSurfaceIdentity,
    VirtualCompositor, WgcCaptureDecision, WindowsDispatchPlan, WindowsTargetMeta, classify_linux_backend,
    compute_downscale_dimensions, compute_scale_factors, is_windows_background_postable_key, plan_linux_action,
    plan_linux_capture, plan_windows_action, plan_windows_capture,
};
use computah::policy::{
    PlatformOs, blocked_app_reason, is_clipboard_key_chord_for_platform, is_password_node, is_sensitive_field_label,
    normalize_key_chord, refused_key_chord_for_platform, refused_key_chord_in_mode_for_platform,
};
use computah::{ActionKind, ActionTarget, DeliveryMode, ElementTarget, MouseButton, Rect, RefusalCode};

use common::{click, win_meta};

#[test]
fn policy_blocks_sensitive_apps_chords_and_strips_bidi_spoofing() {
    // Safety floor: computah itself, password managers, and OS auth/lock prompts stay hard-blocked.
    assert!(blocked_app_reason("computah").is_some());
    assert!(blocked_app_reason("computah-driver").is_some());
    assert!(blocked_app_reason("com.1password.1password").is_some());
    assert!(blocked_app_reason("com.keepersecurity.keeper").is_some());
    assert!(blocked_app_reason("com.siber.roboform").is_some());
    assert!(blocked_app_reason("com.hicknhacksoftware.macpass").is_some());
    assert!(blocked_app_reason("enpass").is_some());
    assert!(blocked_app_reason("kwalletmanager6").is_some());
    assert!(blocked_app_reason("org.kde.kwalletmanager").is_some());
    assert!(blocked_app_reason("polkit-mate-authentication-agent-1").is_some());
    assert!(blocked_app_reason("lxpolkit").is_some());
    assert!(blocked_app_reason("com.apple.SecurityAgent").is_some());
    assert!(blocked_app_reason("com.apple.keychainaccess").is_some());
    // Passphrase prompts (GnuPG pinentry, GNOME gcr, ssh-askpass) are blocked like password managers.
    for prompt in [
        "pinentry",
        "pinentry-gnome3",
        "pinentry-gtk-2",
        "pinentry-qt",
        "org.gpgtools.pinentry-mac",
        "gcr-prompter",
        "gcr4-ssh-askpass",
        "ssh-askpass",
        "gnome-ssh-askpass",
        "ksshaskpass",
        "lxqt-openssh-askpass",
    ] {
        assert!(blocked_app_reason(prompt).is_some(), "{prompt} must be blocked");
    }
    // Normal apps (including System Settings, browsers, editors, terminals) are NOT hard-blocked.
    assert!(blocked_app_reason("com.apple.SystemSettings").is_none());
    for pane in [
        "com.apple.settings.PrivacySecurity.extension",
        "com.apple.Touch-ID-Settings.extension",
        "com.apple.Passwords-Settings.extension",
        "com.apple.Users-Groups-Settings.extension",
        "com.apple.systempreferences.AppleIDSettings",
        "com.apple.Profiles-Settings.extension",
    ] {
        assert!(computah::policy::blocked_settings_pane(pane).is_some(), "{pane} must stay with the user");
    }
    assert!(computah::policy::blocked_settings_pane("com.apple.Sound-Settings.extension").is_none());
    assert!(blocked_app_reason("com.google.Chrome").is_none());
    assert!(blocked_app_reason("com.apple.Safari").is_none());
    assert!(blocked_app_reason("com.apple.Terminal").is_none());
    assert!(blocked_app_reason("com.microsoft.VSCode").is_none());
    assert!(blocked_app_reason("com.apple.Notes").is_none());

    assert_eq!(normalize_key_chord("Super_L + Shift_L + a").ok().as_deref(), Some("shift+cmd+a"));
    assert!(refused_key_chord_for_platform("Control+Super_L+q", PlatformOs::MacOs).is_some());
    assert!(refused_key_chord_for_platform("Ctrl+Alt+Delete", PlatformOs::current()).is_some());
    assert!(refused_key_chord_for_platform("Super_L+q", PlatformOs::MacOs).is_none());
    assert!(refused_key_chord_for_platform("Alt+F4", PlatformOs::Windows).is_none());
    assert!(refused_key_chord_for_platform("Super_L+k", PlatformOs::MacOs).is_none());
    assert!(refused_key_chord_for_platform("Super_L+backspace", PlatformOs::MacOs).is_none());
    // Per-OS chord tables: macOS keeps cmd+l for browser address bars; Windows/Linux block win+l/super+l/alt+tab.
    assert!(refused_key_chord_for_platform("cmd+l", PlatformOs::MacOs).is_none());
    assert!(refused_key_chord_for_platform("cmd+tab", PlatformOs::MacOs).is_some());
    assert!(refused_key_chord_for_platform("win+l", PlatformOs::Windows).is_some());
    assert!(refused_key_chord_for_platform("alt+tab", PlatformOs::Windows).is_some());
    assert!(refused_key_chord_for_platform("ctrl+shift+escape", PlatformOs::Windows).is_some());
    assert!(refused_key_chord_for_platform("win+r", PlatformOs::Windows).is_some());
    assert!(refused_key_chord_for_platform("win+d", PlatformOs::Windows).is_some());
    assert!(refused_key_chord_for_platform("win+x", PlatformOs::Windows).is_some());
    assert!(!is_clipboard_key_chord_for_platform("win+x", false));
    assert!(is_clipboard_key_chord_for_platform("cmd+v", true));
    assert!(!is_clipboard_key_chord_for_platform("ctrl+c", true));
    for chord in ["ctrl+c", "ctrl+v", "shift+ctrl+v", "ctrl+x"] {
        assert!(is_clipboard_key_chord_for_platform(chord, false), "{chord}");
    }
    assert!(!is_clipboard_key_chord_for_platform("ctrl+a", false));
    assert!(refused_key_chord_for_platform("super+l", PlatformOs::Linux).is_some());
    assert!(refused_key_chord_for_platform("alt+tab", PlatformOs::Linux).is_some());
    assert!(refused_key_chord_for_platform("ctrl+alt+backspace", PlatformOs::Linux).is_some());
    assert!(refused_key_chord_for_platform("ctrl+alt+l", PlatformOs::Linux).is_some());
    // Clipboard chords are refused in background mode, allowed in explicit foreground mode.
    assert!(refused_key_chord_in_mode_for_platform("Command+V", DeliveryMode::Background, PlatformOs::MacOs).is_some());
    assert!(refused_key_chord_in_mode_for_platform("Command+V", DeliveryMode::Foreground, PlatformOs::MacOs).is_none());
    assert!(refused_key_chord_in_mode_for_platform("Ctrl+V", DeliveryMode::Background, PlatformOs::Windows).is_some());
    assert!(refused_key_chord_in_mode_for_platform("Ctrl+V", DeliveryMode::Foreground, PlatformOs::Windows).is_none());
    assert!(refused_key_chord_in_mode_for_platform("Ctrl+C", DeliveryMode::Background, PlatformOs::MacOs).is_none());
    assert!(refused_key_chord_in_mode_for_platform("Ctrl+C", DeliveryMode::Background, PlatformOs::Linux).is_some());

    assert!(is_password_node("AXSecureTextField", false));
    assert!(is_password_node("AXTextField", true));
    assert!(!is_password_node("AXTextField", false));
    assert!(is_sensitive_field_label("One-Time Code"));
    assert!(is_sensitive_field_label("Credit Card Number"));
    assert!(is_sensitive_field_label("Passwort"));
    assert!(is_sensitive_field_label("Mot de passe"));
    assert!(is_sensitive_field_label("Contraseña"));
    assert!(is_sensitive_field_label("Seed phrase"));
    // Cyrillic 'а' homoglyph in "Pаssword"
    assert!(is_sensitive_field_label("P\u{0430}ssword"));
    assert!(!is_sensitive_field_label("Search query"));
    assert!(!is_sensitive_field_label("Submit"));
    // "pin" is sensitive only as a PIN-code field, never as a pin/unpin control.
    for benign in ["Pin", "Map Pin", "Pin to top", "Pin message", "Unpin tab", "Drop pin"] {
        assert!(!is_sensitive_field_label(benign), "{benign:?} must not be sensitive");
    }
    for pin in [
        "PIN code",
        "Enter PIN",
        "Card PIN",
        "Security PIN",
        "4-digit PIN",
        "ATM PIN",
        "Verification PIN",
        "PIN number",
    ] {
        assert!(is_sensitive_field_label(pin), "{pin:?} must stay sensitive");
    }
}

fn menu() -> ActionKind {
    ActionKind::InvokeMenu {
        target: ElementTarget { element_id: 11, element_token: "menu".into() },
        path: vec!["File".into(), "New".into()],
    }
}

#[test]
fn windows_planner_uses_uia_cache_background_invoke_and_never_steals_focus() {
    let bounds = Rect { x: 0.0, y: 0.0, width: 1920.0, height: 1080.0 };
    let click = click(ActionTarget::Element(ElementTarget { element_id: 11, element_token: "el-11".to_string() }));

    // Background WinUI3 with InvokePattern -> BackgroundUiaInvoke (ZERO focus steal / taskbar flash).
    let winui_invoke = WindowsTargetMeta {
        hwnd: 0x10042,
        is_occluded: true,
        is_uwp_or_winui3: true,
        element_id: Some(11),
        supports_invoke: true,
        ..win_meta(bounds)
    };
    assert_eq!(
        plan_windows_action(&winui_invoke, DeliveryMode::Background, &click, None),
        WindowsDispatchPlan::BackgroundUiaInvoke { hwnd: 0x10042, element_id: 11 }
    );

    // Background WinUI3 WITHOUT InvokePattern -> structured BackgroundUnavailable (NEVER silent focus steal!).
    for mode in [DeliveryMode::Background, DeliveryMode::Foreground] {
        assert_eq!(plan_windows_action(&winui_invoke, mode, &menu(), Some((25., 30.))),
            WindowsDispatchPlan::UiaMenu { hwnd: 0x10042 });
    }
    let unsupported = WindowsTargetMeta { supports_invoke: false, ..winui_invoke.clone() };
    assert!(matches!(
        plan_windows_action(&unsupported, DeliveryMode::Background, &click, Some((200.0, 200.0))),
        WindowsDispatchPlan::Refuse { code: RefusalCode::BackgroundUnavailable, .. }
    ));

    // Explicit Foreground mode -> ForegroundSendInput preserving click metadata.
    assert_eq!(
        plan_windows_action(&unsupported, DeliveryMode::Foreground, &click, Some((200.0, 200.0))),
        WindowsDispatchPlan::ForegroundSendInput {
            hwnd: 0x10042,
            button: Some(MouseButton::Left),
            click_count: 1,
            modifiers: Vec::new(),
        }
    );

    // Password control -> PasswordField refusal even in foreground mode!
    let pw = WindowsTargetMeta { is_password: true, ..winui_invoke };
    assert!(matches!(
        plan_windows_action(&pw, DeliveryMode::Foreground, &click, None),
        WindowsDispatchPlan::Refuse { code: RefusalCode::PasswordField, .. }
    ));

    // Background keys: plain navigation keys PostMessage; modifiers, UWP and password fields stay refused.
    let plain = WindowsTargetMeta { is_occluded: false, is_uwp_or_winui3: false, element_id: None, ..unsupported };
    let hover = ActionKind::Hover { target: ActionTarget::Point { x: 32., y: 80. } };
    let plan_hover = |meta: &WindowsTargetMeta| plan_windows_action(meta, DeliveryMode::Background, &hover, Some((32., 80.)));
    assert_eq!(plan_hover(&plain), WindowsDispatchPlan::BackgroundWin32Hover);
    for point in [None, Some((-10., 50.)), Some((f64::NAN, 5.))] {
        assert!(matches!(plan_windows_action(&plain, DeliveryMode::Background, &hover, point),
            WindowsDispatchPlan::Refuse { .. }));
    }
    for blocked in [
        WindowsTargetMeta { is_uwp_or_winui3: true, ..plain.clone() },
        WindowsTargetMeta { is_password: true, ..plain.clone() },
        WindowsTargetMeta { is_minimized: true, ..plain.clone() },
    ] {
        assert!(matches!(plan_hover(&blocked), WindowsDispatchPlan::Refuse { .. }));
    }
    let enter = ActionKind::PressKey { chord: "Enter".to_string(), target: None };
    let drag = ActionKind::Drag {
        from: ActionTarget::Point { x: 32.0, y: 80.0 },
        to: ActionTarget::Point { x: 32.0, y: 140.0 },
    };
    let plan_drag = |meta: &WindowsTargetMeta| plan_windows_action(meta, DeliveryMode::Background, &drag, Some((32.0, 80.0)));
    let pad = WindowsTargetMeta { local_drag_only: true, ..plain.clone() };
    assert_eq!(plan_drag(&pad), WindowsDispatchPlan::BackgroundWin32Drag { hwnd: plain.hwnd });
    for blocked in [
        plain.clone(),
        WindowsTargetMeta { is_uwp_or_winui3: true, ..pad.clone() },
        WindowsTargetMeta { is_password: true, ..pad.clone() },
        WindowsTargetMeta { is_minimized: true, ..pad },
        WindowsTargetMeta { is_occluded: true, ..plain.clone() },
    ] {
        assert!(matches!(plan_drag(&blocked), WindowsDispatchPlan::Refuse { .. }));
    }
    assert_eq!(
        plan_windows_action(&plain, DeliveryMode::Background, &enter, None),
        WindowsDispatchPlan::BackgroundWin32PostKey { hwnd: 0x10042, chord: "Enter".to_string() }
    );
    assert!(is_windows_background_postable_key("Return") && is_windows_background_postable_key("PageDown"));
    assert!(!is_windows_background_postable_key("ctrl+c") && !is_windows_background_postable_key("shift+enter"));
    let ctrl_s = ActionKind::PressKey { chord: "ctrl+s".to_string(), target: None };
    for (meta, kind, code) in [
        (plain.clone(), &ctrl_s, RefusalCode::BackgroundUnavailable),
        (WindowsTargetMeta { is_uwp_or_winui3: true, ..plain.clone() }, &enter, RefusalCode::BackgroundUnavailable),
        (WindowsTargetMeta { is_password: true, ..plain.clone() }, &enter, RefusalCode::PasswordField),
    ] {
        assert!(matches!(
            plan_windows_action(&meta, DeliveryMode::Background, kind, None),
            WindowsDispatchPlan::Refuse { code: c, .. } if c == code
        ));
    }

    // A plain left double-click on a non-UWP window posts client-relative messages.
    let dbl_click = ActionKind::Click {
        target: ActionTarget::Point { x: 200.0, y: 250.0 },
        button: MouseButton::Left,
        click_count: 2,
        modifiers: Vec::new(),
    };
    let offset = WindowsTargetMeta { window_bounds: Rect { x: 100.0, y: 100.0, width: 800.0, height: 600.0 }, ..plain };
    assert_eq!(
        plan_windows_action(&offset, DeliveryMode::Background, &dbl_click, Some((200.0, 250.0))),
        WindowsDispatchPlan::BackgroundWin32PostMessage {
            hwnd: 0x10042,
            client_x: 100,
            client_y: 150,
            button: MouseButton::Left,
            click_count: 2,
            modifiers: Vec::new(),
        }
    );

    // WGC capture detects WindowMoved and scales cleanly.
    let shifted = Rect { x: 20.0, ..bounds };
    assert_eq!(plan_windows_capture(bounds, shifted, false, true, 3840, 2160, 1440), Err(RefusalCode::WindowMoved));
    assert_eq!(
        plan_windows_capture(bounds, bounds, false, true, 3840, 2160, 1440),
        Ok(WgcCaptureDecision::WindowsGraphicsCapture { target_w: 1440, target_h: 810 })
    );
}

#[test]
fn linux_planner_enforces_surface_identity_unproven_and_routes_atspi_xvfb_wayland() {
    let click = click(ActionTarget::Element(ElementTarget { element_id: 5, element_token: "el-5".to_string() }));

    // 1. Unproven surface identity ALWAYS refuses with SurfaceIdentityUnproven!
    let xvfb_backend = classify_linux_backend(&LinuxEnvSnapshot {
        display: Some(":99".to_string()),
        is_xvfb: true,
        ..LinuxEnvSnapshot::default()
    });
    assert_eq!(
        xvfb_backend,
        LinuxDisplayBackend::HeadlessVirtual {
            compositor: VirtualCompositor::Xvfb,
            display: ":99".to_string(),
            owned_virtual: false,
        }
    );
    let unproven = LinuxSurfaceIdentity::Unproven { reason: "no compositor window id".to_string() };
    assert!(matches!(
        plan_linux_action(&xvfb_backend, &unproven, DeliveryMode::Background, &click, true, false, false),
        LinuxDispatchPlan::Refuse { code: RefusalCode::SurfaceIdentityUnproven, .. }
    ));
    assert_eq!(plan_linux_capture(&xvfb_backend, &unproven, false), Err(RefusalCode::SurfaceIdentityUnproven));

    // External/shared Xvfb must refuse background synthetic pointer input; owned virtual Xvfb allows it.
    let verified_no_atspi =
        LinuxSurfaceIdentity::Verified { pid: 1234, window_id: 77, atspi_bus_name: None, atspi_object_path: None };
    assert!(matches!(
        plan_linux_action(&xvfb_backend, &verified_no_atspi, DeliveryMode::Background, &click, false, false, false),
        LinuxDispatchPlan::Refuse { code: RefusalCode::BackgroundUnavailable, .. }
    ));
    let owned_xvfb = classify_linux_backend(&LinuxEnvSnapshot {
        display: Some(":100".to_string()),
        is_xvfb: true,
        owned_virtual: true,
        ..LinuxEnvSnapshot::default()
    });
    assert!(matches!(
        plan_linux_action(&owned_xvfb, &verified_no_atspi, DeliveryMode::Background, &click, false, false, false),
        LinuxDispatchPlan::HeadlessVirtualInput { compositor: VirtualCompositor::Xvfb, .. }
    ));

    let hover = ActionKind::Hover { target: ActionTarget::Point { x: 32., y: 80. } };
    let plan_hover = |backend, identity, password| plan_linux_action(backend, identity, DeliveryMode::Background, &hover, true, false, password);
    let shared = classify_linux_backend(&LinuxEnvSnapshot { display: Some(":0".into()), ..LinuxEnvSnapshot::default() });
    for backend in [&shared, &xvfb_backend] {
        assert_eq!(plan_hover(backend, &verified_no_atspi, false),
            LinuxDispatchPlan::BackgroundHover { private_pointer: false });
    }
    assert_eq!(plan_hover(&owned_xvfb, &verified_no_atspi, false),
        LinuxDispatchPlan::BackgroundHover { private_pointer: true });
    assert!(matches!(plan_hover(&shared, &unproven, false), LinuxDispatchPlan::Refuse { .. }));
    assert!(matches!(plan_hover(&shared, &verified_no_atspi, true), LinuxDispatchPlan::Refuse { .. }));

    // 2. Verified AT-SPI2 node routes natively over D-Bus without focus steal.
    let verified = LinuxSurfaceIdentity::Verified {
        pid: 1234,
        window_id: 77,
        atspi_bus_name: Some(":1.88".to_string()),
        atspi_object_path: Some("/org/a11y/atspi/accessible/42".to_string()),
    };
    assert_eq!(
        plan_linux_action(&xvfb_backend, &verified, DeliveryMode::Background, &click, true, false, false),
        LinuxDispatchPlan::BackgroundAtSpiAction {
            bus_name: ":1.88".to_string(),
            object_path: "/org/a11y/atspi/accessible/42".to_string(),
            action_name: None,
        }
    );

    for mode in [DeliveryMode::Background, DeliveryMode::Foreground] {
        assert!(matches!(plan_linux_action(&owned_xvfb, &verified, mode, &menu(), false, false, false),
            LinuxDispatchPlan::AtSpiMenu { .. }));
        assert!(matches!(plan_linux_action(&owned_xvfb, &verified_no_atspi, mode, &menu(), false, false, false),
            LinuxDispatchPlan::Refuse { .. }));
    }

    // 3. Wayland without RemoteDesktop+libei refuses BackgroundUnavailable; without ScreenCast refuses SurfaceIdentityUnproven!
    let wayland_no_portal = classify_linux_backend(&LinuxEnvSnapshot {
        wayland_display: Some("wayland-0".to_string()),
        xdg_session_type: Some("wayland".to_string()),
        xdg_current_desktop: Some("GNOME".to_string()),
        has_libei: false,
        has_remote_desktop_portal: false,
        has_screencast_portal: false,
        ..LinuxEnvSnapshot::default()
    });
    assert!(matches!(
        plan_linux_action(&wayland_no_portal, &verified, DeliveryMode::Background, &click, false, false, false),
        LinuxDispatchPlan::Refuse { code: RefusalCode::BackgroundUnavailable, .. }
    ));
    assert_eq!(plan_hover(&wayland_no_portal, &verified, false),
        LinuxDispatchPlan::BackgroundHover { private_pointer: false });
    assert!(matches!(plan_hover(&wayland_no_portal, &verified_no_atspi, false),
        LinuxDispatchPlan::Refuse { code: RefusalCode::BackgroundUnavailable, .. }));
    assert_eq!(plan_linux_capture(&wayland_no_portal, &verified, false), Err(RefusalCode::SurfaceIdentityUnproven));

    // 4. Wayland WITH portals routes cleanly.
    let wayland_ok = classify_linux_backend(&LinuxEnvSnapshot {
        wayland_display: Some("wayland-0".to_string()),
        xdg_session_type: Some("wayland".to_string()),
        has_libei: true,
        has_remote_desktop_portal: true,
        has_screencast_portal: true,
        ..LinuxEnvSnapshot::default()
    });
    assert_eq!(
        plan_linux_action(&wayland_ok, &verified, DeliveryMode::Background, &click, false, false, false),
        LinuxDispatchPlan::WaylandLibeiPortal {
            window_id: 77,
            button: Some(MouseButton::Left),
            click_count: 1,
            modifiers: Vec::new(),
        }
    );
    assert_eq!(
        plan_linux_capture(&wayland_ok, &verified, true),
        Ok(LinuxCaptureMethod::WaylandScreenCastPortal { window_id: 77 })
    );

    // 5. X11 overlapped window without XComposite MUST NOT fake cropped desktop capture!
    let x11_no_comp = classify_linux_backend(&LinuxEnvSnapshot {
        display: Some(":0".to_string()),
        has_xcomposite: false,
        ..LinuxEnvSnapshot::default()
    });
    assert_eq!(plan_linux_capture(&x11_no_comp, &verified, true), Err(RefusalCode::SurfaceIdentityUnproven));
}

#[test]
fn downscale_and_scale_factor_math_preserves_aspect_ratio() {
    assert_eq!(compute_downscale_dimensions(3560, 2220, 1440), (1440, 898));
    assert_eq!(compute_downscale_dimensions(800, 600, 1440), (800, 600));
    let (sx, sy) = compute_scale_factors(Rect { x: 0.0, y: 0.0, width: 1780.0, height: 1110.0 }, 1440, 898);
    assert!((sx - sy).abs() < 0.01);
}

#[test]
fn foreground_target_allows_same_pid_overlays_and_sheets_but_rejects_siblings_and_foreign_apps() {
    use computah::platform::planner::{WindowOverlayRecord, is_same_pid_foreground_target};
    let bounds = Rect { x: 100.0, y: 100.0, width: 400.0, height: 300.0 };
    let above = [(201, 500, 3), (202, 500, 0), (203, 999, 3)]
        .map(|(window_id, owner_pid, layer)| WindowOverlayRecord { window_id, owner_pid, layer, bounds });
    let sheets = [204u64];
    // Exact match.
    assert!(is_same_pid_foreground_target(500, 100, Some((500, 100)), &above, &sheets));
    // Same-PID floating panel / popover / menu (`layer > 0`) above leased window.
    assert!(is_same_pid_foreground_target(500, 100, Some((500, 201)), &above, &sheets));
    // Same-PID attached sheet (even at `layer == 0`).
    assert!(is_same_pid_foreground_target(500, 100, Some((500, 204)), &above, &sheets));
    // Unrelated same-PID layer-0 sibling window MUST still be rejected.
    assert!(!is_same_pid_foreground_target(500, 100, Some((500, 202)), &above, &sheets));
    // Foreign-PID window (even at `layer > 0`) MUST always be rejected.
    assert!(!is_same_pid_foreground_target(500, 100, Some((999, 203)), &above, &sheets));
    // Missing topmost window fails closed.
    assert!(!is_same_pid_foreground_target(500, 100, None, &above, &sheets));
}

#[test]
fn punctuation_key_chords_normalize_and_are_permitted() {
    assert_eq!(normalize_key_chord("cmd+,").as_deref(), Ok("cmd+,"));
    assert_eq!(normalize_key_chord("Command+comma").as_deref(), Ok("cmd+,"));
    assert_eq!(normalize_key_chord("cmd+.").as_deref(), Ok("cmd+."));
    assert_eq!(normalize_key_chord("cmd+-").as_deref(), Ok("cmd+-"));
    assert_eq!(normalize_key_chord("cmd+=").as_deref(), Ok("cmd+="));
    assert_eq!(normalize_key_chord("cmd+[").as_deref(), Ok("cmd+["));
    assert_eq!(normalize_key_chord("cmd+]").as_deref(), Ok("cmd+]"));
    assert_eq!(normalize_key_chord("cmd+/").as_deref(), Ok("cmd+/"));
    assert_eq!(normalize_key_chord("ctrl+grave").as_deref(), Ok("ctrl+`"));
    assert!(refused_key_chord_for_platform("cmd+,", PlatformOs::current()).is_none());
    // W3C key names, numpad Enter and shifted punctuation.
    for (raw, want) in [
        ("NumpadEnter", "return"),
        ("numpadenter", "return"),
        ("KP_Enter", "return"),
        ("kp_enter", "return"),
        ("kpenter", "return"),
        ("return", "return"),
        ("Ctrl+NumpadEnter", "ctrl+return"),
        ("Shift+KP_Enter", "shift+return"),
        ("ArrowDown", "down"),
        ("shift+ArrowRight", "shift+right"),
        ("*", "shift+8"),
        ("asterisk", "shift+8"),
        ("+", "shift+="),
        ("cmd++", "shift+cmd+="),
        ("?", "shift+/"),
        (" ", "space"),
        ("Enter", "return"),
    ] {
        assert_eq!(normalize_key_chord(raw).as_deref(), Ok(want), "{raw:?}");
    }
}

#[test]
fn linux_background_text_and_drags_never_borrow_a_shared_desktops_input() -> Result<(), serde_json::Error> {
    let verified = LinuxSurfaceIdentity::Verified { pid: 7, window_id: 9, atspi_bus_name: None, atspi_object_path: None };
    let xvfb = |owned_virtual| LinuxDisplayBackend::HeadlessVirtual {
        compositor: VirtualCompositor::Xvfb, display: ":99".into(), owned_virtual,
    };
    let x11 = LinuxDisplayBackend::X11 { display: ":0".into(), has_xcomposite: true };
    let point = |x| ActionTarget::Point { x, y: 5.0 };
    let drag = ActionKind::Drag { from: point(1.0), to: point(9.0) };
    let text = serde_json::from_value(serde_json::json!({ "action": "type_text", "text": "a" }))?;
    let plan = |backend: &LinuxDisplayBackend, mode, kind| plan_linux_action(backend, &verified, mode, kind, false, false, false);
    for shared in [&x11, &xvfb(false)] {
        assert_eq!(plan(shared, DeliveryMode::Background, &drag), LinuxDispatchPlan::BackgroundDrag);
        // `set_value` is refused here too, so the refusal must not send the agent there.
        let LinuxDispatchPlan::Refuse { reason, .. } = plan(shared, DeliveryMode::Background, &text) else {
            panic!("background text on a shared desktop must be refused");
        };
        assert!(reason.contains("foreground()") && !reason.contains("set_value"), "{reason}");
        assert_ne!(plan(shared, DeliveryMode::Foreground, &drag), LinuxDispatchPlan::BackgroundDrag);
    }
    for kind in [&drag, &text] {
        assert!(matches!(plan(&xvfb(true), DeliveryMode::Background, kind), LinuxDispatchPlan::HeadlessVirtualInput { .. }));
    }
    Ok(())
}

#[test]
fn linux_screen_reader_flag_avoids_launching_orca_on_gnome_family_unless_opted_in() {
    use computah::platform::planner::should_enable_linux_screen_reader;

    for de in ["GNOME", "ubuntu:GNOME", "COSMIC", "X-Cinnamon", "MATE", "pop:GNOME"] {
        assert!(!should_enable_linux_screen_reader(Some(de), false), "{de} must not auto-launch Orca");
        assert!(should_enable_linux_screen_reader(Some(de), true), "{de} honors explicit opt-in");
    }
    assert!(should_enable_linux_screen_reader(Some("XFCE"), false));
    assert!(should_enable_linux_screen_reader(None, false));
}
