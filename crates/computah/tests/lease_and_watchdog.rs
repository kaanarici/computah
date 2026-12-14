//! Permanent regression tests for every Opus Audit #2 P0, P1, and P2 defect
//! (including every repro from `/tmp/lc-repro`).

mod common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use computah::format_node_line;
use computah::platform::planner::{
    LinuxDispatchPlan, LinuxEnvSnapshot, LinuxSurfaceIdentity, WindowsDispatchPlan, WindowsTargetMeta,
    classify_linux_backend, plan_linux_action, plan_windows_action, should_yield_to_human,
};
use computah::policy::{blocked_app_info_reason, blocked_app_reason};
use computah::{
    ActRequest, ActionContext, ActionEffect, ActionKind, ActionTarget, AppInfo, AsyncEvent, AxFlags, AxNode, AxTree,
    CapturedImage, ComputerEngine, DeliveryMode, DriverError, ElementTarget, ForegroundRequest, MouseButton,
    NdjsonServer, ObserveRequest, PreviewRequest, Rect, RefusalCode, ServerMessage, StartRequest, StopRequest,
    SurfaceDriver, TreeOutputMode, WindowOperation, WindowsRequest,
};

use common::{HarnessDriver, start_and_observe};

fn start(session: &str, app_id: &str, window_id: Option<u64>) -> StartRequest {
    StartRequest {
        session_id: session.to_string(),
        app_id: Some(app_id.to_string()),
        pid: None,
        window_id,
        permission_fingerprint: "fp".to_string(),
        delivery_mode: DeliveryMode::Background,
        reset_user_stop: false,
        launch_if_closed: false,
        open_paths: Vec::new(),
    }
}

/// Query-projection observes MUST NEVER overwrite the full diff baseline.
#[test]
fn regression_query_projection_never_poisons_diff_baseline() -> Result<(), String> {
    let d = HarnessDriver::new();
    let e = ComputerEngine::new(Arc::clone(&d) as Arc<dyn SurfaceDriver>);
    let st = e.start(&start("s", "com.example.notes", Some(42))).map_err(|err| err.message)?;

    // First look is a query projection ("Title").
    let q = e
        .observe(&ObserveRequest {
            lease_id: st.lease_id.clone(),
            query: Some("Title".to_string()),
            ..ObserveRequest::default()
        })
        .map_err(|err| err.message)?;
    assert_eq!(q.output_mode, TreeOutputMode::QueryProjection);

    // Next default observe: model has NEVER seen the full tree, so mode MUST be Full!
    let full = e
        .observe(&ObserveRequest { lease_id: st.lease_id.clone(), ..ObserveRequest::default() })
        .map_err(|err| err.message)?;
    assert_eq!(full.output_mode, TreeOutputMode::Full);
    assert!(full.tree_markdown.contains("Master Password"));

    // Following identical default observe MUST now be Unchanged.
    let same = e
        .observe(&ObserveRequest { lease_id: st.lease_id.clone(), ..ObserveRequest::default() })
        .map_err(|err| err.message)?;
    assert_eq!(same.output_mode, TreeOutputMode::Unchanged);

    // Mutate tree, perform a query projection, then default observe MUST still diff against `full`!
    if let Ok(mut t) = d.tree.lock()
        && let Some(node) = t.nodes.iter_mut().find(|n| n.id == 2)
    {
        node.value = Some("Revised Draft".to_string());
    }
    let q2 = e
        .observe(&ObserveRequest {
            lease_id: st.lease_id.clone(),
            query: Some("Revised".to_string()),
            ..ObserveRequest::default()
        })
        .map_err(|err| err.message)?;
    assert_eq!(q2.output_mode, TreeOutputMode::QueryProjection);

    let after_q2 = e
        .observe(&ObserveRequest { lease_id: st.lease_id.clone(), ..ObserveRequest::default() })
        .map_err(|err| err.message)?;
    assert_eq!(after_q2.output_mode, TreeOutputMode::Diff);
    assert!(after_q2.tree_markdown.contains("Revised Draft"));

    // The service consumes this observation for a predicate without giving its tree to the model.
    d.tree.lock().map_err(|e| e.to_string())?.nodes[1].value = Some("Saved Draft".to_string());
    let probe: ObserveRequest = serde_json::from_value(serde_json::json!({
        "lease_id": st.lease_id,
        "skip_diff_baseline": true,
    }))
    .map_err(|e| e.to_string())?;
    e.observe(&probe).map_err(|err| err.message)?;
    let after_probe = e
        .observe(&ObserveRequest { lease_id: probe.lease_id, ..ObserveRequest::default() })
        .map_err(|err| err.message)?;
    assert_eq!(after_probe.output_mode, TreeOutputMode::Diff, "a hidden probe cannot consume a model-visible change");
    assert!(after_probe.tree_markdown.contains("Saved Draft"));
    Ok(())
}

/// Escape while lease A holds foreground stops lease A (NOT unrelated lease B)
/// and immediately releases foreground + emits `foreground_ended`.
#[test]
fn regression_escape_stops_actual_foreground_lease_not_unrelated_caller() -> Result<(), String> {
    let d = HarnessDriver::new();
    if let Ok(mut apps) = d.apps.lock() {
        apps.push(AppInfo {
            app_id: "com.example.other".to_string(),
            name: "Other".to_string(),
            pid: 5001,
            bundle_path: None,
            code_identity: None,
            active: false,
            hidden: false,
        });
    }
    let e = ComputerEngine::new(Arc::clone(&d) as Arc<dyn SurfaceDriver>);
    let a = e.start(&start("A", "com.example.notes", Some(42))).map_err(|err| err.message)?;
    let b = e.start(&start("B", "com.example.other", Some(42))).map_err(|err| err.message)?;

    let fg = e
        .foreground(&ForegroundRequest {
            lease_id: a.lease_id.clone(),
            reason: "drag".to_string(),
            ..ForegroundRequest::default()
        })
        .map_err(|err| err.message)?;
    let ob = e
        .observe(&ObserveRequest { lease_id: b.lease_id.clone(), ..ObserveRequest::default() })
        .map_err(|err| err.message)?;

    // Human hits Escape to abort A's foreground lock; next `act` comes from unrelated lease B.
    d.escape_pressed.store(true, Ordering::SeqCst);
    let r = e.act(&ActRequest {
        lease_id: b.lease_id.clone(),
        snapshot_id: ob.snapshot_id,
        generation: None,
        permission_fingerprint: None,
        delivery_mode: None,
        tool_call_id: None,
        kind: ActionKind::Hover { target: ActionTarget::Point { x: 10.0, y: 100.0 } },
    });

    // Foreground lock MUST be released and lease A stopped!
    let st = e.status();
    assert_eq!(st.foreground_lease, None);
    assert_eq!(d.foreground_exits.load(Ordering::SeqCst), 1);

    // Events MUST report A's foreground_ended and lease_stopped!
    let events = e.drain_events();
    assert!(events.iter().any(|ev| matches!(
        ev,
        AsyncEvent::ForegroundEnded { lease_id, foreground_id, reason }
            if lease_id == &a.lease_id && foreground_id == &fg.foreground_id && reason == "escape_pressed"
    )));
    assert!(events.iter().any(|ev| matches!(
        ev,
        AsyncEvent::LeaseStopped { lease_id, reason } if lease_id == &a.lease_id && reason == "escape_pressed"
    )));

    // Lease A was user-stopped so restarting A without reset_user_stop fails.
    let restart_a = e.start(&start("A", "com.example.notes", None));
    assert_eq!(restart_a.err().and_then(|err| err.refusal), Some(RefusalCode::LeaseRevoked));

    // Unrelated lease B was NOT stopped and its action & restart succeed!
    assert_ne!(r.effect.refusal_code(), Some(RefusalCode::LeaseRevoked));
    let restart_b = e.start(&start("B", "com.example.other", None));
    assert!(restart_b.is_ok());
    Ok(())
}

/// Foreground watchdog & heartbeat timeout auto-release foreground lock and emit event.
#[test]
fn regression_heartbeat_watchdog_auto_releases_foreground() -> Result<(), String> {
    let d = HarnessDriver::new();
    let e = ComputerEngine::new(Arc::clone(&d) as Arc<dyn SurfaceDriver>);
    let (lease_id, _, _, _) = start_and_observe(&e)?;

    let fg = e
        .foreground(&ForegroundRequest {
            lease_id,
            reason: "heartbeat test".to_string(),
            window_id: None,
            max_duration_ms: Some(30_000),
        })
        .map_err(|err| err.message)?;
    thread::sleep(Duration::from_millis(25));
    assert!(e.check_heartbeat_timeout(Duration::from_millis(10)));
    assert_eq!(e.status().foreground_lease, None);
    let events = e.drain_events();
    assert!(events.iter().any(|ev| matches!(
        ev,
        AsyncEvent::ForegroundEnded { foreground_id, reason, .. }
            if foreground_id == &fg.foreground_id && reason == "heartbeat_timeout"
    )));
    Ok(())
}

struct SnapshotSlotDriver {
    inner: Arc<HarnessDriver>,
    walk: AtomicU32,
    fail_capture: AtomicBool,
    slots: Mutex<HashMap<String, u32>>,
    acted_on_walk: AtomicU32,
    released_count: AtomicUsize,
}

impl SurfaceDriver for SnapshotSlotDriver {
    crate::delegate!(inner: capabilities, permissions, list_apps, list_windows, window_bounds, verify_app_identity);
    fn platform_name(&self) -> &'static str {
        "slot"
    }
    fn minimum_os(&self) -> &'static str {
        "1"
    }
    fn human_interacted_since(&self, _: u32, _: u64, _: u64) -> bool {
        false
    }
    fn observe_tree(&self, p: u32, w: Option<u64>, wh: bool, m: usize, slot: &str) -> Result<AxTree, DriverError> {
        let n = self.walk.fetch_add(1, Ordering::SeqCst) + 1;
        if let Ok(mut g) = self.slots.lock() {
            g.insert(slot.to_string(), n);
        }
        self.inner.observe_tree(p, w, wh, m, slot)
    }
    fn capture_window(&self, p: u32, w: u64, s: u32) -> Result<CapturedImage, DriverError> {
        if self.fail_capture.load(Ordering::SeqCst) {
            return Err(DriverError::refused(RefusalCode::PermissionDenied, "capture failed"));
        }
        self.inner.capture_window(p, w, s)
    }
    fn perform_action(&self, ctx: &ActionContext<'_>) -> ActionEffect {
        let walk_num = self.slots.lock().ok().and_then(|g| g.get(&ctx.snapshot.snapshot_id).copied()).unwrap_or(0);
        self.acted_on_walk.store(walk_num, Ordering::SeqCst);
        ActionEffect::unverifiable("dispatched")
    }
    fn enter_foreground(&self, _: &str, _: &str) -> Result<(), DriverError> {
        Ok(())
    }
    fn leave_foreground(&self, _: &str) {}
    fn release_snapshot(&self, snapshot_slot: &str) {
        if let Ok(mut g) = self.slots.lock()
            && g.remove(snapshot_slot).is_some()
        {
            self.released_count.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// Failed observe NEVER overwrites committed snapshot handles, and stop/eviction frees handles.
#[test]
fn regression_failed_observe_keeps_committed_snapshot_handles_and_evicts_cleanly() -> Result<(), String> {
    let d = Arc::new(SnapshotSlotDriver {
        inner: HarnessDriver::new(),
        walk: AtomicU32::new(0),
        fail_capture: AtomicBool::new(false),
        slots: Mutex::new(HashMap::new()),
        acted_on_walk: AtomicU32::new(0),
        released_count: AtomicUsize::new(0),
    });
    let e = ComputerEngine::new(Arc::clone(&d) as Arc<dyn SurfaceDriver>);
    let (lease, _gen, snap1, el) = start_and_observe(&e)?;

    // Observe #2 fails during capture; walk #2 slot MUST be released without touching snap1's walk #1 handles!
    d.fail_capture.store(true, Ordering::SeqCst);
    let err =
        e.observe(&ObserveRequest { lease_id: lease.clone(), include_screenshot: true, ..ObserveRequest::default() });
    assert!(err.is_err());
    assert_eq!(d.released_count.load(Ordering::SeqCst), 1);

    // Acting on snap1 MUST still resolve walk #1 handles (never walk #2!).
    let _ = e.act(&ActRequest {
        lease_id: lease.clone(),
        snapshot_id: snap1,
        generation: None,
        permission_fingerprint: None,
        delivery_mode: None,
        tool_call_id: None,
        kind: ActionKind::SetValue { target: el, value: "x".to_string() },
    });
    assert_eq!(d.acted_on_walk.load(Ordering::SeqCst), 1);

    // Stop MUST release snap1's retained handles (zero leak!).
    let _ = e.stop(&StopRequest { lease_id: lease, reason: None, user_initiated: false }).map_err(|err| err.message)?;
    assert_eq!(d.released_count.load(Ordering::SeqCst), 2);
    assert!(d.slots.lock().map(|g| g.is_empty()).unwrap_or(false));
    Ok(())
}

/// (Repro #4 / P2) Blocklist catches non-.app security binaries, signing IDs, and filters apps/windows + checks preview lock.
#[test]
fn regression_blocklist_non_app_binaries_signing_ids_and_privacy_filters() -> Result<(), String> {
    for id in [
        "coreautha",
        "authorizationhost",
        "com.apple.coreautha",
        "com.apple.authorizationhost",
        "1Password.exe",
        "KeePassXC.exe",
        "Bitwarden.exe",
    ] {
        assert!(blocked_app_reason(id).is_some(), "expected {id} to be blocked");
    }
    for allowed in ["WindowsTerminal.exe", "com.google.Chrome", "com.apple.Terminal", "com.microsoft.VSCode"] {
        assert!(blocked_app_reason(allowed).is_none(), "expected {allowed} to be allowed under computah safety floor");
    }

    let disguised = AppInfo {
        app_id: "benign-name".to_string(),
        name: "Helper".to_string(),
        pid: 7777,
        bundle_path: None,
        code_identity: Some("apple:com.apple.SecurityAgent:deadbeef".to_string()),
        active: false,
        hidden: false,
    };
    assert!(blocked_app_info_reason(&disguised).is_some());

    // Privacy filtering: `list_apps` & `list_windows` exclude blocked apps.
    let d = HarnessDriver::new();
    let e = ComputerEngine::new(Arc::clone(&d) as Arc<dyn SurfaceDriver>);
    let visible_apps = e.list_apps().map_err(|err| err.message)?;
    assert!(visible_apps.iter().all(|a| blocked_app_info_reason(a).is_none()));
    assert!(!visible_apps.iter().any(|a| a.app_id.contains("1password") || a.app_id.contains("keychainaccess")));

    let blocked_wins =
        e.list_windows(&WindowsRequest { pid: Some(5002), ..WindowsRequest::default() }).map_err(|err| err.message)?;
    assert!(blocked_wins.is_empty());

    // `preview` refuses with ScreenLocked when screen is locked.
    let (lease_id, _, _, _) = start_and_observe(&e)?;
    if let Ok(mut perms) = d.perms.lock() {
        perms.screen_locked = true;
    }
    let prev = e.preview(&PreviewRequest { lease_id, window_id: Some(42), max_side: None, if_changed_hash: None });
    assert_eq!(prev.err().and_then(|err| err.refusal), Some(RefusalCode::ScreenLocked));
    Ok(())
}

#[test]
fn updating_app_permissions_fences_only_the_addressed_session() -> Result<(), String> {
    let driver = HarnessDriver::new();
    {
        let mut apps = driver.apps.lock().map_err(|err| err.to_string())?;
        apps.push(AppInfo {
            app_id: "com.example.calendar".into(),
            name: "Calendar".into(),
            pid: 5004,
            bundle_path: None,
            code_identity: None,
            active: false,
            hidden: false,
        });
    }
    let server = NdjsonServer::new(ComputerEngine::new(driver as Arc<dyn SurfaceDriver>));
    let request = |method, params| -> Result<serde_json::Value, String> {
        let (message, _) =
            server.handle_line(&serde_json::json!({"request_id":"r","method":method,"params":params}).to_string());
        match message {
            ServerMessage::Result { ok: true, result: Some(value), .. } => Ok(value),
            other => Err(format!("{method}: {other:?}")),
        }
    };
    let notes = request(
        "start",
        serde_json::json!({"session_id":"notes","app_id":"com.example.notes","permission_fingerprint":"notes-v1"}),
    )?;
    let calendar = request(
        "start",
        serde_json::json!({"session_id":"calendar","app_id":"com.example.calendar","permission_fingerprint":"calendar-v1"}),
    )?;
    let result = request(
        "update_permissions",
        serde_json::json!({"session_id":"calendar","permission_fingerprint":"calendar-v2","reset_user_stop":true}),
    )?;
    assert_eq!(result["revoked_leases"], serde_json::json!([calendar["lease_id"]]));
    request("keepalive", serde_json::json!({"lease_id":notes["lease_id"],"permission_fingerprint":"notes-v1"}))?;
    let result = request("update_permissions", serde_json::json!({"permission_fingerprint":"global-v2"}))?;
    assert_eq!(result["revoked_leases"], serde_json::json!([notes["lease_id"]]));
    Ok(())
}

/// Target-scoped yield, click button/count/modifier preservation, role/action sanitization,
/// and pre-dispatch refusal for unimplemented ops.
#[test]
fn regression_scoped_yield_planner_click_metadata_sanitization_and_preflight() -> Result<(), String> {
    let win_bounds = Rect { x: 100.0, y: 100.0, width: 600.0, height: 400.0 };
    // Typing in ANOTHER app while background window is unfocused MUST NOT yield!
    assert!(!should_yield_to_human(false, 5001, Some(9999), Some(win_bounds), Some((10.0, 10.0)), false, true));
    // Cursor over leased bounds BUT covered by another window MUST NOT yield!
    assert!(!should_yield_to_human(false, 5001, Some(9999), Some(win_bounds), Some((200.0, 200.0)), false, true));
    // Typing in leased app (frontmost == leased) MUST yield!
    assert!(should_yield_to_human(false, 5001, Some(5001), Some(win_bounds), Some((10.0, 10.0)), false, true));
    // Cursor directly over uncovered leased window MUST yield!
    assert!(should_yield_to_human(false, 5001, Some(9999), Some(win_bounds), Some((200.0, 200.0)), true, true));
    // Foreground mode with HID active MUST yield!
    assert!(should_yield_to_human(true, 5001, Some(9999), Some(win_bounds), Some((10.0, 10.0)), false, true));

    // Planner preserves right-click, double-click, and modifiers instead of degrading into UIA Invoke / DoAction(0).
    let right_dbl_click = ActionKind::Click {
        target: ActionTarget::Element(ElementTarget { element_id: 7, element_token: "tok".to_string() }),
        button: MouseButton::Right,
        click_count: 2,
        modifiers: vec!["shift".to_string()],
    };
    let win_meta = WindowsTargetMeta {
        pid: 100,
        hwnd: 0x55,
        window_bounds: win_bounds,
        is_minimized: false,
        is_occluded: false,
        is_uwp_or_winui3: false,
        local_drag_only: false,
        is_password: false,
        element_id: Some(7),
        supports_invoke: true,
        supports_value: false,
        supports_toggle: false,
        supports_scroll: false,
    };
    assert!(matches!(
        plan_windows_action(&win_meta, DeliveryMode::Background, &right_dbl_click, Some((200.0, 200.0))),
        WindowsDispatchPlan::Refuse { code: RefusalCode::BackgroundUnavailable, .. }
    ));
    assert_eq!(
        plan_windows_action(&win_meta, DeliveryMode::Foreground, &right_dbl_click, Some((200.0, 200.0))),
        WindowsDispatchPlan::ForegroundSendInput {
            hwnd: 0x55,
            button: Some(MouseButton::Right),
            click_count: 2,
            modifiers: vec!["shift".to_string()],
        }
    );

    let linux_x11 = classify_linux_backend(&LinuxEnvSnapshot { display: Some(":0".to_string()), ..Default::default() });
    let verified = LinuxSurfaceIdentity::Verified {
        pid: 100,
        window_id: 88,
        atspi_bus_name: Some(":1.4".to_string()),
        atspi_object_path: Some("/a/b".to_string()),
    };
    assert!(matches!(
        plan_linux_action(&linux_x11, &verified, DeliveryMode::Background, &right_dbl_click, true, false, false),
        LinuxDispatchPlan::Refuse { code: RefusalCode::BackgroundUnavailable, .. }
    ));
    let sec_action = ActionKind::SecondaryAction {
        target: ElementTarget { element_id: 7, element_token: "tok".to_string() },
        action_name: "show_context_menu".to_string(),
    };
    assert_eq!(
        plan_linux_action(&linux_x11, &verified, DeliveryMode::Background, &sec_action, true, false, false),
        LinuxDispatchPlan::BackgroundAtSpiAction {
            bus_name: ":1.4".to_string(),
            object_path: "/a/b".to_string(),
            action_name: Some("show_context_menu".to_string()),
        }
    );

    // Role strings & secondary action names strip BiDi/newlines and bound length.
    let nasty_node = AxNode {
        id: 1,
        parent_id: None,
        depth: 0,
        role: format!("AXButton\n\u{202E}Injected{}", "x".repeat(120)),
        label: "OK".to_string(),
        value: None,
        value_total_chars: None,
        bounds: None,
        flags: AxFlags { enabled: true, ..AxFlags::default() },
        shortcut: None,
        secondary_actions: vec![format!("AXShow\n\u{202E}Menu{}", "y".repeat(120))],
        children: Vec::new(),
    };
    let line = format_node_line(&nasty_node);
    assert!(!line.contains('\n'), "role/action newlines must be stripped");
    assert!(!line.contains('\u{202E}'), "BiDi RLO must be stripped");

    // Pre-dispatch refusal: preflight_action refusing an unsupported WindowOp allocates no marker.
    struct PreflightRefuseDriver(Arc<HarnessDriver>);
    impl SurfaceDriver for PreflightRefuseDriver {
        crate::delegate!(
            0: capabilities, permissions, list_apps, list_windows, window_bounds, verify_app_identity, observe_tree, capture_window, perform_action, enter_foreground, leave_foreground
        );
        fn platform_name(&self) -> &'static str {
            "preflight"
        }
        fn minimum_os(&self) -> &'static str {
            "1"
        }
        fn human_interacted_since(&self, _: u32, _: u64, _: u64) -> bool {
            false
        }
        fn preflight_action(&self, ctx: &ActionContext<'_>) -> Result<(), DriverError> {
            if matches!(ctx.kind, ActionKind::WindowOp { .. }) {
                return Err(DriverError::refused(RefusalCode::UnsupportedPlatform, "unimplemented"));
            }
            Ok(())
        }
    }

    let eng = ComputerEngine::new(Arc::new(PreflightRefuseDriver(HarnessDriver::new())));
    let (lease, _, snap, _) = start_and_observe(&eng)?;
    let r = eng.act(&ActRequest {
        lease_id: lease,
        snapshot_id: snap,
        generation: None,
        permission_fingerprint: None,
        delivery_mode: None,
        tool_call_id: None,
        kind: ActionKind::WindowOp { operation: WindowOperation::Raise },
    });
    assert_eq!(r.effect.refusal_code(), Some(RefusalCode::UnsupportedPlatform));
    assert!(r.non_replayable_id.is_none(), "must not allocate a marker for a refused unimplemented WindowOp");
    Ok(())
}
