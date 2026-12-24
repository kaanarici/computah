//! Regression tests for P0/P1 macOS computer-use reliability fixes:
//! - Same-window calibration preservation (`screenshot -> read -> click(point)`)
//! - Same-window AX element & handle preservation (`read -> screenshot -> click(ref)`)
//! - Bounded 4-snapshot ring retention & clean handle eviction
//! - Traffic-light-only background `TitleBarClick` guard (tabs & foreground unblocked)
//! - `ComputerEngine::foreground()` activation & idempotent renewal

mod common;

use computah::{
    ActRequest, ActionTarget, DeliveryMode, ForegroundRequest, ObserveRequest, Rect, RefusalCode, StopRequest,
};

use common::{
    HarnessDriver, act_req, click, engine, observe, observe_req, set_value, start_and_observe, target,
};

#[test]
fn screenshot_then_read_preserves_calibration_and_resets_when_window_moves() -> Result<(), String> {
    let driver = HarnessDriver::new();
    let engine = engine(&driver);
    let (lease_id, _, snap_shot, _) = start_and_observe(&engine)?;
    let click_at = |snap: &str| {
        let click = act_req(&lease_id, snap, click(ActionTarget::Point { x: 100.0, y: 120.0 }));
        assert_eq!(engine.act(&click).effect.refusal_code(), None);
        driver.dispatched_points.lock().ok().and_then(|g| g.last().copied())
    };

    // `start_and_observe` ran with `include_screenshot: true` on an 800x600 window -> 400x300 image (scale 2.0).
    let read_obs = observe(&engine, &observe_req(&lease_id))?;
    assert_ne!(read_obs.snapshot_id, snap_shot);
    assert!((read_obs.scale_x - 2.0).abs() < 1e-6, "read must inherit scale_x from prior screenshot");
    assert!((read_obs.scale_y - 2.0).abs() < 1e-6, "read must inherit scale_y from prior screenshot");
    assert_eq!(read_obs.image_width, Some(400));
    assert_eq!(read_obs.image_height, Some(300));

    // Clicking an image-space point against the read-only snapshot maps through the preserved 2.0 scale.
    assert_eq!(click_at(&read_obs.snapshot_id), Some((Some((300.0, 340.0)), None)));

    // Moving the window to a negative origin and new size resets read calibration until re-captured.
    if let Ok(mut b) = driver.window_bounds.lock() {
        *b = Rect { x: -1600.0, y: -1300.0, width: 600.0, height: 150.0 };
    }
    let moved_read = observe(&engine, &observe_req(&lease_id))?;
    assert!((moved_read.scale_x - 1.0).abs() < 1e-6, "moved window must reset scale_x to 1.0");
    assert!((moved_read.scale_y - 1.0).abs() < 1e-6, "moved window must reset scale_y to 1.0");
    assert_eq!(moved_read.image_width, None);
    assert_eq!(moved_read.image_height, None);

    // Re-observing with a screenshot picks up the new scale (1.5x, 0.5x) and dispatches at the negative origin.
    let moved_shot = observe(&engine, &ObserveRequest { include_screenshot: true, ..observe_req(&lease_id) })?;
    assert!((moved_shot.scale_x - 1.5).abs() < 1e-6 && (moved_shot.scale_y - 0.5).abs() < 1e-6);
    assert_eq!(click_at(&moved_shot.snapshot_id), Some((Some((-1450.0, -1240.0)), None)));
    Ok(())
}

#[test]
fn read_then_screenshot_preserves_ax_elements_and_inherits_native_handles() -> Result<(), String> {
    let driver = HarnessDriver::new();
    let engine = engine(&driver);
    let (lease_id, _, _, _) = start_and_observe(&engine)?;

    let read_obs = observe(&engine, &observe_req(&lease_id))?;
    let target = target(read_obs.elements.iter().find(|e| e.element_id == 2).ok_or("missing element 2")?);

    // Simulate a screenshot-only observe returning only the root window node (no child AX walk).
    if let Ok(mut tree) = driver.tree.lock() {
        tree.nodes.retain(|n| n.id == 1);
    }
    let shot_obs = observe(&engine, &ObserveRequest { include_screenshot: true, ..observe_req(&lease_id) })?;

    assert!(
        driver
            .inherited_snapshots
            .lock()
            .is_ok_and(|g| g.contains(&(read_obs.snapshot_id.clone(), shot_obs.snapshot_id.clone()))),
        "same-window screenshot observe must inherit native AX handles from the prior read snapshot"
    );

    // Acting with the prior read's element token succeeds against BOTH the new screenshot snapshot
    // (via inherited element summaries/handles) AND the original read snapshot (still in the ring).
    for snap in [&shot_obs.snapshot_id, &read_obs.snapshot_id] {
        assert!(engine.act(&act_req(&lease_id, snap, set_value(&target, "text"))).effect.is_confirmed(), "{snap}");
    }
    Ok(())
}

#[test]
fn snapshot_ring_evicts_after_four_and_stop_releases_all_remaining_handles() -> Result<(), String> {
    let driver = HarnessDriver::new();
    let engine = engine(&driver);
    let (lease_id, _, snap1, target) = start_and_observe(&engine)?;
    let act = |snap: &str| engine.act(&act_req(&lease_id, snap, set_value(&target, "text"))).effect;

    let mut snaps = vec![snap1];
    for _ in 0..=computah::MAX_RETAINED_SNAPSHOTS_PER_WINDOW {
        snaps.push(observe(&engine, &observe_req(&lease_id))?.snapshot_id);
    }

    // Ring depth is `MAX_RETAINED_SNAPSHOTS_PER_WINDOW`: snaps[0..2] are evicted; snaps[2..] stay valid.
    let released = HarnessDriver::list(&driver.released_snapshots);
    assert!(released.contains(&snaps[0]));
    assert!(released.contains(&snaps[1]));
    assert!(!released.contains(&snaps[2]));
    assert_eq!(act(&snaps[1]).refusal_code(), Some(RefusalCode::StaleSnapshot));
    assert!(act(&snaps[2]).is_confirmed());

    // Stopping the lease releases every retained snapshot.
    engine
        .stop(&StopRequest { lease_id: lease_id.clone(), user_initiated: false, reason: None })
        .map_err(|e| e.message)?;
    let released_after_stop = HarnessDriver::list(&driver.released_snapshots);
    for id in &snaps[2..] {
        assert!(released_after_stop.contains(id), "stop must release retained snapshot {id}");
    }
    let dispatched = driver.dispatched();
    assert!(act(&snaps[2]).refusal_code().is_some(), "acting on a snapshot after stop must refuse");
    assert_eq!(driver.dispatched(), dispatched);
    Ok(())
}

#[test]
fn foreground_allows_traffic_light_clicks_while_background_blocks_only_traffic_lights() -> Result<(), String> {
    let engine = engine(&HarnessDriver::new());
    let (lease_id, _, snap_id, _) = start_and_observe(&engine)?;
    let refusal = |mode, x| {
        let click = act_req(&lease_id, &snap_id, click(ActionTarget::Point { x, y: 6.0 }));
        engine.act(&ActRequest { delivery_mode: Some(mode), ..click }).effect.refusal_code()
    };

    // Background click in traffic lights (x=20 -> dx=40 < 78, y=6 -> dy=12 < 28) is refused.
    assert_eq!(refusal(DeliveryMode::Background, 20.0), Some(RefusalCode::TitleBarClick));
    // Background click on a browser/Electron tab (x=60 -> dx=120 >= 78, y=6 -> dy=12) is allowed.
    assert_eq!(refusal(DeliveryMode::Background, 60.0), None);

    // Foreground mode permits clicking anywhere in the window including the top-left corner.
    let fg = ForegroundRequest { lease_id: lease_id.clone(), reason: "window control".into(), ..Default::default() };
    engine.foreground(&fg).map_err(|e| e.message)?;
    assert_eq!(refusal(DeliveryMode::Foreground, 20.0), None);
    Ok(())
}
