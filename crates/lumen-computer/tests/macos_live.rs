//! Live macOS 15+ E2E tests and latency benchmarks:
//! 1. Self-test snake_case wire JSON, `--disclaim` in-place `POSIX_SPAWN_SETEXEC`, clean-env probe
//! 2. SkyLight primary vs SCK fallback latency, 2.0 s SCWindow cache, `WindowMoved` no-fallback,
//!    and `0.65` preview vs `0.80` observe JPEG quality size comparison
//! 3. Live SkyLight `layer > 0` compositing helper & real `SLSHWCaptureWindowListInRect` call
//! 4. Background observe/hover/scroll zero-focus-steal proof + exact CGEvent field stamping
//! 5. `makeKey` titlebar double-click cooldown & left-click proof + focus-tap filter proof
//! 6. Escape abort from any non-self source + bounded Escape-only key-up drain + strict `self_pid` filter
//! 7. Live fast base-attr (`whole=false`) vs +2 geometry (`whole=true`) Finder AX walk benchmark
//! 8. arm64 qualification: real `CPSReleaseKeyFocus` via the `0xf102` tap path + `NSEvent` type-21 posts
//! 9. Real HID foreground tap: `CGGetEventTapList` proves Quartz kept the key down/up event bits
//!
//! Tests that post events to other running apps or call key-focus SPIs are `#[ignore]`d; run them
//! explicitly with `cargo test --test macos_live -- --ignored --nocapture`.

#![cfg(target_os = "macos")]

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use lumen_computer::platform::macos::ax::{BASE_BATCH_ATTR_NAMES, GEOMETRY_BATCH_ATTR_NAMES};
use lumen_computer::platform::macos::capture::{
    CaptureBackendPreference, capture_window_with_backend, query_above_window_records, sck_cache_contains,
};
use lumen_computer::platform::macos::focus::{
    FocusTapDecision, MakeKeyOutcome, MakeKeyState, drive_key_focus_claim_for_test, evaluate_focus_tap_event,
    post_focus_event_for_test, system_double_click_interval,
};
use lumen_computer::platform::macos::focus_tap::qualify_focus_tap_for_test;
use lumen_computer::platform::macos::foreground::test_hid_tap_sequence;
use lumen_computer::platform::macos::frontmost_pid;
use lumen_computer::platform::macos::input::{inspect_mouse_event_fields_for_test, next_mouse_event_number};
use lumen_computer::platform::macos::paste::qualify_private_pasteboard_for_test;
use lumen_computer::platform::macos::tap_list::event_tap_rows;
use lumen_computer::platform::planner::collect_composited_window_ids;
use lumen_computer::platform::{StartupEnv, create_native_driver};
use lumen_computer::{
    ActRequest, ActionKind, ActionTarget, ComputerEngine, DeliveryMode, ElementTarget, HealthReport, MouseButton,
    OBSERVE_JPEG_QUALITY, ObserveRequest, PREVIEW_JPEG_QUALITY, PROTOCOL_VERSION, Rect, RefusalCode, ScrollDirection,
    SelfTestReport, ServerMessage, ShutdownResponse, StartRequest, StopRequest, WindowsRequest,
};

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_lumen-computer")
}

#[test]
fn live_macos_self_test_snake_case_disclaim_and_nonzero_cli_exit() -> Result<(), String> {
    let out = Command::new(bin_path())
        .arg("--self-test")
        .output()
        .map_err(|e| format!("failed to run lumen-computer --self-test: {e}"))?;
    assert!(out.status.success(), "--self-test exited with {:?}", out.status);
    let stdout = String::from_utf8(out.stdout).map_err(|e| e.to_string())?;
    let raw: serde_json::Value = serde_json::from_str(stdout.trim()).map_err(|e| e.to_string())?;
    assert_eq!(raw.get("protocol_version").and_then(serde_json::Value::as_u64), Some(u64::from(PROTOCOL_VERSION)));
    assert!(raw.get("elapsed_ms").is_some(), "expected snake_case elapsed_ms");
    assert!(raw.get("protocolVersion").is_none(), "must NOT emit camelCase protocolVersion");
    assert!(raw.get("elapsedMs").is_none(), "must NOT emit camelCase elapsedMs");

    let report: SelfTestReport = serde_json::from_value(raw).map_err(|e| e.to_string())?;
    assert!(report.ok);
    assert_eq!(report.platform, "macos");
    assert_eq!(report.protocol_version, PROTOCOL_VERSION);
    assert!(report.capabilities.background_semantic_ax);
    assert!(report.capabilities.occlusion_proof_capture);
    assert!(report.capabilities.human_activity_yield);
    assert!(report.capabilities.binary_signature_pinning);
    assert!(report.capabilities.self_disclaim_available);

    let spoofed = Command::new(bin_path())
        .env("LUMEN_COMPUTER_DISCLAIMED", "1")
        .arg("--self-test")
        .output()
        .map_err(|e| format!("failed to run spoofed --self-test: {e}"))?;
    assert!(spoofed.status.success());
    let spoof_report: SelfTestReport =
        serde_json::from_str(String::from_utf8(spoofed.stdout).map_err(|e| e.to_string())?.trim())
            .map_err(|e| e.to_string())?;
    assert_eq!(spoof_report.permissions.responsible_self, report.permissions.responsible_self);

    eprintln!(
        "[live:self-test] os={} elapsed_ms={} ax_trusted={} screen_trusted={} input_trusted={} responsible_self={} spi_win_loc={} spi_focus={}",
        report.capabilities.os_version,
        report.elapsed_ms,
        report.permissions.accessibility_trusted,
        report.permissions.screen_recording_trusted,
        report.permissions.input_monitoring_trusted,
        report.permissions.responsible_self,
        report.capabilities.optional_spi_window_location,
        report.capabilities.optional_spi_focus_preserve
    );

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
    // 1. Live `[NSEvent doubleClickInterval]` query succeeds with sane value.
    let sys_interval = system_double_click_interval();
    assert!(
        sys_interval >= Duration::from_millis(50) && sys_interval <= Duration::from_secs(5),
        "unexpected system doubleClickInterval: {sys_interval:?}"
    );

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
    eprintln!(
        "[live:makekey-focus] PASS: doubleClickInterval={:?} waited_ms={} bg_fields={:?} fg_subtype={}",
        sys_interval, waited_ms, bg, fg.field_7_subtype
    );
    Ok(())
}

#[test]
#[ignore = "posts background hover/scroll events to a running app and captures its window"]
fn live_macos_skylight_vs_sck_capture_ax_20_vs_22_and_zero_focus_steal_benchmarks() -> Result<(), String> {
    // Verify AX batch attribute split invariants.
    assert!(!BASE_BATCH_ATTR_NAMES.contains(&"AXValue"), "AXValue must stay omitted from batch");
    assert!(!BASE_BATCH_ATTR_NAMES.contains(&"AXPosition"), "AXPosition must be omitted when whole == false");
    assert!(!BASE_BATCH_ATTR_NAMES.contains(&"AXSize"), "AXSize must be omitted when whole == false");
    assert_eq!(GEOMETRY_BATCH_ATTR_NAMES, &["AXPosition", "AXSize"]);

    let env = StartupEnv::capture();
    let driver = create_native_driver(&env);
    let engine = ComputerEngine::with_memory_journal(driver);

    let apps = engine.list_apps().map_err(|e| e.message)?;
    let wins = engine.list_windows(&WindowsRequest::default()).map_err(|e| e.message)?;
    let front_initial = frontmost_pid();

    // Prefer on-screen Finder first, then on-screen background windows, then any selectable >= 200x200 window.
    let finder_pid = apps.iter().find(|a| a.app_id.eq_ignore_ascii_case("com.apple.finder")).map(|a| a.pid);
    let mut candidates: Vec<_> =
        wins.iter().filter(|w| w.selectable && w.bounds.width >= 200.0 && w.bounds.height >= 200.0).collect();
    candidates.sort_by_key(|w| {
        let is_finder = Some(w.pid) == finder_pid;
        let is_bg = Some(w.pid) != front_initial;
        let has_title = !w.title.is_empty();
        (!w.on_screen, !is_finder, !is_bg, !has_title)
    });

    // 1. Live WindowMoved refusal check (bogus window_id must immediately return WindowMoved without falling back!).
    let bogus = capture_window_with_backend(
        std::process::id(),
        u64::from(u32::MAX - 1),
        960,
        PREVIEW_JPEG_QUALITY,
        CaptureBackendPreference::Auto,
    );
    assert_eq!(
        bogus.err().and_then(|e| e.refusal),
        Some(RefusalCode::WindowMoved),
        "missing/moved window MUST immediately refuse with WindowMoved without SCK fallback"
    );

    let mut tested_capture = false;
    let mut tested_ax = false;
    let mut tested_bg_focus = false;

    for win in &candidates {
        let Ok(st) = engine.start(&StartRequest {
            session_id: "live-drift-bench".to_string(),
            app_id: None,
            pid: Some(win.pid),
            window_id: Some(win.window_id),
            permission_fingerprint: "drift-fp".to_string(),
            delivery_mode: DeliveryMode::Background,
            reset_user_stop: false,
            launch_if_closed: false,
        }) else {
            continue;
        };

        // 2. Live SkyLight primary vs SCK fallback benchmark + quality 0.65 vs 0.80 proof + overlay query.
        if !tested_capture {
            let wid_u32 = u32::try_from(win.window_id).unwrap_or(0);
            let above = query_above_window_records(wid_u32);
            let comp_ids = collect_composited_window_ids(wid_u32, win.pid, win.bounds, &above);
            assert_eq!(comp_ids.last().copied(), Some(wid_u32), "target_wid must be last in composited list");

            let t_sls = Instant::now();
            let sls_res = capture_window_with_backend(
                win.pid,
                win.window_id,
                960,
                PREVIEW_JPEG_QUALITY,
                CaptureBackendPreference::Auto,
            );
            let sls_ms = t_sls.elapsed().as_millis();

            let t_sck_cold = Instant::now();
            let sck_cold = capture_window_with_backend(
                win.pid,
                win.window_id,
                960,
                PREVIEW_JPEG_QUALITY,
                CaptureBackendPreference::ScreenCaptureKitOnly,
            );
            let sck_cold_ms = t_sck_cold.elapsed().as_millis();

            let t_sck_warm = Instant::now();
            let sck_warm = capture_window_with_backend(
                win.pid,
                win.window_id,
                960,
                PREVIEW_JPEG_QUALITY,
                CaptureBackendPreference::ScreenCaptureKitOnly,
            );
            let sck_warm_ms = t_sck_warm.elapsed().as_millis();

            let obs_q80 = capture_window_with_backend(
                win.pid,
                win.window_id,
                960,
                OBSERVE_JPEG_QUALITY,
                CaptureBackendPreference::Auto,
            );

            match (sls_res, sck_cold, sck_warm, obs_q80) {
                (Ok(sls), Ok(sck1), Ok(sck2), Ok(q80)) => {
                    assert_eq!(sls.capture_backend.as_deref(), Some("skylight"), "primary path must be skylight");
                    assert_eq!(sck1.capture_backend.as_deref(), Some("screencapturekit"));
                    assert_eq!(sck2.capture_backend.as_deref(), Some("screencapturekit"));
                    assert!(sck_cache_contains(wid_u32), "2.0s SCWindow cache must be populated after SCK capture");
                    assert!(
                        sls.data_url.len() < q80.data_url.len(),
                        "preview q=0.65 ({} bytes) must be smaller than observe q=0.80 ({} bytes) at same 960px side",
                        sls.data_url.len(),
                        q80.data_url.len()
                    );
                    eprintln!(
                        "[live:capture-bench] app={} wid={} composited_ids={} skylight_ms={} sck_cold_ms={} sck_warm_ms={} q65_b64={} q80_b64={} dims={}x{}",
                        st.app.app_id,
                        win.window_id,
                        comp_ids.len(),
                        sls_ms,
                        sck_cold_ms,
                        sck_warm_ms,
                        sls.data_url.len(),
                        q80.data_url.len(),
                        sls.width,
                        sls.height
                    );
                    tested_capture = true;
                }
                (sls_r, sck_r, _, _) => {
                    eprintln!(
                        "[live:capture-bench] app={} wid={} skipped_or_denied sls={:?} sck={:?}",
                        st.app.app_id,
                        win.window_id,
                        sls_r.err().map(|e| e.message),
                        sck_r.err().map(|e| e.message)
                    );
                }
            }
        }

        // 3. Live fast base-attr (`whole=false`) vs +2 geometry (`whole=true`) AX walk benchmark.
        if !tested_ax {
            // 1 warmup pass so neither mode bears cold AX IPC initialization overhead.
            drop(engine.observe(&ObserveRequest {
                lease_id: st.lease_id.clone(),
                window_id: Some(win.window_id),
                whole: false,
                disable_diffing: true,
                ..ObserveRequest::default()
            }));

            let t_fast = Instant::now();
            let fast_res = engine.observe(&ObserveRequest {
                lease_id: st.lease_id.clone(),
                window_id: Some(win.window_id),
                whole: false,
                disable_diffing: true,
                ..ObserveRequest::default()
            });
            let fast_ms = t_fast.elapsed().as_millis();

            if let Ok(fast) = fast_res
                && fast.total_nodes > 0
            {
                assert!(
                    fast.elements.iter().all(|e| e.bounds.is_none()),
                    "whole=false fast observe must omit per-element AXPosition/AXSize bounds"
                );

                // 4. Real background hover+scroll zero-focus-steal proof using the active `fast` snapshot!
                if !tested_bg_focus && Some(win.pid) != front_initial {
                    let front_before = frontmost_pid();
                    // Exercise live dispatch-time AXPosition+AXSize resolution from retained AXUIElementRef
                    // when `whole == false` omitted element bounds!
                    let element_hover_target = fast
                        .elements
                        .iter()
                        .find(|e| e.element_id > 1 && !e.secure && e.bounds.is_none())
                        .map(|e| {
                            ActionTarget::Element(ElementTarget {
                                element_id: e.element_id,
                                element_token: e.element_token.clone(),
                            })
                        })
                        .unwrap_or(ActionTarget::Point { x: 40.0, y: 60.0 });
                    let hover_r = engine.act(&ActRequest {
                        lease_id: st.lease_id.clone(),
                        snapshot_id: fast.snapshot_id.clone(),
                        generation: Some(st.generation),
                        permission_fingerprint: Some("drift-fp".to_string()),
                        delivery_mode: Some(DeliveryMode::Background),
                        tool_call_id: Some("bg-hover".to_string()),
                        kind: ActionKind::Hover { target: element_hover_target },
                    });
                    let scroll_r = engine.act(&ActRequest {
                        lease_id: st.lease_id.clone(),
                        snapshot_id: fast.snapshot_id.clone(),
                        generation: Some(st.generation),
                        permission_fingerprint: Some("drift-fp".to_string()),
                        delivery_mode: Some(DeliveryMode::Background),
                        tool_call_id: Some("bg-scroll".to_string()),
                        kind: ActionKind::Scroll {
                            target: ActionTarget::Point { x: 40.0, y: 60.0 },
                            direction: ScrollDirection::Down,
                            amount: 1.0,
                        },
                    });
                    let front_after = frontmost_pid();
                    assert_eq!(
                        front_before, front_after,
                        "background hover+scroll on {} (pid={}) MUST NOT steal focus (before={front_before:?}, after={front_after:?})",
                        st.app.app_id, win.pid
                    );
                    assert!(
                        hover_r.effect.refusal_code().is_none() && scroll_r.effect.refusal_code().is_none(),
                        "background hover/scroll should dispatch cleanly without refusal (including live AX bounds fallback): hover={:?} scroll={:?}",
                        hover_r.effect,
                        scroll_r.effect
                    );
                    eprintln!(
                        "[live:bg-focus-preserve] PASS: target={} (pid={}) frontmost_before={:?} frontmost_after={:?} (element live-bounds hover ok)",
                        st.app.app_id, win.pid, front_before, front_after
                    );
                    tested_bg_focus = true;
                }

                let t_whole = Instant::now();
                let whole_res = engine.observe(&ObserveRequest {
                    lease_id: st.lease_id.clone(),
                    window_id: Some(win.window_id),
                    whole: true,
                    disable_diffing: true,
                    ..ObserveRequest::default()
                });
                let whole_ms = t_whole.elapsed().as_millis();

                if let Ok(whole) = whole_res {
                    assert!(
                        whole.elements.iter().any(|e| e.bounds.is_some()),
                        "whole=true observe must populate AXPosition/AXSize bounds"
                    );
                    eprintln!(
                        "[live:ax-bench] app={} wid={} fast_nodes={} fast_ms={} fast_bytes={} whole_nodes={} whole_ms={} whole_bytes={}",
                        st.app.app_id,
                        win.window_id,
                        fast.total_nodes,
                        fast_ms,
                        fast.tree_markdown.len(),
                        whole.total_nodes,
                        whole_ms,
                        whole.tree_markdown.len()
                    );
                    tested_ax = true;
                }
            }
        }

        drop(engine.stop(&StopRequest { lease_id: st.lease_id, reason: None, user_initiated: false }));
        if tested_capture && tested_ax && tested_bg_focus {
            break;
        }
    }

    assert!(tested_ax, "expected at least one accessible macOS window for AX walk benchmark");
    assert!(tested_capture, "expected at least one capturable macOS window for SkyLight vs SCK benchmark");
    assert!(tested_bg_focus, "expected at least one background macOS window to prove zero focus steal");
    Ok(())
}

#[test]
fn live_macos_ndjson_stdio_fast_apps_and_shutdown() -> Result<(), String> {
    let journal_dir = std::env::temp_dir().join(format!("lumen-cu-live-ndjson-{}", std::process::id()));
    drop(std::fs::remove_dir_all(&journal_dir));

    let mut child = Command::new(bin_path())
        .env("LUMEN_COMPUTER_JOURNAL_DIR", &journal_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn lumen-computer: {e}"))?;

    let mut stdin = child.stdin.take().ok_or_else(|| "missing child stdin".to_string())?;
    let stdout = child.stdout.take().ok_or_else(|| "missing child stdout".to_string())?;
    let mut reader = BufReader::new(stdout);

    let mut send = |req: &str| -> Result<ServerMessage, String> {
        writeln!(stdin, "{req}").map_err(|e| e.to_string())?;
        stdin.flush().map_err(|e| e.to_string())?;
        let mut line = String::new();
        reader.read_line(&mut line).map_err(|e| e.to_string())?;
        serde_json::from_str::<ServerMessage>(line.trim()).map_err(|e| e.to_string())
    };

    let t_cold = Instant::now();
    let apps_msg = send(r#"{"request_id":"a1","method":"apps","params":{}}"#)?;
    let cold_ms = t_cold.elapsed().as_millis();
    let apps: Vec<lumen_computer::AppInfo> = match apps_msg {
        ServerMessage::Result { ok: true, result: Some(v), .. } => {
            serde_json::from_value(v).map_err(|e| e.to_string())?
        }
        other => return Err(format!("unexpected apps response: {other:?}")),
    };
    assert!(!apps.is_empty());

    let t_warm = Instant::now();
    let _ = send(r#"{"request_id":"a2","method":"apps","params":{}}"#)?;
    let warm_ms = t_warm.elapsed().as_millis();
    eprintln!("[live:apps] count={} cold_ms={} warm_ms={}", apps.len(), cold_ms, warm_ms);
    assert!(warm_ms < 250, "warm list_apps exceeded 250ms: {warm_ms}ms");

    let sd_msg = send(r#"{"request_id":"s1","method":"shutdown","params":{}}"#)?;
    match sd_msg {
        ServerMessage::Result { ok: true, result: Some(v), .. } => {
            let sd: ShutdownResponse = serde_json::from_value(v).map_err(|e| e.to_string())?;
            assert!(sd.ok && sd.shutdown);
        }
        other => return Err(format!("unexpected shutdown response: {other:?}")),
    }
    assert!(child.wait().map_err(|e| e.to_string())?.success());
    drop(std::fs::remove_dir_all(&journal_dir));
    Ok(())
}
