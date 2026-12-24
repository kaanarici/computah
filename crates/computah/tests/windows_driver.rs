mod common;

use std::cell::Cell;
use std::collections::HashSet;

use common::{click, win_meta};
use computah::platform::planner::{
    WgcCaptureDecision, WindowsDispatchPlan, WindowsTargetMeta, plan_windows_action, plan_windows_capture,
};
use computah::{
    ActionEffect, ActionKind, ActionTarget, DeliveryMode, ReadbackEvidence, Rect, RefusalCode, RevocationFence,
};
use computah::policy;
mod receipt {
    pub use computah::{ActionEffect, ReadbackEvidence, RefusalCode};
}

#[path = "../src/platform/windows/contract.rs"]
mod contract;

use contract::{
    BinaryState, CLIPBOARD_TOTAL_BUDGET_BYTES, ClipboardFormatKind, CycleGuard, HARD_MAX_PERSISTENT_IDS_PER_WINDOW,
    MIN_WINDOWS_BUILD, MIN_WINDOWS_OS_VERSION, WindowElementIdTable, absolute_axis, chord_to_vk, classify_clipboard_format,
    cursor_within_tolerance, is_disconnected_hresult, is_supported_windows_build, refused_windows_chord,
    set_binary_state,
};

#[test]
fn windows_refuses_shell_chords_globally_and_clipboard_chords_in_background() {
    for mode in [DeliveryMode::Foreground, DeliveryMode::Background] {
        for shortcut in [
            "Alt+Tab",
            "Option + Esc",
            "Control+Escape",
            "Shift+Ctrl+Esc",
            "Alt+Space",
            "Ctrl+Alt+Delete",
            "Alt+Ctrl+Del",
            "Cmd+L",
            "Win+R",
            "Command+X",
            "Super+i",
            "Win+D",
            "Win+M",
            "Win+E",
            "Win+V",
        ] {
            assert!(refused_windows_chord(shortcut, mode).is_some(), "{shortcut}");
        }
        assert!(refused_windows_chord("ctrl+s", mode).is_none());
    }
    for shortcut in ["ctrl+c", "ctrl+x", "ctrl+v", "Shift + Ctrl + V", "ctrl+insert", "shift+insert", "shift+del"] {
        assert!(refused_windows_chord(shortcut, DeliveryMode::Background).is_some(), "{shortcut}");
        assert!(refused_windows_chord(shortcut, DeliveryMode::Foreground).is_none(), "{shortcut}");
    }
}

#[test]
fn absolute_mouse_coordinates_land_on_exact_pixels_with_negative_monitor_origins() {
    // Test negative multi-monitor origins, standard, fractional-DPI (125%/150%/175%/200%)
    // physical spans, degenerate 1px span, and full 16-bit span.
    for (origin, span) in
        [(-2560, 4480), (-1800, 3240), (-3840, 7680), (0, 1920), (0, 1536), (0, 2880), (15, 1), (0, 65536)]
    {
        assert_eq!(absolute_axis(origin, origin, span), Some(0), "left/top edge ({origin}, {span})");
        for offset in 0..span {
            let Some(normalized) = absolute_axis(origin + offset, origin, span) else {
                panic!("pixel out of range: origin={origin} offset={offset} span={span}")
            };
            assert!((0..=65_535).contains(&normalized));
            // Verify Windows' actual 65,536-bin kernel/WPF inverse `(normalized * span) >> 16 == offset`.
            let kernel_pixel = (i64::from(normalized) * i64::from(span)) >> 16;
            assert_eq!(kernel_pixel, i64::from(offset), "kernel round-trip ({origin}, {offset}, {span})");
        }
        assert_eq!(absolute_axis(origin - 1, origin, span), None);
        assert_eq!(absolute_axis(origin + span, origin, span), None);
    }
    assert_eq!(absolute_axis(0, 0, 0), None);
    assert_eq!(absolute_axis(0, 0, -100), None);
    assert_eq!(absolute_axis(0, 0, 65_537), None);
}

#[test]
fn cursor_tolerance_allows_one_physical_pixel_quantization() {
    for dx in -1..=1 {
        for dy in -1..=1 {
            assert!(cursor_within_tolerance((100 + dx, -200 + dy), (100, -200)));
        }
    }
    assert!(!cursor_within_tolerance((102, -200), (100, -200)));
    assert!(!cursor_within_tolerance((98, -200), (100, -200)));
    assert!(!cursor_within_tolerance((100, -202), (100, -200)));
    assert!(!cursor_within_tolerance((100, -198), (100, -200)));
    // Extreme coordinates must never panic on subtraction overflow.
    assert!(!cursor_within_tolerance((i32::MIN, 0), (i32::MAX, 0)));
    assert!(cursor_within_tolerance((i32::MIN, i32::MAX), (i32::MIN + 1, i32::MAX - 1)));
}

#[test]
fn clipboard_format_classification_preserves_hglobal_and_fails_closed_on_gdi_handles() {
    assert_eq!(CLIPBOARD_TOTAL_BUDGET_BYTES, 16 * 1024 * 1024);
    // Standard HGLOBAL formats (text, images/DIB, file drops, locale, TIFF, display text)
    for fmt in [1, 4, 5, 6, 7, 8, 10, 11, 12, 13, 15, 16, 17, 0x0081] {
        assert_eq!(classify_clipboard_format(fmt), ClipboardFormatKind::HGlobal, "standard format {fmt:#x}");
    }
    // Registered formats (HTML Format, RTF, UniformResourceLocatorW, Chromium/Office/Explorer)
    for fmt in [0xC000, 0xC009, 0xC123, 0xD400, 0xFFFF] {
        assert_eq!(classify_clipboard_format(fmt), ClipboardFormatKind::HGlobal, "registered format {fmt:#x}");
    }
    // Non-HGLOBAL GDI/object/owner/private handles must fail closed.
    for fmt in [
        0,      // invalid
        2,      // CF_BITMAP
        3,      // CF_METAFILEPICT
        9,      // CF_PALETTE
        14,     // CF_ENHMETAFILE
        0x0080, // CF_OWNERDISPLAY
        0x0082, // CF_DSPBITMAP
        0x0083, // CF_DSPMETAFILEPICT
        0x008E, // CF_DSPENHMETAFILE
        0x0200, // CF_PRIVATEFIRST
        0x02FF, // CF_PRIVATELAST
        0x0300, // CF_GDIOBJFIRST
        0x03FF, // CF_GDIOBJLAST
        0xBFFF, // just below registered range
        0x10000,
    ] {
        assert_eq!(classify_clipboard_format(fmt), ClipboardFormatKind::Unsupported, "unsupported format {fmt:#x}");
    }
}

#[test]
fn window_element_id_table_preserves_ids_and_lru_prunes_while_protecting_retained_snapshots() {
    let mut table = WindowElementIdTable::default();
    assert!(table.is_empty());
    let mut walk1 = HashSet::new();
    let id_a = table.id_for(Some(&[42, 1]), &mut walk1);
    let id_b = table.id_for(Some(&[42, 2]), &mut walk1);
    let id_anon = table.id_for(None, &mut walk1);
    assert_ne!(id_a, id_b);
    assert_ne!(id_b, id_anon);
    assert!(!table.is_empty());
    assert_eq!(table.len(), 2);

    // Consecutive walk reuses persistent IDs for unchanged runtime IDs.
    let mut walk2 = HashSet::new();
    assert_eq!(table.id_for(Some(&[42, 1]), &mut walk2), id_a);
    assert_eq!(table.id_for(Some(&[42, 2]), &mut walk2), id_b);

    // Populate beyond the 3,000 hard cap (incomplete walk so only LRU cap applies).
    let mut all_ids = Vec::new();
    let mut walk3 = HashSet::new();
    for i in 0..3_200i32 {
        let id = table.id_for(Some(&[99, i]), &mut walk3);
        all_ids.push(id);
    }
    assert!(table.len() > HARD_MAX_PERSISTENT_IDS_PER_WINDOW);

    // Protect the oldest entry (`all_ids[0]`) as retained in a snapshot, and mark only the newest as live.
    let Some(&newest_id) = all_ids.last() else { panic!("expected populated IDs") };
    let mut retained = HashSet::new();
    retained.insert(all_ids[0]);
    retained.insert(id_a);
    let mut live = HashSet::new();
    live.insert(newest_id);

    table.prune_after_walk(&live, &retained, false);
    assert_eq!(table.len(), HARD_MAX_PERSISTENT_IDS_PER_WINDOW);

    // Protected retained IDs and most-recent live ID survived LRU eviction, while unretained old IDs were evicted.
    let mut verify_walk = HashSet::new();
    assert_eq!(table.id_for(Some(&[42, 1]), &mut verify_walk), id_a);
    assert_eq!(table.id_for(Some(&[99, 0]), &mut verify_walk), all_ids[0]);
    assert_eq!(table.id_for(Some(&[99, 3199]), &mut verify_walk), newest_id);
    // `[42, 2]` (`id_b`) was older and unprotected, so it was evicted and gets a fresh ID.
    assert_ne!(table.id_for(Some(&[42, 2]), &mut verify_walk), id_b);

    // Complete window walk prunes down to only live + retained IDs when above 1,500.
    table.prune_after_walk(&live, &retained, true);
    assert_eq!(table.len(), 3);
}

#[test]
fn cycle_guard_stops_revisited_runtime_ids_and_allows_missing_ids() {
    let mut guard = CycleGuard::default();
    assert!(guard.enter(Some(&[42, 100, 1])));
    assert!(guard.enter(Some(&[42, 100, 2])));
    assert!(!guard.enter(Some(&[42, 100, 1])), "revisited runtime_id must be rejected as cycle");
    // Missing or empty runtime IDs do not spuriously collide.
    assert!(guard.enter(None));
    assert!(guard.enter(None));
    assert!(guard.enter(Some(&[])));
    assert!(guard.enter(Some(&[])));
}

#[test]
fn windows_build_support_accepts_win10_1903_through_win11_24h2_and_rejects_older() {
    assert!(MIN_WINDOWS_OS_VERSION.ends_with(&MIN_WINDOWS_BUILD.to_string()), "the two minimums must agree");
    assert!(!is_supported_windows_build(6, 9_600)); // Windows 8.1
    assert!(!is_supported_windows_build(10, 17_763)); // Windows 10 1809
    assert!(!is_supported_windows_build(10, 18_361)); // one below 1903
    assert!(is_supported_windows_build(10, 18_362)); // Windows 10 1903
    assert!(is_supported_windows_build(10, 19_045)); // Windows 10 22H2
    assert!(is_supported_windows_build(10, 22_000)); // Windows 11 21H2
    assert!(is_supported_windows_build(10, 26_100)); // Windows 11 24H2
    assert!(is_supported_windows_build(11, 1)); // future major version
}

#[test]
fn disconnected_com_hresult_detection_catches_rpc_failures_only() {
    assert!(is_disconnected_hresult(0x8001_0108_u32 as i32)); // RPC_E_DISCONNECTED
    assert!(is_disconnected_hresult(0x8001_0007_u32 as i32)); // RPC_E_SERVER_DIED
    assert!(is_disconnected_hresult(0x8001_0012_u32 as i32)); // RPC_E_SERVER_DIED_DNE
    assert!(is_disconnected_hresult(0x8004_01FD_u32 as i32)); // CO_E_OBJNOTCONNECTED
    assert!(is_disconnected_hresult(0x8007_06BA_u32 as i32)); // RPC_S_SERVER_UNAVAILABLE
    assert!(!is_disconnected_hresult(0)); // S_OK
    assert!(!is_disconnected_hresult(0x8007_0005_u32 as i32)); // E_ACCESSDENIED
    assert!(!is_disconnected_hresult(0x8004_0201_u32 as i32)); // UIA_E_ELEMENTNOTAVAILABLE
}

#[test]
fn normalized_chords_map_to_native_virtual_keys() {
    assert_eq!(chord_to_vk("Super + Shift + Option + Control + Enter"), Ok(vec![0x11, 0x12, 0x10, 0x5b, 0x0d]));
    for key in b'a'..=b'z' {
        assert_eq!(chord_to_vk(&char::from(key).to_string()), Ok(vec![u16::from(key.to_ascii_uppercase())]));
    }
    for key in b'0'..=b'9' {
        assert_eq!(chord_to_vk(&char::from(key).to_string()), Ok(vec![u16::from(key)]));
    }
    for i in 1..=12 {
        assert_eq!(chord_to_vk(&format!("f{i}")), Ok(vec![0x6f + i]));
    }
    for (key, expected) in [
        ("tab", 0x09),
        ("esc", 0x1b),
        ("space", 0x20),
        ("backspace", 0x08),
        ("insert", 0x2d),
        ("del", 0x2e),
        ("home", 0x24),
        ("end", 0x23),
        ("page_up", 0x21),
        ("page_down", 0x22),
        ("arrowleft", 0x25),
        ("arrowup", 0x26),
        ("arrowright", 0x27),
        ("arrowdown", 0x28),
    ] {
        assert_eq!(chord_to_vk(key), Ok(vec![expected]));
    }
    for key in ["", "ctrl++x", "ctrl+f13", "power", "unknown+x"] {
        assert!(chord_to_vk(key).is_err(), "{key}");
    }
}

#[test]
fn window_capture_plan_rejects_minimized_and_preserves_aspect() {
    let before = Rect { x: -1920.0, y: 20.0, width: 1920.0, height: 1080.0 };
    assert_eq!(
        plan_windows_capture(before, before, false, false, 1920, 1080, 1440),
        Ok(WgcCaptureDecision::PrintWindowFallback { target_w: 1440, target_h: 810 })
    );
    assert_eq!(
        plan_windows_capture(before, before, true, false, 1920, 1080, 1440),
        Err(RefusalCode::BackgroundUnavailable)
    );
}

#[test]
fn background_click_plan_prefers_semantics_and_only_routes_legacy_uncovered_points() {
    let mut target = WindowsTargetMeta {
        element_id: Some(7),
        supports_invoke: true,
        ..win_meta(Rect { x: -300.0, y: -100.0, width: 150.0, height: 120.0 })
    };
    let point = Some((-250.0, -55.0));
    let click = click(ActionTarget::Point { x: 50.0, y: 45.0 });
    let plan = |target: &WindowsTargetMeta| plan_windows_action(target, DeliveryMode::Background, &click, point);
    assert!(matches!(plan(&target), WindowsDispatchPlan::BackgroundUiaInvoke { element_id: 7, .. }));
    target.supports_toggle = true;
    assert!(matches!(plan(&target), WindowsDispatchPlan::BackgroundUiaToggle { element_id: 7, .. }));
    target.supports_toggle = false;
    target.supports_invoke = false;
    assert!(matches!(
        plan(&target),
        WindowsDispatchPlan::BackgroundWin32PostMessage { client_x: 50, client_y: 45, .. }
    ));
    target.is_occluded = true;
    assert!(matches!(plan(&target), WindowsDispatchPlan::Refuse { code: RefusalCode::BackgroundUnavailable, .. }));
    target.is_occluded = false;
    target.is_uwp_or_winui3 = true;
    assert!(matches!(plan(&target), WindowsDispatchPlan::Refuse { code: RefusalCode::BackgroundUnavailable, .. }));
}

#[test]
fn stateful_uia_only_confirms_binary_readback_and_does_not_mutate_noops_or_mixed_state() {
    for state in [BinaryState::Checked, BinaryState::Expanded] {
        let dispatched = Cell::new(0);
        let step = || {
            dispatched.set(dispatched.get() + 1);
            Ok(Some(true))
        };
        assert!(set_binary_state(8, state, Some(true), true, step).is_confirmed());
        assert_eq!(
            set_binary_state(8, state, None, true, step).refusal_code(),
            Some(RefusalCode::BackgroundUnavailable)
        );
        assert_eq!(dispatched.get(), 0);
        let effect = set_binary_state(8, state, Some(false), true, step);
        let ActionEffect::Confirmed { evidence } = effect else { panic!("missing state evidence") };
        let expected = match state {
            BinaryState::Checked => ReadbackEvidence::CheckedFlipped { element_id: 8, before: false, after: true },
            BinaryState::Expanded => ReadbackEvidence::ValueReadback {
                element_id: 8,
                observed_value: "expanded".to_string(),
                expected_value: Some("expanded".to_string()),
            },
        };
        assert_eq!(evidence.as_slice(), &[expected]);
        assert_eq!(dispatched.get(), 1);
        assert!(matches!(
            set_binary_state(8, state, Some(true), false, || Ok(Some(true))),
            ActionEffect::SuspectedNoop { .. }
        ));
        assert!(matches!(
            set_binary_state(8, state, Some(true), false, || Ok(None)),
            ActionEffect::Unverifiable { .. }
        ));
        let fence = RevocationFence::new();
        fence.revoke();
        assert_eq!(
            set_binary_state(8, state, Some(true), false, || {
                fence.check()?;
                step()
            })
            .refusal_code(),
            Some(RefusalCode::LeaseRevoked)
        );
        assert_eq!(dispatched.get(), 1);
    }
}

#[test]
fn held_input_needs_foreground_sendinput() {
    let input = ActionKind::Input { events: vec![computah::InputEvent::KeyDown { key: "shift".into() }] };
    let bounds = Rect { x: 0., y: 0., width: 640., height: 480. };
    let mut target = WindowsTargetMeta {
        hwnd: 9, local_drag_only: true, supports_invoke: true, supports_value: true, ..win_meta(bounds)
    };
    let route = |t: &WindowsTargetMeta, mode| plan_windows_action(t, mode, &input, None);
    assert!(matches!(route(&target, DeliveryMode::Foreground), WindowsDispatchPlan::ForegroundSendInput { hwnd: 9, .. }));
    assert!(matches!(route(&target, DeliveryMode::Background), WindowsDispatchPlan::Refuse { .. }));
    target.is_password = true;
    assert!(matches!(route(&target, DeliveryMode::Foreground), WindowsDispatchPlan::Refuse { code: RefusalCode::PasswordField, .. }));
}
