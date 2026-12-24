//! Security guardrails, and refusals and loading reasons on the wire.

mod common;

use std::sync::atomic::Ordering;

use computah::{
    ActRequest, ActionKind, DeliveryMode, ForegroundRequest, KeepaliveRequest, ObserveRequest, PreviewRequest,
    RefusalCode, WindowsRequest,
};

use common::{
    HarnessDriver, act_req, engine, observe, observe_req, refusal, set_value, start_and_observe, start_req, target,
};

#[test]
fn security_guards_block_apps_passwords_secure_input_lock_chords_and_identity() -> Result<(), String> {
    let driver = HarnessDriver::new();
    let engine = engine(&driver);

    for blocked_id in ["com.1password.1password", "com.apple.keychainaccess"] {
        assert_eq!(refusal(engine.start(&start_req("s", blocked_id, None, "fp"))), Some(RefusalCode::BlockedApp));
    }

    let (lease_id, _, _, note) = start_and_observe(&engine)?;
    let obs = observe(&engine, &ObserveRequest { include_screenshot: true, ..observe_req(&lease_id) })?;
    let field = |id| obs.elements.iter().find(|e| e.element_id == id).map(target).ok_or(format!("missing element {id}"));
    let (password, cvv) = (field(3)?, field(4)?);
    let act = |kind| engine.act(&act_req(&lease_id, &obs.snapshot_id, kind)).effect.refusal_code();
    let set_perms = |secure_input_active, screen_locked| {
        if let Ok(mut p) = driver.perms.lock() {
            (p.secure_input_active, p.screen_locked) = (secure_input_active, screen_locked);
        }
    };

    assert_eq!(act(set_value(&password, "secret")), Some(RefusalCode::PasswordField));
    assert_eq!(act(set_value(&cvv, "999")), Some(RefusalCode::SensitiveField));
    let paste = ActionKind::Paste { text: "secret".into(), target: Some(password) };
    assert_eq!(act(paste), Some(RefusalCode::PasswordField), "paste into a password field");

    #[cfg(target_os = "macos")]
    let lock_chord = "Control_L+Super_L+q";
    #[cfg(target_os = "windows")]
    let lock_chord = "Win+L";
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let lock_chord = "Super_L+L";
    let press = ActionKind::PressKey { chord: lock_chord.to_string(), target: None };
    assert_eq!(act(press), Some(RefusalCode::BlockedKeyChord));

    let foreground = ActRequest {
        delivery_mode: Some(DeliveryMode::Foreground),
        ..act_req(&lease_id, &obs.snapshot_id, set_value(&note, "fg"))
    };
    assert_eq!(engine.act(&foreground).effect.refusal_code(), Some(RefusalCode::ForegroundBusy));

    set_perms(true, false);
    assert_eq!(act(set_value(&note, "x")), Some(RefusalCode::SecureInput));
    set_perms(false, true);
    assert_eq!(act(set_value(&note, "x")), Some(RefusalCode::ScreenLocked));
    set_perms(false, false);
    driver.identity_valid.store(false, Ordering::SeqCst);
    assert_eq!(act(set_value(&note, "x")), Some(RefusalCode::AppIdentityChanged));
    assert_eq!(driver.dispatched(), 0);

    // Exited/relaunched target process must also fail closed on windows/observe/preview/foreground
    // with AppIdentityChanged rather than returning an empty window list or surface_identity_unproven.
    let preview = |if_changed_hash| {
        engine.preview(&PreviewRequest { lease_id: lease_id.clone(), window_id: None, max_side: None, if_changed_hash })
    };
    let windows = WindowsRequest { lease_id: Some(lease_id.clone()), ..Default::default() };
    let fg = ForegroundRequest { lease_id: lease_id.clone(), reason: "stale pid".into(), ..Default::default() };
    for (method, refused) in [
        ("windows", refusal(engine.list_windows(&windows))),
        ("observe", refusal(engine.observe(&observe_req(&lease_id)))),
        ("preview", refusal(preview(None))),
        ("foreground", refusal(engine.foreground(&fg))),
    ] {
        assert_eq!(refused, Some(RefusalCode::AppIdentityChanged), "{method}");
    }
    assert_eq!(driver.foreground_entries.load(Ordering::SeqCst), 0);

    // Restore valid identity and verify preview frame-hash deduplication sends zero bytes on unchanged frames.
    driver.identity_valid.store(true, Ordering::SeqCst);
    let first = preview(None).map_err(|e| e.message)?;
    assert!(!first.unchanged);
    assert!(!first.data_url.is_empty());
    assert!(first.frame_hash.is_some(), "expected frame_hash on first preview");
    let second = preview(first.frame_hash.clone()).map_err(|e| e.message)?;
    assert!(second.unchanged);
    assert!(second.data_url.is_empty());
    assert_eq!(second.frame_hash, first.frame_hash);

    let fingerprint = Some("fp-v1".to_string());
    let keepalive = KeepaliveRequest { lease_id, generation: None, permission_fingerprint: fingerprint };
    assert!(engine.keepalive(&keepalive).map_err(|e| e.message)?.alive);
    assert_eq!(driver.dispatched(), 0);
    Ok(())
}

#[test]
fn observe_serializes_web_loading_reason_for_read_retry() -> Result<(), String> {
    let driver = HarnessDriver::new();
    let engine = engine(&driver);
    let (lease_id, ..) = start_and_observe(&engine)?;
    let observe = || {
        serde_json::to_value(observe(&engine, &observe_req(&lease_id))?).map_err(|e| e.to_string())
    };
    assert!(observe()?.get("incomplete_reason").is_none());
    {
        let mut tree = driver.tree.lock().map_err(|e| e.to_string())?;
        tree.traversal_complete = false;
        tree.incomplete_reason = Some("web content still loading".into());
    }
    assert_eq!(observe()?["incomplete_reason"], "web content still loading");
    Ok(())
}

#[test]
fn clipboard_read_checks_unfiltered_front_app_and_session_before_driver() -> Result<(), String> {
    let driver = HarnessDriver::new();
    let engine = engine(&driver);
    let refusal = || refusal(engine.read_clipboard());
    assert_eq!(refusal(), Some(RefusalCode::BlockedApp));
    driver.perms.lock().map_err(|e| e.to_string())?.secure_input_active = true;
    assert_eq!(refusal(), Some(RefusalCode::SecureInput));
    driver.perms.lock().map_err(|e| e.to_string())?.screen_locked = true;
    assert_eq!(refusal(), Some(RefusalCode::ScreenLocked));
    Ok(())
}
