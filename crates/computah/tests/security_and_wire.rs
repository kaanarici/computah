//! Security guardrails, foreground Escape fencing, and full NDJSON stdio wire tests.

mod common;

use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use computah::{MemoryJournal, NonReplayableJournal};
use computah::{
    ActRequest, ActionKind, ActionTarget, ComputerEngine, DeliveryMode, ElementTarget, EndForegroundRequest,
    ForegroundRequest, HealthReport, KeepaliveRequest, MouseButton, NdjsonServer, ObserveRequest, ObserveResponse,
    ObserveSurface, PROTOCOL_VERSION, PreviewRequest, RefusalCode, ServerMessage, StartRequest,
    SurfaceDriver, TreeOutputMode, WindowOperation, WindowsRequest,
};

use common::{HarnessDriver, start_and_observe};

#[test]
fn security_guards_block_apps_passwords_secure_input_lock_chords_and_titlebar() -> Result<(), String> {
    let driver = HarnessDriver::new();
    let engine = ComputerEngine::with_memory_journal(Arc::clone(&driver) as Arc<dyn SurfaceDriver>);

    for blocked_id in ["com.1password.1password", "com.apple.keychainaccess"] {
        let err = engine
            .start(&StartRequest {
                session_id: "s".to_string(),
                app_id: Some(blocked_id.to_string()),
                pid: None,
                window_id: None,
                permission_fingerprint: "fp".to_string(),
                delivery_mode: DeliveryMode::Background,
                reset_user_stop: false,
                launch_if_closed: false,
            })
            .err();
        assert_eq!(err.and_then(|e| e.refusal), Some(RefusalCode::BlockedApp));
    }

    let (lease_id, _, snap_id, target) = start_and_observe(&engine)?;
    let obs = engine
        .observe(&ObserveRequest { lease_id: lease_id.clone(), include_screenshot: true, ..ObserveRequest::default() })
        .map_err(|e| e.message)?;
    let pw = obs.elements.iter().find(|e| e.element_id == 3).ok_or_else(|| "missing password element".to_string())?;
    let cvv = obs.elements.iter().find(|e| e.element_id == 4).ok_or_else(|| "missing cvv element".to_string())?;

    let r_pw = engine.act(&ActRequest {
        lease_id: lease_id.clone(),
        snapshot_id: obs.snapshot_id.clone(),
        generation: None,
        permission_fingerprint: None,
        delivery_mode: None,
        tool_call_id: None,
        kind: ActionKind::SetValue {
            target: ElementTarget { element_id: pw.element_id, element_token: pw.element_token.clone() },
            value: "secret".to_string(),
        },
    });
    assert_eq!(r_pw.effect.refusal_code(), Some(RefusalCode::PasswordField));

    let r_cvv = engine.act(&ActRequest {
        lease_id: lease_id.clone(),
        snapshot_id: obs.snapshot_id.clone(),
        generation: None,
        permission_fingerprint: None,
        delivery_mode: None,
        tool_call_id: None,
        kind: ActionKind::SetValue {
            target: ElementTarget { element_id: cvv.element_id, element_token: cvv.element_token.clone() },
            value: "999".to_string(),
        },
    });
    assert_eq!(r_cvv.effect.refusal_code(), Some(RefusalCode::SensitiveField));

    #[cfg(target_os = "macos")]
    let lock_chord = "Control_L+Super_L+q";
    #[cfg(target_os = "windows")]
    let lock_chord = "Win+L";
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let lock_chord = "Super_L+L";
    let r_chord = engine.act(&ActRequest {
        lease_id: lease_id.clone(),
        snapshot_id: obs.snapshot_id.clone(),
        generation: None,
        permission_fingerprint: None,
        delivery_mode: None,
        tool_call_id: None,
        kind: ActionKind::PressKey { chord: lock_chord.to_string(), target: None },
    });
    assert_eq!(r_chord.effect.refusal_code(), Some(RefusalCode::BlockedKeyChord));

    // Background traffic-light region (dx=40 < 78, dy=8 < 28) is refused with TitleBarClick.
    let r_tb = engine.act(&ActRequest {
        lease_id: lease_id.clone(),
        snapshot_id: obs.snapshot_id.clone(),
        generation: None,
        permission_fingerprint: None,
        delivery_mode: None,
        tool_call_id: None,
        kind: ActionKind::Click {
            target: ActionTarget::Point { x: 20.0, y: 4.0 },
            button: MouseButton::Left,
            click_count: 1,
            modifiers: Vec::new(),
        },
    });
    assert_eq!(r_tb.effect.refusal_code(), Some(RefusalCode::TitleBarClick));

    let r_fg = engine.act(&ActRequest {
        lease_id: lease_id.clone(),
        snapshot_id: obs.snapshot_id.clone(),
        generation: None,
        permission_fingerprint: None,
        delivery_mode: Some(DeliveryMode::Foreground),
        tool_call_id: None,
        kind: ActionKind::SetValue { target: target.clone(), value: "fg".to_string() },
    });
    assert_eq!(r_fg.effect.refusal_code(), Some(RefusalCode::ForegroundBusy));

    if let Ok(mut p) = driver.perms.lock() {
        p.secure_input_active = true;
    }
    let r_sec = engine.act(&ActRequest {
        lease_id: lease_id.clone(),
        snapshot_id: obs.snapshot_id.clone(),
        generation: None,
        permission_fingerprint: None,
        delivery_mode: None,
        tool_call_id: None,
        kind: ActionKind::SetValue { target: target.clone(), value: "x".to_string() },
    });
    assert_eq!(r_sec.effect.refusal_code(), Some(RefusalCode::SecureInput));

    if let Ok(mut p) = driver.perms.lock() {
        p.secure_input_active = false;
        p.screen_locked = true;
    }
    let r_lock = engine.act(&ActRequest {
        lease_id: lease_id.clone(),
        snapshot_id: obs.snapshot_id.clone(),
        generation: None,
        permission_fingerprint: None,
        delivery_mode: None,
        tool_call_id: None,
        kind: ActionKind::SetValue { target: target.clone(), value: "x".to_string() },
    });
    assert_eq!(r_lock.effect.refusal_code(), Some(RefusalCode::ScreenLocked));

    if let Ok(mut p) = driver.perms.lock() {
        p.screen_locked = false;
    }
    driver.identity_valid.store(false, Ordering::SeqCst);
    let r_id = engine.act(&ActRequest {
        lease_id: lease_id.clone(),
        snapshot_id: obs.snapshot_id,
        generation: None,
        permission_fingerprint: None,
        delivery_mode: None,
        tool_call_id: None,
        kind: ActionKind::SetValue { target, value: "x".to_string() },
    });
    assert_eq!(r_id.effect.refusal_code(), Some(RefusalCode::AppIdentityChanged));
    assert_eq!(driver.dispatched(), 0);

    // Exited/relaunched target process must also fail closed on windows/observe/preview/foreground
    // with AppIdentityChanged rather than returning an empty window list or surface_identity_unproven.
    let err_win = engine
        .list_windows(&WindowsRequest { lease_id: Some(lease_id.clone()), app_id: None, pid: None })
        .err()
        .ok_or("expected list_windows refusal when target pid exited/changed")?;
    assert_eq!(err_win.refusal, Some(RefusalCode::AppIdentityChanged));
    let err_obs = engine
        .observe(&ObserveRequest {
            lease_id: lease_id.clone(),
            generation: None,
            permission_fingerprint: Some("fp-v1".to_string()),
            window_id: None,
            surface: ObserveSurface::Window,
            query: None,
            max_chars: None,
            whole: false,
            include_screenshot: false,
            disable_diffing: false,
            skip_diff_baseline: false,
            ..Default::default()
        })
        .err()
        .ok_or("expected observe refusal when target pid exited/changed")?;
    assert_eq!(err_obs.refusal, Some(RefusalCode::AppIdentityChanged));
    let err_prev = engine
        .preview(&PreviewRequest { lease_id: lease_id.clone(), window_id: None, max_side: None, if_changed_hash: None })
        .err()
        .ok_or("expected preview refusal when target pid exited/changed")?;
    assert_eq!(err_prev.refusal, Some(RefusalCode::AppIdentityChanged));
    let err_fg = engine
        .foreground(&ForegroundRequest {
            lease_id: lease_id.clone(),
            reason: "stale pid".to_string(),
            max_duration_ms: None,
        })
        .err()
        .ok_or("expected foreground refusal when target pid exited/changed")?;
    assert_eq!(err_fg.refusal, Some(RefusalCode::AppIdentityChanged));
    assert_eq!(driver.foreground_entries.load(Ordering::SeqCst), 0);

    // Restore valid identity and verify preview frame-hash deduplication sends zero bytes on unchanged frames.
    driver.identity_valid.store(true, Ordering::SeqCst);
    let first = engine
        .preview(&PreviewRequest { lease_id: lease_id.clone(), window_id: None, max_side: None, if_changed_hash: None })
        .map_err(|e| e.message)?;
    assert!(!first.unchanged);
    assert!(!first.data_url.is_empty());
    let first_hash = first.frame_hash.clone().ok_or("expected frame_hash on first preview")?;
    let second = engine
        .preview(&PreviewRequest {
            lease_id: lease_id.clone(),
            window_id: None,
            max_side: None,
            if_changed_hash: Some(first_hash.clone()),
        })
        .map_err(|e| e.message)?;
    assert!(second.unchanged);
    assert!(second.data_url.is_empty());
    assert_eq!(second.frame_hash.as_deref(), Some(first_hash.as_str()));

    driver.identity_valid.store(true, Ordering::SeqCst);
    let fg = engine
        .foreground(&ForegroundRequest {
            lease_id: lease_id.clone(),
            reason: "canvas drag".to_string(),
            max_duration_ms: None,
        })
        .map_err(|e| e.message)?;
    assert!(fg.active);
    assert_eq!(driver.foreground_entries.load(Ordering::SeqCst), 1);

    let end_fg = engine
        .end_foreground(&EndForegroundRequest {
            lease_id: lease_id.clone(),
            foreground_id: Some(fg.foreground_id),
            reason: None,
        })
        .map_err(|e| e.message)?;
    assert!(end_fg.ended);
    assert_eq!(driver.foreground_exits.load(Ordering::SeqCst), 1);

    let ka = engine
        .keepalive(&KeepaliveRequest {
            lease_id: lease_id.clone(),
            generation: None,
            permission_fingerprint: Some("fp-v1".to_string()),
        })
        .map_err(|e| e.message)?;
    assert!(ka.alive);

    driver.escape_pressed.store(true, Ordering::SeqCst);
    let r_esc = engine.act(&ActRequest {
        lease_id,
        snapshot_id: snap_id,
        generation: None,
        permission_fingerprint: None,
        delivery_mode: None,
        tool_call_id: None,
        kind: ActionKind::WindowOp { operation: WindowOperation::Raise },
    });
    assert_eq!(r_esc.effect.refusal_code(), Some(RefusalCode::LeaseRevoked));
    assert_eq!(driver.dispatched(), 0);
    Ok(())
}

#[test]
fn ndjson_stdio_protocol_round_trip_all_commands() -> Result<(), String> {
    let driver = HarnessDriver::new();
    let journal = Arc::new(MemoryJournal::default());
    let engine = ComputerEngine::new(
        Arc::clone(&driver) as Arc<dyn SurfaceDriver>,
        Arc::clone(&journal) as Arc<dyn NonReplayableJournal>,
    );
    let server = NdjsonServer::new(engine);

    let (health_msg, _) = server.handle_line(r#"{"request_id":"req-0","method":"health","params":{}}"#);
    if let ServerMessage::Result { request_id, ok: true, result: Some(v), .. } = health_msg {
        assert_eq!(request_id, "req-0");
        let h: HealthReport = serde_json::from_value(v).map_err(|e| e.to_string())?;
        assert!(h.ok && h.protocol_version == PROTOCOL_VERSION);
    } else {
        return Err("expected ok health result".to_string());
    }

    let (start_msg, _) = server.handle_line(
        r#"{"request_id":"req-start","method":"start","params":{"session_id":"s1","app_id":"com.example.notes","window_id":42}}"#,
    );
    let lease_id = match start_msg {
        ServerMessage::Result { ok: true, result: Some(v), .. } => {
            v.get("lease_id").and_then(|x| x.as_str()).ok_or_else(|| "missing lease_id".to_string())?.to_string()
        }
        other => return Err(format!("unexpected start response: {other:?}")),
    };

    let input = format!(
        concat!(
            "{{\"request_id\":\"req-1\",\"method\":\"status\",\"params\":{{}}}}\n",
            "{{\"request_id\":\"req-2\",\"method\":\"apps\",\"params\":{{}}}}\n",
            "{{\"request_id\":\"req-3\",\"method\":\"windows\",\"params\":{{\"pid\":5001}}}}\n",
            "{{\"request_id\":\"req-4\",\"method\":\"observe\",\"params\":{{\"lease_id\":\"{lid}\"}}}}\n",
            "{{\"request_id\":\"req-5\",\"method\":\"observe\",\"params\":{{\"lease_id\":\"{lid}\"}}}}\n",
            "{{\"request_id\":\"req-6\",\"method\":\"preview\",\"params\":{{\"lease_id\":\"{lid}\"}}}}\n",
            "{{\"request_id\":\"req-7\",\"method\":\"keepalive\",\"params\":{{\"lease_id\":\"{lid}\"}}}}\n",
            "{{\"request_id\":\"req-8\",\"method\":\"unknown_op\",\"params\":{{}}}}\n",
            "not-valid-json\n"
        ),
        lid = lease_id
    );

    let out_buf = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    struct SharedVec(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for SharedVec {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().map_err(|_| std::io::Error::other("poisoned"))?.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    server
        .with_idle_exit_secs(0)
        .run_stdio_live(Cursor::new(input.as_bytes()), SharedVec(Arc::clone(&out_buf)))
        .map_err(|e| e.to_string())?;
    let out = out_buf.lock().map_err(|_| "poisoned".to_string())?.clone();
    let text = String::from_utf8(out).map_err(|e| e.to_string())?;
    let msgs: Vec<ServerMessage> = text
        .lines()
        .map(|l| serde_json::from_str::<ServerMessage>(l).map_err(|e| e.to_string()))
        .collect::<Result<Vec<_>, _>>()?;

    assert_eq!(msgs.len(), 9);
    let obs2 = msgs
        .iter()
        .find(|m| matches!(m, ServerMessage::Result { request_id, .. } if request_id == "req-5"))
        .ok_or_else(|| "missing observe #2 response".to_string())?;
    if let ServerMessage::Result { ok, result, .. } = obs2 {
        assert!(*ok);
        let obs: ObserveResponse =
            serde_json::from_value(result.clone().ok_or_else(|| "missing observe result".to_string())?)
                .map_err(|e| e.to_string())?;
        assert_eq!(obs.output_mode, TreeOutputMode::Unchanged);
    } else {
        return Err("expected Result for observe #2".to_string());
    }
    assert!(msgs.iter().any(|m| matches!(m, ServerMessage::Result { request_id, ok: false, .. } if request_id == "req-8")));
    assert!(msgs.iter().any(|m| matches!(m, ServerMessage::ProtocolError { .. })));
    Ok(())
}
