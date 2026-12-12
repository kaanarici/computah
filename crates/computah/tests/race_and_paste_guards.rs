//! Turn-2 regressions: in-flight revocation fence (stop / `-3817` / Escape mid-action), the
//! foreground-acquisition `-3817` race, target-less Paste, replaced-lease indicator cleanup,
//! the clipboard change-count restore rule, and observe-surface wire names.

mod common;

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use computah::platform::planner::clipboard_restore_allowed;
use computah::{
    ActRequest, ActionKind, ActionTarget, AxTree, ComputerEngine, DeliveryMode, DriverError, ForegroundRequest,
    ObserveRequest, ObserveSurface, RefusalCode, RootKind, StartRequest, SurfaceDriver, TreeOutputMode,
};

use common::{HarnessDriver, start_and_observe};

fn drag(lease: &str, generation: u64, snap: &str, mode: Option<DeliveryMode>) -> ActRequest {
    ActRequest {
        lease_id: lease.to_string(),
        snapshot_id: snap.to_string(),
        generation: Some(generation),
        permission_fingerprint: Some("fp-v1".to_string()),
        delivery_mode: mode,
        tool_call_id: Some("drag-1".to_string()),
        kind: ActionKind::Drag {
            from: ActionTarget::Point { x: 100.0, y: 200.0 },
            to: ActionTarget::Point { x: 300.0, y: 250.0 },
        },
    }
}

#[test]
fn focus_notice_names_its_action_and_is_reported_once() -> Result<(), String> {
    let d = HarnessDriver::new();
    let e = ComputerEngine::new(Arc::clone(&d) as Arc<dyn SurfaceDriver>);
    let (lease, generation, snap, target) = start_and_observe(&e)?;
    let set = |value: &str| ActRequest {
        kind: ActionKind::SetValue { target: target.clone(), value: value.to_string() },
        ..drag(&lease, generation, &snap, None)
    };
    let note = |action: &str, text: &str| {
        d.focus_notices.lock().map(|mut g| g.push((action.to_string(), text.to_string()))).map_err(|e| e.to_string())
    };
    note("", "the app took the focus")?;
    assert_eq!(e.act(&set("one")).summary.as_deref(), Some("focus: the app took the focus"), "its own action");
    assert_eq!(e.act(&set("two")).summary, None, "a notice is reported once");
    note("nr-earlier", "again")?;
    let dragged = serde_json::to_string(&e.act(&drag(&lease, generation, &snap, None))).map_err(|e| e.to_string())?;
    assert!(dragged.contains("dispatched (focus: after action nr-earlier, again)") && !dragged.contains("summary"), "{dragged}");
    Ok(())
}

#[test]
fn sharing_stopped_mid_action_trips_fence_and_never_returns_success() -> Result<(), String> {
    let d = HarnessDriver::new();
    let e = ComputerEngine::new(Arc::clone(&d) as Arc<dyn SurfaceDriver>);
    let (lease, generation, snap, _) = start_and_observe(&e)?;
    if let Ok(mut g) = d.revoke_during_action.lock() {
        *g = Some(lease.clone());
    }

    let receipt = e.act(&drag(&lease, generation, &snap, None));
    assert!(d.fence_seen_revoked.load(Ordering::SeqCst), "driver must observe the fence trip mid-action");
    assert_eq!(receipt.effect.refusal_code(), Some(RefusalCode::LeaseRevoked));
    assert!(receipt.non_replayable_id.is_some(), "input may have been posted: the marker must stay attached");
    assert_eq!(e.active_lease_count(), 0);
    Ok(())
}

#[test]
fn escape_mid_foreground_action_trips_fence_and_releases_lock() -> Result<(), String> {
    let d = HarnessDriver::new();
    let e = ComputerEngine::new(Arc::clone(&d) as Arc<dyn SurfaceDriver>);
    let (lease, generation, snap, _) = start_and_observe(&e)?;
    let fg = e
        .foreground(&ForegroundRequest { lease_id: lease.clone(), reason: "drag".to_string(), ..ForegroundRequest::default() })
        .map_err(|err| err.message)?;
    if let Ok(mut g) = d.escape_during_action.lock() {
        *g = Some(fg.foreground_id.clone());
    }

    let receipt = e.act(&drag(&lease, generation, &snap, Some(DeliveryMode::Foreground)));
    assert!(d.fence_seen_revoked.load(Ordering::SeqCst));
    assert_eq!(receipt.effect.refusal_code(), Some(RefusalCode::LeaseRevoked));
    assert_eq!(e.status().foreground_lease, None);
    assert_eq!(HarnessDriver::list(&d.left_ids), vec![fg.foreground_id], "teardown is keyed by the foreground_id");
    Ok(())
}

#[test]
fn sharing_stopped_during_foreground_engage_never_leaks_native_lock() -> Result<(), String> {
    let d = HarnessDriver::new();
    let e = ComputerEngine::new(Arc::clone(&d) as Arc<dyn SurfaceDriver>);
    let (lease, _, _, _) = start_and_observe(&e)?;
    if let Ok(mut g) = d.revoke_during_enter.lock() {
        *g = Some(lease.clone());
    }

    let res = e.foreground(&ForegroundRequest { lease_id: lease, reason: "race".to_string(), ..ForegroundRequest::default() });
    assert_eq!(res.err().and_then(|err| err.refusal), Some(RefusalCode::LeaseRevoked), "must be refused, not active");
    let entered = HarnessDriver::list(&d.entered_ids);
    assert_eq!(entered.len(), 1);
    assert!(
        HarnessDriver::list(&d.left_ids).contains(&entered[0]),
        "the native lock engaged for the revoked reservation must be torn down by its foreground_id"
    );
    assert_eq!(e.status().foreground_lease, None);
    Ok(())
}

#[test]
fn paste_without_target_is_allowed() -> Result<(), String> {
    let d = HarnessDriver::new();
    let e = ComputerEngine::new(Arc::clone(&d) as Arc<dyn SurfaceDriver>);
    let (lease, generation, snap, _) = start_and_observe(&e)?;
    // Authorized target-less paste dispatches to the currently focused non-secure element.
    let receipt = e.act(&ActRequest {
        lease_id: lease,
        snapshot_id: snap,
        generation: Some(generation),
        permission_fingerprint: Some("fp-v1".to_string()),
        delivery_mode: None,
        tool_call_id: None,
        kind: ActionKind::Paste { text: "payload".to_string(), target: None },
    });
    assert_eq!(receipt.effect.refusal_code(), None);
    assert_eq!(d.dispatched(), 1);

    Ok(())
}

#[test]
fn replacing_a_lease_stops_the_replaced_lease_indicator() -> Result<(), String> {
    let d = HarnessDriver::new();
    let e = ComputerEngine::new(Arc::clone(&d) as Arc<dyn SurfaceDriver>);
    let start = |reset| StartRequest {
        session_id: "sess-1".to_string(),
        app_id: Some("com.example.notes".to_string()),
        pid: None,
        window_id: Some(42),
        permission_fingerprint: "fp-v1".to_string(),
        delivery_mode: DeliveryMode::Background,
        reset_user_stop: reset,
        launch_if_closed: false,
    };
    let first = e.start(&start(false)).map_err(|err| err.message)?;
    let second = e.start(&start(false)).map_err(|err| err.message)?;
    assert_ne!(first.lease_id, second.lease_id);
    assert!(second.generation > first.generation);
    assert_eq!(
        HarnessDriver::list(&d.stopped_leases),
        vec![first.lease_id],
        "replaced lease must get on_lease_stopped"
    );
    assert_eq!(e.active_lease_count(), 1);
    Ok(())
}

#[test]
fn clipboard_is_restored_only_when_nobody_else_wrote_to_it() {
    assert!(clipboard_restore_allowed(41, Some(41)));
    assert!(!clipboard_restore_allowed(41, Some(42)), "user copied during the wait: never clobber it");
    assert!(!clipboard_restore_allowed(41, None));
}

struct SurfaceCaptureDriver {
    inner: Arc<HarnessDriver>,
    surfaces: Mutex<Vec<ObserveSurface>>,
}

impl SurfaceDriver for SurfaceCaptureDriver {
    crate::delegate!(
        inner: platform_name, minimum_os, capabilities, permissions, list_apps, list_windows, window_bounds, verify_app_identity, observe_tree, capture_window, perform_action, enter_foreground
    );
    fn human_interacted_since(&self, _: u32, _: u64, _: u64) -> bool {
        false
    }
    fn observe_surface_tree(
        &self,
        p: u32,
        w: Option<u64>,
        _explicit_window: bool,
        surface: ObserveSurface,
        wh: bool,
        m: usize,
        s: &str,
    ) -> Result<AxTree, DriverError> {
        if let Ok(mut guard) = self.surfaces.lock() {
            guard.push(surface);
        }
        let mut tree = self.inner.observe_tree(p, w, wh, m, s)?;
        if matches!(surface, ObserveSurface::Menubar | ObserveSurface::Menu) {
            tree.root_kind = RootKind::Menu;
            tree.title = "Menu Bar".to_string();
        }
        Ok(tree)
    }
    fn leave_foreground(&self, f: &str) {
        self.inner.leave_foreground(f);
    }
}

#[test]
fn p0_4_observe_surface_deserializes_forwards_and_isolates_diff_baselines() -> Result<(), String> {
    for (raw, expected) in [
        ("window", ObserveSurface::Window),
        ("focused", ObserveSurface::Focused),
        ("menubar", ObserveSurface::Menubar),
        ("menu", ObserveSurface::Menu),
        ("sheet", ObserveSurface::Sheet),
        ("popover", ObserveSurface::Popover),
        ("alert", ObserveSurface::Alert),
    ] {
        let req: ObserveRequest =
            serde_json::from_str(&format!(r#"{{"lease_id":"L1","surface":"{raw}"}}"#)).map_err(|e| e.to_string())?;
        assert_eq!(req.surface, expected);
    }
    let default_req: ObserveRequest = serde_json::from_str(r#"{"lease_id":"L1"}"#).map_err(|e| e.to_string())?;
    assert_eq!(default_req.surface, ObserveSurface::Window);

    let driver = Arc::new(SurfaceCaptureDriver { inner: HarnessDriver::new(), surfaces: Mutex::new(Vec::new()) });
    let engine = ComputerEngine::new(Arc::clone(&driver) as Arc<dyn SurfaceDriver>);
    let started = engine
        .start(&StartRequest {
            session_id: "surf-1".to_string(),
            app_id: Some("com.example.notes".to_string()),
            pid: None,
            window_id: Some(42),
            permission_fingerprint: "fp-v1".to_string(),
            delivery_mode: DeliveryMode::Background,
            reset_user_stop: false,
            launch_if_closed: false,
        })
        .map_err(|e| e.message)?;

    let win_obs = engine
        .observe(&ObserveRequest {
            lease_id: started.lease_id.clone(),
            generation: Some(started.generation),
            permission_fingerprint: Some("fp-v1".to_string()),
            surface: ObserveSurface::Window,
            ..ObserveRequest::default()
        })
        .map_err(|e| e.message)?;
    assert_eq!(win_obs.root_kind, RootKind::Window);
    assert_eq!(win_obs.output_mode, TreeOutputMode::Full);

    let bar_first = engine
        .observe(&ObserveRequest {
            lease_id: started.lease_id.clone(),
            generation: Some(started.generation),
            permission_fingerprint: Some("fp-v1".to_string()),
            surface: ObserveSurface::Menubar,
            include_screenshot: true,
            ..ObserveRequest::default()
        })
        .map_err(|e| e.message)?;
    assert_eq!(bar_first.root_kind, RootKind::Menu);
    assert_eq!(bar_first.output_mode, TreeOutputMode::Full, "distinct surface must not diff against window baseline");

    let bar_second = engine
        .observe(&ObserveRequest {
            lease_id: started.lease_id,
            generation: Some(started.generation),
            permission_fingerprint: Some("fp-v1".to_string()),
            surface: ObserveSurface::Menubar,
            ..ObserveRequest::default()
        })
        .map_err(|e| e.message)?;
    assert_eq!(bar_second.output_mode, TreeOutputMode::Unchanged, "same surface keeps its own diff baseline");
    assert_eq!(
        driver.surfaces.lock().map(|g| g.clone()).unwrap_or_default(),
        vec![ObserveSurface::Window, ObserveSurface::Menubar, ObserveSurface::Menubar]
    );
    Ok(())
}
