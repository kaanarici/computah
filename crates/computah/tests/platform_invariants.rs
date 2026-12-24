//! Cross-OS unit & contract tests covering ground-truth drift fixes:
//! - SkyLight layer > 0 child-window compositing filter (`collect_composited_window_ids`)
//! - Occluded native spinner filter (`classify_spinner_occlusion`) & OS sharing pill detector
//! - Windows/Linux planner background `Paste` refusal
//! - OS sharing-stopped callback (`"sharing_stopped"`) immediate lease revocation

mod common;

use computah::platform::planner::{
    LinuxDispatchPlan, LinuxEnvSnapshot, LinuxSurfaceIdentity, WindowOverlayRecord, WindowsDispatchPlan,
    WindowsTargetMeta, classify_linux_backend, classify_spinner_occlusion, collect_composited_window_ids,
    is_sharing_indicator_children, plan_linux_action, plan_windows_action,
};
use computah::{ActionKind, AsyncEvent, DeliveryMode, ElementTarget, Rect, RefusalCode};

use common::{HarnessDriver, engine, refusal, set_value, start_and_observe, start_req, win_meta};

#[test]
fn skylight_compositing_includes_only_same_pid_layer_gt_zero_intersecting_overlays() {
    let target = Rect { x: 100.0, y: 100.0, width: 600.0, height: 400.0 };
    let inside = Rect { x: 150.0, y: 150.0, width: 120.0, height: 80.0 };
    let above = [
        (201, 42, 101, inside), // popup menu
        (202, 42, 0, inside),   // ordinary sibling window: excluded
        (203, 99, 101, inside), // another process: excluded
        (204, 42, 25, Rect { x: 900.0, y: 900.0, width: 100.0, height: 50.0 }), // does not intersect: excluded
        (205, 42, 3, Rect { x: 650.0, y: 200.0, width: 100.0, height: 60.0 }),  // sheet or tooltip over the edge
        (100, 42, 5, target),   // the target itself: not repeated
        (206, 42, -1, target),  // desktop layer: excluded
    ]
    .map(|(window_id, owner_pid, layer, bounds)| WindowOverlayRecord { window_id, owner_pid, layer, bounds });

    let ids = collect_composited_window_ids(100, 42, target, &above);
    assert_eq!(ids, vec![201, 205, 100], "overlays must be prepended front-to-back ahead of the target");
}

#[test]
fn occluded_spinner_and_sharing_indicator_filters_match_ground_truth() {
    // Directly hit spinner -> visible (NOT hidden)
    assert!(!classify_spinner_occlusion(true, true, &[], true));
    // Hit belongs to a different window -> NOT hidden by native same-window view
    assert!(!classify_spinner_occlusion(false, false, &[(Some("AXGroup"), false)], true));
    // Hit landed on spinner's own enclosing container -> visible (NOT hidden)
    assert!(!classify_spinner_occlusion(false, true, &[(Some("AXGroup"), true), (Some("AXWindow"), false)], true));
    // Spinner lives inside AXWebArea -> NEVER dismiss web spinners via native hit-test occlusion
    assert!(!classify_spinner_occlusion(false, true, &[(Some("AXGroup"), false), (Some("AXWebArea"), false)], true));
    // Unrelated same-window native view occluded spinner and parent walk reached root -> HIDDEN!
    assert!(classify_spinner_occlusion(false, true, &[(Some("AXGroup"), false), (Some("AXWindow"), false)], true));
    // Chain did not reach root (32-hop budget hit) -> conservative false
    assert!(!classify_spinner_occlusion(false, true, &[(Some("AXGroup"), false)], false));

    // OS window sharing pill detector
    assert!(is_sharing_indicator_children(&[Some("WindowSharingSessionButton")]));
    assert!(!is_sharing_indicator_children(&[Some("WindowSharingSessionButton"), Some("Other")]));
    assert!(!is_sharing_indicator_children(&[Some("Close")]));
    assert!(!is_sharing_indicator_children(&[]));
}

#[test]
fn paste_planners_refuse_background_paste_and_keep_set_value_routing() {
    // Windows planner: background Paste/TypeText never fall back to whole-field UIA SetValue.
    let target = ElementTarget { element_id: 9, element_token: "tok".to_string() };
    let set_act = set_value(&target, "payload");
    let paste_act = ActionKind::Paste { text: "payload".into(), target: Some(target) };
    let win_meta = WindowsTargetMeta {
        is_occluded: true,
        is_uwp_or_winui3: true,
        element_id: Some(9),
        supports_value: true,
        ..win_meta(Rect { x: 0.0, y: 0.0, width: 800.0, height: 600.0 })
    };
    assert!(matches!(
        plan_windows_action(&win_meta, DeliveryMode::Background, &paste_act, None),
        WindowsDispatchPlan::Refuse { code: RefusalCode::UnsupportedPlatform, .. }
    ));
    assert_eq!(
        plan_windows_action(&win_meta, DeliveryMode::Background, &set_act, None),
        WindowsDispatchPlan::BackgroundUiaValue { hwnd: 0x44, element_id: 9 }
    );

    // Linux planner: background Paste is refused; whole-field SetTextContents stays under SetValue.
    let linux_x11 = classify_linux_backend(&LinuxEnvSnapshot { display: Some(":0".to_string()), ..Default::default() });
    let verified = LinuxSurfaceIdentity::Verified {
        pid: 200,
        window_id: 77,
        atspi_bus_name: Some(":1.5".to_string()),
        atspi_object_path: Some("/el/9".to_string()),
    };
    assert!(matches!(
        plan_linux_action(&linux_x11, &verified, DeliveryMode::Background, &paste_act, false, true, false),
        LinuxDispatchPlan::Refuse { code: RefusalCode::UnsupportedPlatform, .. }
    ));
    assert_eq!(
        plan_linux_action(&linux_x11, &verified, DeliveryMode::Background, &set_act, false, true, false),
        LinuxDispatchPlan::BackgroundAtSpiSetValue { bus_name: ":1.5".to_string(), object_path: "/el/9".to_string() }
    );
    let unproven = LinuxSurfaceIdentity::Unproven { reason: "unverified".to_string() };
    assert!(matches!(
        plan_linux_action(&linux_x11, &unproven, DeliveryMode::Background, &paste_act, false, true, false),
        LinuxDispatchPlan::Refuse { code: RefusalCode::SurfaceIdentityUnproven, .. }
    ));
}

#[test]
fn os_sharing_stopped_callback_revokes_lease_and_emits_sharing_stopped_event() -> Result<(), String> {
    let driver = HarnessDriver::new();
    let engine = engine(&driver);
    let (lease_id, _, _, _) = start_and_observe(&engine)?;

    // SCStreamError.userStopped (-3817) fired by macOS's native Stop Sharing pill.
    driver.fire_sharing_stopped(lease_id.clone());

    assert_eq!(engine.active_lease_count(), 0);
    let events = engine.drain_events();
    assert!(events.iter().any(|ev| matches!(
        ev,
        AsyncEvent::LeaseStopped { lease_id: id, reason } if id == &lease_id && reason == "sharing_stopped"
    )));

    // User-initiated stop blocks immediate restart without `reset_user_stop: true`.
    let restart = engine.start(&start_req("sess-1", "com.example.notes", Some(42), "fp-v1"));
    assert_eq!(refusal(restart), Some(RefusalCode::LeaseRevoked));
    Ok(())
}
