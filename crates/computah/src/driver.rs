//! Unified cross-OS `SurfaceDriver` trait and action context types.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::lease::{LeaseRecord, SnapshotRecord};
use crate::protocol::{
    ActionKind, AppInfo, CapturedImage, DeliveryMode, DisplayInfo, ElementSummary, ObserveSurface,
    PermissionStatus, PlatformCapabilities, Rect, WindowInfo,
};
use crate::receipt::{ActionEffect, RefusalCode};
use crate::tree::AxTree;

/// Structured driver error carrying an optional protocol refusal code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverError {
    pub refusal: Option<RefusalCode>,
    pub message: String,
}

impl DriverError {
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self { refusal: None, message: message.into() }
    }

    #[must_use]
    pub fn refused(code: RefusalCode, message: impl Into<String>) -> Self {
        Self { refusal: Some(code), message: message.into() }
    }
}

pub(crate) fn clamp_screenshot_region(region: Rect, full_w: u32, full_h: u32) -> Result<Rect, DriverError> {
    if ![region.x, region.y, region.width, region.height].into_iter().all(f64::is_finite)
        || region.width <= 0.0 || region.height <= 0.0
    {
        return Err(DriverError::refused(RefusalCode::InvalidCoordinate, "screenshot region requires finite positive width and height"));
    }
    let (width, height) = (f64::from(full_w), f64::from(full_h));
    let left = region.x.clamp(0.0, width);
    let top = region.y.clamp(0.0, height);
    let width = ((region.x + region.width).clamp(0.0, width) - left).floor();
    let height = ((region.y + region.height).clamp(0.0, height) - top).floor();
    if width < 8.0 || height < 8.0 {
        return Err(DriverError::refused(
            RefusalCode::InvalidCoordinate,
            format!("screenshot region does not intersect the {full_w}x{full_h} window screenshot"),
        ));
    }
    Ok(Rect { x: left.floor(), y: top.floor(), width, height })
}

/// In-flight revocation fence armed under the lease lock for exactly one `act`.
///
/// The lease manager flips it when the acting lease is stopped/replaced or (for foreground
/// delivery) when the foreground reservation it was armed under is released, so drivers can
/// refuse every native post that would land after Escape, `-3817`, or a lease stop.
#[derive(Debug, Clone, Default)]
pub struct RevocationFence {
    revoked: Arc<AtomicBool>,
    foreground_id: Option<Arc<str>>,
}

impl RevocationFence {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Fence for an `act` dispatched under foreground reservation `foreground_id`.
    #[must_use]
    pub fn for_foreground(foreground_id: &str) -> Self {
        Self { revoked: Arc::default(), foreground_id: Some(Arc::from(foreground_id)) }
    }

    /// The foreground reservation this fence was armed under, if any.
    #[must_use]
    pub fn foreground_id(&self) -> Option<&str> {
        self.foreground_id.as_deref()
    }

    #[must_use]
    pub fn is_revoked(&self) -> bool {
        self.revoked.load(Ordering::Acquire)
    }

    pub fn revoke(&self) {
        self.revoked.store(true, Ordering::Release);
    }

    /// Refuse with `LeaseRevoked` when the fence has been flipped.
    pub fn check(&self) -> Result<(), ActionEffect> {
        if self.is_revoked() {
            return Err(ActionEffect::refused(
                RefusalCode::LeaseRevoked,
                "lease or foreground lock was revoked mid-action; remaining native input was not posted",
            ));
        }
        Ok(())
    }

    pub(crate) fn downgrade(&self) -> std::sync::Weak<AtomicBool> {
        Arc::downgrade(&self.revoked)
    }
}

/// Verified, snapshot-pinned action context handed to a `SurfaceDriver`.
pub struct ActionContext<'a> {
    pub lease: &'a LeaseRecord,
    pub snapshot: &'a SnapshotRecord,
    pub delivery_mode: DeliveryMode,
    pub kind: &'a ActionKind,
    pub resolved_element: Option<&'a ElementSummary>,
    pub resolved_point: Option<(f64, f64)>,
    pub secondary_element: Option<&'a ElementSummary>,
    pub secondary_point: Option<(f64, f64)>,
    pub fence: &'a RevocationFence,
    /// This action's `non_replayable_id`, which names it in later focus notices.
    pub action_id: &'a str,
}

pub(crate) const FOREGROUND_KEPT: &str = "another window kept the foreground and the OS would not hand it over";

/// Unified cross-OS perception and action contract implemented by macOS, Windows, and Linux drivers.
pub trait SurfaceDriver: Send + Sync {
    fn platform_name(&self) -> &'static str;
    fn minimum_os(&self) -> &'static str;
    fn supported_os(&self) -> bool;
    fn capabilities(&self) -> PlatformCapabilities;
    fn permissions(&self) -> PermissionStatus;
    /// Lightweight session security precheck returning `(screen_locked, secure_input_active)`.
    /// Platform drivers can override this to skip redundant TCC preflights on hot `act`/`observe` paths.
    fn session_security(&self) -> (bool, bool) {
        let perms = self.permissions();
        (perms.screen_locked, perms.secure_input_active)
    }
    fn read_clipboard(&self) -> Result<Vec<crate::ClipboardItem>, DriverError> {
        Err(DriverError::new("clipboard read unavailable"))
    }
    fn list_apps(&self) -> Result<Vec<AppInfo>, DriverError>;
    /// Launch the app with `bundle_id` strictly in the background (never activated, no focus steal),
    /// bounded by `deadline` and cancelled promptly when `shutting_down` flips.
    fn launch_app_background(
        &self,
        _bundle_id: &str,
        _deadline: Instant,
        _shutting_down: &AtomicBool,
    ) -> Result<(), DriverError> {
        Err(DriverError::refused(RefusalCode::UnsupportedPlatform, "background app launch is unsupported here"))
    }
    /// Open `paths` in the app with `bundle_id` strictly in the background (never activated, no
    /// focus steal), bounded by `deadline` and cancelled promptly when `shutting_down` flips.
    fn open_documents_background(
        &self,
        _bundle_id: &str,
        _paths: &[String],
        _deadline: Instant,
        _shutting_down: &AtomicBool,
    ) -> Result<(), DriverError> {
        Err(DriverError::refused(RefusalCode::UnsupportedPlatform, "background document open is unsupported here"))
    }
    /// Other ids the app launched for `bundle_id` may run under (Linux: `org.gnome.gedit` runs as `gedit`).
    fn launched_app_aliases(&self, _bundle_id: &str) -> Vec<String> {
        Vec::new()
    }
    fn desktop(&self, _apps: &[AppInfo], _screenshot: bool, _target: Option<(&crate::desktop::Item, &RevocationFence)>) -> Result<crate::desktop::Desktop, DriverError> {
        Err(DriverError::new("Desktop unavailable"))
    }
    fn list_displays(&self) -> Result<Vec<DisplayInfo>, DriverError> {
        Ok(Vec::new())
    }
    /// Create an opt-in session-owned virtual display (macOS `CGVirtualDisplay`).
    fn create_virtual_display(
        &self,
        _width: u32,
        _height: u32,
        _hi_dpi: bool,
        _name: Option<&str>,
    ) -> Result<DisplayInfo, DriverError> {
        Err(DriverError::new("virtual displays are supported on macOS only (use Xvfb on Linux)"))
    }
    /// Tear down a session-owned virtual display created by `create_virtual_display`.
    fn remove_virtual_display(&self, _display_id: u32) -> Result<bool, DriverError> {
        Ok(false)
    }
    /// Tear down all session-owned virtual displays on helper shutdown.
    fn clear_virtual_displays(&self) {}
    /// Consume the last action's wait before reading either its tree or its pixels.
    /// A wake is not evidence of successful input.
    fn settle(&self, _lease: &LeaseRecord, _window_id: Option<u64>, _timeout_ms: u64) -> bool { false }
    fn list_windows(&self, pid: Option<u32>) -> Result<Vec<WindowInfo>, DriverError>;
    fn window_bounds(&self, pid: u32, window_id: u64) -> Result<Option<Rect>, DriverError>;
    /// A minimized window may still have a live native handle but no compositor bounds.
    fn has_unmapped_window(&self, _pid: u32, _window_id: u64) -> bool { false }
    fn verify_app_identity(&self, app: &AppInfo) -> Result<(), RefusalCode>;
    fn human_interacted_since(&self, pid: u32, window_id: u64, since_epoch_ms: u64) -> bool;
    fn observe_tree(
        &self,
        pid: u32,
        window_id: Option<u64>,
        whole: bool,
        max_chars: usize,
        snapshot_slot: &str,
    ) -> Result<AxTree, DriverError>;
    /// Surface-aware observe: routes `Window` to `observe_tree` and refuses unsupported non-window
    /// surfaces fail-closed unless overridden by a platform driver that implements them.
    #[allow(clippy::too_many_arguments)]
    fn observe_surface_tree(
        &self,
        pid: u32,
        window_id: Option<u64>,
        _explicit_window: bool,
        surface: ObserveSurface,
        whole: bool,
        max_chars: usize,
        snapshot_slot: &str,
    ) -> Result<AxTree, DriverError> {
        if surface != ObserveSurface::Window {
            return Err(DriverError::refused(
                RefusalCode::SurfaceIdentityUnproven,
                format!("observe surface {surface:?} is not supported on {}", self.platform_name()),
            ));
        }
        self.observe_tree(pid, window_id, whole, max_chars, snapshot_slot)
    }
    /// Query-aware surface observe: defaults to `observe_surface_tree`; platforms with native
    /// whole-document search predicates (e.g. macOS `AXSearchText`) override this so `query` finds
    /// off-screen matches beyond the default viewport/character walk budget.
    #[allow(clippy::too_many_arguments)]
    fn observe_surface_tree_with_query(
        &self,
        pid: u32,
        window_id: Option<u64>,
        explicit_window: bool,
        surface: ObserveSurface,
        whole: bool,
        max_chars: usize,
        snapshot_slot: &str,
        _query: Option<&str>,
    ) -> Result<AxTree, DriverError> {
        self.observe_surface_tree(pid, window_id, explicit_window, surface, whole, max_chars, snapshot_slot)
    }
    /// Read lossless multiline text (up to `max_chars`, starting at character offset `from`)
    /// directly from a retained native element, enforcing live password/sensitive security checks.
    /// Returns `Ok(None)` when the platform does not implement direct text reads so the engine
    /// falls back cleanly to the snapshot's `ElementSummary.value`.
    #[allow(clippy::too_many_arguments)]
    fn read_element_text(
        &self,
        _pid: u32,
        _window_id: u64,
        _snapshot_slot: &str,
        _element_id: u32,
        _from: usize,
        _max_chars: usize,
    ) -> Result<Option<(String, Option<usize>, bool)>, DriverError> {
        Ok(None)
    }
    fn capture_window(&self, pid: u32, window_id: u64, max_side: u32) -> Result<CapturedImage, DriverError>;
    /// Capture a window screenshot with an explicit JPEG quality factor (e.g. `0.65` preview, `0.80` observe).
    fn capture_window_with_quality(
        &self,
        pid: u32,
        window_id: u64,
        max_side: u32,
        _jpeg_quality: f64,
    ) -> Result<CapturedImage, DriverError> {
        self.capture_window(pid, window_id, max_side)
    }
    /// Capture a screenshot and return the applied crop in calibrated pixels, if any.
    fn capture_window_with_options(
        &self,
        pid: u32,
        window_id: u64,
        max_side: u32,
        jpeg_quality: f64,
        _region: Option<Rect>,
    ) -> Result<(CapturedImage, Option<Rect>), DriverError> {
        let img = self.capture_window_with_quality(pid, window_id, max_side, jpeg_quality)?;
        Ok((img, None))
    }
    /// Optional pre-dispatch check allowing drivers to refuse unimplemented operations before
    /// persisting a `non_replayable` write-ahead marker.
    fn preflight_action(&self, _ctx: &ActionContext<'_>) -> Result<(), DriverError> {
        Ok(())
    }
    /// Dispatch the action. Implementations must check `ctx.fence` before every native post.
    fn perform_action(&self, ctx: &ActionContext<'_>) -> ActionEffect;
    /// How long an agent waits for another agent's foreground lock.
    fn foreground_wait(&self) -> Duration {
        Duration::ZERO
    }
    /// Engage the OS foreground lock for reservation `foreground_id`.
    fn enter_foreground(&self, foreground_id: &str, reason: &str) -> Result<(), DriverError>;
    /// Bring the leased app/window to the foreground while reservation `foreground_id` remains live.
    /// Errs with the reason when the driver knows the target did not get the foreground.
    fn activate_foreground_app(&self, _foreground_id: &str, _pid: u32, _window_id: Option<u64>) -> Result<(), &'static str> {
        Ok(())
    }
    /// Release the OS foreground lock owned by reservation `foreground_id` (no-op for any other id).
    fn leave_foreground(&self, foreground_id: &str);
    /// Register an asynchronous callback invoked with the `foreground_id` whose lock saw Escape, so
    /// the engine releases exactly that reservation and emits push events without another RPC.
    fn set_escape_callback(&self, _callback: Arc<dyn Fn(String) + Send + Sync>) {}
    /// Register an asynchronous callback invoked when the OS revokes window sharing (e.g. user
    /// clicks macOS's native "Stop Sharing" button), passing `(lease_id, reason)`.
    fn set_sharing_stopped_callback(&self, _callback: Arc<dyn Fn(String, String) + Send + Sync>) {}
    /// Optional hook invoked when a lease starts or binds a window (e.g. to show OS sharing pill).
    fn on_lease_started(&self, _lease_id: &str, _generation: u64, _pid: u32, _window_id: Option<u64>) {}
    /// Optional hook invoked when a specific lease stops.
    fn on_lease_stopped(&self, _lease_id: &str) {}
    /// Optional hook invoked when all leases for `pid` have stopped (e.g. to revert AX flags).
    fn on_app_unleased(&self, _pid: u32) {}
    /// `(action_id, notice)`, oldest first, for each time an app moved the user's keyboard focus during or after a
    /// background action in `session_id`, and what computah did about it. Each is returned once.
    fn take_focus_notices(&self, _session_id: &str) -> Vec<(String, String)> {
        Vec::new()
    }
    /// Consume a latched Escape, returning the `foreground_id` of the lock that saw it.
    fn take_escape_triggered(&self) -> Option<String> {
        None
    }
    /// Copy any retained native element handles missing from `to_slot` out of `from_slot`
    /// when a same-window screenshot or partial observe preserves prior refs.
    fn inherit_snapshot_handles(&self, _from_slot: &str, _to_slot: &str) {}
    fn release_snapshot(&self, _snapshot_slot: &str) {}
}
