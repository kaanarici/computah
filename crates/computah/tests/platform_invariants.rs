//! Cross-OS unit & contract tests covering ground-truth drift fixes:
//! - SkyLight layer > 0 child-window compositing filter (`collect_composited_window_ids`)
//! - Occluded native spinner filter (`classify_spinner_occlusion`) & OS sharing pill detector
//! - Windows/Linux planner background `Paste` refusal
//! - OS sharing-stopped callback (`"sharing_stopped"`) immediate lease revocation

mod common;

use std::sync::Arc;

use computah::platform::planner::{
    LinuxDispatchPlan, LinuxEnvSnapshot, LinuxSurfaceIdentity, WindowOverlayRecord, WindowsDispatchPlan,
    WindowsTargetMeta, classify_linux_backend, classify_spinner_occlusion, collect_composited_window_ids,
    is_sharing_indicator_children, plan_linux_action, plan_windows_action,
};
use computah::{
    ActionKind, AsyncEvent, ComputerEngine, DeliveryMode, ElementTarget, Rect, RefusalCode, StartRequest, SurfaceDriver,
};

use common::{HarnessDriver, start_and_observe};

#[test]
fn skylight_compositing_includes_only_same_pid_layer_gt_zero_intersecting_overlays() {
    let target_bounds = Rect { x: 100.0, y: 100.0, width: 600.0, height: 400.0 };
    let above = vec![
        // Included: same PID, layer > 0, intersects (e.g. popup menu)
        WindowOverlayRecord {
            window_id: 201,
            owner_pid: 42,
            layer: 101,
            bounds: Rect { x: 150.0, y: 150.0, width: 120.0, height: 80.0 },
        },
        // Excluded: same PID, layer == 0 (ordinary sibling window)
        WindowOverlayRecord {
            window_id: 202,
            owner_pid: 42,
            layer: 0,
            bounds: Rect { x: 120.0, y: 120.0, width: 300.0, height: 300.0 },
        },
        // Excluded: different PID, layer > 0
        WindowOverlayRecord {
            window_id: 203,
            owner_pid: 99,
            layer: 101,
            bounds: Rect { x: 150.0, y: 150.0, width: 120.0, height: 80.0 },
        },
        // Excluded: same PID, layer > 0, does NOT intersect target_bounds
        WindowOverlayRecord {
            window_id: 204,
            owner_pid: 42,
            layer: 25,
            bounds: Rect { x: 900.0, y: 900.0, width: 100.0, height: 50.0 },
        },
        // Included: same PID, layer > 0, partial edge intersection (e.g. sheet/tooltip)
        WindowOverlayRecord {
            window_id: 205,
            owner_pid: 42,
            layer: 3,
            bounds: Rect { x: 650.0, y: 200.0, width: 100.0, height: 60.0 },
        },
        // Excluded: duplicate of target_wid itself
        WindowOverlayRecord { window_id: 100, owner_pid: 42, layer: 5, bounds: target_bounds },
        // Excluded: same PID, negative desktop layer
        WindowOverlayRecord { window_id: 206, owner_pid: 42, layer: -1, bounds: target_bounds },
    ];

    let ids = collect_composited_window_ids(100, 42, target_bounds, &above);
    assert_eq!(ids, vec![201, 205, 100], "overlays must be prepended front-to-back ahead of target_wid");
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
    let paste_act = ActionKind::Paste {
        text: "payload".to_string(),
        target: Some(ElementTarget { element_id: 9, element_token: "tok".to_string() }),
    };
    let set_act = ActionKind::SetValue {
        target: ElementTarget { element_id: 9, element_token: "tok".to_string() },
        value: "payload".to_string(),
    };
    let win_meta = WindowsTargetMeta {
        pid: 100,
        hwnd: 0x44,
        window_bounds: Rect { x: 0.0, y: 0.0, width: 800.0, height: 600.0 },
        is_minimized: false,
        is_occluded: true,
        is_uwp_or_winui3: true,
        local_drag_only: false,
        is_password: false,
        element_id: Some(9),
        supports_invoke: false,
        supports_value: true,
        supports_toggle: false,
        supports_scroll: false,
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
    let engine = ComputerEngine::new(Arc::clone(&driver) as Arc<dyn SurfaceDriver>);
    let (lease_id, _, _, _) = start_and_observe(&engine)?;

    // Simulate SCStreamError.userStopped (-3817) firing from macOS's native Stop Sharing pill.
    let cb =
        driver.sharing_cb.lock().ok().and_then(|g| g.clone()).ok_or_else(|| "missing sharing callback".to_string())?;
    cb(lease_id.clone(), "sharing_stopped".to_string());

    assert_eq!(engine.active_lease_count(), 0);
    let events = engine.drain_events();
    assert!(events.iter().any(|ev| matches!(
        ev,
        AsyncEvent::LeaseStopped { lease_id: id, reason } if id == &lease_id && reason == "sharing_stopped"
    )));

    // User-initiated stop blocks immediate restart without `reset_user_stop: true`.
    let restart = engine.start(&StartRequest {
        session_id: "sess-1".to_string(),
        app_id: Some("com.example.notes".to_string()),
        pid: None,
        window_id: Some(42),
        permission_fingerprint: "fp-v1".to_string(),
        delivery_mode: DeliveryMode::Background,
        reset_user_stop: false,
        launch_if_closed: false,
        open_paths: Vec::new(),
    });
    assert_eq!(restart.err().and_then(|e| e.refusal), Some(RefusalCode::LeaseRevoked));
    Ok(())
}
