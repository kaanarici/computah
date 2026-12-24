//! Turn-3 regressions: one foreground reservation per lease, Escape and watchdogs keyed by
//! `foreground_id`, watchdogs armed at the reservation's absolute expiry, preview pixels discarded
//! after a mid-capture revocation, one in-window check for every pointer target, the event-tap mask
//! predicate, the blocked paste chord, and `launch_if_closed`.

mod common;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use computah::platform::planner::new_event_tap_grants;
use computah::policy::{PlatformOs, blocked_app_reason, refused_key_chord_in_mode_for_platform};
use computah::{
    ActRequest, ActionKind, ActionTarget, AsyncEvent, ComputerEngine, DeliveryMode, DriverError, EndForegroundRequest,
    ForegroundRequest, PreviewRequest, Rect, RefusalCode, StartRequest, SurfaceDriver,
};

use common::{HarnessDriver, act_req, app, click, engine, refusal, start_and_observe, start_req};

fn start(session: &str, app_id: &str, launch_if_closed: bool) -> StartRequest {
    StartRequest { launch_if_closed, ..start_req(session, app_id, Some(42), "fp") }
}

fn fg(lease_id: &str, max_duration_ms: Option<u64>) -> ForegroundRequest {
    ForegroundRequest { lease_id: lease_id.to_string(), reason: "test".to_string(), max_duration_ms, window_id: None }
}

fn end(lease_id: &str, foreground_id: Option<String>) -> EndForegroundRequest {
    EndForegroundRequest { lease_id: lease_id.to_string(), foreground_id, reason: None }
}

fn ended(events: &[AsyncEvent], fg_id: &str, why: &str) -> bool {
    events.iter().any(|ev| {
        matches!(ev, AsyncEvent::ForegroundEnded { foreground_id, reason, .. } if foreground_id == fg_id && reason == why)
    })
}

#[test]
fn same_lease_reacquire_is_idempotent_same_session_hands_off_and_cross_session_is_busy() -> Result<(), String> {
    let d = HarnessDriver::new();
    if let Ok(mut apps) = d.apps.lock() {
        apps.push(app("com.example.other", 5001));
        apps.push(app("com.example.peer", 5001));
    }
    let e = engine(&d);
    let (lease, _, _, _) = start_and_observe(&e)?;
    let missing = e.foreground(&ForegroundRequest { window_id: Some(43), ..fg(&lease, None) });
    assert_eq!(refusal(missing), Some(RefusalCode::WindowMoved));
    let first = e.foreground(&fg(&lease, None)).map_err(|err| err.message)?;
    // Re-acquiring foreground for the same lease is idempotent: reuses the existing native lock
    // and re-activates the leased app/window without orphaning a second lock.
    let renewal = ForegroundRequest { window_id: Some(42), ..fg(&lease, Some(30_000)) };
    let again = e.foreground(&renewal).map_err(|err| err.message)?;
    assert_eq!(again.foreground_id, first.foreground_id);
    assert_eq!(d.foreground_entries.load(Ordering::SeqCst), 1, "no second native lock may be engaged");
    let calls = d.foreground_activations.lock().map_err(|err| err.to_string())?.clone();
    assert_eq!(calls, vec![(5001, Some(42)), (5001, Some(42))]);
    assert_eq!(e.status().foreground_lease.as_deref(), Some(lease.as_str()));

    // A different session's lease is STILL refused with ForegroundBusy.
    let foreign = e.start(&start("sess-2", "com.example.other", false)).map_err(|err| err.message)?;
    let busy = e.foreground(&fg(&foreign.lease_id, None));
    assert_eq!(refusal(busy), Some(RefusalCode::ForegroundBusy));
    assert_eq!(d.foreground_entries.load(Ordering::SeqCst), 1);

    // Another lease in the SAME session ("sess-1") cleanly hands off foreground without ForegroundBusy.
    let peer = e.start(&start("sess-1", "com.example.peer", false)).map_err(|err| err.message)?;
    let handed = e.foreground(&fg(&peer.lease_id, None)).map_err(|err| err.message)?;
    assert_ne!(handed.foreground_id, first.foreground_id);
    assert_eq!(d.foreground_exits.load(Ordering::SeqCst), 1, "previous lease lock must exit on handoff");
    assert_eq!(d.foreground_entries.load(Ordering::SeqCst), 2, "new lease acquires its own native lock");
    assert_eq!(e.status().foreground_lease.as_deref(), Some(peer.lease_id.as_str()));
    assert!(ended(&e.drain_events(), &first.foreground_id, "handed_off"));

    e.end_foreground(&end(&peer.lease_id, None)).map_err(|err| err.message)?;
    assert_eq!(d.last_foreground.lock().ok().and_then(|g| g.clone()), Some(handed.foreground_id.clone()));
    assert_eq!(d.foreground_exits.load(Ordering::SeqCst), 2);

    // A late end carrying a retired reservation's id never releases the lease's next one.
    let second = e.foreground(&fg(&lease, None)).map_err(|err| err.message)?;
    let stale = e.end_foreground(&end(&lease, Some(first.foreground_id))).map_err(|err| err.message)?;
    assert!(!stale.ended);
    assert_eq!(e.status().foreground_lease.as_deref(), Some(lease.as_str()));
    assert!(e.end_foreground(&end(&lease, Some(second.foreground_id))).map_err(|err| err.message)?.ended);
    Ok(())
}

#[test]
fn late_escape_stops_only_its_own_reservation_owner_and_spares_the_new_watchdog() -> Result<(), String> {
    let d = HarnessDriver::new();
    if let Ok(mut apps) = d.apps.lock() {
        apps.push(app("com.example.other", 5001));
        apps.push(app("com.example.peer", 5001));
    }
    let e = engine(&d);
    let a = e.start(&start("A", "com.example.notes", false)).map_err(|err| err.message)?;
    let b = e.start(&start("B", "com.example.other", false)).map_err(|err| err.message)?;
    let fg_a = e.foreground(&fg(&a.lease_id, None)).map_err(|err| err.message)?;
    e.end_foreground(&end(&a.lease_id, None)).map_err(|err| err.message)?;
    let fg_b = e.foreground(&fg(&b.lease_id, Some(120))).map_err(|err| err.message)?;

    // The Escape that A's (already torn down) lock latched is delivered only now.
    d.fire_escape(&fg_a.foreground_id);
    assert_eq!(e.status().foreground_lease.as_deref(), Some(b.lease_id.as_str()), "B keeps its reservation");
    assert_eq!(e.active_lease_count(), 1, "A (the lease Escape was aimed at) is stopped");
    assert_eq!(d.foreground_exits.load(Ordering::SeqCst), 1, "B's native lock was not torn down");

    // B's watchdog was not cancelled by A's Escape cleanup: it still fires on time.
    thread::sleep(Duration::from_millis(320));
    assert_eq!(e.status().foreground_lease, None);
    assert!(ended(&e.drain_events(), &fg_b.foreground_id, "foreground_timeout"));
    Ok(())
}

#[test]
fn watchdog_fires_at_the_reservation_expiry_not_a_full_duration_after_engage() -> Result<(), String> {
    let d = HarnessDriver::new();
    d.enter_delay_ms.store(400, Ordering::SeqCst);
    let e = engine(&d);
    let (lease, _, _, _) = start_and_observe(&e)?;
    // Reserved for 600 ms; the native lock takes 400 ms of that to engage.
    let res = e.foreground(&fg(&lease, Some(600))).map_err(|err| err.message)?;
    thread::sleep(Duration::from_millis(400));
    // ~800 ms after acquisition: 200 ms past the 600 ms expiry, 200 ms before 400 + 600 = 1000 ms.
    assert!(ended(&e.drain_events(), &res.foreground_id, "foreground_timeout"));
    assert_eq!(e.status().foreground_lease, None);
    assert_eq!(d.foreground_exits.load(Ordering::SeqCst), 1);
    Ok(())
}

#[test]
fn preview_discards_pixels_when_sharing_is_revoked_mid_capture() -> Result<(), String> {
    let d = HarnessDriver::new();
    let e = engine(&d);
    let (lease, _, _, _) = start_and_observe(&e)?;
    if let Ok(mut g) = d.stop_sharing_during_capture.lock() {
        *g = Some(lease.clone());
    }
    let res = e.preview(&PreviewRequest { lease_id: lease, window_id: None, max_side: None, if_changed_hash: None });
    assert_eq!(refusal(res), Some(RefusalCode::LeaseRevoked));
    assert_eq!(e.active_lease_count(), 0);
    Ok(())
}

#[test]
fn off_window_element_center_never_reaches_the_driver() -> Result<(), String> {
    let d = HarnessDriver::new();
    if let Ok(mut tree) = d.tree.lock()
        && let Some(node) = tree.nodes.iter_mut().find(|n| n.id == 2)
    {
        // Scrolled far below the 100..700 window: its cached center is outside the window.
        node.bounds = Some(Rect { x: 140.0, y: 2_000.0, width: 240.0, height: 30.0 });
    }
    let e = engine(&d);
    let (lease, _, snap, el) = start_and_observe(&e)?;
    let receipt = e.act(&act_req(&lease, &snap, click(ActionTarget::Element(el))));
    assert_eq!(receipt.effect.refusal_code(), None);
    let points = d.dispatched_points.lock().map(|g| g.clone()).unwrap_or_default();
    assert_eq!(points, vec![(None, None)], "only in-window points may be handed to the driver");
    Ok(())
}

#[test]
fn contained_point_is_the_single_finite_in_window_check() {
    let w = Rect { x: 100.0, y: 100.0, width: 800.0, height: 600.0 };
    assert_eq!(w.contained_point((150.0, 150.0)), Some((150.0, 150.0)));
    assert_eq!(w.contained_point((150.0, 2_000.0)), None);
    assert_eq!(w.contained_point((f64::NAN, 150.0)), None);
    assert_eq!(w.contained_point((150.0, f64::INFINITY)), None);
}

#[test]
fn event_tap_mask_predicate_fails_closed() {
    const KEYS: u64 = (1 << 10) | (1 << 11);
    let me = 77;
    let full = (9, 0, me, 0, KEYS | (1 << 1));
    assert!(new_event_tap_grants(&[1, 2], &[(1, 0, 5, 0, KEYS), full], me, 0, KEYS));
    assert!(!new_event_tap_grants(&[1], &[(9, 0, me, 0, 1 << 1)], me, 0, KEYS), "stripped key bits");
    assert!(!new_event_tap_grants(&[9], &[full], me, 0, KEYS), "pre-existing tap is not ours");
    assert!(!new_event_tap_grants(&[], &[(9, 2, me, 0, KEYS)], me, 0, KEYS), "other tap point");
    assert!(!new_event_tap_grants(&[], &[(9, 0, 5, 0, KEYS)], me, 0, KEYS), "other process");
    assert!(!new_event_tap_grants(&[], &[(9, 0, me, 123, KEYS)], me, 0, KEYS), "per-process tap");
    assert!(!new_event_tap_grants(&[], &[], me, 0, KEYS), "tap missing from the list");
}

#[test]
fn paste_and_clipboard_chords_are_blocked_in_background_in_any_modifier_order() {
    for chord in ["alt+shift+cmd+v", "cmd+shift+alt+v", "cmd+alt+v", "ctrl+cmd+v", "alt+cmd+c", "shift+cmd+x"] {
        assert!(refused_key_chord_in_mode_for_platform(chord, DeliveryMode::Background, PlatformOs::MacOs).is_some(), "{chord}");
        assert!(refused_key_chord_in_mode_for_platform(chord, DeliveryMode::Foreground, PlatformOs::MacOs).is_none(), "{chord}");
    }
    for platform in [PlatformOs::Windows, PlatformOs::Linux] {
        for chord in ["alt+shift+ctrl+v", "ctrl+shift+v", "ctrl+c", "shift+ctrl+x"] {
            assert!(refused_key_chord_in_mode_for_platform(chord, DeliveryMode::Background, platform).is_some(), "{chord} ({platform:?})");
            assert!(refused_key_chord_in_mode_for_platform(chord, DeliveryMode::Foreground, platform).is_none(), "{chord} ({platform:?})");
        }
    }
    assert!(blocked_app_reason("org.keepassxc.keepassxc").is_some());
}

#[test]
fn launch_if_closed_refuses_blocked_apps_before_launching_anything() {
    let d = HarnessDriver::new();
    let e = engine(&d);
    for (id, code) in [("com.1password.1password", RefusalCode::BlockedApp), ("-n", RefusalCode::InvalidAction)] {
        let res = e.start(&start("S", id, true));
        assert_eq!(res.err().and_then(|err| err.refusal), Some(code), "{id}");
    }
    assert!(e.start(&start("S", "com.example.closed", false)).is_err(), "no launch unless asked");
    assert!(d.launched.lock().is_ok_and(|g| g.is_empty()), "nothing may be launched");
}

#[test]
fn launch_if_closed_launches_in_background_then_leases_once_running() -> Result<(), String> {
    let d = HarnessDriver::new();
    if let Ok(mut closed) = d.closed_app.lock() {
        // Appears only after two more `list_apps` polls.
        *closed = Some((app("com.example.closed", 6001), 2));
    }
    let e = engine(&d);
    let res = e.start(&start("S", "com.example.closed", true)).map_err(|err| err.message)?;
    assert_eq!(d.launched.lock().map(|g| g.clone()).unwrap_or_default(), vec!["com.example.closed".to_string()]);
    assert_eq!((res.app.app_id.as_str(), res.app.pid), ("com.example.closed", 6001));
    assert_eq!(e.active_lease_count(), 1);

    // Already running, with a window: leased without a launch.
    let sample = d.apps.lock().ok().and_then(|g| g.iter().find(|a| a.pid == 5001).cloned()).ok_or("no sample app")?;
    e.start(&start("W", &sample.app_id, true)).map_err(|err| err.message)?;
    assert_eq!(d.launched.lock().map(|g| g.len()).unwrap_or_default(), 1);

    // Already running with no window: the same session re-leases it, and a Mac app is asked to show one.
    let again = e.start(&start("S", "com.example.closed", true)).map_err(|err| err.message)?;
    assert_eq!(again.app.pid, 6001);
    let launches = 1 + usize::from(cfg!(target_os = "macos"));
    assert_eq!(d.launched.lock().map(|g| g.len()).unwrap_or_default(), launches);

    // User-stopped app (once closed again) must be refused BEFORE launching anything.
    e.stop(&computah::StopRequest {
        lease_id: again.lease_id,
        reason: Some("user_stop".to_string()),
        user_initiated: true,
    })
    .map_err(|err| err.message)?;
    if let Ok(mut apps) = d.apps.lock() {
        apps.retain(|a| a.app_id != "com.example.closed");
    }
    let denied = e.start(&start("S", "com.example.closed", true));
    assert_eq!(denied.err().and_then(|err| err.refusal), Some(RefusalCode::LeaseRevoked));
    assert_eq!(d.launched.lock().map(|g| g.len()).unwrap_or_default(), launches, "user-stopped app must not relaunch");

    // After shutdown, `start { launch_if_closed: true }` must also refuse BEFORE launching.
    e.shutdown_all();
    let after_shutdown = e.start(&start("S2", "com.example.other", true));
    assert_eq!(after_shutdown.err().and_then(|err| err.refusal), Some(RefusalCode::LeaseRevoked));
    assert_eq!(d.launched.lock().map(|g| g.len()).unwrap_or_default(), launches, "shutdown must block launch");
    Ok(())
}

fn hover_req(lease_id: &str, generation: u64, snap: &str, delivery_mode: Option<DeliveryMode>) -> ActRequest {
    let kind = ActionKind::Hover { target: ActionTarget::Point { x: 200.0, y: 200.0 } };
    ActRequest { generation: Some(generation), delivery_mode, ..act_req(lease_id, snap, kind) }
}

#[test]
fn background_override_on_foreground_owner_attaches_to_foreground_escape_fence() -> Result<(), String> {
    let d = HarnessDriver::new();
    let e = engine(&d);
    let (lease, generation, snap, _) = start_and_observe(&e)?;
    let fg_res = e.foreground(&fg(&lease, Some(2_000))).map_err(|err| err.message)?;
    let receipt = e.act(&hover_req(&lease, generation, &snap, Some(DeliveryMode::Background)));
    assert_eq!(receipt.effect.refusal_code(), None);
    let seen = d.dispatched_fence_fgs.lock().map(|g| g.clone()).unwrap_or_default();
    assert_eq!(seen, vec![Some(fg_res.foreground_id)]);
    Ok(())
}

#[test]
fn foreground_refuses_and_ends_the_reservation_when_the_os_keeps_another_window_in_front() -> Result<(), String> {
    let d = HarnessDriver::new();
    let e = engine(&d);
    let (lease, generation, snap, _) = start_and_observe(&e)?;
    let hover = || e.act(&hover_req(&lease, generation, &snap, Some(DeliveryMode::Foreground)));
    d.activation_fails.store(true, Ordering::SeqCst);
    let refused = e.foreground(&fg(&lease, None)).err().ok_or("foreground reported active without the foreground")?;
    assert_eq!(refused.refusal, Some(RefusalCode::ForegroundBusy));
    assert_eq!(e.status().foreground_lease, None, "a failed activation must not leave a reservation");
    assert_eq!(d.foreground_exits.load(Ordering::SeqCst), d.foreground_entries.load(Ordering::SeqCst));
    assert_eq!(hover().effect.refusal_code(), Some(RefusalCode::ForegroundBusy), "focus-only actions stay refused");

    // A renewal that cannot reactivate the app ends the held reservation too.
    d.activation_fails.store(false, Ordering::SeqCst);
    let held = e.foreground(&fg(&lease, None)).map_err(|err| err.message)?;
    assert!(held.active);
    d.activation_fails.store(true, Ordering::SeqCst);
    let renewal = e.foreground(&fg(&lease, None)).err().ok_or("renewal reported active without the foreground")?;
    assert_eq!(renewal.refusal, Some(RefusalCode::ForegroundBusy));
    assert!(ended(&e.drain_events(), &held.foreground_id, "not_activated"));
    assert_eq!(e.status().foreground_lease, None);
    assert_eq!(hover().effect.refusal_code(), Some(RefusalCode::ForegroundBusy));
    Ok(())
}

#[test]
fn agents_sharing_one_driver_take_turns_with_the_foreground() -> Result<(), String> {
    let d = HarnessDriver::new();
    if let Ok(mut apps) = d.apps.lock() {
        apps.push(app("com.example.other", 5001));
    }
    let e = Arc::new(ComputerEngine::new(Arc::clone(&d) as Arc<dyn SurfaceDriver>));
    let (lease, _, _, _) = start_and_observe(&e)?;
    let other = e.start(&start("sess-2", "com.example.other", false)).map_err(|err| err.message)?.lease_id;
    let first = e.foreground(&fg(&lease, None)).map_err(|err| err.message)?;

    d.foreground_wait_ms.store(60, Ordering::SeqCst);
    let busy = refusal(e.foreground(&fg(&other, None)));
    assert_eq!(busy, Some(RefusalCode::ForegroundBusy), "a holder that stays is reported");

    d.foreground_wait_ms.store(10_000, Ordering::SeqCst);
    let waiting = {
        let (e, other) = (Arc::clone(&e), other.clone());
        thread::spawn(move || e.foreground(&fg(&other, None)))
    };
    thread::sleep(Duration::from_millis(80));
    assert_eq!(e.status().foreground_lease.as_deref(), Some(lease.as_str()), "a waiting agent takes nothing away");
    let released = e.end_foreground(&end(&lease, Some(first.foreground_id))).map_err(|err| err.message)?;
    assert!(released.ended);
    let second = waiting.join().map_err(|_| "the waiting agent panicked".to_string())?.map_err(|err| err.message)?;
    assert!(second.active);
    assert_eq!(e.status().foreground_lease.as_deref(), Some(other.as_str()));
    Ok(())
}

#[test]
fn racing_act_during_foreground_engage_never_routes_foreground_or_background() -> Result<(), String> {
    let d = HarnessDriver::new();
    let e = Arc::new(ComputerEngine::new(Arc::clone(&d) as Arc<dyn SurfaceDriver>));
    let (lease, generation, snap, _) = start_and_observe(&e)?;
    let spawn_fg = || {
        let (e_bg, lease_bg) = (Arc::clone(&e), lease.clone());
        thread::spawn(move || e_bg.foreground(&fg(&lease_bg, None)))
    };
    let assert_busy = |phase: &str| {
        for mode in [None, Some(DeliveryMode::Foreground), Some(DeliveryMode::Background)] {
            let r = e.act(&hover_req(&lease, generation, &snap, mode));
            assert_eq!(r.effect.refusal_code(), Some(RefusalCode::ForegroundBusy), "mode={mode:?} during {phase}");
        }
        assert_eq!(d.dispatched(), 0, "no action may dispatch while {phase}");
        assert_eq!(e.status().foreground_lease, None, "must not publish foreground while {phase}");
    };

    let (enter_seen, release_enter) = HarnessDriver::arm_gate(&d.enter_gate);
    let (act_seen, release_activate) = HarnessDriver::arm_gate(&d.activate_gate);
    let join = spawn_fg();
    let _ = enter_seen.recv_timeout(Duration::from_secs(2)).map_err(|err| err.to_string())?;
    assert_busy("entering");
    assert_eq!(e.foreground(&fg(&lease, None)).err().and_then(|err| err.refusal), Some(RefusalCode::ForegroundBusy));

    release_enter.send(Ok(())).map_err(|err| err.to_string())?;
    let _ = act_seen.recv_timeout(Duration::from_secs(2)).map_err(|err| err.to_string())?;
    assert_busy("activating");

    release_activate.send(Ok(())).map_err(|err| err.to_string())?;
    let fg_res = join.join().map_err(|_| "foreground thread panicked".to_string())?.map_err(|err| err.message)?;
    let (renewing, complete) = HarnessDriver::arm_gate(&d.activate_gate);
    let renewal = spawn_fg();
    renewing.recv_timeout(Duration::from_secs(2)).map_err(|err| err.to_string())?;
    assert_busy("renewing");
    complete.send(Ok(())).map_err(|err| err.to_string())?;
    let renewed = renewal.join().map_err(|_| "panicked".to_string())?.map_err(|err| err.message)?;
    assert_eq!(renewed.foreground_id, fg_res.foreground_id);
    assert!(fg_res.active);
    assert_eq!(e.status().foreground_lease.as_deref(), Some(lease.as_str()));
    assert_eq!(e.act(&hover_req(&lease, generation, &snap, None)).effect.refusal_code(), None);
    e.end_foreground(&end(&lease, Some(fg_res.foreground_id))).map_err(|err| err.message)?;
    assert_eq!(e.act(&hover_req(&lease, generation, &snap, None)).effect.refusal_code(), None);
    assert_eq!(d.dispatched_modes.lock().map(|g| g.clone()).unwrap_or_default(), vec![DeliveryMode::Foreground, DeliveryMode::Background]);

    // Failed enter_foreground rolls back cleanly; Escape while engaging stops owner and tears down lock.
    let (enter_seen, release_enter) = HarnessDriver::arm_gate(&d.enter_gate);
    let failed = spawn_fg();
    let _ = enter_seen.recv_timeout(Duration::from_secs(2)).map_err(|err| err.to_string())?;
    release_enter.send(Err(DriverError::refused(RefusalCode::UserActive, "typing"))).map_err(|err| err.to_string())?;
    let err = failed.join().map_err(|_| "panicked".to_string())?.err().ok_or("expected UserActive")?;
    assert_eq!(err.refusal, Some(RefusalCode::UserActive));
    assert_eq!(e.status().foreground_lease, None);
    assert_eq!(e.act(&hover_req(&lease, generation, &snap, None)).effect.refusal_code(), None);

    let (enter_seen, release_enter) = HarnessDriver::arm_gate(&d.enter_gate);
    let escaped = spawn_fg();
    let fg_id = enter_seen.recv_timeout(Duration::from_secs(2)).map_err(|err| err.to_string())?;
    d.fire_escape(&fg_id);
    release_enter.send(Ok(())).map_err(|err| err.to_string())?;
    let esc_err = escaped.join().map_err(|_| "panicked".to_string())?.err().ok_or("expected LeaseRevoked")?;
    assert_eq!(esc_err.refusal, Some(RefusalCode::LeaseRevoked));
    assert_eq!(e.status().foreground_lease, None);
    assert_eq!(e.active_lease_count(), 0);
    assert!(HarnessDriver::list(&d.left_ids).contains(&fg_id));
    Ok(())
}
