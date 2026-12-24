//! Run from crates/computah after tests/fixtures/macos/build.sh on an isolated Mac.
#![cfg(target_os = "macos")]
use base64::Engine;
use computah::platform::macos::frontmost_pid;
use computah::platform::{StartupEnv, create_native_driver};
use computah::{
    ActRequest, ActionKind, ActionTarget, ComputerEngine, DeliveryMode, ElementTarget, ObserveRequest, RefusalCode,
    StartRequest, StopRequest, WindowsRequest,
};
use std::process::{Child, Command};
use std::time::Duration;

struct Fixture(Child);
impl Drop for Fixture {
    fn drop(&mut self) {
        drop(self.0.kill());
        drop(self.0.wait());
    }
}

#[allow(unsafe_code, reason = "read the hardware cursor independently of the driver")]
fn cursor() -> (f64, f64) {
    #[repr(C)]
    struct Point {
        x: f64,
        y: f64,
    }
    unsafe extern "C" {
        fn CGEventCreate(source: *const ()) -> *const ();
        fn CGEventGetLocation(event: *const ()) -> Point;
        fn CFRelease(event: *const ());
    }
    // SAFETY: null source snapshots the cursor. Release the owned event once after reading it.
    unsafe {
        let event = CGEventCreate(std::ptr::null());
        assert!(!event.is_null());
        let p = CGEventGetLocation(event);
        CFRelease(event);
        (p.x, p.y)
    }
}

#[test]
#[ignore = "requires accessibility and window capture on a dedicated Mac"]
fn background_hover() -> Result<(), String> {
    run(false)
}

#[test]
#[ignore = "requires Google Chrome and a dedicated Mac"]
fn chromium_hover() -> Result<(), String> {
    run(true)
}

fn run(chrome: bool) -> Result<(), String> {
    let dir = std::path::Path::new("../../tests/fixtures/macos");
    let build = dir.join("build");
    let page = dir.join("hover.html").canonicalize().map_err(|e| e.to_string())?;
    let fixture = Fixture(
        if chrome {
            Command::new(
                ["/Applications", "../.."]
                    .iter()
                    .map(|root| std::path::Path::new(root).join("Google Chrome.app/Contents/MacOS/Google Chrome"))
                    .find(|p| p.exists())
                    .ok_or("Chrome not installed or in workspace")?,
            )
            .args(["--no-first-run", "--no-default-browser-check", "--force-renderer-accessibility"])
            .arg(format!(
                "--user-data-dir={}",
                std::env::temp_dir().join(format!("hover-{}", std::process::id())).display()
            ))
            .arg(format!("file://{}", page.display()))
            .spawn()
        } else {
            Command::new(build.join("ComputahFixture.app/Contents/MacOS/ComputahFixture"))
                .arg("hover")
                .arg(page)
                .spawn()
        }
        .map_err(|e| e.to_string())?,
    );
    let engine = ComputerEngine::new(create_native_driver(&StartupEnv::capture()));
    let pid = fixture.0.id();
    let win = (0..250)
        .find_map(|_| {
            std::thread::sleep(Duration::from_millis(100));
            engine
                .list_windows(&WindowsRequest::default())
                .ok()?
                .into_iter()
                .find(|w| w.pid == pid && w.selectable && w.on_screen)
        })
        .ok_or("fixture did not open")?;
    std::thread::sleep(Duration::from_secs(1));
    // Establish an unrelated foreground owner before acquiring the lease. Chrome activates itself again a second or so
    // after its window opens, with no driver running, so go on only once Finder has stayed in front for two seconds.
    let settled = (0..5).any(|_| {
        let activated = Command::new("osascript")
            .args(["-e", "tell application \"Finder\" to activate"])
            .status()
            .is_ok_and(|status| status.success());
        activated
            && (0..20).all(|_| {
                std::thread::sleep(Duration::from_millis(100));
                frontmost_pid().is_some_and(|front| front != pid)
            })
    });
    if !settled {
        return Err("Finder did not stay in front".into());
    }
    let st = engine
        .start(&StartRequest {
            session_id: "hover".into(),
            app_id: None,
            pid: Some(pid),
            window_id: Some(win.window_id),
            permission_fingerprint: "fixture".into(),
            delivery_mode: DeliveryMode::Background,
            reset_user_stop: false,
            launch_if_closed: false,
            open_paths: Vec::new(),
        })
        .map_err(|e| e.message)?;
    let read = |name: &str| {
        let obs = engine
            .observe(&ObserveRequest {
                lease_id: st.lease_id.clone(),
                window_id: Some(win.window_id),
                disable_diffing: true,
                whole: true,
                include_screenshot: true,
                ..ObserveRequest::default()
            })
            .map_err(|e| e.message)?;
        println!("{name}: {} complete={} {:?}", obs.tree_markdown, obs.traversal_complete, obs.incomplete_reason);
        let (_, data) = obs.screenshot.as_ref().ok_or("no screenshot")?.data_url.split_once(',').ok_or("bad data")?;
        std::fs::write(
            build.join(format!("{name}.jpg")),
            base64::engine::general_purpose::STANDARD.decode(data).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        Ok::<_, String>(obs)
    };
    std::thread::sleep(Duration::from_secs(2));
    let mut results = vec![];
    let targets: &[(&str, &str)] = if chrome {
        &[("Web menu", "chrome")]
    } else {
        &[("Inbox row", "row"), ("Info", "tip"), ("Web menu", "web"), ("Inbox row", "point")]
    };
    for &(label, name) in targets {
        let before = read(&format!("{name}-before"))?;
        let el = before.elements.iter().find(|e| e.label == label).ok_or_else(|| format!("missing {label}"))?;
        let focus = frontmost_pid().ok_or("no frontmost app")?;
        assert_ne!(focus, pid);
        let pos = cursor();
        let target = if name == "point" {
            let (x, y) = el.bounds.ok_or("missing row bounds")?.center();
            ActionTarget::Point { x: (x - before.bounds.x) / before.scale_x, y: (y - before.bounds.y) / before.scale_y }
        } else {
            ActionTarget::Element(ElementTarget { element_id: el.element_id, element_token: el.element_token.clone() })
        };
        let request = ActRequest {
            lease_id: st.lease_id.clone(),
            generation: Some(st.generation),
            snapshot_id: before.snapshot_id,
            permission_fingerprint: None,
            delivery_mode: Some(DeliveryMode::Background),
            tool_call_id: None,
            kind: ActionKind::Hover { target },
        };
        let receipt = std::thread::scope(|scope| {
            let action = scope.spawn(|| engine.act(&request));
            while !action.is_finished() {
                assert_eq!(frontmost_pid(), Some(focus));
                assert_eq!(cursor(), pos);
                std::thread::sleep(Duration::from_millis(10));
            }
            action.join().map_err(|_| "hover panicked")
        })?;
        println!("{name}: {:?}, front={focus} cursor={pos:?}", receipt.effect);
        std::thread::sleep(Duration::from_millis(800));
        let after = read(&format!("{name}-after"))?;
        assert_eq!(frontmost_pid(), Some(focus));
        assert_eq!(cursor(), pos);
        results.push((before.tree_markdown, receipt.effect, after.tree_markdown));
    }
    drop(engine.stop(&StopRequest { lease_id: st.lease_id, reason: None, user_initiated: false }));
    if !chrome {
        for (before, effect, after) in [&results[0], &results[3]] {
            assert!(!before.contains("Archive message") && after.contains("Archive message") && effect.is_confirmed());
        }
        let (_, effect, after) = &results[1];
        assert!(!after.contains("Archive message"));
        assert_eq!(effect.refusal_code(), Some(RefusalCode::BackgroundUnavailable));
        assert!(format!("{effect:?}").contains("Messages expire in seven days"));
    }
    let (before, effect, after) = &results[if chrome { 0 } else { 2 }];
    assert!(!before.contains("Web details"));
    if after.contains("Web details") {
        assert!(effect.is_confirmed());
    } else {
        assert_eq!(effect.refusal_code(), Some(RefusalCode::BackgroundUnavailable));
    }
    Ok(())
}
