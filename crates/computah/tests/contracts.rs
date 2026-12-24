//! Falsifying contract tests for receipts, lease fencing, snapshot pinning, and human-activity yield.

mod common;

use std::sync::atomic::Ordering;

use computah::{
    ActRequest, ActionEffect, ActionTarget, ReadbackEvidence, ReceiptError, RefusalCode, StopRequest, TextWant,
    WindowsRequest, text_readback,
};

use common::{HarnessDriver, act_req, click, engine, refusal, set_value, start_and_observe, start_req};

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
fn text_readback_confirms_only_the_wanted_text() {
    let judge = |want: &TextWant<'_>, observed: Option<&str>| text_readback(1, want, Some("old draft"), observed.map(String::from));
    let noop = |e: ActionEffect| matches!(e, ActionEffect::SuspectedNoop { .. });
    let partial = |e: ActionEffect, n: u32| matches!(e, ActionEffect::Partial { delivered_count, .. } if delivered_count.get() == n);
    let reformat = |e: ActionEffect| matches!(e, ActionEffect::Unverifiable { .. });
    let set = TextWant::Exact("new text");
    assert!(judge(&set, Some("new text")).is_confirmed());
    // Untouched, appended instead of replaced, or garbled keys: suspected_noop, which pauses a plan.
    for held in ["old draft", "old draftnew text", "new txet", ""] {
        assert!(noop(judge(&set, Some(held))), "{held}");
    }
    // Cut short by maxlength: partial, which pauses a plan too.
    assert!(partial(judge(&set, Some("new te")), 6));
    // The app reformatted it (auto-capitalised, smart quotes, an input mask): unverifiable, never success, no pause.
    assert!(reformat(judge(&set, Some("New text"))));
    assert!(reformat(text_readback(1, &TextWant::Exact("it's"), Some(""), Some("it\u{2019}s".into()))));
    assert!(reformat(text_readback(1, &TextWant::Exact("5551234567"), Some(""), Some("(555) 123-4567".into()))));
    assert!(noop(text_readback(1, &TextWant::Exact("Größe"), Some(""), Some("Görße".into()))), "garbled keys");
    assert!(reformat(judge(&set, None)));
    // Typing keeps the old text (minus any selection it replaced) and adds exactly the typed text.
    let typed = TextWant::Inserted { kept: 9, text: " more" };
    assert!(judge(&typed, Some("old draft more")).is_confirmed());
    assert!(noop(judge(&typed, Some("old draft"))));
    assert!(partial(judge(&typed, Some("old draft mo")), 3));
    assert!(reformat(judge(&typed, Some("old draft More"))));
    assert!(noop(judge(&typed, Some(" more"))), "the old text is gone");
    assert!(judge(&TextWant::Inserted { kept: 0, text: "x" }, Some("x")).is_confirmed());
}

#[test]
fn text_readback_never_calls_a_changed_number_a_reformat() {
    let judge = |want: &str, observed: &str| text_readback(1, &TextWant::Exact(want), Some(""), Some(observed.into()));
    let reformat = |e: ActionEffect| matches!(e, ActionEffect::Unverifiable { .. });
    // Case, whitespace, quote and dash style, and phone or card masks keep the value.
    for (want, held) in [
        ("hello world", "Hello world"),
        ("\"quoted\" it's", "\u{201c}quoted\u{201d} it\u{2019}s"),
        ("well-known -- fact", "well\u{2013}known \u{2014} fact"),
        ("5551234567", "(555) 123-4567"),
        ("555-123-4567", "5551234567"),
        ("4111111111111111", "4111 1111 1111 1111"),
        ("-500", "\u{2212}500"),
        ("5'10\"", "5\u{2032}10\u{2033}"),
        ("12012026", "12/01/2026"),
    ] {
        assert!(reformat(judge(want, held)), "{want:?} -> {held:?}");
    }
    // A lost decimal point, sign or grouping, or accounting parentheses, changes the value: pause, never reformat.
    // "1,000" -> "1000" is a grouping change in en-US but 1.0 -> 1000 where the comma is the decimal mark.
    for (want, held) in [("1.5", "15"), ("-500", "500"), ("1,000", "1000"), ("1000", "1,000"), ("$1.50", "$150"), ("+5", "5")] {
        assert!(matches!(judge(want, held), ActionEffect::SuspectedNoop { .. }), "{want:?} -> {held:?}");
    }
    for (want, held) in [("-5551234567", "5551234567"), ("(5551234)", "5551234"), ("555.123.4567", "5551234567"), ("5'10\"", "510"), ("1/12/2026", "11/22/026"), ("555 123 4567", "5551 234 567")] {
        assert!(!reformat(judge(want, held)), "{want:?} -> {held:?}");
    }
    let typed = |text, held: &str| text_readback(1, &TextWant::Inserted { kept: 2, text }, Some("x "), Some(held.into()));
    assert!(reformat(typed("it's", "x It\u{2019}s")));
    assert!(matches!(typed("1.5", "x 15"), ActionEffect::SuspectedNoop { .. }));
}

#[test]
fn moved_window_refuses_action_before_dispatch() -> Result<(), String> {
    let driver = HarnessDriver::new();
    let engine = engine(&driver);
    let (lease_id, _, snap_id, target) = start_and_observe(&engine)?;

    if let Ok(mut b) = driver.window_bounds.lock() {
        b.x += 15.0;
    }

    // Semantic element target succeeds across a 15 pt window move (translating cached bounds).
    let semantic = engine.act(&act_req(&lease_id, &snap_id, click(ActionTarget::Element(target))));
    assert_eq!(semantic.effect.refusal_code(), None);
    assert_eq!(driver.dispatched(), 1);

    // Explicit coordinate target refuses as WindowMoved after the 15 pt drift.
    let receipt = engine.act(&act_req(&lease_id, &snap_id, click(ActionTarget::Point { x: 40.0, y: 40.0 })));
    assert_eq!(receipt.effect.refusal_code(), Some(RefusalCode::WindowMoved));
    assert_eq!(driver.dispatched(), 1);
    Ok(())
}

#[test]
fn lease_fencing_permission_change_and_user_stop_memory() -> Result<(), String> {
    let driver = HarnessDriver::new();
    let engine = engine(&driver);
    let start = || engine.start(&start_req("sess-1", "com.example.notes", Some(42), "fp-v2"));
    let (lease_id, gen1, snap_id, target) = start_and_observe(&engine)?;

    let revoked = engine.update_permission_fingerprint(None, "fp-v2");
    assert_eq!(revoked, vec![lease_id.clone()]);

    let r = engine.act(&ActRequest {
        generation: Some(gen1),
        permission_fingerprint: Some("fp-v1".to_string()),
        ..act_req(&lease_id, &snap_id, set_value(&target, "Blocked"))
    });
    assert_eq!(r.effect.refusal_code(), Some(RefusalCode::LeaseRevoked));
    assert_eq!(driver.dispatched(), 0);

    let st2 = start().map_err(|e| e.message)?;
    assert!(st2.generation > gen1);

    let reason = Some("user_clicked_stop".to_string());
    let stop = StopRequest { lease_id: st2.lease_id, reason, user_initiated: true };
    assert!(engine.stop(&stop).map_err(|e| e.message)?.stopped);
    assert_eq!(refusal(start()), Some(RefusalCode::LeaseRevoked));

    engine.reset_user_stop_for_session("sess-1");
    assert!(start().map_err(|e| e.message)?.generation > st2.generation);
    Ok(())
}

#[test]
fn human_activity_yield_aborts_and_returns_fresh_observe() -> Result<(), String> {
    let driver = HarnessDriver::new();
    let engine = engine(&driver);
    let (lease_id, _, snap_id, target) = start_and_observe(&engine)?;

    driver.human_active.store(true, Ordering::SeqCst);
    let receipt = engine.act(&act_req(&lease_id, &snap_id, set_value(&target, "Do not fight user")));
    assert_eq!(receipt.effect.refusal_code(), Some(RefusalCode::UserActive));
    assert_eq!(driver.dispatched(), 0);
    let fresh = receipt.fresh_observe.ok_or_else(|| "UserActive must include fresh_observe".to_string())?;
    assert_ne!(fresh.snapshot_id, snap_id);
    Ok(())
}

#[test]
fn list_windows_with_unknown_app_id_returns_empty_not_all_windows() -> Result<(), String> {
    let engine = engine(&HarnessDriver::new());
    let list = |app_id| engine.list_windows(&WindowsRequest { app_id, ..Default::default() }).map_err(|e| e.message);
    assert!(!list(None)?.is_empty(), "sanity: harness exposes at least one window");
    let unknown = list(Some("com.example.definitely-missing".to_string()))?;
    assert!(unknown.is_empty(), "unknown app_id must return empty window list, got {unknown:?}");
    Ok(())
}
