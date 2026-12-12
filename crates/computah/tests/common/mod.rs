//! Shared deterministic `SurfaceDriver` harness for falsifying contract and security tests.

#![allow(dead_code)]

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use computah::{
    ActionContext, ActionEffect, ActionKind, AppInfo, AxFlags, AxNode, AxTree, CapturedImage, ComputerEngine,
    DeliveryMode, DriverError, ElementTarget, ObserveRequest, PermissionStatus, PlatformCapabilities, ReadbackEvidence,
    Rect, RefusalCode, RootKind, StartRequest, SurfaceDriver, WindowInfo,
};

/// Inside an `impl SurfaceDriver`, forward the named required methods unchanged to `self.$inner`,
/// so a test driver spells out only the methods it changes. `supported_os` is always `true`.
#[macro_export]
macro_rules! delegate {
    ($i:tt: $($m:ident),+ $(,)?) => {
        fn supported_os(&self) -> bool {
            true
        }
        $( $crate::delegate!(@ $i $m); )+
    };
    (@ $i:tt platform_name) => { fn platform_name(&self) -> &'static str { self.$i.platform_name() } };
    (@ $i:tt minimum_os) => { fn minimum_os(&self) -> &'static str { self.$i.minimum_os() } };
    (@ $i:tt capabilities) => { fn capabilities(&self) -> computah::PlatformCapabilities { self.$i.capabilities() } };
    (@ $i:tt permissions) => { fn permissions(&self) -> computah::PermissionStatus { self.$i.permissions() } };
    (@ $i:tt list_apps) => {
        fn list_apps(&self) -> Result<Vec<computah::AppInfo>, computah::DriverError> { self.$i.list_apps() }
    };
    (@ $i:tt list_windows) => {
        fn list_windows(&self, p: Option<u32>) -> Result<Vec<computah::WindowInfo>, computah::DriverError> {
            self.$i.list_windows(p)
        }
    };
    (@ $i:tt window_bounds) => {
        fn window_bounds(&self, p: u32, w: u64) -> Result<Option<computah::Rect>, computah::DriverError> {
            self.$i.window_bounds(p, w)
        }
    };
    (@ $i:tt verify_app_identity) => {
        fn verify_app_identity(&self, a: &computah::AppInfo) -> Result<(), computah::RefusalCode> {
            self.$i.verify_app_identity(a)
        }
    };
    (@ $i:tt human_interacted_since) => {
        fn human_interacted_since(&self, p: u32, w: u64, s: u64) -> bool { self.$i.human_interacted_since(p, w, s) }
    };
    (@ $i:tt observe_tree) => {
        fn observe_tree(
            &self, p: u32, w: Option<u64>, wh: bool, m: usize, slot: &str,
        ) -> Result<computah::AxTree, computah::DriverError> {
            self.$i.observe_tree(p, w, wh, m, slot)
        }
    };
    (@ $i:tt capture_window) => {
        fn capture_window(&self, p: u32, w: u64, s: u32) -> Result<computah::CapturedImage, computah::DriverError> {
            self.$i.capture_window(p, w, s)
        }
    };
    (@ $i:tt perform_action) => {
        fn perform_action(&self, ctx: &computah::ActionContext<'_>) -> computah::ActionEffect { self.$i.perform_action(ctx) }
    };
    (@ $i:tt enter_foreground) => {
        fn enter_foreground(&self, f: &str, r: &str) -> Result<(), computah::DriverError> { self.$i.enter_foreground(f, r) }
    };
    (@ $i:tt leave_foreground) => { fn leave_foreground(&self, f: &str) { self.$i.leave_foreground(f) } };
}

pub type Point = Option<(f64, f64)>;
pub type EscapeHook = Arc<dyn Fn(String) + Send + Sync>;
pub type SharingHook = Arc<dyn Fn(String, String) + Send + Sync>;

pub struct HarnessDriver {
    pub apps: Mutex<Vec<AppInfo>>,
    pub window_bounds: Mutex<Rect>,
    pub tree: Mutex<AxTree>,
    pub perms: Mutex<PermissionStatus>,
    pub identity_valid: AtomicBool,
    pub human_active: AtomicBool,
    pub escape_pressed: AtomicBool,
    /// `foreground_id` of the last engaged lock; a latched Escape is attributed to it.
    pub last_foreground: Mutex<Option<String>>,
    pub dispatched_actions: AtomicUsize,
    pub foreground_entries: AtomicUsize,
    pub foreground_exits: AtomicUsize,
    /// `(pid, window_id)` passed to `activate_foreground_app`.
    pub foreground_activations: Mutex<Vec<(u32, Option<u64>)>>,
    /// The OS keeps another window in front: `activate_foreground_app` reports failure.
    pub activation_fails: AtomicBool,
    /// `(from_slot, to_slot)` passed to `inherit_snapshot_handles`.
    pub inherited_snapshots: Mutex<Vec<(String, String)>>,
    /// Snapshot IDs passed to `release_snapshot`.
    pub released_snapshots: Mutex<Vec<String>>,
    /// `(resolved_point, secondary_point)` of every dispatched action.
    pub dispatched_points: Mutex<Vec<(Point, Point)>>,
    /// `fence.foreground_id()` of every dispatched action.
    pub dispatched_fence_fgs: Mutex<Vec<Option<String>>>,
    /// Slow native foreground engage, in milliseconds.
    pub enter_delay_ms: AtomicU64,
    /// Bundle IDs passed to `launch_app_background`.
    pub launched: Mutex<Vec<String>>,
    /// A closed app that starts running once launched and `list_apps` polled this many times.
    pub closed_app: Mutex<Option<(AppInfo, usize)>>,
    pub escape_cb: Mutex<Option<EscapeHook>>,
    pub sharing_cb: Mutex<Option<SharingHook>>,
    /// Lease whose sharing the OS "stops" while a screenshot is being captured.
    pub stop_sharing_during_capture: Mutex<Option<String>>,
    /// Race hooks: inside `perform_action`, stop sharing for this lease / fire Escape for this foreground_id;
    /// inside `enter_foreground`, stop sharing for this lease.
    pub revoke_during_action: Mutex<Option<String>>,
    pub escape_during_action: Mutex<Option<String>>,
    pub revoke_during_enter: Mutex<Option<String>>,
    /// Whether the fence was revoked when the last `perform_action` returned.
    pub fence_seen_revoked: AtomicBool,
    /// `foreground_id`s passed to `enter_foreground` / `leave_foreground`, and leases passed to `on_lease_stopped`.
    pub entered_ids: Mutex<Vec<String>>,
    pub left_ids: Mutex<Vec<String>>,
    pub stopped_leases: Mutex<Vec<String>>,
    /// Returned, once, by `take_focus_notices`.
    /// `(action_id, notice)`; an empty action id stands for the action being dispatched.
    pub focus_notices: Mutex<Vec<(String, String)>>,
    pub last_action_id: Mutex<String>,
}

impl HarnessDriver {
    pub fn new() -> Arc<Self> {
        let bounds = Rect { x: 100.0, y: 100.0, width: 800.0, height: 600.0 };
        let tree = AxTree {
            root_kind: RootKind::Window,
            window_id: 42,
            title: "Sample Notes".to_string(),
            bounds,
            nodes: vec![
                AxNode {
                    id: 1,
                    parent_id: None,
                    depth: 0,
                    role: "AXWindow".to_string(),
                    label: "Sample Notes".to_string(),
                    value: None,
                    value_total_chars: None,
                    bounds: Some(bounds),
                    flags: AxFlags { enabled: true, ..AxFlags::default() },
                    shortcut: None,
                    secondary_actions: Vec::new(),
                    children: vec![2, 3, 4],
                },
                AxNode {
                    id: 2,
                    parent_id: Some(1),
                    depth: 1,
                    role: "AXTextField".to_string(),
                    label: "Note Title".to_string(),
                    value: Some("Draft".to_string()),
                    value_total_chars: Some(5),
                    bounds: Some(Rect { x: 140.0, y: 180.0, width: 240.0, height: 30.0 }),
                    flags: AxFlags { enabled: true, settable: true, ..AxFlags::default() },
                    shortcut: None,
                    secondary_actions: Vec::new(),
                    children: Vec::new(),
                },
                AxNode {
                    id: 3,
                    parent_id: Some(1),
                    depth: 1,
                    role: "AXSecureTextField".to_string(),
                    label: "Master Password".to_string(),
                    value: None,
                    value_total_chars: None,
                    bounds: Some(Rect { x: 140.0, y: 230.0, width: 240.0, height: 30.0 }),
                    flags: AxFlags { enabled: true, secure: true, ..AxFlags::default() },
                    shortcut: None,
                    secondary_actions: Vec::new(),
                    children: Vec::new(),
                },
                AxNode {
                    id: 4,
                    parent_id: Some(1),
                    depth: 1,
                    role: "AXTextField".to_string(),
                    label: "Card CVV".to_string(),
                    value: None,
                    value_total_chars: None,
                    bounds: Some(Rect { x: 140.0, y: 280.0, width: 120.0, height: 30.0 }),
                    flags: AxFlags { enabled: true, settable: true, ..AxFlags::default() },
                    shortcut: None,
                    secondary_actions: Vec::new(),
                    children: Vec::new(),
                },
            ],
            focused_id: Some(2),
            traversal_complete: true,
            incomplete_reason: None,
        };

        Arc::new(Self {
            apps: Mutex::new(vec![
                AppInfo {
                    app_id: "com.example.notes".to_string(),
                    name: "Notes".to_string(),
                    pid: 5001,
                    bundle_path: Some("/Applications/Notes.app".to_string()),
                    code_identity: Some("TEAM1:com.example.notes:deadbeef".to_string()),
                    active: false,
                    hidden: false,
                },
                AppInfo {
                    app_id: "com.1password.1password".to_string(),
                    name: "1Password".to_string(),
                    pid: 5002,
                    bundle_path: None,
                    code_identity: None,
                    active: false,
                    hidden: false,
                },
                AppInfo {
                    app_id: "com.apple.keychainaccess".to_string(),
                    name: "Keychain Access".to_string(),
                    pid: 5003,
                    bundle_path: None,
                    code_identity: None,
                    active: true,
                    hidden: false,
                },
            ]),
            window_bounds: Mutex::new(bounds),
            tree: Mutex::new(tree),
            perms: Mutex::new(PermissionStatus {
                accessibility_trusted: true,
                screen_recording_trusted: true,
                input_monitoring_trusted: true,
                screen_locked: false,
                secure_input_active: false,
                responsible_self: true,
            }),
            identity_valid: AtomicBool::new(true),
            human_active: AtomicBool::new(false),
            escape_pressed: AtomicBool::new(false),
            last_foreground: Mutex::new(None),
            dispatched_actions: AtomicUsize::new(0),
            foreground_entries: AtomicUsize::new(0),
            foreground_exits: AtomicUsize::new(0),
            foreground_activations: Mutex::new(Vec::new()),
            activation_fails: AtomicBool::new(false),
            inherited_snapshots: Mutex::new(Vec::new()),
            released_snapshots: Mutex::new(Vec::new()),
            dispatched_points: Mutex::new(Vec::new()),
            dispatched_fence_fgs: Mutex::new(Vec::new()),
            enter_delay_ms: AtomicU64::new(0),
            launched: Mutex::new(Vec::new()),
            closed_app: Mutex::new(None),
            escape_cb: Mutex::new(None),
            sharing_cb: Mutex::new(None),
            stop_sharing_during_capture: Mutex::new(None),
            revoke_during_action: Mutex::new(None),
            escape_during_action: Mutex::new(None),
            revoke_during_enter: Mutex::new(None),
            fence_seen_revoked: AtomicBool::new(false),
            entered_ids: Mutex::new(Vec::new()),
            left_ids: Mutex::new(Vec::new()),
            stopped_leases: Mutex::new(Vec::new()),
            focus_notices: Mutex::new(Vec::new()),
            last_action_id: Mutex::new(String::new()),
        })
    }

    pub fn dispatched(&self) -> usize {
        self.dispatched_actions.load(Ordering::SeqCst)
    }

    /// Deliver the OS "sharing stopped" callback for `lease_id`.
    pub fn fire_sharing_stopped(&self, lease_id: String) {
        let cb = self.sharing_cb.lock().ok().and_then(|g| g.clone());
        if let Some(cb) = cb {
            cb(lease_id, "sharing_stopped".to_string());
        }
    }

    pub fn list(m: &Mutex<Vec<String>>) -> Vec<String> {
        m.lock().map(|g| g.clone()).unwrap_or_default()
    }

    /// Deliver Escape as the native lock for `foreground_id` would.
    pub fn fire_escape(&self, foreground_id: &str) {
        let cb = self.escape_cb.lock().ok().and_then(|g| g.clone());
        if let Some(cb) = cb {
            cb(foreground_id.to_string());
        }
    }
}

impl SurfaceDriver for HarnessDriver {
    fn platform_name(&self) -> &'static str {
        "test-harness"
    }
    fn minimum_os(&self) -> &'static str {
        "1.0"
    }
    fn supported_os(&self) -> bool {
        true
    }
    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            platform: "test-harness".to_string(),
            os_version: "1.0".to_string(),
            background_semantic_ax: true,
            background_input_routing: true,
            foreground_input_lock: true,
            occlusion_proof_capture: true,
            human_activity_yield: true,
            binary_signature_pinning: true,
            self_disclaim_available: false,
            optional_spi_focus_preserve: true,
            optional_spi_window_location: true,
        }
    }
    fn permissions(&self) -> PermissionStatus {
        self.perms.lock().map(|g| g.clone()).unwrap_or_default()
    }
    fn list_apps(&self) -> Result<Vec<AppInfo>, DriverError> {
        let launched = self.launched.lock().is_ok_and(|g| !g.is_empty());
        if launched && let Ok(mut closed) = self.closed_app.lock() {
            match closed.take() {
                Some((app, 0)) => self.apps.lock().map_err(|_| DriverError::new("lock"))?.push(app),
                Some((app, polls)) => *closed = Some((app, polls - 1)),
                None => {}
            }
        }
        self.apps.lock().map(|g| g.clone()).map_err(|_| DriverError::new("lock"))
    }
    fn launch_app_background(
        &self,
        bundle_id: &str,
        _deadline: Instant,
        _shutting_down: &AtomicBool,
    ) -> Result<(), DriverError> {
        self.launched.lock().map_err(|_| DriverError::new("lock"))?.push(bundle_id.to_string());
        Ok(())
    }
    fn list_windows(&self, pid: Option<u32>) -> Result<Vec<WindowInfo>, DriverError> {
        if pid.is_some_and(|p| p != 5001) {
            return Ok(Vec::new());
        }
        let bounds = self.window_bounds.lock().map(|g| *g).unwrap_or_default();
        Ok(vec![WindowInfo {
            window_id: 42,
            pid: 5001,
            title: "Sample Notes".to_string(),
            bounds,
            focused: true,
            selectable: true,
            minimized: false,
            off_space: false,
            on_screen: true,
            layer: 0,
        }])
    }
    fn window_bounds(&self, _pid: u32, window_id: u64) -> Result<Option<Rect>, DriverError> {
        if window_id != 42 {
            return Ok(None);
        }
        Ok(self.window_bounds.lock().ok().map(|g| *g))
    }
    fn verify_app_identity(&self, _app: &AppInfo) -> Result<(), RefusalCode> {
        if self.identity_valid.load(Ordering::SeqCst) { Ok(()) } else { Err(RefusalCode::AppIdentityChanged) }
    }
    fn human_interacted_since(&self, _pid: u32, _window_id: u64, _since_epoch_ms: u64) -> bool {
        self.human_active.load(Ordering::SeqCst)
    }
    fn observe_tree(
        &self,
        _pid: u32,
        _window_id: Option<u64>,
        _whole: bool,
        _max_chars: usize,
        _snapshot_slot: &str,
    ) -> Result<AxTree, DriverError> {
        let mut t = self.tree.lock().map(|g| g.clone()).map_err(|_| DriverError::new("lock"))?;
        if let Ok(b) = self.window_bounds.lock() {
            t.bounds = *b;
        }
        Ok(t)
    }
    fn capture_window(&self, _pid: u32, window_id: u64, _max_side: u32) -> Result<CapturedImage, DriverError> {
        if let Some(lease_id) = self.stop_sharing_during_capture.lock().ok().and_then(|mut g| g.take()) {
            let cb = self.sharing_cb.lock().ok().and_then(|g| g.clone());
            if let Some(cb) = cb {
                cb(lease_id, "sharing_stopped".to_string());
            }
        }
        let bounds = self.window_bounds.lock().map(|g| *g).unwrap_or_default();
        Ok(CapturedImage {
            data_url: "data:image/jpeg;base64,/9j/4AAQ".to_string(),
            width: 400,
            height: 300,
            scale_x: bounds.width / 400.0,
            scale_y: bounds.height / 300.0,
            window_id,
            captured_bounds: bounds,
            capture_backend: Some("harness".to_string()),
            frame_hash: None,
            unchanged: false,
        })
    }
    fn perform_action(&self, ctx: &ActionContext<'_>) -> ActionEffect {
        assert!(!ctx.fence.is_revoked(), "fence must be live when dispatch starts");
        if let Some(lease_id) = self.revoke_during_action.lock().ok().and_then(|mut g| g.take()) {
            self.fire_sharing_stopped(lease_id);
        }
        if let Some(fg_id) = self.escape_during_action.lock().ok().and_then(|mut g| g.take()) {
            self.fire_escape(&fg_id);
        }
        self.fence_seen_revoked.store(ctx.fence.is_revoked(), Ordering::SeqCst);
        if let Ok(mut id) = self.last_action_id.lock() {
            *id = ctx.action_id.to_string();
        }
        self.dispatched_actions.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut points) = self.dispatched_points.lock() {
            points.push((ctx.resolved_point, ctx.secondary_point));
        }
        if let Ok(mut fgs) = self.dispatched_fence_fgs.lock() {
            fgs.push(ctx.fence.foreground_id().map(ToString::to_string));
        }
        match ctx.kind {
            ActionKind::SetValue { target, value } => ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
                element_id: target.element_id,
                observed_value: value.clone(),
                expected_value: Some(value.clone()),
            }),
            _ => ActionEffect::unverifiable("dispatched"),
        }
    }
    fn enter_foreground(&self, foreground_id: &str, _reason: &str) -> Result<(), DriverError> {
        if let Ok(mut g) = self.entered_ids.lock() {
            g.push(foreground_id.to_string());
        }
        if let Some(lease_id) = self.revoke_during_enter.lock().ok().and_then(|mut g| g.take()) {
            self.fire_sharing_stopped(lease_id);
        }
        thread::sleep(Duration::from_millis(self.enter_delay_ms.load(Ordering::SeqCst)));
        self.foreground_entries.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut last) = self.last_foreground.lock() {
            *last = Some(foreground_id.to_string());
        }
        Ok(())
    }
    fn activate_foreground_app(&self, _foreground_id: &str, pid: u32, window_id: Option<u64>) -> Result<(), &'static str> {
        if let Ok(mut g) = self.foreground_activations.lock() {
            g.push((pid, window_id));
        }
        if self.activation_fails.load(Ordering::SeqCst) { Err("another window kept the foreground") } else { Ok(()) }
    }
    fn leave_foreground(&self, foreground_id: &str) {
        self.foreground_exits.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut g) = self.left_ids.lock() {
            g.push(foreground_id.to_string());
        }
    }
    fn on_lease_stopped(&self, lease_id: &str) {
        if let Ok(mut g) = self.stopped_leases.lock() {
            g.push(lease_id.to_string());
        }
    }
    fn inherit_snapshot_handles(&self, from_slot: &str, to_slot: &str) {
        if let Ok(mut g) = self.inherited_snapshots.lock() {
            g.push((from_slot.to_string(), to_slot.to_string()));
        }
    }
    fn release_snapshot(&self, snapshot_slot: &str) {
        if let Ok(mut g) = self.released_snapshots.lock() {
            g.push(snapshot_slot.to_string());
        }
    }
    fn set_escape_callback(&self, callback: EscapeHook) {
        if let Ok(mut g) = self.escape_cb.lock() {
            *g = Some(callback);
        }
    }
    fn set_sharing_stopped_callback(&self, callback: SharingHook) {
        if let Ok(mut g) = self.sharing_cb.lock() {
            *g = Some(callback);
        }
    }
    fn take_focus_notices(&self, _session_id: &str) -> Vec<(String, String)> {
        let last = self.last_action_id.lock().map(|g| g.clone()).unwrap_or_default();
        let taken = self.focus_notices.lock().map(|mut g| std::mem::take(&mut *g)).unwrap_or_default();
        taken.into_iter().map(|(a, n)| (if a.is_empty() { last.clone() } else { a }, n)).collect()
    }
    fn take_escape_triggered(&self) -> Option<String> {
        if !self.escape_pressed.swap(false, Ordering::SeqCst) {
            return None;
        }
        Some(self.last_foreground.lock().ok().and_then(|g| g.clone()).unwrap_or_default())
    }
}

pub fn start_and_observe(engine: &ComputerEngine) -> Result<(String, u64, String, ElementTarget), String> {
    let st = engine
        .start(&StartRequest {
            session_id: "sess-1".to_string(),
            app_id: Some("com.example.notes".to_string()),
            pid: None,
            window_id: Some(42),
            permission_fingerprint: "fp-v1".to_string(),
            delivery_mode: DeliveryMode::Background,
            reset_user_stop: false,
            launch_if_closed: false,
        })
        .map_err(|e| e.message)?;
    let obs = engine
        .observe(&ObserveRequest {
            lease_id: st.lease_id.clone(),
            include_screenshot: true,
            ..ObserveRequest::default()
        })
        .map_err(|e| e.message)?;
    let el = obs.elements.iter().find(|e| e.element_id == 2).ok_or_else(|| "missing element 2".to_string())?;
    Ok((
        st.lease_id,
        st.generation,
        obs.snapshot_id,
        ElementTarget { element_id: el.element_id, element_token: el.element_token.clone() },
    ))
}
