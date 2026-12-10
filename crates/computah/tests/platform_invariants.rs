//! Cross-OS unit & contract tests covering ground-truth drift fixes:
//! - SkyLight layer > 0 child-window compositing filter (`collect_composited_window_ids`)
//! - Smootherstep & <= 200 ms Fitts drag timing (`smootherstep`, `drag_duration_secs`)
//! - Occluded native spinner filter (`classify_spinner_occlusion`) & OS sharing pill detector
//! - `ActionKind::Paste` policy & Windows/Linux planner zero-focus-steal routing
//! - OS sharing-stopped callback (`"sharing_stopped"`) immediate lease revocation

mod common;

use std::sync::{Arc, Mutex};

use computah::platform::planner::{
    LinuxDispatchPlan, LinuxEnvSnapshot, LinuxSurfaceIdentity, WindowOverlayRecord, WindowsDispatchPlan,
    WindowsTargetMeta, classify_linux_backend, classify_spinner_occlusion, collect_composited_window_ids,
    drag_duration_secs, is_sharing_indicator_children, plan_linux_action, plan_windows_action, smootherstep,
};
use computah::policy::{PlatformOs, refused_key_chord_in_mode_for_platform};
use computah::{
    ActRequest, ActionContext, ActionEffect, ActionKind, AppInfo, AsyncEvent, AxTree, CapturedImage, ComputerEngine,
    DeliveryMode, DriverError, ElementTarget, ObserveRequest, PermissionStatus, PlatformCapabilities, Rect,
    RefusalCode, StartRequest, SurfaceDriver, WindowInfo,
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
fn smootherstep_and_fitts_drag_duration_are_bounded_and_monotonic() {
    assert!((smootherstep(0.0) - 0.0).abs() < 1e-12);
    assert!((smootherstep(0.5) - 0.5).abs() < 1e-12);
    assert!((smootherstep(1.0) - 1.0).abs() < 1e-12);
    let mut prev = -1.0;
    for i in 0..=20 {
        let val = smootherstep(f64::from(i) / 20.0);
        assert!(val >= prev, "smootherstep must be monotonically non-decreasing");
        prev = val;
    }
    for dist in [0.0, 10.0, 100.0, 500.0, 2000.0, 10_000.0] {
        let secs = drag_duration_secs(dist);
        assert!(secs > 0.0 && secs <= 0.20 + 1e-12, "drag duration must stay <= 200 ms, got {secs}s for {dist}pt");
    }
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
fn paste_action_preserves_cmd_v_block_and_cross_os_zero_focus_steal_planners() -> Result<(), String> {
    // Raw `PressKey("cmd+v")` MUST remain blocked in Background mode (zero clipboard disturbance),
    // while allowed under an explicit Foreground lock.
    assert!(refused_key_chord_in_mode_for_platform("cmd+v", DeliveryMode::Background, PlatformOs::MacOs).is_some());
    assert!(refused_key_chord_in_mode_for_platform("shift+cmd+v", DeliveryMode::Background, PlatformOs::MacOs).is_some());
    assert!(refused_key_chord_in_mode_for_platform("cmd+v", DeliveryMode::Foreground, PlatformOs::MacOs).is_none());
    for platform in [PlatformOs::Windows, PlatformOs::Linux] {
        assert!(refused_key_chord_in_mode_for_platform("ctrl+v", DeliveryMode::Background, platform).is_some());
        assert!(refused_key_chord_in_mode_for_platform("ctrl+v", DeliveryMode::Foreground, platform).is_none());
    }

    // Engine accepts `ActionKind::Paste` on normal text fields, refuses password/CVV targets!
    let d = HarnessDriver::new();
    let e = ComputerEngine::with_memory_journal(Arc::clone(&d) as Arc<dyn SurfaceDriver>);
    let (lease, lease_gen, snap, normal_el) = start_and_observe(&e)?;

    let ok_receipt = e.act(&ActRequest {
        lease_id: lease.clone(),
        snapshot_id: snap.clone(),
        generation: Some(lease_gen),
        permission_fingerprint: Some("fp-v1".to_string()),
        delivery_mode: None,
        tool_call_id: Some("paste-1".to_string()),
        kind: ActionKind::Paste { text: "hello pasted text".to_string(), target: Some(normal_el) },
    });
    assert!(ok_receipt.effect.refusal_code().is_none());
    assert_eq!(d.dispatched(), 1);

    // Password target MUST be refused even for `ActionKind::Paste`!
    let obs = e
        .observe(&ObserveRequest { lease_id: lease.clone(), ..ObserveRequest::default() })
        .map_err(|err| err.message)?;
    let pw = obs.elements.iter().find(|el| el.element_id == 3).ok_or_else(|| "missing pw element".to_string())?;
    let pw_receipt = e.act(&ActRequest {
        lease_id: lease,
        snapshot_id: obs.snapshot_id,
        generation: Some(lease_gen),
        permission_fingerprint: Some("fp-v1".to_string()),
        delivery_mode: None,
        tool_call_id: None,
        kind: ActionKind::Paste {
            text: "secret".to_string(),
            target: Some(ElementTarget { element_id: pw.element_id, element_token: pw.element_token.clone() }),
        },
    });
    assert_eq!(pw_receipt.effect.refusal_code(), Some(RefusalCode::PasswordField));
    assert_eq!(d.dispatched(), 1, "password paste must never dispatch to driver");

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
    Ok(())
}

type SharingStoppedCb = Arc<dyn Fn(String, String) + Send + Sync>;

struct SharingCallbackDriver {
    inner: Arc<HarnessDriver>,
    cb: Mutex<Option<SharingStoppedCb>>,
    stopped_leases: Mutex<Vec<String>>,
}

impl SurfaceDriver for SharingCallbackDriver {
    fn platform_name(&self) -> &'static str {
        "share-test"
    }
    fn minimum_os(&self) -> &'static str {
        "1"
    }
    fn supported_os(&self) -> bool {
        true
    }
    fn capabilities(&self) -> PlatformCapabilities {
        self.inner.capabilities()
    }
    fn permissions(&self) -> PermissionStatus {
        self.inner.permissions()
    }
    fn list_apps(&self) -> Result<Vec<AppInfo>, DriverError> {
        self.inner.list_apps()
    }
    fn list_windows(&self, p: Option<u32>) -> Result<Vec<WindowInfo>, DriverError> {
        self.inner.list_windows(p)
    }
    fn window_bounds(&self, p: u32, w: u64) -> Result<Option<Rect>, DriverError> {
        self.inner.window_bounds(p, w)
    }
    fn verify_app_identity(&self, a: &AppInfo) -> Result<(), RefusalCode> {
        self.inner.verify_app_identity(a)
    }
    fn human_interacted_since(&self, _: u32, _: u64, _: u64) -> bool {
        false
    }
    fn observe_tree(&self, p: u32, w: Option<u64>, wh: bool, m: usize, s: &str) -> Result<AxTree, DriverError> {
        self.inner.observe_tree(p, w, wh, m, s)
    }
    fn capture_window(&self, p: u32, w: u64, s: u32) -> Result<CapturedImage, DriverError> {
        self.inner.capture_window(p, w, s)
    }
    fn perform_action(&self, ctx: &ActionContext<'_>) -> ActionEffect {
        self.inner.perform_action(ctx)
    }
    fn enter_foreground(&self, l: &str, r: &str) -> Result<(), DriverError> {
        self.inner.enter_foreground(l, r)
    }
    fn leave_foreground(&self, l: &str) {
        self.inner.leave_foreground(l)
    }
    fn set_sharing_stopped_callback(&self, callback: Arc<dyn Fn(String, String) + Send + Sync>) {
        if let Ok(mut g) = self.cb.lock() {
            *g = Some(callback);
        }
    }
    fn on_lease_stopped(&self, lease_id: &str) {
        if let Ok(mut g) = self.stopped_leases.lock() {
            g.push(lease_id.to_string());
        }
    }
}

#[test]
fn os_sharing_stopped_callback_revokes_lease_and_emits_sharing_stopped_event() -> Result<(), String> {
    let driver = Arc::new(SharingCallbackDriver {
        inner: HarnessDriver::new(),
        cb: Mutex::new(None),
        stopped_leases: Mutex::new(Vec::new()),
    });
    let engine = ComputerEngine::with_memory_journal(Arc::clone(&driver) as Arc<dyn SurfaceDriver>);
    let (lease_id, _, _, _) = start_and_observe(&engine)?;

    // Simulate SCStreamError.userStopped (-3817) firing from macOS's native Stop Sharing pill.
    let cb = driver.cb.lock().ok().and_then(|g| g.clone()).ok_or_else(|| "missing sharing callback".to_string())?;
    cb(lease_id.clone(), "sharing_stopped".to_string());

    assert_eq!(engine.active_lease_count(), 0);
    let events = engine.drain_events();
    assert!(events.iter().any(|ev| matches!(
        ev,
        AsyncEvent::LeaseStopped { lease_id: id, reason } if id == &lease_id && reason == "sharing_stopped"
    )));
    assert!(driver.stopped_leases.lock().map(|g| g.contains(&lease_id)).unwrap_or(false));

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
    });
    assert_eq!(restart.err().and_then(|e| e.refusal), Some(RefusalCode::LeaseRevoked));
    Ok(())
}
