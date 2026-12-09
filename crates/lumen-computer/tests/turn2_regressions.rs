//! Turn-2 regressions: in-flight revocation fence (stop / `-3817` / Escape mid-action), the
//! foreground-acquisition `-3817` race, mandatory Paste targets, replaced-lease indicator cleanup,
//! and the clipboard change-count restore rule.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use lumen_computer::platform::planner::clipboard_restore_allowed;
use lumen_computer::tree::{AxFlags, AxNode, format_node_line, summarize_elements};
use lumen_computer::{
    ActRequest, ActionContext, ActionEffect, ActionKind, ActionTarget, AppInfo, AxTree, CapturedImage, ComputerEngine,
    DeliveryMode, DriverError, ForegroundRequest, ObserveRequest, ObserveSurface, PermissionStatus,
    PlatformCapabilities, Rect, RefusalCode, RootKind, StartRequest, SurfaceDriver, TreeOutputMode, WindowInfo,
};

use common::{HarnessDriver, start_and_observe};

type Hook = Arc<dyn Fn(String) + Send + Sync>;
type StopCb = Arc<dyn Fn(String, String) + Send + Sync>;

/// Wraps the harness and lets a test fire the engine's own Escape / sharing-stopped callbacks from
/// inside `perform_action` or `enter_foreground`, reproducing in-flight revocation races.
struct RaceDriver {
    inner: Arc<HarnessDriver>,
    escape_cb: Mutex<Option<Hook>>,
    sharing_cb: Mutex<Option<StopCb>>,
    revoke_during_action: Mutex<Option<String>>,
    escape_during_action: Mutex<Option<String>>,
    revoke_during_enter: Mutex<Option<String>>,
    fence_seen_revoked: AtomicBool,
    entered: Mutex<Vec<String>>,
    left: Mutex<Vec<String>>,
    stopped: Mutex<Vec<String>>,
}

impl RaceDriver {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: HarnessDriver::new(),
            escape_cb: Mutex::new(None),
            sharing_cb: Mutex::new(None),
            revoke_during_action: Mutex::new(None),
            escape_during_action: Mutex::new(None),
            revoke_during_enter: Mutex::new(None),
            fence_seen_revoked: AtomicBool::new(false),
            entered: Mutex::new(Vec::new()),
            left: Mutex::new(Vec::new()),
            stopped: Mutex::new(Vec::new()),
        })
    }

    fn fire_sharing_stopped(&self, lease_id: String) {
        let cb = self.sharing_cb.lock().ok().and_then(|g| g.clone());
        if let Some(cb) = cb {
            cb(lease_id, "sharing_stopped".to_string());
        }
    }

    fn list(m: &Mutex<Vec<String>>) -> Vec<String> {
        m.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

impl SurfaceDriver for RaceDriver {
    fn platform_name(&self) -> &'static str {
        "race"
    }
    fn minimum_os(&self) -> &'static str {
        "1"
    }
    fn supported_os(&self) -> bool {
        true
    }
    fn capabilities(&self) -> PlatformCapabilities {
        self.inner.capabilities()
    }
    fn permissions(&self) -> PermissionStatus {
        self.inner.permissions()
    }
    fn list_apps(&self) -> Result<Vec<AppInfo>, DriverError> {
        self.inner.list_apps()
    }
    fn list_windows(&self, p: Option<u32>) -> Result<Vec<WindowInfo>, DriverError> {
        self.inner.list_windows(p)
    }
    fn window_bounds(&self, p: u32, w: u64) -> Result<Option<Rect>, DriverError> {
        self.inner.window_bounds(p, w)
    }
    fn verify_app_identity(&self, a: &AppInfo) -> Result<(), RefusalCode> {
        self.inner.verify_app_identity(a)
    }
    fn human_interacted_since(&self, _: u32, _: u64, _: u64) -> bool {
        false
    }
    fn observe_tree(&self, p: u32, w: Option<u64>, wh: bool, m: usize, s: &str) -> Result<AxTree, DriverError> {
        self.inner.observe_tree(p, w, wh, m, s)
    }
    fn capture_window(&self, p: u32, w: u64, s: u32) -> Result<CapturedImage, DriverError> {
        self.inner.capture_window(p, w, s)
    }
    fn perform_action(&self, ctx: &ActionContext<'_>) -> ActionEffect {
        assert!(!ctx.fence.is_revoked(), "fence must be live when dispatch starts");
        // Mouse-down posted... then the user stops sharing / presses Escape mid-drag.
        if let Some(lease_id) = self.revoke_during_action.lock().ok().and_then(|mut g| g.take()) {
            self.fire_sharing_stopped(lease_id);
        }
        if let Some(fg_id) = self.escape_during_action.lock().ok().and_then(|mut g| g.take()) {
            let cb = self.escape_cb.lock().ok().and_then(|g| g.clone());
            if let Some(cb) = cb {
                cb(fg_id);
            }
        }
        self.fence_seen_revoked.store(ctx.fence.is_revoked(), Ordering::SeqCst);
        // A driver that ignored the fence would report success here; the engine must not trust it.
        self.inner.perform_action(ctx)
    }
    fn enter_foreground(&self, foreground_id: &str, r: &str) -> Result<(), DriverError> {
        if let Ok(mut g) = self.entered.lock() {
            g.push(foreground_id.to_string());
        }
        // `-3817` lands while the native lock is still engaging.
        if let Some(lease_id) = self.revoke_during_enter.lock().ok().and_then(|mut g| g.take()) {
            self.fire_sharing_stopped(lease_id);
        }
        self.inner.enter_foreground(foreground_id, r)
    }
    fn leave_foreground(&self, foreground_id: &str) {
        if let Ok(mut g) = self.left.lock() {
            g.push(foreground_id.to_string());
        }
        self.inner.leave_foreground(foreground_id);
    }
    fn set_escape_callback(&self, callback: Hook) {
        if let Ok(mut g) = self.escape_cb.lock() {
            *g = Some(callback);
        }
    }
    fn set_sharing_stopped_callback(&self, callback: StopCb) {
        if let Ok(mut g) = self.sharing_cb.lock() {
            *g = Some(callback);
        }
    }
    fn on_lease_stopped(&self, lease_id: &str) {
        if let Ok(mut g) = self.stopped.lock() {
            g.push(lease_id.to_string());
        }
    }
}

fn drag(lease: &str, generation: u64, snap: &str, mode: Option<DeliveryMode>) -> ActRequest {
    ActRequest {
        lease_id: lease.to_string(),
        snapshot_id: snap.to_string(),
        generation: Some(generation),
        permission_fingerprint: Some("fp-v1".to_string()),
        delivery_mode: mode,
        tool_call_id: Some("drag-1".to_string()),
        kind: ActionKind::Drag {
            from: ActionTarget::Point { x: 100.0, y: 200.0 },
            to: ActionTarget::Point { x: 300.0, y: 250.0 },
        },
    }
}

#[test]
fn sharing_stopped_mid_action_trips_fence_and_never_returns_success() -> Result<(), String> {
    let d = RaceDriver::new();
    let e = ComputerEngine::with_memory_journal(Arc::clone(&d) as Arc<dyn SurfaceDriver>);
    let (lease, generation, snap, _) = start_and_observe(&e)?;
    if let Ok(mut g) = d.revoke_during_action.lock() {
        *g = Some(lease.clone());
    }

    let receipt = e.act(&drag(&lease, generation, &snap, None));
    assert!(d.fence_seen_revoked.load(Ordering::SeqCst), "driver must observe the fence trip mid-action");
    assert_eq!(receipt.effect.refusal_code(), Some(RefusalCode::LeaseRevoked));
    assert!(receipt.non_replayable_id.is_some(), "input may have been posted: the marker must stay attached");
    assert_eq!(e.active_lease_count(), 0);
    Ok(())
}

#[test]
fn escape_mid_foreground_action_trips_fence_and_releases_lock() -> Result<(), String> {
    let d = RaceDriver::new();
    let e = ComputerEngine::with_memory_journal(Arc::clone(&d) as Arc<dyn SurfaceDriver>);
    let (lease, generation, snap, _) = start_and_observe(&e)?;
    let fg = e
        .foreground(&ForegroundRequest { lease_id: lease.clone(), reason: "drag".to_string(), max_duration_ms: None })
        .map_err(|err| err.message)?;
    if let Ok(mut g) = d.escape_during_action.lock() {
        *g = Some(fg.foreground_id.clone());
    }

    let receipt = e.act(&drag(&lease, generation, &snap, Some(DeliveryMode::Foreground)));
    assert!(d.fence_seen_revoked.load(Ordering::SeqCst));
    assert_eq!(receipt.effect.refusal_code(), Some(RefusalCode::LeaseRevoked));
    assert_eq!(e.status().foreground_lease, None);
    assert_eq!(RaceDriver::list(&d.left), vec![fg.foreground_id], "teardown is keyed by the foreground_id");
    Ok(())
}

#[test]
fn background_fence_is_not_tripped_by_unrelated_foreground_release() -> Result<(), String> {
    let d = RaceDriver::new();
    let e = ComputerEngine::with_memory_journal(Arc::clone(&d) as Arc<dyn SurfaceDriver>);
    let (lease, generation, snap, _) = start_and_observe(&e)?;
    let receipt = e.act(&drag(&lease, generation, &snap, None));
    assert!(!d.fence_seen_revoked.load(Ordering::SeqCst));
    assert_eq!(receipt.effect.refusal_code(), None);
    Ok(())
}

#[test]
fn sharing_stopped_during_foreground_engage_never_leaks_native_lock() -> Result<(), String> {
    let d = RaceDriver::new();
    let e = ComputerEngine::with_memory_journal(Arc::clone(&d) as Arc<dyn SurfaceDriver>);
    let (lease, _, _, _) = start_and_observe(&e)?;
    if let Ok(mut g) = d.revoke_during_enter.lock() {
        *g = Some(lease.clone());
    }

    let res = e.foreground(&ForegroundRequest { lease_id: lease, reason: "race".to_string(), max_duration_ms: None });
    assert_eq!(res.err().and_then(|err| err.refusal), Some(RefusalCode::LeaseRevoked), "must be refused, not active");
    let entered = RaceDriver::list(&d.entered);
    assert_eq!(entered.len(), 1);
    assert!(
        RaceDriver::list(&d.left).contains(&entered[0]),
        "the native lock engaged for the revoked reservation must be torn down by its foreground_id"
    );
    assert_eq!(e.status().foreground_lease, None);
    Ok(())
}

#[test]
fn paste_without_target_is_allowed_while_sensitive_targets_stay_refused() -> Result<(), String> {
    let d = HarnessDriver::new();
    let e = ComputerEngine::with_memory_journal(Arc::clone(&d) as Arc<dyn SurfaceDriver>);
    let (lease, generation, snap, _) = start_and_observe(&e)?;
    // Authorized target-less paste dispatches to the currently focused non-secure element.
    let receipt = e.act(&ActRequest {
        lease_id: lease.clone(),
        snapshot_id: snap.clone(),
        generation: Some(generation),
        permission_fingerprint: Some("fp-v1".to_string()),
        delivery_mode: None,
        tool_call_id: None,
        kind: ActionKind::Paste { text: "payload".to_string(), target: None },
    });
    assert_eq!(receipt.effect.refusal_code(), None);
    assert_eq!(d.dispatched(), 1);

    // Targeted paste into a password field or forged element token is still refused before dispatch.
    let forged = e.act(&ActRequest {
        lease_id: lease,
        snapshot_id: snap,
        generation: Some(generation),
        permission_fingerprint: Some("fp-v1".to_string()),
        delivery_mode: None,
        tool_call_id: None,
        kind: ActionKind::Paste {
            text: "secret".to_string(),
            target: Some(lumen_computer::ElementTarget { element_id: 3, element_token: "forged".to_string() }),
        },
    });
    assert_eq!(forged.effect.refusal_code(), Some(RefusalCode::StaleElement));
    assert_eq!(d.dispatched(), 1);
    Ok(())
}

#[test]
fn replacing_a_lease_stops_the_replaced_lease_indicator() -> Result<(), String> {
    let d = RaceDriver::new();
    let e = ComputerEngine::with_memory_journal(Arc::clone(&d) as Arc<dyn SurfaceDriver>);
    let start = |reset| StartRequest {
        session_id: "sess-1".to_string(),
        app_id: Some("com.example.notes".to_string()),
        pid: None,
        window_id: Some(42),
        permission_fingerprint: "fp-v1".to_string(),
        delivery_mode: DeliveryMode::Background,
        reset_user_stop: reset,
        launch_if_closed: false,
    };
    let first = e.start(&start(false)).map_err(|err| err.message)?;
    let second = e.start(&start(false)).map_err(|err| err.message)?;
    assert_ne!(first.lease_id, second.lease_id);
    assert!(second.generation > first.generation);
    assert_eq!(RaceDriver::list(&d.stopped), vec![first.lease_id], "replaced lease must get on_lease_stopped");
    assert_eq!(e.active_lease_count(), 1);
    Ok(())
}

#[test]
fn clipboard_is_restored_only_when_nobody_else_wrote_to_it() {
    assert!(clipboard_restore_allowed(41, Some(41)));
    assert!(!clipboard_restore_allowed(41, Some(42)), "user copied during the wait: never clobber it");
    assert!(!clipboard_restore_allowed(41, None));
}

#[test]
fn p0_1_element_summary_carries_depth_value_flags_verbs_and_redacts_secrets() {
    let tree = AxTree {
        root_kind: RootKind::Window,
        window_id: 42,
        title: "Composer".to_string(),
        bounds: Rect { x: 0.0, y: 0.0, width: 800.0, height: 600.0 },
        nodes: vec![
            AxNode {
                id: 1,
                parent_id: None,
                depth: 0,
                role: "AXWindow".to_string(),
                label: "Composer".to_string(),
                value: None,
                value_total_chars: None,
                bounds: Some(Rect { x: 0.0, y: 0.0, width: 800.0, height: 600.0 }),
                flags: AxFlags { enabled: true, ..AxFlags::default() },
                shortcut: None,
                secondary_actions: Vec::new(),
                children: vec![2, 3, 4, 5, 6],
            },
            AxNode {
                id: 2,
                parent_id: Some(1),
                depth: 1,
                role: "AXTextField".to_string(),
                label: "Recipient".to_string(),
                value: Some("alice@example.com".to_string()),
                value_total_chars: Some(17),
                bounds: Some(Rect { x: 20.0, y: 40.0, width: 300.0, height: 28.0 }),
                flags: AxFlags { enabled: true, focused: true, settable: true, ..AxFlags::default() },
                shortcut: None,
                secondary_actions: Vec::new(),
                children: Vec::new(),
            },
            AxNode {
                id: 3,
                parent_id: Some(1),
                depth: 1,
                role: "AXSecureTextField".to_string(),
                label: "Account Secret".to_string(),
                value: Some("hunter2".to_string()),
                value_total_chars: Some(7),
                bounds: Some(Rect { x: 20.0, y: 80.0, width: 300.0, height: 28.0 }),
                flags: AxFlags { enabled: true, secure: true, settable: true, ..AxFlags::default() },
                shortcut: None,
                secondary_actions: Vec::new(),
                children: Vec::new(),
            },
            AxNode {
                id: 4,
                parent_id: Some(1),
                depth: 1,
                role: "AXTextField".to_string(),
                label: "One-time code".to_string(),
                value: Some("654321".to_string()),
                value_total_chars: Some(6),
                bounds: Some(Rect { x: 20.0, y: 120.0, width: 160.0, height: 28.0 }),
                flags: AxFlags { enabled: true, settable: true, ..AxFlags::default() },
                shortcut: None,
                secondary_actions: Vec::new(),
                children: Vec::new(),
            },
            AxNode {
                id: 5,
                parent_id: Some(1),
                depth: 2,
                role: "AXCheckBox".to_string(),
                label: "Attach receipt".to_string(),
                value: None,
                value_total_chars: None,
                bounds: Some(Rect { x: 20.0, y: 160.0, width: 20.0, height: 20.0 }),
                flags: AxFlags { enabled: true, checked: Some(true), ..AxFlags::default() },
                shortcut: None,
                secondary_actions: Vec::new(),
                children: Vec::new(),
            },
            AxNode {
                id: 6,
                parent_id: Some(1),
                depth: 2,
                role: "AXPopUpButton".to_string(),
                label: "Priority".to_string(),
                value: Some("High".to_string()),
                value_total_chars: Some(4),
                bounds: Some(Rect { x: 20.0, y: 200.0, width: 120.0, height: 26.0 }),
                flags: AxFlags { enabled: true, ..AxFlags::default() },
                shortcut: None,
                secondary_actions: vec!["AXShowMenu".to_string()],
                children: Vec::new(),
            },
        ],
        focused_id: Some(2),
        traversal_complete: true,
        incomplete_reason: None,
    };

    let summaries = summarize_elements(&tree);
    assert_eq!(summaries.len(), 6);
    assert_eq!(summaries[1].depth, 1);
    assert_eq!(summaries[1].value.as_deref(), Some("alice@example.com"));
    assert!(summaries[1].flags.contains(&"focused".to_string()));
    assert!(summaries[1].flags.contains(&"settable".to_string()));
    assert!(summaries[1].verbs.contains(&"type".to_string()));
    assert!(summaries[1].verbs.contains(&"press".to_string()));

    assert!(summaries[2].secure);
    assert_eq!(summaries[2].value.as_deref(), Some("[redacted]"));
    assert!(!format_node_line(&tree.nodes[2]).contains("hunter2"));

    assert!(!summaries[3].secure, "sensitive label stays distinct from AXSecureTextField role");
    assert_eq!(summaries[3].value.as_deref(), Some("[redacted]"));
    assert!(!format_node_line(&tree.nodes[3]).contains("654321"));

    assert_eq!(summaries[4].depth, 2);
    assert!(summaries[4].flags.contains(&"checked".to_string()));
    assert!(summaries[4].verbs.contains(&"check".to_string()));

    assert_eq!(summaries[5].secondary_actions, vec!["AXShowMenu".to_string()]);
    assert!(summaries[5].verbs.contains(&"select".to_string()));
    assert!(summaries[5].verbs.contains(&"secondary_action".to_string()));
    assert!(summaries[5].verbs.contains(&"hover".to_string()));
    assert!(summaries[5].verbs.contains(&"drag".to_string()));
}

struct SurfaceCaptureDriver {
    inner: Arc<HarnessDriver>,
    surfaces: Mutex<Vec<ObserveSurface>>,
}

impl SurfaceDriver for SurfaceCaptureDriver {
    fn platform_name(&self) -> &'static str {
        self.inner.platform_name()
    }
    fn minimum_os(&self) -> &'static str {
        self.inner.minimum_os()
    }
    fn supported_os(&self) -> bool {
        true
    }
    fn capabilities(&self) -> PlatformCapabilities {
        self.inner.capabilities()
    }
    fn permissions(&self) -> PermissionStatus {
        self.inner.permissions()
    }
    fn list_apps(&self) -> Result<Vec<AppInfo>, DriverError> {
        self.inner.list_apps()
    }
    fn list_windows(&self, p: Option<u32>) -> Result<Vec<WindowInfo>, DriverError> {
        self.inner.list_windows(p)
    }
    fn window_bounds(&self, p: u32, w: u64) -> Result<Option<Rect>, DriverError> {
        self.inner.window_bounds(p, w)
    }
    fn verify_app_identity(&self, a: &AppInfo) -> Result<(), RefusalCode> {
        self.inner.verify_app_identity(a)
    }
    fn human_interacted_since(&self, _: u32, _: u64, _: u64) -> bool {
        false
    }
    fn observe_tree(&self, p: u32, w: Option<u64>, wh: bool, m: usize, s: &str) -> Result<AxTree, DriverError> {
        self.inner.observe_tree(p, w, wh, m, s)
    }
    fn observe_surface_tree(
        &self,
        p: u32,
        w: Option<u64>,
        _explicit_window: bool,
        surface: ObserveSurface,
        wh: bool,
        m: usize,
        s: &str,
    ) -> Result<AxTree, DriverError> {
        if let Ok(mut guard) = self.surfaces.lock() {
            guard.push(surface);
        }
        let mut tree = self.inner.observe_tree(p, w, wh, m, s)?;
        if matches!(surface, ObserveSurface::Menubar | ObserveSurface::Menu) {
            tree.root_kind = RootKind::Menu;
            tree.title = "Menu Bar".to_string();
        }
        Ok(tree)
    }
    fn capture_window(&self, p: u32, w: u64, s: u32) -> Result<CapturedImage, DriverError> {
        self.inner.capture_window(p, w, s)
    }
    fn perform_action(&self, ctx: &ActionContext<'_>) -> ActionEffect {
        self.inner.perform_action(ctx)
    }
    fn enter_foreground(&self, f: &str, r: &str) -> Result<(), DriverError> {
        self.inner.enter_foreground(f, r)
    }
    fn leave_foreground(&self, f: &str) {
        self.inner.leave_foreground(f);
    }
}

#[test]
fn p0_4_observe_surface_deserializes_forwards_and_isolates_diff_baselines() -> Result<(), String> {
    for (raw, expected) in [
        ("window", ObserveSurface::Window),
        ("focused", ObserveSurface::Focused),
        ("menubar", ObserveSurface::Menubar),
        ("menu", ObserveSurface::Menu),
        ("sheet", ObserveSurface::Sheet),
        ("popover", ObserveSurface::Popover),
        ("alert", ObserveSurface::Alert),
    ] {
        let req: ObserveRequest =
            serde_json::from_str(&format!(r#"{{"lease_id":"L1","surface":"{raw}"}}"#)).map_err(|e| e.to_string())?;
        assert_eq!(req.surface, expected);
    }
    let default_req: ObserveRequest = serde_json::from_str(r#"{"lease_id":"L1"}"#).map_err(|e| e.to_string())?;
    assert_eq!(default_req.surface, ObserveSurface::Window);

    let driver = Arc::new(SurfaceCaptureDriver { inner: HarnessDriver::new(), surfaces: Mutex::new(Vec::new()) });
    let engine = ComputerEngine::with_memory_journal(Arc::clone(&driver) as Arc<dyn SurfaceDriver>);
    let started = engine
        .start(&StartRequest {
            session_id: "surf-1".to_string(),
            app_id: Some("com.example.notes".to_string()),
            pid: None,
            window_id: Some(42),
            permission_fingerprint: "fp-v1".to_string(),
            delivery_mode: DeliveryMode::Background,
            reset_user_stop: false,
            launch_if_closed: false,
        })
        .map_err(|e| e.message)?;

    let win_obs = engine
        .observe(&ObserveRequest {
            lease_id: started.lease_id.clone(),
            generation: Some(started.generation),
            permission_fingerprint: Some("fp-v1".to_string()),
            surface: ObserveSurface::Window,
            ..ObserveRequest::default()
        })
        .map_err(|e| e.message)?;
    assert_eq!(win_obs.root_kind, RootKind::Window);
    assert_eq!(win_obs.output_mode, TreeOutputMode::Full);

    let bar_first = engine
        .observe(&ObserveRequest {
            lease_id: started.lease_id.clone(),
            generation: Some(started.generation),
            permission_fingerprint: Some("fp-v1".to_string()),
            surface: ObserveSurface::Menubar,
            include_screenshot: true,
            ..ObserveRequest::default()
        })
        .map_err(|e| e.message)?;
    assert_eq!(bar_first.root_kind, RootKind::Menu);
    assert_eq!(bar_first.output_mode, TreeOutputMode::Full, "distinct surface must not diff against window baseline");

    let bar_second = engine
        .observe(&ObserveRequest {
            lease_id: started.lease_id,
            generation: Some(started.generation),
            permission_fingerprint: Some("fp-v1".to_string()),
            surface: ObserveSurface::Menubar,
            ..ObserveRequest::default()
        })
        .map_err(|e| e.message)?;
    assert_eq!(bar_second.output_mode, TreeOutputMode::Unchanged, "same surface keeps its own diff baseline");
    assert_eq!(
        driver.surfaces.lock().map(|g| g.clone()).unwrap_or_default(),
        vec![ObserveSurface::Window, ObserveSurface::Menubar, ObserveSurface::Menubar]
    );
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn p1_1_macos_background_paste_refused_in_preflight_before_touching_clipboard() {
    use lumen_computer::driver::RevocationFence;
    use lumen_computer::lease::{LeaseRecord, SnapshotRecord};
    use lumen_computer::platform::macos::paste::pasteboard_change_count;
    use lumen_computer::platform::{StartupEnv, create_native_driver};
    use lumen_computer::protocol::ElementTarget;
    use lumen_computer::tree::RenderedTree;

    let driver = create_native_driver(&StartupEnv::capture());
    let before_count = pasteboard_change_count();
    assert!(before_count.is_some(), "macOS general pasteboard changeCount must be readable");
    let lease = LeaseRecord {
        lease_id: "L-paste".to_string(),
        generation: 1,
        session_id: "S-paste".to_string(),
        app: AppInfo {
            app_id: "com.example.notes".to_string(),
            name: "Notes".to_string(),
            pid: 99_999_999,
            bundle_path: None,
            code_identity: None,
            active: false,
            hidden: false,
        },
        window_id: Some(42),
        permission_fingerprint: "fp-v1".to_string(),
        stop_generation: 0,
        delivery_mode: DeliveryMode::Background,
        created_at_ms: 0,
        last_keepalive_ms: 0,
    };
    let snapshot = SnapshotRecord {
        snapshot_id: "snap-1".to_string(),
        lease_id: lease.lease_id.clone(),
        generation: 1,
        surface: ObserveSurface::Window,
        root_kind: RootKind::Window,
        window_id: 42,
        window_bounds: Rect { x: 0.0, y: 0.0, width: 800.0, height: 600.0 },
        scale_x: 1.0,
        scale_y: 1.0,
        image_width: None,
        image_height: None,
        observed_at_ms: 0,
        elements: std::collections::HashMap::new(),
        rendered: RenderedTree {
            markdown: String::new(),
            lines: Vec::new(),
            line_by_id: std::collections::HashMap::new(),
            root_children: Vec::new(),
            focused_id: None,
            total_nodes: 0,
            shown_nodes: 0,
            truncated: false,
            traversal_complete: true,
        },
    };
    let fence = RevocationFence::new();
    let kind = ActionKind::Paste {
        text: "background payload".to_string(),
        target: Some(ElementTarget { element_id: 2, element_token: "tok-2".to_string() }),
    };
    let resolved = lumen_computer::ElementSummary {
        element_id: 2,
        element_token: "tok-2".to_string(),
        role: "AXTextField".to_string(),
        label: "Note Title".to_string(),
        depth: 1,
        value: None,
        bounds: None,
        secure: false,
        sensitive: false,
        shortcut: None,
        flags: Vec::new(),
        verbs: vec!["paste".to_string()],
        secondary_actions: Vec::new(),
    };
    let ctx = ActionContext {
        lease: &lease,
        snapshot: &snapshot,
        delivery_mode: DeliveryMode::Background,
        kind: &kind,
        resolved_element: Some(&resolved),
        resolved_point: None,
        secondary_element: None,
        secondary_point: None,
        fence: &fence,
    };
    let preflight = driver.preflight_action(&ctx);
    assert_eq!(
        preflight.err().and_then(|e| e.refusal),
        Some(RefusalCode::BackgroundUnavailable),
        "background paste must refuse in preflight so the user's clipboard is never touched"
    );
    let effect = driver.perform_action(&ctx);
    assert_eq!(effect.refusal_code(), Some(RefusalCode::BackgroundUnavailable));
    assert_eq!(
        pasteboard_change_count(),
        before_count,
        "refused background paste must never bump NSPasteboard.changeCount"
    );

    // Target-less background paste also refuses before touching NSPasteboard.
    let targetless_kind = ActionKind::Paste { text: "background payload".to_string(), target: None };
    let targetless_ctx = ActionContext {
        kind: &targetless_kind,
        resolved_element: None,
        ..ctx
    };
    let targetless_eff = driver.perform_action(&targetless_ctx);
    assert_eq!(targetless_eff.refusal_code(), Some(RefusalCode::BackgroundUnavailable));
    assert_eq!(
        pasteboard_change_count(),
        before_count,
        "refused target-less background paste must never bump NSPasteboard.changeCount"
    );
}
