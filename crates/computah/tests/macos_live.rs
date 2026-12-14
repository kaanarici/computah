//! Live macOS 15+ E2E tests:
//! 1. `--disclaim` in-place `POSIX_SPAWN_SETEXEC`, spoofed-env self-test, non-zero CLI exit
//! 2. `WindowMoved` with no SCK fallback; background hover/scroll zero-focus-steal proof
//! 3. Exact CGEvent field stamping, `makeKey` titlebar double-click cooldown, focus-tap filter proof
//! 4. Escape abort from any non-self source + bounded Escape-only key-up drain + strict `self_pid` filter
//! 5. arm64 qualification: real `CPSReleaseKeyFocus` via the `0xf102` tap path + `NSEvent` type-21 posts
//! 6. Real HID foreground tap: `CGGetEventTapList` proves Quartz kept the key down/up event bits
//!
//! Tests that post events to other running apps or call key-focus SPIs are `#[ignore]`d; CI runs them after
//! the TCC grant. Run them locally with `cargo test --test macos_live -- --ignored --nocapture`.

#![cfg(target_os = "macos")]

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use computah::platform::macos::capture::{CaptureBackendPreference, capture_window_with_backend};
use computah::platform::macos::focus::{
    FocusTapDecision, MakeKeyOutcome, MakeKeyState, drive_key_focus_claim_for_test, evaluate_focus_tap_event,
    post_focus_event_for_test,
};
use computah::platform::macos::focus_tap::qualify_focus_tap_for_test;
use computah::platform::macos::foreground::test_hid_tap_sequence;
use computah::platform::macos::frontmost_pid;
use computah::platform::macos::input::{inspect_mouse_event_fields_for_test, next_mouse_event_number};
use computah::platform::macos::paste::qualify_private_pasteboard_for_test;
use computah::platform::macos::tap_list::event_tap_rows;
use computah::platform::{StartupEnv, create_native_driver};
use computah::{
    ActRequest, ActionKind, ActionTarget, ComputerEngine, DeliveryMode, ElementTarget, HealthReport, MouseButton,
    ObserveRequest, PREVIEW_JPEG_QUALITY, Rect, RefusalCode, ScrollDirection, SelfTestReport, ServerMessage,
    StartRequest, StopRequest, WindowsRequest,
};

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_computah")
}

#[test]
fn live_macos_self_test_disclaim_and_nonzero_cli_exit() -> Result<(), String> {
    // snake_case wire fields and protocol_version: chaos_soak::compiled_cli_runs_without_the_host… (all OSes).
    let out = Command::new(bin_path())
        .arg("--self-test")
        .output()
        .map_err(|e| format!("failed to run computah --self-test: {e}"))?;
    assert!(out.status.success(), "--self-test exited with {:?}", out.status);
    let report: SelfTestReport = serde_json::from_str(String::from_utf8(out.stdout).map_err(|e| e.to_string())?.trim())
        .map_err(|e| e.to_string())?;
    assert!(report.ok && report.capabilities.self_disclaim_available);

    let spoofed = Command::new(bin_path())
        .env("COMPUTAH_DISCLAIMED", "1")
        .arg("--self-test")
        .output()
        .map_err(|e| format!("failed to run spoofed --self-test: {e}"))?;
    assert!(spoofed.status.success());
    let spoof_report: SelfTestReport =
        serde_json::from_str(String::from_utf8(spoofed.stdout).map_err(|e| e.to_string())?.trim())
            .map_err(|e| e.to_string())?;
    assert_eq!(spoof_report.permissions.responsible_self, report.permissions.responsible_self);

    let mut disc_child = Command::new(bin_path())
        .arg("--disclaim")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn --disclaim child: {e}"))?;
    let outer_pid = disc_child.id();
    let mut disc_in = disc_child.stdin.take().ok_or_else(|| "missing disclaim stdin".to_string())?;
    let disc_out = disc_child.stdout.take().ok_or_else(|| "missing disclaim stdout".to_string())?;
    let mut disc_reader = BufReader::new(disc_out);
    writeln!(disc_in, r#"{{"request_id":"d1","method":"health","params":{{}}}}"#).map_err(|e| e.to_string())?;
    disc_in.flush().map_err(|e| e.to_string())?;
    let mut disc_line = String::new();
    disc_reader.read_line(&mut disc_line).map_err(|e| e.to_string())?;
    let disc_msg: ServerMessage = serde_json::from_str(disc_line.trim()).map_err(|e| e.to_string())?;
    match disc_msg {
        ServerMessage::Result { ok: true, result: Some(v), .. } => {
            let h: HealthReport = serde_json::from_value(v).map_err(|e| e.to_string())?;
            assert_eq!(h.pid, outer_pid, "POSIX_SPAWN_SETEXEC must preserve exact PID (zero orphan)");
            assert!(h.permissions.responsible_self, "disclaimed process must report kernel responsible_self=true");
        }
        other => return Err(format!("unexpected disclaimed health reply: {other:?}")),
    }
    writeln!(disc_in, r#"{{"request_id":"d2","method":"shutdown","params":{{}}}}"#).map_err(|e| e.to_string())?;
    disc_in.flush().map_err(|e| e.to_string())?;
    let _ = disc_child.wait().map_err(|e| e.to_string())?;

    let bad_cli = Command::new(bin_path())
        .arg("nonexistent_method")
        .output()
        .map_err(|e| format!("failed to run one-shot invalid command: {e}"))?;
    assert!(!bad_cli.status.success(), "one-shot CLI must exit non-zero on ok:false");
    Ok(())
}

#[test]
fn live_macos_escape_drain_and_strict_self_pid_hid_filter_proof() -> Result<(), String> {
    let self_pid = i64::from(std::process::id());
    let remote_tool_pid = self_pid + 77;
    let (key_down, key_up, key_a, key_esc) = (10u32, 11u32, 0u16, 0x35u16);

    let o = test_hid_tap_sequence(
        self_pid,
        &[
            (key_down, key_a, self_pid),          // 0: own synthetic key -> PASS
            (key_down, key_a, remote_tool_pid),   // 1: non-self synthetic key -> BLOCKED
            (key_down, key_a, 0),                 // 2: hardware non-Escape key -> BLOCKED
            (key_down, key_esc, remote_tool_pid), // 3: Escape from a remote/a11y tool -> revoke + swallow
            (key_down, key_a, 0),                 // 4: during drain other input flows to the user again
            (key_up, key_esc, remote_tool_pid),   // 5: paired Escape KEY_UP -> swallowed, drain ends
            (key_up, key_esc, 0),                 // 6: a second Escape KEY_UP is no longer swallowed
        ],
    )
    .ok_or_else(|| "test_hid_tap_sequence returned None".to_string())?;

    assert!(o[0].passed_through && !o[0].escape_triggered, "self-PID event must pass through");
    assert!(!o[1].passed_through && !o[1].escape_triggered, "non-self synthetic event must be blocked");
    assert!(!o[2].passed_through && !o[2].escape_triggered, "hardware non-Escape key must be swallowed");
    assert!(!o[3].passed_through, "Escape KEY_DOWN must be swallowed");
    assert!(o[3].escape_triggered && o[3].stop_triggered, "Escape from any non-self source must revoke");
    assert!(!o[2].fence_tripped && o[3].fence_tripped, "Escape trips the reservation's fence on the tap thread");
    assert!(o[3].draining, "Escape KEY_DOWN must enter the bounded Escape-only drain");
    assert!(o[4].passed_through, "non-Escape input must pass while draining");
    assert!(!o[5].passed_through && !o[5].draining, "paired Escape KEY_UP is swallowed and ends the drain");
    assert!(o[6].passed_through, "after the drain nothing else is swallowed");

    let hw = test_hid_tap_sequence(self_pid, &[(key_down, key_esc, 0)]).ok_or("hardware sequence failed")?;
    assert!(hw[0].escape_triggered && !hw[0].passed_through, "hardware Escape must also revoke");
    eprintln!("[live:escape-drain] PASS: self passed, others blocked, Escape (remote+hardware) revoked + drained");
    Ok(())
}

#[test]
#[ignore = "live arm64 qualification: calls CPSReleaseKeyFocus and posts NSEvent type-21 events to this test process"]
fn live_macos_arm64_key_focus_release_and_type21_focus_event_qualification() -> Result<(), String> {
    let t0 = Instant::now();
    let (released_via_tap, status) = drive_key_focus_claim_for_test()
        .ok_or_else(|| "own PSN lookup (GetProcessForPID) or 0xf102 claim event failed".to_string())?;
    let release_us = t0.elapsed().as_micros();
    assert!(released_via_tap, "0xf102 claim must route through the tap to a real CPSReleaseKeyFocus call");
    assert!(status.is_some(), "the status must come from the tap callback's own CPSReleaseKeyFocus call");

    let self_pid = i32::try_from(std::process::id()).map_err(|e| e.to_string())?;
    let t1 = Instant::now();
    let gained = post_focus_event_for_test(self_pid, true);
    let lost = post_focus_event_for_test(self_pid, false);
    let type21_us = t1.elapsed().as_micros();
    assert!(gained && lost, "NSEvent type-21 focus events must be created and posted without an ObjC exception");
    eprintln!(
        "[live:arm64-qualification] arch={} cps_release_status={status:?} release_us={release_us} type21_posted=({gained},{lost}) type21_us={type21_us}",
        std::env::consts::ARCH
    );
    Ok(())
}

#[test]
#[ignore = "engages the real HID foreground lock for a moment (non-self input is blocked meanwhile)"]
fn live_macos_foreground_hid_tap_keeps_keyboard_event_bits() -> Result<(), String> {
    const KEYS: u64 = (1 << 10) | (1 << 11);
    let driver = create_native_driver(&StartupEnv::capture());
    let listen_ok = driver.permissions().input_monitoring_trusted;
    let self_pid = i32::try_from(std::process::id()).map_err(|e| e.to_string())?;
    let t0 = Instant::now();
    let engaged = driver.enter_foreground("fg-live-mask", "live tap-mask qualification");
    let engage_us = t0.elapsed().as_micros();
    let rows = event_tap_rows().ok_or("CGGetEventTapList failed")?;
    driver.leave_foreground("fg-live-mask");
    let ours: Vec<_> = rows.iter().filter(|row| row.2 == self_pid).collect();
    eprintln!(
        "[live:hid-tap-mask] input_monitoring={listen_ok} engaged={} engage_us={engage_us} taps_total={} ours={ours:?}",
        engaged.is_ok(),
        rows.len()
    );
    match engaged {
        Ok(()) => assert!(
            ours.iter().any(|row| row.1 == 0 && row.3 == 0 && row.4 & KEYS == KEYS),
            "an engaged HID lock must be listed with its key down/up bits intact"
        ),
        Err(err) => assert!(!listen_ok, "engage may only fail without Input Monitoring: {}", err.message),
    }
    Ok(())
}

#[test]
#[ignore = "installs a brief annotated-session focus-guard event tap to verify key bits"]
fn live_macos_focus_tap_keeps_keyboard_event_bits() -> Result<(), String> {
    let driver = create_native_driver(&StartupEnv::capture());
    let listen_ok = driver.permissions().input_monitoring_trusted;
    let self_pid = std::process::id();
    let t0 = Instant::now();
    let started = qualify_focus_tap_for_test(self_pid, self_pid.saturating_add(1));
    let elapsed_us = t0.elapsed().as_micros();
    eprintln!("[live:focus-tap-mask] input_monitoring={listen_ok} started={started} elapsed_us={elapsed_us}");
    if listen_ok {
        assert!(started, "annotated-session focus tap must start with key down/up bits intact");
    }
    Ok(())
}

#[test]
fn live_macos_private_pasteboard_count_and_zero_byte_markers() -> Result<(), String> {
    let (after_clear, after_write, markers_preserved) = qualify_private_pasteboard_for_test()?;
    eprintln!(
        "[live:private-pasteboard] after_clear={after_clear} after_write={after_write} markers_preserved={markers_preserved}"
    );
    assert_eq!(after_clear, after_write, "writeObjects: must not bump changeCount past clearContents");
    assert!(markers_preserved, "zero-byte ConcealedType/TransientType markers must survive snapshot + restore");
    Ok(())
}

#[test]
fn live_macos_make_key_cooldown_cgevent_fields_and_focus_tap_proof() -> Result<(), String> {
    // 2. MakeKeyState cooldown proof: left-click only, skips when AXFocusedWindow matches, waits cooldown otherwise.
    let state = MakeKeyState::new();
    let clicks = AtomicUsize::new(0);
    let first = state.ensure_key_with(
        500,
        true,
        Duration::from_millis(60),
        || false,
        |btn, count| {
            assert_eq!(btn, MouseButton::Left, "makeKey must send Left click, NEVER Middle");
            assert_eq!(count, 1);
            clicks.fetch_add(1, Ordering::SeqCst);
        },
    );
    assert_eq!(first, MakeKeyOutcome::Clicked { waited_cooldown: false, button: MouseButton::Left, click_count: 1 });
    assert_eq!(clicks.load(Ordering::SeqCst), 1);

    // Repeat makeKey when already focused -> skips click immediately!
    let skipped = state.ensure_key_with(
        500,
        true,
        Duration::from_millis(60),
        || true,
        |_, _| {
            clicks.fetch_add(1, Ordering::SeqCst);
        },
    );
    assert_eq!(skipped, MakeKeyOutcome::SkippedAlreadyFocused);
    assert_eq!(clicks.load(Ordering::SeqCst), 1);

    // Repeat makeKey when NOT focused within cooldown -> waits >= 60 ms to avoid titlebar double-click!
    let t0 = Instant::now();
    let waited = state.ensure_key_with(
        500,
        true,
        Duration::from_millis(60),
        || false,
        |btn, count| {
            assert_eq!(btn, MouseButton::Left);
            assert_eq!(count, 1);
            clicks.fetch_add(1, Ordering::SeqCst);
        },
    );
    let waited_ms = t0.elapsed().as_millis();
    assert_eq!(waited, MakeKeyOutcome::Clicked { waited_cooldown: true, button: MouseButton::Left, click_count: 1 });
    assert!(
        waited_ms >= 50,
        "makeKey cooldown must wait near interval to prevent double-click zoom, waited {waited_ms}ms"
    );
    assert_eq!(clicks.load(Ordering::SeqCst), 2);

    // 3. Exact CGEvent fields: `7=3` ONLY on Background mouse, `51/91/92=wid`, monotonic paired `58=eventNumber`.
    let bounds = Rect { x: 100.0, y: 100.0, width: 800.0, height: 600.0 };
    let n1 = next_mouse_event_number();
    let n2 = next_mouse_event_number();
    assert!(n2 > n1, "mouse eventNumber must increase monotonically");

    let bg =
        inspect_mouse_event_fields_for_test(9876, bounds, 1, 0, (200.0, 200.0), Some(n1), DeliveryMode::Background)
            .ok_or_else(|| "failed to build background mouse CGEvent".to_string())?;
    assert_eq!(bg.field_7_subtype, 3, "Background mouse event must stamp field 7 = 3");
    assert_eq!(bg.field_41_source_pid, i64::from(std::process::id()));
    assert_eq!(bg.field_51_window_id, 9876, "Background mouse event must stamp field 51 = window_id");
    assert_eq!(bg.field_58_event_number, n1, "Background mouse event must stamp field 58 = eventNumber");
    assert_eq!(bg.field_0_mouse_event_number, n1, "mouse events must stamp public field 0 = kCGMouseEventNumber");
    assert_eq!(bg.field_91_under_pointer, 9876);
    assert_eq!(bg.field_92_can_handle, 9876);

    let fg =
        inspect_mouse_event_fields_for_test(9876, bounds, 1, 0, (200.0, 200.0), Some(n2), DeliveryMode::Foreground)
            .ok_or_else(|| "failed to build foreground mouse CGEvent".to_string())?;
    assert_ne!(fg.field_7_subtype, 3, "Foreground HID mouse event MUST NOT stamp field 7 = 3");
    assert_eq!(fg.field_41_source_pid, i64::from(std::process::id()));
    assert_eq!(fg.field_58_event_number, n2);
    assert_eq!(fg.field_0_mouse_event_number, n2);

    // 4. Focus tap decision logic: 0xf102 -> CPSReleaseKeyFocus(claim), 0x4000 -> Swallow, stray key -> RedirectToUser.
    assert_eq!(
        evaluate_focus_tap_event(21, 0, 500, 0x0001_f102, 0x0000_0000_0000_1234, 900, 100, 900, 500),
        FocusTapDecision::ReleaseKeyFocus { claim: 0x1234 }
    );
    // High 32 bits non-zero -> must NOT release invalid claim token!
    assert_eq!(
        evaluate_focus_tap_event(21, 0, 500, 0xf102, 0x0000_0001_0000_1234, 900, 100, 900, 500),
        FocusTapDecision::Pass
    );
    assert_eq!(evaluate_focus_tap_event(21, 0, 500, 0x4000, 0, 900, 100, 900, 500), FocusTapDecision::Swallow);
    assert_eq!(
        evaluate_focus_tap_event(10, 0, 900, 0, 0, 0, 100, 900, 500),
        FocusTapDecision::RedirectToUser { user_pid: 500 }
    );
    assert_eq!(evaluate_focus_tap_event(10, 100, 900, 0, 0, 0, 100, 900, 500), FocusTapDecision::Pass);
    Ok(())
}

#[test]
#[ignore = "posts background hover/scroll events to a running app"]
fn live_macos_bogus_window_refuses_and_background_hover_scroll_never_steal_focus() -> Result<(), String> {
    // A missing/moved window refuses with WindowMoved at once, without an SCK fallback.
    let bogus = capture_window_with_backend(
        std::process::id(),
        u64::from(u32::MAX - 1),
        960,
        PREVIEW_JPEG_QUALITY,
        CaptureBackendPreference::Auto,
    );
    assert_eq!(bogus.err().and_then(|e| e.refusal), Some(RefusalCode::WindowMoved));

    // Our own background window (tests/fixtures/macos/build.sh): `list` orders it front without activating it.
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/macos/build/ComputahFixture.app/Contents/MacOS/ComputahFixture"
    );
    let child = KillOnDrop(Command::new(fixture).arg("list").stdout(Stdio::null()).spawn().map_err(|e| e.to_string())?);
    let engine = ComputerEngine::new(create_native_driver(&StartupEnv::capture()));
    let win = (0..100)
        .find_map(|_| {
            std::thread::sleep(Duration::from_millis(100));
            let wins = engine.list_windows(&WindowsRequest::default()).ok()?;
            wins.into_iter().find(|w| w.pid == child.0.id() && w.selectable && w.on_screen)
        })
        .ok_or("the list fixture's window never became selectable")?;
    assert_ne!(frontmost_pid(), Some(win.pid), "the fixture must stay in the background");
    let st = engine
        .start(&StartRequest {
            session_id: "live-bg-focus".to_string(),
            app_id: None,
            pid: Some(win.pid),
            window_id: Some(win.window_id),
            permission_fingerprint: "bg-fp".to_string(),
            delivery_mode: DeliveryMode::Background,
            reset_user_stop: false,
            launch_if_closed: false,
            open_paths: Vec::new(),
        })
        .map_err(|e| e.message)?;
    let fast = (0..15)
        .find_map(|attempt| {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(200));
            }
            match engine.observe(&ObserveRequest {
                lease_id: st.lease_id.clone(),
                window_id: Some(win.window_id),
                disable_diffing: true,
                ..ObserveRequest::default()
            }) {
                Ok(obs) => Some(Ok(obs)),
                Err(err) if err.message.contains("not present in accessible windows") && attempt < 14 => None,
                Err(err) => Some(Err(err.message)),
            }
        })
        .unwrap_or_else(|| Err("fixture window never appeared in accessible windows".to_string()))?;
    // `whole == false` omits element bounds, so hovering an element resolves its live AX position at dispatch.
    let hover_target = fast
        .elements
        .iter()
        .find(|e| e.element_id > 1 && !e.secure && e.bounds.is_none())
        .map(|e| {
            ActionTarget::Element(ElementTarget { element_id: e.element_id, element_token: e.element_token.clone() })
        })
        .unwrap_or(ActionTarget::Point { x: 40.0, y: 60.0 });
    let act = |kind| {
        engine.act(&ActRequest {
            lease_id: st.lease_id.clone(),
            snapshot_id: fast.snapshot_id.clone(),
            generation: Some(st.generation),
            permission_fingerprint: Some("bg-fp".to_string()),
            delivery_mode: Some(DeliveryMode::Background),
            tool_call_id: None,
            kind,
        })
    };
    let front_before = frontmost_pid();
    let hover = act(ActionKind::Hover { target: hover_target });
    let scroll = act(ActionKind::Scroll {
        target: ActionTarget::Point { x: 40.0, y: 60.0 },
        direction: ScrollDirection::Down,
        amount: 1.0,
    });
    assert_eq!(front_before, frontmost_pid(), "background hover+scroll on {} stole focus", st.app.app_id);
    assert!(
        hover.effect.refusal_code().is_none() && scroll.effect.refusal_code().is_none(),
        "background hover/scroll refused: hover={:?} scroll={:?}",
        hover.effect,
        scroll.effect
    );
    drop(engine.stop(&StopRequest { lease_id: st.lease_id, reason: None, user_initiated: false }));
    Ok(())
}

struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        drop(self.0.kill());
        drop(self.0.wait());
    }
}
