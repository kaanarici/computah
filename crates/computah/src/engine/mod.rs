//! High-level `ComputerEngine` orchestrating leases, snapshot pinning, guardrails,
//! pre-input write-ahead `non_replayable` markers, human-activity yield, foreground watchdogs,
//! and action receipts.

mod act;
mod launch;
mod state;
mod validate;

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use crate::diff::diff_trees;
use crate::driver::{DriverError, SurfaceDriver};
use crate::lease::{
    ForegroundAcquisition, LeaseManager, LeaseRecord, WINDOW_MOVED_TOLERANCE_PT,
};
use crate::policy::blocked_app_info_reason;
use crate::protocol::{
    AppInfo, AsyncEvent, CapturedImage, CreateDisplayRequest, CreateDisplayResponse, DEFAULT_FOREGROUND_DURATION_MS,
    DisplayInfo, EndForegroundRequest, EndForegroundResponse, ForegroundRequest, ForegroundResponse, KeepaliveRequest,
    KeepaliveResponse, MAX_FOREGROUND_DURATION_MS, MAX_OBSERVE_SCREENSHOT_SIDE, MAX_PREVIEW_SCREENSHOT_SIDE,
    MAX_READ_TEXT_CHARS, OBSERVE_JPEG_QUALITY, ObserveRequest, ObserveResponse, ObserveSurface, OcrBox,
    PREVIEW_JPEG_QUALITY, PROTOCOL_VERSION, PermissionStatus, PreviewRequest, ReadTextRequest, ReadTextResponse, Rect,
    RemoveDisplayRequest, RemoveDisplayResponse, SelfTestReport, StartRequest, StartResponse, StatusResponse,
    StopRequest, StopResponse, TreeOutputMode, WindowInfo, WindowsRequest,
};
use crate::receipt::RefusalCode;
use crate::tree::{AxTree, NEEDS_RESTART_NOTICE, project_query, render_tree, resolve_char_budget, summarize_elements};

use self::state::EngineInner;
use self::validate::{elapsed_ms, resolve_app, violation_to_error};

fn fnv1a_64_hex(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Normalize CRLF/CR to `\n` and slice a character range `[from .. from + max_chars]` while
/// preserving all newlines. Returns `(sliced, total_chars, truncated)`.
pub(crate) fn slice_chars_window(raw: &str, from: usize, max_chars: usize) -> (String, usize, bool) {
    let normalized: std::borrow::Cow<'_, str> = if raw.contains('\r') {
        std::borrow::Cow::Owned(raw.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        std::borrow::Cow::Borrowed(raw)
    };
    let mut out = String::new();
    let mut total = 0usize;
    let end = from.saturating_add(max_chars);
    for ch in normalized.chars() {
        if total >= from && total < end {
            out.push(ch);
        }
        total += 1;
    }
    let truncated = end < total;
    (out, total, truncated)
}

pub struct ComputerEngine {
    inner: Arc<EngineInner>,
}

impl ComputerEngine {
    #[must_use]
    pub fn new(driver: Arc<dyn SurfaceDriver>) -> Self {
        let inner = Arc::new(EngineInner {
            driver: Arc::clone(&driver),
            leases: Mutex::new(LeaseManager::new()),
            pid_lifecycle: Mutex::new(()),
            event_sink: Mutex::new(None),
            extra_event_sinks: Mutex::new(Vec::new()),
            next_event_sink_id: std::sync::atomic::AtomicU64::new(0),
            pending_events: Mutex::new(Vec::new()),
            last_activity: Mutex::new(Instant::now()),
            fg_watchdog: Mutex::new(None),
            shutting_down: AtomicBool::new(false),
        });
        let weak: Weak<EngineInner> = Arc::downgrade(&inner);
        driver.set_escape_callback(Arc::new(move |foreground_id: String| {
            if let Some(engine) = weak.upgrade() {
                // Consume the latch so a later `act` never re-attributes it; abort any other latched id too.
                let latched = engine.driver.take_escape_triggered();
                drop(engine.handle_escape_abort(&foreground_id));
                if let Some(other) = latched.filter(|id| *id != foreground_id) {
                    drop(engine.handle_escape_abort(&other));
                }
            }
        }));
        let weak_share: Weak<EngineInner> = Arc::downgrade(&inner);
        driver.set_sharing_stopped_callback(Arc::new(move |lease_id, reason| {
            if let Some(engine) = weak_share.upgrade() {
                engine.handle_sharing_stopped(&lease_id, &reason);
            }
        }));
        Self { inner }
    }

    /// Install a push-event callback invoked asynchronously on Escape or foreground watchdog expiry.
    pub fn set_event_sink(&self, sink: Arc<dyn Fn(AsyncEvent) + Send + Sync>) {
        if let Ok(mut guard) = self.inner.event_sink.lock() {
            *guard = Some(sink);
        }
    }

    /// Register an additional push-event subscriber (used by multi-client Unix socket daemons).
    pub fn add_event_sink(&self, sink: Arc<dyn Fn(AsyncEvent) + Send + Sync>) -> u64 {
        self.inner.add_event_sink(sink)
    }

    /// Unregister an additional push-event subscriber.
    pub fn remove_event_sink(&self, id: u64) {
        self.inner.remove_event_sink(id);
    }

    /// Drain queued async events when no live sink is attached.
    #[must_use]
    pub fn drain_events(&self) -> Vec<AsyncEvent> {
        self.inner.pending_events.lock().map(|mut g| std::mem::take(&mut *g)).unwrap_or_default()
    }

    #[must_use]
    pub fn last_activity(&self) -> Instant {
        self.inner.last_activity.lock().map(|g| *g).unwrap_or_else(|_| Instant::now())
    }

    pub fn touch_activity(&self) {
        self.inner.touch_activity();
    }

    /// Enforce foreground heartbeat auto-release if no client activity arrived within `timeout`.
    pub fn check_heartbeat_timeout(&self, timeout: Duration) -> bool {
        let idle = self.last_activity().elapsed();
        if idle < timeout {
            return false;
        }
        let fg_id = self.inner.leases.lock().ok().and_then(|g| g.foreground_lock().map(|l| l.foreground_id.clone()));
        if let Some(id) = fg_id {
            return self.inner.expire_foreground(&id, "heartbeat_timeout");
        }
        false
    }

    /// Cleanly stop all leases and release any active foreground lock before shutdown.
    pub fn shutdown_all(&self) {
        // Flip the flag under the lease lock so any concurrent `start` strictly orders before or after.
        let lease_ids = {
            let guard = self.inner.leases.lock();
            self.inner.shutting_down.store(true, Ordering::Release);
            guard.map(|g| g.all_lease_ids()).unwrap_or_default()
        };
        for lease_id in lease_ids {
            drop(self.stop(&StopRequest { lease_id, reason: Some("shutdown".to_string()), user_initiated: false }));
        }
        self.inner.cancel_watchdog(None);
        let foreground = self.inner.leases.lock().ok().and_then(|mut leases| leases.release_foreground_any());
        if let Some(fg) = foreground {
            self.inner.driver.leave_foreground(&fg.foreground_id);
        }
        self.inner.driver.clear_virtual_displays();
    }

    #[must_use]
    pub fn self_test(&self) -> SelfTestReport {
        let started = Instant::now();
        SelfTestReport {
            ok: self.inner.driver.supported_os(),
            platform: self.inner.driver.platform_name().to_string(),
            protocol_version: PROTOCOL_VERSION,
            capabilities: self.inner.driver.capabilities(),
            permissions: self.inner.driver.permissions(),
            elapsed_ms: elapsed_ms(started),
        }
    }

    #[must_use]
    pub fn status(&self) -> StatusResponse {
        self.inner.touch_activity();
        self.inner.check_expired_foreground_now();
        let (active_leases, foreground_lease) = match self.inner.leases.lock() {
            Ok(g) => (g.active_lease_count(), g.foreground_lease_id().map(ToString::to_string)),
            Err(_) => (0, None),
        };
        StatusResponse {
            ok: self.inner.driver.supported_os(),
            platform: self.inner.driver.platform_name().to_string(),
            protocol_version: PROTOCOL_VERSION,
            supported_os: self.inner.driver.supported_os(),
            minimum_os: self.inner.driver.minimum_os().to_string(),
            capabilities: self.inner.driver.capabilities(),
            permissions: self.inner.driver.permissions(),
            active_leases,
            foreground_lease,
        }
    }

    #[must_use]
    pub fn permissions(&self) -> PermissionStatus {
        self.inner.driver.permissions()
    }

    #[must_use]
    pub fn active_lease_count(&self) -> usize {
        self.inner.leases.lock().map(|g| g.active_lease_count()).unwrap_or(0)
    }

    pub(crate) fn idle_state(&self) -> (usize, bool) {
        self.inner.leases.lock().map(|g| (g.active_lease_count(), g.foreground_lock().is_some())).unwrap_or_default()
    }

    /// List active displays with full and visible (work-area) bounds in global coordinates.
    pub fn list_displays(&self) -> Result<Vec<DisplayInfo>, DriverError> {
        self.inner.touch_activity();
        self.inner.driver.list_displays()
    }

    pub fn create_display(&self, req: &CreateDisplayRequest) -> Result<CreateDisplayResponse, DriverError> {
        self.inner.touch_activity();
        let display = self.inner.driver.create_virtual_display(req.width, req.height, req.hi_dpi, req.name.as_deref())?;
        Ok(CreateDisplayResponse { display })
    }

    pub fn remove_display(&self, req: &RemoveDisplayRequest) -> Result<RemoveDisplayResponse, DriverError> {
        self.inner.touch_activity();
        let removed = self.inner.driver.remove_virtual_display(req.display_id)?;
        Ok(RemoveDisplayResponse { removed })
    }

    /// List running apps, filtering out blocked security/password/system apps for privacy.
    pub fn list_apps(&self) -> Result<Vec<AppInfo>, DriverError> {
        self.inner.touch_activity();
        let apps = self.inner.driver.list_apps()?;
        Ok(apps.into_iter().filter(|app| blocked_app_info_reason(app).is_none()).collect())
    }

    /// List windows, omitting windows belonging to blocked apps so sensitive titles never leak.
    pub fn list_windows(&self, req: &WindowsRequest) -> Result<Vec<WindowInfo>, DriverError> {
        self.inner.touch_activity();
        let all_apps = self.inner.driver.list_apps().unwrap_or_default();
        let blocked_pids: HashSet<u32> =
            all_apps.iter().filter(|a| blocked_app_info_reason(a).is_some()).map(|a| a.pid).collect();

        let pid = if let Some(pid) = req.pid {
            if blocked_pids.contains(&pid) {
                return Ok(Vec::new());
            }
            Some(pid)
        } else if let Some(lease_id) = &req.lease_id {
            let app = {
                let guard = self.lock_leases()?;
                guard
                    .get_lease(lease_id)
                    .ok_or_else(|| {
                        DriverError::refused(RefusalCode::LeaseRevoked, format!("lease {lease_id} not found"))
                    })?
                    .app
                    .clone()
            };
            self.verify_lease_app_identity(&app)?;
            Some(app.pid)
        } else if let Some(app_id) = &req.app_id {
            let allowed: Vec<AppInfo> =
                all_apps.iter().filter(|a| blocked_app_info_reason(a).is_none()).cloned().collect();
            let Ok(app) = resolve_app(&allowed, Some(app_id), None) else {
                return Ok(Vec::new());
            };
            Some(app.pid)
        } else {
            None
        };
        let windows = self.inner.driver.list_windows(pid)?;
        Ok(windows.into_iter().filter(|w| !blocked_pids.contains(&w.pid)).collect())
    }

    pub fn start(&self, req: &StartRequest) -> Result<StartResponse, DriverError> {
        self.inner.touch_activity();
        let apps = self.inner.driver.list_apps()?;
        let app = match resolve_app(&apps, req.app_id.as_deref(), req.pid) {
            Ok(app) => app,
            Err(not_running) => self.launch_closed_app(req, not_running)?,
        };
        if let Some(reason) = blocked_app_info_reason(&app) {
            return Err(DriverError::refused(
                RefusalCode::BlockedApp,
                format!("{} ({}) is blocked: {reason}", app.name, app.app_id),
            ));
        }
        if let Err(code) = self.inner.driver.verify_app_identity(&app) {
            return Err(DriverError::refused(
                code,
                format!("application identity verification failed for {}", app.app_id),
            ));
        }
        let started = {
            let mut guard = self.lock_leases()?;
            if self.inner.shutting_down.load(Ordering::Acquire) {
                return Err(DriverError::refused(RefusalCode::LeaseRevoked, "helper is shutting down"));
            }
            guard
                .start_lease(
                    req.session_id.clone(),
                    app,
                    req.window_id,
                    req.permission_fingerprint.clone(),
                    req.delivery_mode,
                    req.reset_user_stop,
                )
                .map_err(violation_to_error)?
        };
        if let Some(fg) = started.released_foreground {
            self.inner.cancel_watchdog(Some(&fg.foreground_id));
            self.inner.driver.leave_foreground(&fg.foreground_id);
            self.inner.emit_event(AsyncEvent::ForegroundEnded {
                lease_id: fg.lease_id,
                foreground_id: fg.foreground_id,
                reason: "lease_replaced".to_string(),
            });
        }
        for replaced in &started.replaced_lease_ids {
            self.inner.driver.on_lease_stopped(replaced);
        }
        for snap_id in &started.evicted_snapshots {
            self.inner.driver.release_snapshot(snap_id);
        }
        for pid in started.unleased_pids {
            self.inner.reconcile_unleased_pid(pid);
        }
        let lease = started.lease;
        self.bind_indicator(&lease, lease.window_id);
        Ok(StartResponse {
            lease_id: lease.lease_id,
            generation: lease.generation,
            app: lease.app,
            window_id: lease.window_id,
            delivery_mode: lease.delivery_mode,
        })
    }

    pub fn stop(&self, req: &StopRequest) -> Result<StopResponse, DriverError> {
        self.inner.touch_activity();
        let outcome = {
            let mut guard = self.lock_leases()?;
            guard.stop_lease(&req.lease_id, req.user_initiated)
        };
        if outcome.stopped {
            self.inner.driver.on_lease_stopped(&req.lease_id);
        }
        if let Some(fg) = outcome.released_foreground {
            self.inner.cancel_watchdog(Some(&fg.foreground_id));
            self.inner.driver.leave_foreground(&fg.foreground_id);
            self.inner.emit_event(AsyncEvent::ForegroundEnded {
                lease_id: fg.lease_id,
                foreground_id: fg.foreground_id,
                reason: req.reason.clone().unwrap_or_else(|| "lease_stopped".to_string()),
            });
        }
        for snap_id in outcome.evicted_snapshots {
            self.inner.driver.release_snapshot(&snap_id);
        }
        if let Some(pid) = outcome.unleased_pid {
            self.inner.reconcile_unleased_pid(pid);
        }
        Ok(StopResponse {
            stopped: outcome.stopped,
            lease_id: req.lease_id.clone(),
            stop_generation: outcome.stop_generation,
        })
    }

    pub fn keepalive(&self, req: &KeepaliveRequest) -> Result<KeepaliveResponse, DriverError> {
        self.inner.touch_activity();
        self.inner.check_expired_foreground_now();
        let mut guard = self.lock_leases()?;
        let generation = guard
            .keepalive(&req.lease_id, req.generation, req.permission_fingerprint.as_deref())
            .map_err(violation_to_error)?;
        Ok(KeepaliveResponse { alive: true, lease_id: req.lease_id.clone(), generation })
    }

    pub fn update_permission_fingerprint(&self, session_id: Option<&str>, new_fingerprint: &str) -> Vec<String> {
        self.inner.touch_activity();
        let outcome = match self.inner.leases.lock() {
            Ok(mut guard) => guard.revoke_mismatched_permissions(session_id, new_fingerprint),
            Err(_) => return Vec::new(),
        };
        if let Some(fg) = outcome.released_foreground {
            self.inner.cancel_watchdog(Some(&fg.foreground_id));
            self.inner.driver.leave_foreground(&fg.foreground_id);
        }
        for lease_id in &outcome.revoked_leases {
            self.inner.driver.on_lease_stopped(lease_id);
        }
        for snap_id in outcome.evicted_snapshots {
            self.inner.driver.release_snapshot(&snap_id);
        }
        for pid in outcome.unleased_pids {
            self.inner.reconcile_unleased_pid(pid);
        }
        outcome.revoked_leases
    }

    pub fn reset_user_stop_for_session(&self, session_id: &str) {
        if let Ok(mut guard) = self.inner.leases.lock() {
            guard.reset_user_stop_for_session(session_id);
        }
    }

    pub fn reset_all_user_stops(&self) {
        if let Ok(mut guard) = self.inner.leases.lock() {
            guard.reset_all_user_stops();
        }
    }

    pub fn foreground(&self, req: &ForegroundRequest) -> Result<ForegroundResponse, DriverError> {
        self.inner.touch_activity();
        self.inner.check_expired_foreground_now();
        let max_duration_ms =
            req.max_duration_ms.unwrap_or(DEFAULT_FOREGROUND_DURATION_MS).clamp(50, MAX_FOREGROUND_DURATION_MS);
        let precheck_app = self
            .lock_leases()?
            .get_lease(&req.lease_id)
            .map(|l| l.app.clone());
        if let Some(app) = precheck_app {
            self.verify_lease_app_identity(&app)?;
        }
        let (acquisition, target_pid, target_window_id) = {
            let mut guard = self.lock_leases()?;
            let acq = guard
                .acquire_foreground(&req.lease_id, req.reason.clone(), max_duration_ms)
                .map_err(violation_to_error)?;
            let lease = guard.get_lease(&req.lease_id);
            let pid = lease.map(|l| l.app.pid);
            let wid = lease.and_then(|l| l.window_id);
            (acq, pid, wid)
        };
        let lock = match acquisition {
            ForegroundAcquisition::AlreadyHeld(lock) => {
                let live = self.inner.leases.lock().is_ok_and(|guard| {
                    let live = guard.foreground_is_live(&lock.foreground_id);
                    if live {
                        self.inner.arm_watchdog(lock.foreground_id.clone(), lock.expires_at);
                    }
                    live
                });
                if !live {
                    return Err(DriverError::refused(
                        RefusalCode::LeaseRevoked,
                        format!("foreground reservation {} was revoked while renewing", lock.foreground_id),
                    ));
                }
                let activated = self.activate(&lock.foreground_id, target_pid, target_window_id);
                if !self.inner.leases.lock().is_ok_and(|guard| guard.foreground_is_live(&lock.foreground_id)) {
                    return Err(DriverError::refused(
                        RefusalCode::LeaseRevoked,
                        format!("foreground reservation {} was revoked while activating", lock.foreground_id),
                    ));
                }
                if let Err(why) = activated {
                    return Err(self.not_activated(&lock.foreground_id, why));
                }
                return Ok(ForegroundResponse {
                    foreground_id: lock.foreground_id,
                    lease_id: lock.lease_id,
                    active: true,
                });
            }
            ForegroundAcquisition::HandedOff { previous, current } => {
                self.inner.cancel_watchdog(Some(&previous.foreground_id));
                self.inner.driver.leave_foreground(&previous.foreground_id);
                self.inner.emit_event(AsyncEvent::ForegroundEnded {
                    lease_id: previous.lease_id,
                    foreground_id: previous.foreground_id,
                    reason: "handed_off".to_string(),
                });
                current
            }
            ForegroundAcquisition::Acquired(lock) => lock,
        };
        if let Err(err) = self.inner.driver.enter_foreground(&lock.foreground_id, &req.reason) {
            if let Ok(mut guard) = self.inner.leases.lock() {
                drop(guard.release_foreground_matching(&lock.foreground_id));
            }
            return Err(err);
        }
        // Reconcile: Escape, `-3817`, a stop, or a replacement may have revoked the reservation while
        // the native lock was engaging. Arm the watchdog (at the reservation's absolute expiry) under
        // the same lease-lock check, so a concurrent release can never be overtaken by a stale arm.
        let live = self.inner.leases.lock().is_ok_and(|guard| {
            let live = guard.foreground_is_live(&lock.foreground_id);
            if live {
                self.inner.arm_watchdog(lock.foreground_id.clone(), lock.expires_at);
            }
            live
        });
        if !live {
            self.inner.driver.leave_foreground(&lock.foreground_id);
            return Err(DriverError::refused(
                RefusalCode::LeaseRevoked,
                format!("foreground reservation {} was revoked while the OS lock was engaging", lock.foreground_id),
            ));
        }
        let activated = self.activate(&lock.foreground_id, target_pid, target_window_id);
        if !self.inner.leases.lock().is_ok_and(|guard| guard.foreground_is_live(&lock.foreground_id)) {
            self.inner.driver.leave_foreground(&lock.foreground_id);
            return Err(DriverError::refused(
                RefusalCode::LeaseRevoked,
                format!("foreground reservation {} was revoked while activating", lock.foreground_id),
            ));
        }
        if let Err(why) = activated {
            return Err(self.not_activated(&lock.foreground_id, why));
        }
        Ok(ForegroundResponse { foreground_id: lock.foreground_id, lease_id: lock.lease_id, active: true })
    }

    fn activate(&self, foreground_id: &str, pid: Option<u32>, window_id: Option<u64>) -> Result<(), &'static str> {
        pid.map_or(Ok(()), |pid| self.inner.driver.activate_foreground_app(foreground_id, pid, window_id))
    }

    /// The target did not get the foreground. End the reservation, so focus-only actions stay refused.
    fn not_activated(&self, foreground_id: &str, why: &str) -> DriverError {
        let _ = self.inner.expire_foreground(foreground_id, "not_activated");
        DriverError::refused(RefusalCode::ForegroundBusy, format!("{why}; foreground control is not active"))
    }

    pub fn end_foreground(&self, req: &EndForegroundRequest) -> Result<EndForegroundResponse, DriverError> {
        self.inner.touch_activity();
        let released = {
            let mut guard = self.lock_leases()?;
            match req.foreground_id.as_deref() {
                // A stale end for an older reservation must never release the lease's newer one.
                Some(id) => {
                    let owned = guard
                        .foreground_lock()
                        .is_some_and(|lock| req.lease_id.is_empty() || lock.lease_id == req.lease_id);
                    if owned { guard.release_foreground_matching(id) } else { None }
                }
                None => guard.release_foreground(&req.lease_id),
            }
        };
        if let Some(lock) = released {
            self.inner.cancel_watchdog(Some(&lock.foreground_id));
            self.inner.driver.leave_foreground(&lock.foreground_id);
            self.inner.emit_event(AsyncEvent::ForegroundEnded {
                lease_id: lock.lease_id.clone(),
                foreground_id: lock.foreground_id,
                reason: req.reason.clone().unwrap_or_else(|| "released".to_string()),
            });
            return Ok(EndForegroundResponse { ended: true, lease_id: lock.lease_id });
        }
        Ok(EndForegroundResponse { ended: false, lease_id: req.lease_id.clone() })
    }

    pub fn preview(&self, req: &PreviewRequest) -> Result<CapturedImage, DriverError> {
        self.inner.touch_activity();
        let lease = {
            let guard = self.lock_leases()?;
            guard.validate_lease(&req.lease_id, None, None).map_err(violation_to_error)?.clone()
        };
        if self.inner.driver.session_security().0 {
            return Err(DriverError::refused(
                RefusalCode::ScreenLocked,
                "screen is locked; cannot preview desktop window",
            ));
        }
        self.verify_lease_app_identity(&lease.app)?;
        let window_id = match req.window_id {
            Some(id) => id,
            None => match lease.window_id {
                Some(id) if self.inner.driver.window_bounds(lease.app.pid, id).ok().flatten().is_some() => id,
                _ => self
                    .inner
                    .driver
                    .list_windows(Some(lease.app.pid))?
                    .into_iter()
                    .find(|w| w.selectable && !w.minimized)
                    .map(|w| w.window_id)
                    .ok_or_else(|| DriverError::new("no selectable window available for preview"))?,
            },
        };
        let max_side = req.max_side.unwrap_or(MAX_PREVIEW_SCREENSHOT_SIDE).clamp(128, MAX_PREVIEW_SCREENSHOT_SIDE);
        let mut img =
            self.inner.driver.capture_window_with_quality(lease.app.pid, window_id, max_side, PREVIEW_JPEG_QUALITY)?;
        // `-3817`, Escape, or a stop may have revoked the lease while pixels were captured: discard them.
        let still_live = self
            .inner
            .leases
            .lock()
            .is_ok_and(|g| g.get_lease(&lease.lease_id).is_some_and(|live| live.generation == lease.generation));
        if !still_live {
            return Err(DriverError::refused(
                RefusalCode::LeaseRevoked,
                format!("lease {} was revoked during preview capture; pixels discarded", lease.lease_id),
            ));
        }
        let hash = fnv1a_64_hex(img.data_url.as_bytes());
        if req.if_changed_hash.as_deref() == Some(hash.as_str()) {
            img.data_url.clear();
            img.unchanged = true;
        }
        img.frame_hash = Some(hash);
        Ok(img)
    }

    pub fn observe(&self, req: &ObserveRequest) -> Result<ObserveResponse, DriverError> {
        self.inner.touch_activity();
        let started = Instant::now();
        let (lease, snapshot_id, speculative_wid, renewed_fg) = {
            let mut guard = self.lock_leases()?;
            let lease = guard
                .validate_lease(&req.lease_id, req.generation, req.permission_fingerprint.as_deref())
                .map_err(violation_to_error)?
                .clone();
            let snap_id = guard.allocate_snapshot_id(&lease.lease_id, lease.generation);
            let spec_wid = req.window_id.or(lease.window_id).or_else(|| {
                (req.surface == ObserveSurface::Window)
                    .then(|| guard.latest_snapshot(&lease.lease_id).map(|s| s.window_id))
                    .flatten()
            });
            let renewed = guard.renew_foreground_on_activity(&lease.lease_id);
            (lease, snap_id, spec_wid, renewed)
        };
        if let Some((fg_id, expires_at)) = renewed_fg {
            self.inner.arm_watchdog(fg_id, expires_at);
        }
        if self.inner.driver.session_security().0 {
            return Err(DriverError::refused(
                RefusalCode::ScreenLocked,
                "screen is locked; cannot observe desktop window",
            ));
        }
        self.verify_lease_app_identity(&lease.app)?;

        let max_chars = resolve_char_budget(req.whole, req.max_chars);
        // RAII guard ensures native snapshot handles are released on ANY error OR panic unwind
        // (and strictly after any inner `leases` lock guard drops).
        struct UncommittedSnapshotGuard<'a> {
            driver: &'a dyn SurfaceDriver,
            snapshot_id: String,
            committed: bool,
        }
        impl Drop for UncommittedSnapshotGuard<'_> {
            fn drop(&mut self) {
                if !self.committed {
                    self.driver.release_snapshot(&self.snapshot_id);
                }
            }
        }
        let mut uncommitted_guard =
            UncommittedSnapshotGuard { driver: self.inner.driver.as_ref(), snapshot_id: snapshot_id.clone(), committed: false };
        let (tree, captured, ocr, screenshot_region) =
            self.observe_pinned(&lease, req, max_chars, &snapshot_id, speculative_wid)?;
        let (scale_x, scale_y, image_dims) = match (&captured, screenshot_region) {
            (Some(img), None) => (img.scale_x, img.scale_y, Some((img.width, img.height))),
            (Some(img), Some(_)) => {
                // Keep full-window calibration so coordinate actions after a zoomed crop still map
                // cleanly into full-window calibrated screenshot pixel space.
                let full_w = (tree.bounds.width / img.scale_x).round().max(1.0) as u32;
                let full_h = (tree.bounds.height / img.scale_y).round().max(1.0) as u32;
                (img.scale_x, img.scale_y, Some((full_w, full_h)))
            }
            (None, _) => self
                .inner
                .leases
                .lock()
                .ok()
                .and_then(|g| {
                    if req.surface != ObserveSurface::Window {
                        return None;
                    }
                    let prev = g.latest_calibrated_snapshot(&lease.lease_id, tree.window_id, ObserveSurface::Window)?;
                    let (w, h) = (prev.image_width?, prev.image_height?);
                    if prev.scale_x.is_finite()
                        && prev.scale_x > 0.0
                        && prev.scale_y.is_finite()
                        && prev.scale_y > 0.0
                        && !prev.window_bounds.moved_beyond(&tree.bounds, WINDOW_MOVED_TOLERANCE_PT)
                    {
                        Some((prev.scale_x, prev.scale_y, Some((w, h))))
                    } else {
                        None
                    }
                })
                .unwrap_or((1.0, 1.0, None)),
        };
        let screenshot = if req.include_screenshot { captured } else { None };
        let mut elements = summarize_elements(&tree);
        // On a same-window screenshot observe where the window did not move, preserve any prior
        // retained AX element refs/handles missing from this walk so `read() -> screenshot() -> click(ref)`
        // never breaks even if the screenshot walk was partial or truncated.
        let inherited_from_snap = if req.include_screenshot || req.include_ocr {
            self.inner.leases.lock().ok().and_then(|g| {
                let prev = g.latest_snapshot_for_window(&lease.lease_id, tree.window_id, req.surface)?;
                if prev.window_bounds.moved_beyond(&tree.bounds, WINDOW_MOVED_TOLERANCE_PT) {
                    return None;
                }
                let present: HashSet<u32> = elements.iter().map(|e| e.element_id).collect();
                let mut added = false;
                for (id, summary) in &prev.elements {
                    if !present.contains(id) {
                        elements.push(summary.clone());
                        added = true;
                    }
                }
                added.then(|| prev.snapshot_id.clone())
            })
        } else {
            None
        };
        if let Some(prev_snap_id) = inherited_from_snap {
            self.inner.driver.inherit_snapshot_handles(&prev_snap_id, &snapshot_id);
        }
        let rendered = render_tree(&tree, max_chars);
        let options_key = format!("surface={:?};whole={};max={max_chars}", req.surface, req.whole);
        let is_query_projection = req.query.as_deref().is_some_and(|q| !q.trim().is_empty());

        let (output_mode, tree_markdown, shown_nodes, truncated) = if let Some(query) = &req.query
            && !query.trim().is_empty()
        {
            let proj = project_query(&tree, query, max_chars);
            (TreeOutputMode::QueryProjection, proj.markdown, proj.shown_nodes, proj.truncated)
        } else if !req.disable_diffing && !req.skip_diff_baseline {
            let prev = self
                .inner
                .leases
                .lock()
                .ok()
                .and_then(|g| g.previous_baseline(&lease.lease_id, tree.window_id, &options_key).cloned());
            match prev {
                Some(previous) => {
                    let diff = diff_trees(&previous, &rendered);
                    (diff.mode, diff.text, rendered.shown_nodes, rendered.truncated)
                }
                None => (TreeOutputMode::Full, rendered.markdown.clone(), rendered.shown_nodes, rendered.truncated),
            }
        } else {
            (TreeOutputMode::Full, rendered.markdown.clone(), rendered.shown_nodes, rendered.truncated)
        };

        let rebind_window = req.surface == ObserveSurface::Window;
        let (snapshot, evicted_snapshots) = {
            let mut guard = self.lock_leases()?;
            guard
                .record_snapshot_with_projection(
                    &lease.lease_id,
                    snapshot_id.clone(),
                    req.surface,
                    tree.root_kind,
                    tree.window_id,
                    tree.bounds,
                    scale_x,
                    scale_y,
                    image_dims,
                    &elements,
                    rendered.clone(),
                    &options_key,
                    !is_query_projection && !req.skip_diff_baseline,
                    is_query_projection,
                )
                .map_err(violation_to_error)?
        };
        uncommitted_guard.committed = true;
        for old_snap_id in evicted_snapshots {
            self.inner.driver.release_snapshot(&old_snap_id);
        }
        if rebind_window {
            self.bind_indicator(&lease, Some(tree.window_id));
        }

        Ok(ObserveResponse {
            snapshot_id: snapshot.snapshot_id.clone(),
            lease_id: lease.lease_id,
            generation: lease.generation,
            window_id: tree.window_id,
            title: tree.title,
            bounds: tree.bounds,
            scale_x,
            scale_y,
            image_width: image_dims.map(|(w, _)| w),
            image_height: image_dims.map(|(_, h)| h),
            root_kind: tree.root_kind,
            output_mode,
            tree_markdown,
            traversal_complete: rendered.traversal_complete,
            truncated,
            total_nodes: rendered.total_nodes,
            shown_nodes,
            elements,
            screenshot,
            ocr,
            screenshot_region,
            elapsed_ms: elapsed_ms(started),
        })
    }

    /// Read lossless multiline text from a pinned element in a retained snapshot (with live native
    /// security checks and newline preservation on macOS, falling back to snapshot value elsewhere).
    pub fn read_text(&self, req: &ReadTextRequest) -> Result<ReadTextResponse, DriverError> {
        self.inner.touch_activity();
        let started = Instant::now();
        let (lease, snapshot, element) = {
            let guard = self.lock_leases()?;
            let (lease, snapshot) = guard
                .validate_snapshot(
                    &req.lease_id,
                    &req.snapshot_id,
                    req.generation,
                    req.permission_fingerprint.as_deref(),
                )
                .map_err(violation_to_error)?;
            let element = guard
                .validate_element(&snapshot, req.target.element_id, &req.target.element_token)
                .map_err(violation_to_error)?
                .clone();
            (lease.clone(), snapshot, element)
        };
        if element.secure || element.sensitive {
            return Err(DriverError::refused(
                RefusalCode::PasswordField,
                "cannot read text from a password or sensitive field",
            ));
        }
        if self.inner.driver.session_security().0 {
            return Err(DriverError::refused(
                RefusalCode::ScreenLocked,
                "screen is locked; cannot read element text",
            ));
        }
        self.verify_lease_app_identity(&lease.app)?;
        let from = req.from.unwrap_or(0);
        let max_chars = req.length.unwrap_or(MAX_READ_TEXT_CHARS).clamp(1, MAX_READ_TEXT_CHARS);
        let (text, total_chars, truncated) = match self.inner.driver.read_element_text(
            lease.app.pid,
            snapshot.window_id,
            &snapshot.snapshot_id,
            element.element_id,
            from,
            max_chars,
        )? {
            Some(native) => native,
            None => {
                let raw = element.value.as_deref().unwrap_or("");
                let (sliced, total, trunc) = slice_chars_window(raw, from, max_chars);
                (sliced, Some(total), trunc)
            }
        };
        // Re-check lease liveness so a concurrent stop/revoke discards text just like preview pixels.
        let still_live = self
            .inner
            .leases
            .lock()
            .is_ok_and(|g| g.get_lease(&lease.lease_id).is_some_and(|live| live.generation == lease.generation));
        if !still_live {
            return Err(DriverError::refused(
                RefusalCode::LeaseRevoked,
                format!("lease {} was revoked during read_text; output discarded", lease.lease_id),
            ));
        }
        let length = text.chars().count();
        Ok(ReadTextResponse { text, from, length, total_chars, truncated, elapsed_ms: elapsed_ms(started) })
    }

    /// Walk + capture with the AX window bounds pinned against the captured frame bounds, so a
    /// snapshot never mixes AX geometry from one window position with screenshot scales from another.
    #[allow(clippy::type_complexity)]
    fn observe_pinned(
        &self,
        lease: &LeaseRecord,
        req: &ObserveRequest,
        max_chars: usize,
        snapshot_id: &str,
        speculative_wid: Option<u64>,
    ) -> Result<(AxTree, Option<CapturedImage>, Vec<OcrBox>, Option<Rect>), DriverError> {
        let mut moved = None;
        let need_capture = req.include_screenshot || req.include_ocr;
        // On Windows, multiple UWP/WinUI apps share `ApplicationFrameHost.exe`'s PID; scope
        // default observations by matching the leased UWP app's window title so sibling UWP apps
        // never bleed into each other.
        let uwp_default_wid = if req.window_id.is_none()
            && lease.window_id.is_none()
            && lease.app.app_id.starts_with("uwp:")
        {
            self.inner.driver.list_windows(Some(lease.app.pid)).ok().and_then(|wins| {
                wins.into_iter()
                    .find(|w| w.selectable && w.title.eq_ignore_ascii_case(&lease.app.name))
                    .map(|w| w.window_id)
            })
        } else {
            None
        };
        for attempt in 0..2 {
            let requested_wid = req.window_id.or(lease.window_id).or(uwp_default_wid);
            let parallel_wid = (attempt == 0 && need_capture).then_some(speculative_wid).flatten();
            let (tree, cap_out) = if let Some(spec_wid) = parallel_wid {
                let (tree_res, img_res) = std::thread::scope(|s| {
                    let cap = s.spawn(|| {
                        self.inner.driver.capture_window_with_options(
                            lease.app.pid,
                            spec_wid,
                            MAX_OBSERVE_SCREENSHOT_SIDE,
                            OBSERVE_JPEG_QUALITY,
                            req.include_ocr,
                            req.screenshot_region,
                        )
                    });
                    let tree = self.inner.driver.observe_surface_tree_with_query(
                        lease.app.pid,
                        requested_wid,
                        req.window_id.is_some(),
                        req.surface,
                        req.whole,
                        max_chars,
                        snapshot_id,
                        req.query.as_deref(),
                    );
                    (tree, cap.join())
                });
                let tree = tree_res?;
                let out = match img_res {
                    Err(panic) => std::panic::resume_unwind(panic),
                    Ok(Ok(out)) if out.0.window_id == tree.window_id => out,
                    Ok(Err(err)) if spec_wid == tree.window_id => return Err(err),
                    Ok(_) => self.inner.driver.capture_window_with_options(
                        lease.app.pid,
                        tree.window_id,
                        MAX_OBSERVE_SCREENSHOT_SIDE,
                        OBSERVE_JPEG_QUALITY,
                        req.include_ocr,
                        req.screenshot_region,
                    )?,
                };
                (tree, Some(out))
            } else {
                let tree = self.inner.driver.observe_surface_tree_with_query(
                    lease.app.pid,
                    requested_wid,
                    req.window_id.is_some(),
                    req.surface,
                    req.whole,
                    max_chars,
                    snapshot_id,
                    req.query.as_deref(),
                )?;
                if !need_capture {
                    if tree.incomplete_reason.as_deref() == Some(NEEDS_RESTART_NOTICE) {
                        return Err(DriverError::new(NEEDS_RESTART_NOTICE));
                    }
                    return Ok((tree, None, Vec::new(), None));
                }
                let out = self.inner.driver.capture_window_with_options(
                    lease.app.pid,
                    tree.window_id,
                    MAX_OBSERVE_SCREENSHOT_SIDE,
                    OBSERVE_JPEG_QUALITY,
                    req.include_ocr,
                    req.screenshot_region,
                )?;
                (tree, Some(out))
            };
            let Some((img, ocr, applied_region)) = cap_out else {
                return Ok((tree, None, Vec::new(), None));
            };
            if !tree.bounds.moved_beyond(&img.captured_bounds, WINDOW_MOVED_TOLERANCE_PT) {
                return Ok((tree, Some(img), ocr, applied_region));
            }
            moved = Some(format!(
                "window {} moved between AX walk ({:?}) and capture ({:?})",
                tree.window_id, tree.bounds, img.captured_bounds
            ));
        }
        Err(DriverError::refused(RefusalCode::WindowMoved, moved.unwrap_or_default()))
    }

    /// Start or rebind the OS sharing indicator, then re-check the lease so a stop that raced this
    /// call can never leave an orphaned indicator stream behind. Serialized via `pid_lifecycle`
    /// with `reconcile_unleased_pid` so a stale unlease callback cannot clear a newly leased PID.
    fn bind_indicator(&self, lease: &LeaseRecord, window_id: Option<u64>) {
        let _lifecycle = self.inner.pid_lifecycle.lock().unwrap_or_else(|err| err.into_inner());
        self.inner.driver.on_lease_started(&lease.lease_id, lease.generation, lease.app.pid, window_id);
        let alive = self
            .inner
            .leases
            .lock()
            .is_ok_and(|g| g.get_lease(&lease.lease_id).is_some_and(|live| live.generation == lease.generation));
        if !alive {
            self.inner.driver.on_lease_stopped(&lease.lease_id);
        }
    }

    /// True if the internal lease lock was poisoned by an unexpected panic.
    #[must_use]
    pub fn is_poisoned(&self) -> bool {
        self.inner.leases.is_poisoned()
    }

    fn verify_lease_app_identity(&self, app: &AppInfo) -> Result<(), DriverError> {
        self.inner.driver.verify_app_identity(app).map_err(|code| {
            DriverError::refused(
                code,
                format!("application {} (pid {}) exited or changed identity since lease started", app.app_id, app.pid),
            )
        })
    }

    fn lock_leases(&self) -> Result<MutexGuard<'_, LeaseManager>, DriverError> {
        self.inner.leases.lock().map_err(|_| DriverError::new("internal lease manager lock poisoned"))
    }
}
