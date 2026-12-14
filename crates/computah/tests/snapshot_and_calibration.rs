//! Regression tests for P0/P1 macOS computer-use reliability fixes:
//! - Same-window calibration preservation (`screenshot -> read -> click(point)`)
//! - Same-window AX element & handle preservation (`read -> screenshot -> click(ref)`)
//! - Bounded 4-snapshot ring retention & clean handle eviction
//! - Traffic-light-only background `TitleBarClick` guard (tabs & foreground unblocked)
//! - `ComputerEngine::foreground()` activation & idempotent renewal

mod common;

use std::sync::Arc;

use computah::{
    ActRequest, ActionKind, ActionTarget, ComputerEngine, DeliveryMode, ElementTarget, ForegroundRequest, MouseButton,
    ObserveRequest, Rect, RefusalCode, StopRequest, SurfaceDriver,
};

use common::{HarnessDriver, start_and_observe};

#[test]
fn screenshot_then_read_preserves_calibration_and_resets_when_window_moves() -> Result<(), String> {
    let driver = HarnessDriver::new();
    let engine = ComputerEngine::new(Arc::clone(&driver) as Arc<dyn SurfaceDriver>);
    let (lease_id, generation, snap_shot, _) = start_and_observe(&engine)?;

    // `start_and_observe` ran with `include_screenshot: true` on an 800x600 window -> 400x300 image (scale 2.0).
    let read_obs = engine
        .observe(&ObserveRequest {
            lease_id: lease_id.clone(),
            generation: Some(generation),
            permission_fingerprint: Some("fp-v1".to_string()),
            include_screenshot: false,
            ..ObserveRequest::default()
        })
        .map_err(|e| e.message)?;
    assert_ne!(read_obs.snapshot_id, snap_shot);
    assert!((read_obs.scale_x - 2.0).abs() < 1e-6, "read must inherit scale_x from prior screenshot");
    assert!((read_obs.scale_y - 2.0).abs() < 1e-6, "read must inherit scale_y from prior screenshot");
    assert_eq!(read_obs.image_width, Some(400));
    assert_eq!(read_obs.image_height, Some(300));

    // Clicking an image-space point against the read-only snapshot maps through the preserved 2.0 scale.
    let click_req = ActRequest {
        lease_id: lease_id.clone(),
        snapshot_id: read_obs.snapshot_id,
        generation: Some(generation),
        permission_fingerprint: Some("fp-v1".to_string()),
        delivery_mode: None,
        tool_call_id: None,
        kind: ActionKind::Click {
            target: ActionTarget::Point { x: 100.0, y: 120.0 },
            button: MouseButton::Left,
            click_count: 1,
            modifiers: Vec::new(),
        },
    };
    let click = engine.act(&click_req);
    assert_eq!(click.effect.refusal_code(), None);
    let points = driver.dispatched_points.lock().map(|g| g.clone()).unwrap_or_default();
    assert_eq!(points.last().copied(), Some((Some((300.0, 340.0)), None)));

    // Moving the window to a negative origin and new size resets read calibration until re-captured.
    if let Ok(mut b) = driver.window_bounds.lock() {
        *b = Rect { x: -1600.0, y: -1300.0, width: 600.0, height: 150.0 };
    }
    let moved_read = engine
        .observe(&ObserveRequest {
            lease_id: lease_id.clone(),
            generation: Some(generation),
            permission_fingerprint: Some("fp-v1".to_string()),
            include_screenshot: false,
            ..ObserveRequest::default()
        })
        .map_err(|e| e.message)?;
    assert!((moved_read.scale_x - 1.0).abs() < 1e-6, "moved window must reset scale_x to 1.0");
    assert!((moved_read.scale_y - 1.0).abs() < 1e-6, "moved window must reset scale_y to 1.0");
    assert_eq!(moved_read.image_width, None);
    assert_eq!(moved_read.image_height, None);

    // Re-observing with a screenshot picks up the new scale (1.5x, 0.5x) and dispatches at the negative origin.
    let moved_shot = engine
        .observe(&ObserveRequest { lease_id, include_screenshot: true, ..ObserveRequest::default() })
        .map_err(|e| e.message)?;
    assert!((moved_shot.scale_x - 1.5).abs() < 1e-6 && (moved_shot.scale_y - 0.5).abs() < 1e-6);
    let moved_click = engine.act(&ActRequest { snapshot_id: moved_shot.snapshot_id, ..click_req });
    assert_eq!(moved_click.effect.refusal_code(), None);
    assert_eq!(
        driver.dispatched_points.lock().ok().and_then(|g| g.last().copied()),
        Some((Some((-1450.0, -1240.0)), None))
    );
    Ok(())
}

#[test]
fn read_then_screenshot_preserves_ax_elements_and_inherits_native_handles() -> Result<(), String> {
    let driver = HarnessDriver::new();
    let engine = ComputerEngine::new(Arc::clone(&driver) as Arc<dyn SurfaceDriver>);
    let (lease_id, generation, _, _) = start_and_observe(&engine)?;

    let read_obs = engine
        .observe(&ObserveRequest {
            lease_id: lease_id.clone(),
            generation: Some(generation),
            permission_fingerprint: Some("fp-v1".to_string()),
            include_screenshot: false,
            ..ObserveRequest::default()
        })
        .map_err(|e| e.message)?;
    let el2 = read_obs
        .elements
        .iter()
        .find(|e| e.element_id == 2)
        .ok_or_else(|| "missing element 2 in read observe".to_string())?;
    let target = ElementTarget { element_id: el2.element_id, element_token: el2.element_token.clone() };

    // Simulate a screenshot-only observe returning only the root window node (no child AX walk).
    if let Ok(mut tree) = driver.tree.lock() {
        tree.nodes.retain(|n| n.id == 1);
    }
    let shot_obs = engine
        .observe(&ObserveRequest {
            lease_id: lease_id.clone(),
            generation: Some(generation),
            permission_fingerprint: Some("fp-v1".to_string()),
            include_screenshot: true,
            ..ObserveRequest::default()
        })
        .map_err(|e| e.message)?;

    assert!(
        driver
            .inherited_snapshots
            .lock()
            .is_ok_and(|g| g.contains(&(read_obs.snapshot_id.clone(), shot_obs.snapshot_id.clone()))),
        "same-window screenshot observe must inherit native AX handles from the prior read snapshot"
    );

    // Acting with the prior read's element token succeeds against BOTH the new screenshot snapshot
    // (via inherited element summaries/handles) AND the original read snapshot (still in the ring).
    let act_on_shot = engine.act(&ActRequest {
        lease_id: lease_id.clone(),
        snapshot_id: shot_obs.snapshot_id,
        generation: Some(generation),
        permission_fingerprint: Some("fp-v1".to_string()),
        delivery_mode: None,
        tool_call_id: None,
        kind: ActionKind::SetValue { target: target.clone(), value: "FromShot".to_string() },
    });
    assert!(act_on_shot.effect.is_confirmed());

    let act_on_read = engine.act(&ActRequest {
        lease_id,
        snapshot_id: read_obs.snapshot_id,
        generation: Some(generation),
        permission_fingerprint: Some("fp-v1".to_string()),
        delivery_mode: None,
        tool_call_id: None,
        kind: ActionKind::SetValue { target, value: "FromRead".to_string() },
    });
    assert!(act_on_read.effect.is_confirmed());
    Ok(())
}

#[test]
fn snapshot_ring_evicts_after_four_and_stop_releases_all_remaining_handles() -> Result<(), String> {
    let driver = HarnessDriver::new();
    let engine = ComputerEngine::new(Arc::clone(&driver) as Arc<dyn SurfaceDriver>);
    let (lease_id, generation, snap1, target) = start_and_observe(&engine)?;

    let mut snaps = vec![snap1];
    let ring = computah::MAX_RETAINED_SNAPSHOTS_PER_WINDOW;
    for _ in 0..(ring + 1) {
        let obs = engine
            .observe(&ObserveRequest {
                lease_id: lease_id.clone(),
                generation: Some(generation),
                permission_fingerprint: Some("fp-v1".to_string()),
                include_screenshot: false,
                ..ObserveRequest::default()
            })
            .map_err(|e| e.message)?;
        snaps.push(obs.snapshot_id);
    }

    // Ring depth is `MAX_RETAINED_SNAPSHOTS_PER_WINDOW`: snaps[0..2] are evicted; snaps[2..] stay valid.
    let released = driver.released_snapshots.lock().map(|g| g.clone()).unwrap_or_default();
    assert!(released.contains(&snaps[0]));
    assert!(released.contains(&snaps[1]));
    assert!(!released.contains(&snaps[2]));

    let stale = engine.act(&ActRequest {
        lease_id: lease_id.clone(),
        snapshot_id: snaps[1].clone(),
        generation: Some(generation),
        permission_fingerprint: Some("fp-v1".to_string()),
        delivery_mode: None,
        tool_call_id: None,
        kind: ActionKind::SetValue { target: target.clone(), value: "stale".to_string() },
    });
    assert_eq!(stale.effect.refusal_code(), Some(RefusalCode::StaleSnapshot));

    let still_valid = engine.act(&ActRequest {
        lease_id: lease_id.clone(),
        snapshot_id: snaps[2].clone(),
        generation: Some(generation),
        permission_fingerprint: Some("fp-v1".to_string()),
        delivery_mode: None,
        tool_call_id: None,
        kind: ActionKind::SetValue { target: target.clone(), value: "valid".to_string() },
    });
    assert!(still_valid.effect.is_confirmed());

    // Stopping the lease releases the remaining 4 retained snapshots.
    engine
        .stop(&StopRequest { lease_id: lease_id.clone(), user_initiated: false, reason: None })
        .map_err(|e| e.message)?;
    let released_after_stop = driver.released_snapshots.lock().map(|g| g.clone()).unwrap_or_default();
    let replay_target = target;
    for id in &snaps[2..] {
        assert!(released_after_stop.contains(id), "stop must release retained snapshot {id}");
    }
    let dispatched = driver.dispatched();
    let replay = engine.act(&ActRequest {
        lease_id,
        snapshot_id: snaps[2].clone(),
        generation: Some(generation),
        permission_fingerprint: Some("fp-v1".to_string()),
        delivery_mode: None,
        tool_call_id: None,
        kind: ActionKind::SetValue { target: replay_target, value: "after stop".to_string() },
    });
    assert!(replay.effect.refusal_code().is_some(), "acting on a snapshot after stop must refuse");
    assert_eq!(driver.dispatched(), dispatched);
    Ok(())
}

#[test]
fn foreground_allows_traffic_light_clicks_while_background_blocks_only_traffic_lights() -> Result<(), String> {
    let driver = HarnessDriver::new();
    let engine = ComputerEngine::new(Arc::clone(&driver) as Arc<dyn SurfaceDriver>);
    let (lease_id, generation, snap_id, _) = start_and_observe(&engine)?;

    // Background click in traffic lights (x=20 -> dx=40 < 78, y=6 -> dy=12 < 28) is refused.
    let bg_traffic = engine.act(&ActRequest {
        lease_id: lease_id.clone(),
        snapshot_id: snap_id.clone(),
        generation: Some(generation),
        permission_fingerprint: Some("fp-v1".to_string()),
        delivery_mode: Some(DeliveryMode::Background),
        tool_call_id: None,
        kind: ActionKind::Click {
            target: ActionTarget::Point { x: 20.0, y: 6.0 },
            button: MouseButton::Left,
            click_count: 1,
            modifiers: Vec::new(),
        },
    });
    assert_eq!(bg_traffic.effect.refusal_code(), Some(RefusalCode::TitleBarClick));

    // Background click on a browser/Electron tab (x=60 -> dx=120 >= 78, y=6 -> dy=12) is allowed.
    let bg_tab = engine.act(&ActRequest {
        lease_id: lease_id.clone(),
        snapshot_id: snap_id.clone(),
        generation: Some(generation),
        permission_fingerprint: Some("fp-v1".to_string()),
        delivery_mode: Some(DeliveryMode::Background),
        tool_call_id: None,
        kind: ActionKind::Click {
            target: ActionTarget::Point { x: 60.0, y: 6.0 },
            button: MouseButton::Left,
            click_count: 1,
            modifiers: Vec::new(),
        },
    });
    assert_eq!(bg_tab.effect.refusal_code(), None);

    // Foreground mode permits clicking anywhere in the window including the top-left corner.
    engine
        .foreground(&ForegroundRequest {
            lease_id: lease_id.clone(),
            reason: "window control".to_string(),
            window_id: None,
            max_duration_ms: Some(15_000),
        })
        .map_err(|e| e.message)?;
    let fg_traffic = engine.act(&ActRequest {
        lease_id,
        snapshot_id: snap_id,
        generation: Some(generation),
        permission_fingerprint: Some("fp-v1".to_string()),
        delivery_mode: Some(DeliveryMode::Foreground),
        tool_call_id: None,
        kind: ActionKind::Click {
            target: ActionTarget::Point { x: 20.0, y: 6.0 },
            button: MouseButton::Left,
            click_count: 1,
            modifiers: Vec::new(),
        },
    });
    assert_eq!(fg_traffic.effect.refusal_code(), None);
    Ok(())
}
