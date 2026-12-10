//! Falsifying contract tests for receipts, lease fencing, snapshot pinning, write-ahead
//! `non_replayable` markers, and human-activity yield.

mod common;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use computah::{AtomicFileJournal, NonReplayableJournal, NonReplayableMarker};
use computah::{
    ActRequest, ActionEffect, ActionKind, ActionTarget, ComputerEngine, DeliveryMode, ElementTarget, MouseButton,
    ObserveRequest, ReadbackEvidence, ReceiptError, RefusalCode, StartRequest, StopRequest, SurfaceDriver,
};

use common::{HarnessDriver, start_and_observe};

struct FailingJournal;
impl NonReplayableJournal for FailingJournal {
    fn persist(&self, _marker: &NonReplayableMarker) -> Result<(), String> {
        Err("simulated ENOSPC journal failure".to_string())
    }
}

#[test]
fn receipt_contract_forbids_empty_confirmed_and_zero_partial() {
    assert_eq!(ActionEffect::confirmed(vec![]), Err(ReceiptError::EmptyEvidence));
    assert_eq!(ActionEffect::partial(0, "none delivered"), Err(ReceiptError::ZeroDeliveredCount));

    let bad_confirmed = r#"{"effect":"confirmed","evidence":[]}"#;
    assert!(serde_json::from_str::<ActionEffect>(bad_confirmed).is_err());

    let bad_partial = r#"{"effect":"partial","delivered_count":0,"reason":"zero"}"#;
    assert!(serde_json::from_str::<ActionEffect>(bad_partial).is_err());

    let good_confirmed =
        ActionEffect::confirmed_one(ReadbackEvidence::CheckedFlipped { element_id: 7, before: false, after: true });
    let json = serde_json::to_string(&good_confirmed).unwrap_or_default();
    let decoded: Result<ActionEffect, _> = serde_json::from_str(&json);
    assert_eq!(decoded.ok(), Some(good_confirmed));

    assert!(ActionEffect::partial(3, "interrupted after 3 chars").is_ok());
}

#[test]
fn stale_snapshot_and_stale_element_refuse_without_dispatching() -> Result<(), String> {
    let driver = HarnessDriver::new();
    let engine = ComputerEngine::with_memory_journal(Arc::clone(&driver) as Arc<dyn SurfaceDriver>);
    let (lease_id, _, snap1, target) = start_and_observe(&engine)?;

    // Same-window snapshot ring retains `MAX_RETAINED_SNAPSHOTS_PER_WINDOW` snapshots so
    // interleaved read/screenshot calls do not self-invalidate; the next observe evicts `snap1`.
    let mut latest = engine
        .observe(&ObserveRequest { lease_id: lease_id.clone(), ..ObserveRequest::default() })
        .map_err(|e| e.message)?;
    for _ in 1..computah::MAX_RETAINED_SNAPSHOTS_PER_WINDOW {
        latest = engine
            .observe(&ObserveRequest { lease_id: lease_id.clone(), ..ObserveRequest::default() })
            .map_err(|e| e.message)?;
    }
    assert!(
        driver.released_snapshots.lock().is_ok_and(|g| g.contains(&snap1)),
        "evicted snapshot must release its native handles"
    );

    let r1 = engine.act(&ActRequest {
        lease_id: lease_id.clone(),
        snapshot_id: snap1,
        generation: None,
        permission_fingerprint: None,
        delivery_mode: None,
        tool_call_id: None,
        kind: ActionKind::SetValue { target: target.clone(), value: "Updated".to_string() },
    });
    assert_eq!(r1.effect.refusal_code(), Some(RefusalCode::StaleSnapshot));
    assert_eq!(driver.dispatched(), 0);

    let r2 = engine.act(&ActRequest {
        lease_id,
        snapshot_id: latest.snapshot_id,
        generation: None,
        permission_fingerprint: None,
        delivery_mode: None,
        tool_call_id: None,
        kind: ActionKind::SetValue {
            target: ElementTarget { element_id: target.element_id, element_token: "el-2-forged".to_string() },
            value: "Updated".to_string(),
        },
    });
    assert_eq!(r2.effect.refusal_code(), Some(RefusalCode::StaleElement));
    assert_eq!(driver.dispatched(), 0);
    Ok(())
}

#[test]
fn moved_window_refuses_action_before_dispatch() -> Result<(), String> {
    let driver = HarnessDriver::new();
    let engine = ComputerEngine::with_memory_journal(Arc::clone(&driver) as Arc<dyn SurfaceDriver>);
    let (lease_id, _, snap_id, target) = start_and_observe(&engine)?;

    if let Ok(mut b) = driver.window_bounds.lock() {
        b.x += 15.0;
    }

    let receipt = engine.act(&ActRequest {
        lease_id,
        snapshot_id: snap_id,
        generation: None,
        permission_fingerprint: None,
        delivery_mode: None,
        tool_call_id: None,
        kind: ActionKind::Click {
            target: ActionTarget::Element(target),
            button: MouseButton::Left,
            click_count: 1,
            modifiers: Vec::new(),
        },
    });
    assert_eq!(receipt.effect.refusal_code(), Some(RefusalCode::WindowMoved));
    assert_eq!(driver.dispatched(), 0);
    Ok(())
}

#[test]
fn non_replayable_write_failure_refuses_input_and_atomic_journal_persists() -> Result<(), String> {
    let driver = HarnessDriver::new();
    let failing_engine = ComputerEngine::new(Arc::clone(&driver) as Arc<dyn SurfaceDriver>, Arc::new(FailingJournal));
    let (lease_id, _, snap_id, target) = start_and_observe(&failing_engine)?;

    let refused = failing_engine.act(&ActRequest {
        lease_id,
        snapshot_id: snap_id,
        generation: None,
        permission_fingerprint: None,
        delivery_mode: None,
        tool_call_id: Some("call-42".to_string()),
        kind: ActionKind::SetValue { target, value: "Hello".to_string() },
    });
    assert_eq!(refused.effect.refusal_code(), Some(RefusalCode::NonReplayableWriteFailed));
    assert!(refused.non_replayable_id.is_none());
    assert_eq!(driver.dispatched(), 0);

    let tmp_dir: PathBuf = std::env::temp_dir().join(format!("computah-journal-test-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&tmp_dir));
    let journal = Arc::new(AtomicFileJournal::new(tmp_dir.clone()));
    let good_engine = ComputerEngine::new(Arc::clone(&driver) as Arc<dyn SurfaceDriver>, journal);
    let (lid2, _, snap2, target2) = start_and_observe(&good_engine)?;
    let ok_receipt = good_engine.act(&ActRequest {
        lease_id: lid2,
        snapshot_id: snap2,
        generation: None,
        permission_fingerprint: None,
        delivery_mode: None,
        tool_call_id: Some("call-99".to_string()),
        kind: ActionKind::SetValue { target: target2, value: "Persisted".to_string() },
    });
    assert!(ok_receipt.effect.is_confirmed());
    let marker_id = ok_receipt.non_replayable_id.ok_or_else(|| "missing non_replayable_id".to_string())?;
    let mut found = false;
    for entry in std::fs::read_dir(&tmp_dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        if name.to_str().is_some_and(|n| n.starts_with("journal-") && n.ends_with(".jsonl")) {
            let content = std::fs::read_to_string(entry.path()).map_err(|e| e.to_string())?;
            if content.contains(&marker_id) && content.contains("\"tool_call_id\":\"call-99\"") {
                found = true;
            }
        }
    }
    assert!(found, "persisted marker {marker_id} with tool_call_id=call-99 must exist in journal segments");
    drop(std::fs::remove_dir_all(&tmp_dir));
    Ok(())
}

#[test]
fn lease_fencing_permission_change_and_user_stop_memory() -> Result<(), String> {
    let driver = HarnessDriver::new();
    let engine = ComputerEngine::with_memory_journal(Arc::clone(&driver) as Arc<dyn SurfaceDriver>);
    let (lease_id, gen1, snap_id, target) = start_and_observe(&engine)?;

    let revoked = engine.update_permission_fingerprint(None, "fp-v2");
    assert_eq!(revoked, vec![lease_id.clone()]);

    let r = engine.act(&ActRequest {
        lease_id,
        snapshot_id: snap_id,
        generation: Some(gen1),
        permission_fingerprint: Some("fp-v1".to_string()),
        delivery_mode: None,
        tool_call_id: None,
        kind: ActionKind::SetValue { target, value: "Blocked".to_string() },
    });
    assert_eq!(r.effect.refusal_code(), Some(RefusalCode::LeaseRevoked));
    assert_eq!(driver.dispatched(), 0);

    let st2 = engine
        .start(&StartRequest {
            session_id: "sess-1".to_string(),
            app_id: Some("com.example.notes".to_string()),
            pid: None,
            window_id: Some(42),
            permission_fingerprint: "fp-v2".to_string(),
            delivery_mode: DeliveryMode::Background,
            reset_user_stop: false,
            launch_if_closed: false,
        })
        .map_err(|e| e.message)?;
    assert!(st2.generation > gen1);

    let stopped = engine
        .stop(&StopRequest {
            lease_id: st2.lease_id,
            reason: Some("user_clicked_stop".to_string()),
            user_initiated: true,
        })
        .map_err(|e| e.message)?;
    assert!(stopped.stopped);

    let retry = engine.start(&StartRequest {
        session_id: "sess-1".to_string(),
        app_id: Some("com.example.notes".to_string()),
        pid: None,
        window_id: Some(42),
        permission_fingerprint: "fp-v2".to_string(),
        delivery_mode: DeliveryMode::Background,
        reset_user_stop: false,
        launch_if_closed: false,
    });
    assert_eq!(retry.err().and_then(|e| e.refusal), Some(RefusalCode::LeaseRevoked));

    engine.reset_user_stop_for_session("sess-1");
    let st3 = engine
        .start(&StartRequest {
            session_id: "sess-1".to_string(),
            app_id: Some("com.example.notes".to_string()),
            pid: None,
            window_id: Some(42),
            permission_fingerprint: "fp-v2".to_string(),
            delivery_mode: DeliveryMode::Background,
            reset_user_stop: false,
            launch_if_closed: false,
        })
        .map_err(|e| e.message)?;
    assert!(st3.generation > st2.generation);
    Ok(())
}

#[test]
fn human_activity_yield_aborts_and_returns_fresh_observe() -> Result<(), String> {
    let driver = HarnessDriver::new();
    let engine = ComputerEngine::with_memory_journal(Arc::clone(&driver) as Arc<dyn SurfaceDriver>);
    let (lease_id, _, snap_id, target) = start_and_observe(&engine)?;

    driver.human_active.store(true, Ordering::SeqCst);
    let receipt = engine.act(&ActRequest {
        lease_id,
        snapshot_id: snap_id.clone(),
        generation: None,
        permission_fingerprint: None,
        delivery_mode: None,
        tool_call_id: None,
        kind: ActionKind::SetValue { target, value: "Do not fight user".to_string() },
    });
    assert_eq!(receipt.effect.refusal_code(), Some(RefusalCode::UserActive));
    assert_eq!(driver.dispatched(), 0);
    let fresh = receipt.fresh_observe.ok_or_else(|| "UserActive must include fresh_observe".to_string())?;
    assert_ne!(fresh.snapshot_id, snap_id);
    Ok(())
}

#[test]
fn list_windows_with_unknown_app_id_returns_empty_not_all_windows() -> Result<(), String> {
    let driver = HarnessDriver::new();
    let engine = ComputerEngine::with_memory_journal(Arc::clone(&driver) as Arc<dyn SurfaceDriver>);
    let all = engine
        .list_windows(&computah::WindowsRequest { lease_id: None, app_id: None, pid: None })
        .map_err(|e| e.message)?;
    assert!(!all.is_empty(), "sanity: harness exposes at least one window");
    let unknown = engine
        .list_windows(&computah::WindowsRequest {
            lease_id: None,
            app_id: Some("com.example.definitely-missing".to_string()),
            pid: None,
        })
        .map_err(|e| e.message)?;
    assert!(unknown.is_empty(), "unknown app_id must return empty window list, got {unknown:?}");
    Ok(())
}
