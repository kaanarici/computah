use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::driver::RevocationFence;
use crate::protocol::{AppInfo, DeliveryMode, ElementSummary, ObserveSurface, Rect, RootKind};
use crate::receipt::RefusalCode;
use crate::tree::RenderedTree;

/// Tolerance (logical points) before a window bounds drift triggers `WindowMoved`.
/// Allows 1–2 pt OS chrome/shadow border settling (e.g. macOS Tahoe AX vs CG frame delta) while
/// still failing closed on real window moves or resizes.
pub const WINDOW_MOVED_TOLERANCE_PT: f64 = 2.5;
/// Maximum retained snapshots per `(lease_id, window_id)` so sequential actions/screenshots stay valid.
pub const MAX_RETAINED_SNAPSHOTS_PER_WINDOW: usize = 24;
/// Upper bound on total retained snapshots per lease across windows/surfaces.
pub const MAX_RETAINED_SNAPSHOTS_PER_LEASE: usize = 48;

/// Active lease fenced by monotonic generation + permission fingerprint.
#[derive(Debug, Clone)]
pub struct LeaseRecord {
    pub lease_id: String,
    pub generation: u64,
    pub session_id: String,
    pub app: AppInfo,
    pub window_id: Option<u64>,
    pub permission_fingerprint: String,
    pub stop_generation: u64,
    pub delivery_mode: DeliveryMode,
    pub created_at_ms: u64,
    pub last_keepalive_ms: u64,
}

/// Machine-wide foreground reservation, including the interval before native activation.
#[derive(Debug, Clone)]
pub struct ForegroundLock {
    pub foreground_id: String,
    pub lease_id: String,
    pub reason: String,
    pub acquired_at_ms: u64,
    pub max_duration_ms: u64,
    pub expires_at: Instant,
}

/// Result of acquiring foreground control for a lease.
#[derive(Debug, Clone)]
pub enum ForegroundAcquisition {
    /// A brand-new foreground reservation was created; the engine must engage the native OS lock.
    Acquired(ForegroundLock),
    /// The same lease already held the live reservation; its deadline was renewed without engaging a second native lock.
    AlreadyHeld(ForegroundLock),
    /// Another lease in the same session held the live reservation; it was cleanly released and replaced.
    HandedOff { previous: ForegroundLock, current: ForegroundLock },
}

/// Result of committing a reserved foreground lock after native engage and activation succeed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForegroundCommit {
    Activated,
    Expired,
    Revoked,
}

struct ForegroundSlot {
    lock: ForegroundLock,
    active: bool,
}

/// Summary returned when stopping a lease so the engine can clean up driver handles/state.
#[derive(Debug, Clone)]
pub struct StopOutcome {
    pub stopped: bool,
    pub stop_generation: u64,
    pub evicted_snapshots: Vec<String>,
    pub unleased_pid: Option<u32>,
    pub released_foreground: Option<ForegroundLock>,
}

/// Summary returned when starting a lease, including every same-session lease it replaced.
#[derive(Debug, Clone)]
pub struct LeaseStart {
    pub lease: LeaseRecord,
    pub replaced_lease_ids: Vec<String>,
    pub evicted_snapshots: Vec<String>,
    pub unleased_pids: Vec<u32>,
    pub released_foreground: Option<ForegroundLock>,
}

/// Summary returned when revoking leases after a permission fingerprint change.
#[derive(Debug, Clone, Default)]
pub struct RevokeOutcome {
    pub revoked_leases: Vec<String>,
    pub evicted_snapshots: Vec<String>,
    pub unleased_pids: Vec<u32>,
    pub released_foreground: Option<ForegroundLock>,
}

/// Pinned snapshot state cached per lease for deterministic `act` validation and diffing.
#[derive(Debug, Clone)]
pub struct SnapshotRecord {
    pub snapshot_id: String,
    pub lease_id: String,
    pub generation: u64,
    pub surface: ObserveSurface,
    pub root_kind: RootKind,
    pub window_id: u64,
    pub window_bounds: Rect,
    pub scale_x: f64,
    pub scale_y: f64,
    pub image_width: Option<u32>,
    pub image_height: Option<u32>,
    pub resized_after_capture: bool,
    pub observed_at_ms: u64,
    pub elements: HashMap<u32, ElementSummary>,
    pub rendered: RenderedTree,
}

struct RetainedSnapshot {
    record: Arc<SnapshotRecord>,
    is_query_projection: bool,
}

impl std::ops::Deref for RetainedSnapshot {
    type Target = SnapshotRecord;

    fn deref(&self) -> &Self::Target {
        &self.record
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseViolation {
    pub code: RefusalCode,
    pub reason: String,
}

impl LeaseViolation {
    #[must_use]
    pub fn new(code: RefusalCode, reason: impl Into<String>) -> Self {
        Self { code, reason: reason.into() }
    }
}

/// Manages monotonic leases, snapshot pinning, foreground exclusivity, and user-stop memory.
pub struct LeaseManager {
    boot_id: String,
    next_lease_seq: AtomicU64,
    next_generation: AtomicU64,
    next_snapshot_seq: AtomicU64,
    next_marker_seq: AtomicU64,
    next_foreground_seq: AtomicU64,
    stop_generation: u64,
    leases: HashMap<String, LeaseRecord>,
    /// Bounded ring of recent snapshots per lease (oldest -> newest) so `read -> screenshot -> click`
    /// and sequential script actions do not self-invalidate while window bounds remain unchanged.
    /// Wrapped in `Arc` so `validate_snapshot` bumps a refcount instead of deep-cloning 1,500+ nodes.
    snapshots: HashMap<String, VecDeque<RetainedSnapshot>>,
    /// Diff baselines keyed by `(lease_id, window_id, options_key)`.
    diff_baselines: HashMap<(String, u64, String), RenderedTree>,
    /// `(session_id, canonical_app_id)` pairs stopped by user action until next user turn.
    user_stopped: HashSet<(String, String)>,
    foreground: Option<ForegroundSlot>,
    /// Recently ended reservations `(foreground_id, lease_id)`, so a late Escape still stops its owner.
    ended_foregrounds: VecDeque<(String, String)>,
    /// In-flight `act` fences: `(lease_id, armed foreground_id, flag)`.
    fences: Vec<(String, Option<String>, Weak<AtomicBool>)>,
}

const ENDED_FOREGROUND_MEMORY: usize = 16;

impl Default for LeaseManager {
    fn default() -> Self {
        Self::new()
    }
}

impl LeaseManager {
    #[must_use]
    pub fn new() -> Self {
        Self {
            boot_id: generate_boot_id(),
            next_lease_seq: AtomicU64::new(1),
            next_generation: AtomicU64::new(1),
            next_snapshot_seq: AtomicU64::new(1),
            next_marker_seq: AtomicU64::new(1),
            next_foreground_seq: AtomicU64::new(1),
            stop_generation: 0,
            leases: HashMap::new(),
            snapshots: HashMap::new(),
            diff_baselines: HashMap::new(),
            user_stopped: HashSet::new(),
            foreground: None,
            ended_foregrounds: VecDeque::new(),
            fences: Vec::new(),
        }
    }

    #[must_use]
    pub fn active_lease_count(&self) -> usize {
        self.leases.len()
    }

    #[must_use]
    pub fn foreground_lock(&self) -> Option<&ForegroundLock> {
        self.foreground.as_ref().map(|slot| &slot.lock)
    }

    #[must_use]
    pub fn foreground_lease_id(&self) -> Option<&str> {
        self.foreground.as_ref()
            .filter(|slot| slot.active && Instant::now() < slot.lock.expires_at)
            .map(|slot| slot.lock.lease_id.as_str())
    }

    #[must_use]
    pub fn is_foreground_engaging(&self, lease_id: &str) -> bool {
        self.foreground.as_ref().is_some_and(|slot| slot.lock.lease_id == lease_id && (!slot.active || Instant::now() >= slot.lock.expires_at))
    }

    #[must_use]
    pub fn get_lease(&self, lease_id: &str) -> Option<&LeaseRecord> {
        self.leases.get(lease_id)
    }

    #[must_use]
    pub fn all_lease_ids(&self) -> Vec<String> {
        self.leases.keys().cloned().collect()
    }

    /// Start a new fenced lease for `(session_id, app)`, replacing any same-session lease on the app.
    pub fn start_lease(
        &mut self,
        session_id: String,
        app: AppInfo,
        window_id: Option<u64>,
        permission_fingerprint: String,
        delivery_mode: DeliveryMode,
        reset_user_stop: bool,
    ) -> Result<LeaseStart, LeaseViolation> {
        let canonical_app = app.app_id.to_ascii_lowercase();
        if reset_user_stop {
            self.user_stopped.remove(&(session_id.clone(), canonical_app.clone()));
        }
        if self.user_stopped.contains(&(session_id.clone(), canonical_app)) {
            return Err(LeaseViolation::new(
                RefusalCode::LeaseRevoked,
                format!("user stopped automated control of {}; wait for the next user turn", app.name),
            ));
        }

        // Prevent cross-session conflicts when two different sessions explicitly pin the exact
        // same window of the same app. Separate windows (or app-level multi-window leases routed
        // per call via `window_id`) are allowed concurrently and serialized per PID on input.
        for existing in self.leases.values() {
            if existing.app.app_id.eq_ignore_ascii_case(&app.app_id)
                && existing.session_id != session_id
                && existing.window_id.is_some()
                && existing.window_id == window_id
            {
                return Err(LeaseViolation::new(
                    RefusalCode::LeaseRevoked,
                    format!("{} is already controlled by session {}", app.name, existing.session_id),
                ));
            }
        }

        // Replace any prior lease held by the same session for the same app, bumping generation.
        let prior_ids: Vec<String> = self
            .leases
            .values()
            .filter(|l| l.session_id == session_id && l.app.app_id.eq_ignore_ascii_case(&app.app_id))
            .map(|l| l.lease_id.clone())
            .collect();
        let mut evicted_snapshots = Vec::new();
        let mut released_foreground = None;
        let mut replaced_lease_ids = Vec::new();
        let mut old_pids = HashSet::new();
        for old_id in prior_ids {
            let (removed, snap_ids, fg) = self.remove_lease_internal(&old_id);
            if let Some(old) = removed {
                old_pids.insert(old.app.pid);
                replaced_lease_ids.push(old.lease_id);
            }
            evicted_snapshots.extend(snap_ids);
            if fg.is_some() {
                released_foreground = fg;
            }
        }

        let seq = self.next_lease_seq.fetch_add(1, Ordering::Relaxed);
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let now = now_epoch_ms();
        let lease = LeaseRecord {
            lease_id: format!("lease-{}-{seq}", self.boot_id),
            generation,
            session_id,
            app,
            window_id,
            permission_fingerprint,
            stop_generation: self.stop_generation,
            delivery_mode,
            created_at_ms: now,
            last_keepalive_ms: now,
        };
        self.leases.insert(lease.lease_id.clone(), lease.clone());
        let unleased_pids =
            old_pids.into_iter().filter(|pid| !self.leases.values().any(|l| l.app.pid == *pid)).collect();
        Ok(LeaseStart { lease, replaced_lease_ids, evicted_snapshots, unleased_pids, released_foreground })
    }

    /// Validate lease existence, monotonic generation, and permission fingerprint.
    pub fn validate_lease(
        &self,
        lease_id: &str,
        expected_generation: Option<u64>,
        expected_fingerprint: Option<&str>,
    ) -> Result<&LeaseRecord, LeaseViolation> {
        let lease = self.leases.get(lease_id).ok_or_else(|| {
            LeaseViolation::new(
                RefusalCode::LeaseRevoked,
                format!("lease {lease_id} does not exist or has been revoked"),
            )
        })?;
        if let Some(expected_gen) = expected_generation
            && lease.generation != expected_gen
        {
            return Err(LeaseViolation::new(
                RefusalCode::LeaseRevoked,
                format!("stale lease generation {expected_gen}; active generation is {}", lease.generation),
            ));
        }
        if let Some(fp) = expected_fingerprint
            && lease.permission_fingerprint != fp
        {
            return Err(LeaseViolation::new(
                RefusalCode::LeaseRevoked,
                "permission fingerprint changed; lease has been fenced",
            ));
        }
        Ok(lease)
    }

    /// Returns true if any active lease currently targets `pid`.
    #[must_use]
    pub fn has_active_lease_for_pid(&self, pid: u32) -> bool {
        self.leases.values().any(|lease| lease.app.pid == pid)
    }

    /// Touch keepalive timestamp after validating fencing parameters.
    pub fn keepalive(
        &mut self,
        lease_id: &str,
        expected_generation: Option<u64>,
        expected_fingerprint: Option<&str>,
    ) -> Result<u64, LeaseViolation> {
        let generation = self.validate_lease(lease_id, expected_generation, expected_fingerprint)?.generation;
        if let Some(lease) = self.leases.get_mut(lease_id) {
            lease.last_keepalive_ms = now_epoch_ms();
        }
        Ok(generation)
    }

    /// Revoke a single lease. When `user_initiated` is true, remembers the stop until next turn.
    pub fn stop_lease(&mut self, lease_id: &str, user_initiated: bool) -> StopOutcome {
        self.stop_generation = self.stop_generation.saturating_add(1);
        let (removed, evicted_snapshots, released_foreground) = self.remove_lease_internal(lease_id);
        if let Some(lease) = removed {
            let pid = lease.app.pid;
            if user_initiated {
                self.user_stopped.insert((lease.session_id, lease.app.app_id.to_ascii_lowercase()));
            }
            let still_leased = self.leases.values().any(|l| l.app.pid == pid);
            return StopOutcome {
                stopped: true,
                stop_generation: self.stop_generation,
                evicted_snapshots,
                unleased_pid: (!still_leased).then_some(pid),
                released_foreground,
            };
        }
        StopOutcome {
            stopped: false,
            stop_generation: self.stop_generation,
            evicted_snapshots: Vec::new(),
            unleased_pid: None,
            released_foreground: None,
        }
    }

    /// Fence stale leases in the addressed session, or across all sessions for an unscoped update.
    pub fn revoke_mismatched_permissions(&mut self, session_id: Option<&str>, new_fingerprint: &str) -> RevokeOutcome {
        let stale: Vec<String> = self
            .leases
            .values()
            .filter(|l| session_id.is_none_or(|id| l.session_id == id) && l.permission_fingerprint != new_fingerprint)
            .map(|l| l.lease_id.clone())
            .collect();
        if !stale.is_empty() {
            self.stop_generation = self.stop_generation.saturating_add(1);
        }
        let mut outcome = RevokeOutcome::default();
        let mut candidate_pids = HashSet::new();
        for id in &stale {
            let (removed, evicted_snaps, fg) = self.remove_lease_internal(id);
            if let Some(lease) = removed {
                candidate_pids.insert(lease.app.pid);
                outcome.revoked_leases.push(lease.lease_id);
            }
            outcome.evicted_snapshots.extend(evicted_snaps);
            if fg.is_some() {
                outcome.released_foreground = fg;
            }
        }
        for pid in candidate_pids {
            if !self.leases.values().any(|l| l.app.pid == pid) {
                outcome.unleased_pids.push(pid);
            }
        }
        outcome
    }

    /// True when the user stopped automated control of `app_id` in `session_id` during this turn.
    #[must_use]
    pub fn is_user_stopped(&self, session_id: &str, app_id: &str) -> bool {
        self.user_stopped.contains(&(session_id.to_string(), app_id.to_ascii_lowercase()))
    }

    /// Clear user-stop flags for a session when the user initiates a new turn.
    pub fn reset_user_stop_for_session(&mut self, session_id: &str) {
        self.user_stopped.retain(|(sess, _)| sess != session_id);
    }

    /// Clear user-stop flags for every session (used on explicit permission re-grant).
    pub fn reset_all_user_stops(&mut self) {
        self.user_stopped.clear();
    }

    /// Reserve or renew exclusive control. Call activate_foreground only after native activation succeeds.
    pub fn acquire_foreground(
        &mut self,
        lease_id: &str,
        reason: String,
        max_duration_ms: u64,
    ) -> Result<ForegroundAcquisition, LeaseViolation> {
        let requester_session = self.validate_lease(lease_id, None, None)?.session_id.clone();
        let mut handed_off_from: Option<ForegroundLock> = None;
        if let Some(slot) = &mut self.foreground {
            if !slot.active || Instant::now() >= slot.lock.expires_at {
                return Err(LeaseViolation::new(
                    RefusalCode::ForegroundBusy,
                    format!(
                        "foreground control is pending or expired for lease {} as {}",
                        slot.lock.lease_id, slot.lock.foreground_id
                    ),
                ));
            }
            if slot.lock.lease_id == lease_id {
                slot.lock.reason = reason;
                slot.lock.max_duration_ms = max_duration_ms;
                slot.lock.expires_at = Instant::now() + Duration::from_millis(max_duration_ms);
                slot.active = false;
                return Ok(ForegroundAcquisition::AlreadyHeld(slot.lock.clone()));
            }
            let same_session =
                self.leases.get(&slot.lock.lease_id).is_some_and(|holder| holder.session_id == requester_session);
            if same_session {
                handed_off_from = self.release_foreground_any();
            } else {
                return Err(LeaseViolation::new(
                    RefusalCode::ForegroundBusy,
                    format!(
                        "foreground control is already held by lease {} as {} ({})",
                        slot.lock.lease_id, slot.lock.foreground_id, slot.lock.reason
                    ),
                ));
            }
        }
        let seq = self.next_foreground_seq.fetch_add(1, Ordering::Relaxed);
        let lock = ForegroundLock {
            foreground_id: format!("fg-{}-{seq}", self.boot_id),
            lease_id: lease_id.to_string(),
            reason,
            acquired_at_ms: now_epoch_ms(),
            max_duration_ms,
            expires_at: Instant::now() + Duration::from_millis(max_duration_ms),
        };
        self.foreground = Some(ForegroundSlot { lock: lock.clone(), active: false });
        match handed_off_from {
            Some(previous) => Ok(ForegroundAcquisition::HandedOff { previous, current: lock }),
            None => Ok(ForegroundAcquisition::Acquired(lock)),
        }
    }

    /// Publish an active reservation without changing the lease's requested delivery mode.
    pub fn activate_foreground(&mut self, foreground_id: &str) -> ForegroundCommit {
        let Some(slot) = self.foreground.as_mut().filter(|s| s.lock.foreground_id == foreground_id) else {
            return ForegroundCommit::Revoked;
        };
        if Instant::now() >= slot.lock.expires_at {
            self.release_foreground_any();
            return ForegroundCommit::Expired;
        }
        slot.active = true;
        ForegroundCommit::Activated
    }

    /// Renew an active foreground lock's inactivity deadline when its owning lease performs an
    /// observe/act call, so long foreground workflows never silently drop back to background mode
    /// while the agent is actively driving the app. Explicit short TTLs (`< 5 s`, used by timeout
    /// tests and bounded reservations) are left untouched.
    pub fn renew_foreground_on_activity(&mut self, lease_id: &str) -> Option<(String, Instant)> {
        let existing = self.foreground.as_mut().filter(|slot| slot.active).map(|slot| &mut slot.lock)?;
        if existing.lease_id != lease_id || existing.max_duration_ms < 5_000 {
            return None;
        }
        let now = Instant::now();
        if now >= existing.expires_at {
            return None;
        }
        existing.expires_at = now + Duration::from_millis(existing.max_duration_ms);
        Some((existing.foreground_id.clone(), existing.expires_at))
    }

    /// Release foreground control if held by `lease_id` (or whichever lease holds it when `lease_id` is empty).
    pub fn release_foreground(&mut self, lease_id: &str) -> Option<ForegroundLock> {
        let matches = self.foreground_lock().is_some_and(|lock| lease_id.is_empty() || lock.lease_id == lease_id);
        if !matches {
            return None;
        }
        self.release_foreground_any()
    }

    /// Release whichever lease currently holds foreground control.
    pub fn release_foreground_any(&mut self) -> Option<ForegroundLock> {
        self.take_foreground()
    }

    /// End the reservation: remember its owner, then trip every fence armed under it.
    fn take_foreground(&mut self) -> Option<ForegroundLock> {
        let lock = self.foreground.take()?.lock;
        if self.ended_foregrounds.len() >= ENDED_FOREGROUND_MEMORY {
            self.ended_foregrounds.pop_front();
        }
        self.ended_foregrounds.push_back((lock.foreground_id.clone(), lock.lease_id.clone()));
        self.revoke_fences(|_, fg| fg == Some(lock.foreground_id.as_str()));
        Some(lock)
    }

    /// Lease that owns (or recently owned) reservation `foreground_id`.
    #[must_use]
    pub fn foreground_owner(&self, foreground_id: &str) -> Option<&str> {
        let live = self.foreground_lock().filter(|lock| lock.foreground_id == foreground_id);
        live.map(|lock| lock.lease_id.as_str()).or_else(|| {
            self.ended_foregrounds.iter().find(|(id, _)| id == foreground_id).map(|(_, lease)| lease.as_str())
        })
    }

    /// True while `foreground_id` is still the live foreground reservation.
    #[must_use]
    pub fn foreground_is_live(&self, foreground_id: &str) -> bool {
        self.foreground_lock().is_some_and(|lock| lock.foreground_id == foreground_id)
    }

    /// Arm an in-flight revocation fence for one `act` on `lease_id`. Foreground fences also trip
    /// when the foreground reservation held by `lease_id` right now is released.
    pub fn arm_fence(&mut self, lease_id: &str, foreground: bool) -> Result<RevocationFence, LeaseViolation> {
        self.validate_lease(lease_id, None, None)?;
        if self.is_foreground_engaging(lease_id) {
            return Err(LeaseViolation::new(RefusalCode::ForegroundBusy, "foreground lock is still engaging"));
        }
        let active_fg = self
            .foreground
            .as_ref()
            .filter(|slot| slot.active && slot.lock.lease_id == lease_id)
            .map(|slot| slot.lock.foreground_id.clone());
        let fg_id = if foreground {
            Some(active_fg.ok_or_else(|| {
                LeaseViolation::new(RefusalCode::ForegroundBusy, "foreground lock was released before dispatch")
            })?)
        } else {
            // Even a background override by the foreground owner attaches to its Escape latch.
            active_fg
        };
        self.fences.retain(|(_, _, flag)| flag.strong_count() > 0);
        let fence = fg_id.as_deref().map_or_else(RevocationFence::new, RevocationFence::for_foreground);
        self.fences.push((lease_id.to_string(), fg_id, fence.downgrade()));
        Ok(fence)
    }

    fn revoke_fences(&mut self, matches: impl Fn(&str, Option<&str>) -> bool) {
        self.fences.retain(|(lease_id, fg_id, flag)| {
            let Some(live) = flag.upgrade() else {
                return false;
            };
            if matches(lease_id, fg_id.as_deref()) {
                live.store(true, Ordering::Release);
                return false;
            }
            true
        });
    }

    /// Release foreground control only if its `foreground_id` still matches (watchdog safety).
    pub fn release_foreground_matching(&mut self, foreground_id: &str) -> Option<ForegroundLock> {
        let matches = self.foreground_lock().is_some_and(|lock| lock.foreground_id == foreground_id);
        if !matches {
            return None;
        }
        self.release_foreground_any()
    }

    /// Allocate a unique snapshot ID before calling the driver so retained element handles are
    /// keyed per-snapshot and cannot overwrite a prior committed snapshot if observe fails.
    #[must_use]
    pub fn allocate_snapshot_id(&self, lease_id: &str, generation: u64) -> String {
        let seq = self.next_snapshot_seq.fetch_add(1, Ordering::Relaxed);
        format!("snap-{lease_id}-g{generation}-{seq}")
    }

    /// Record a freshly observed snapshot, pinning its window bounds, scale, and elements inside
    /// a bounded ring per lease/window. Returns `(new_snapshot, evicted_snapshot_ids)`.
    #[allow(clippy::too_many_arguments)]
    pub fn record_snapshot(
        &mut self,
        lease_id: &str,
        snapshot_id: String,
        surface: ObserveSurface,
        root_kind: RootKind,
        window_id: u64,
        window_bounds: Rect,
        scale_x: f64,
        scale_y: f64,
        image_dims: Option<(u32, u32)>,
        elements: &[ElementSummary],
        rendered: RenderedTree,
        options_key: &str,
        update_diff_baseline: bool,
    ) -> Result<(Arc<SnapshotRecord>, Vec<String>), LeaseViolation> {
        self.record_snapshot_with_projection(
            lease_id,
            snapshot_id,
            surface,
            root_kind,
            window_id,
            window_bounds,
            scale_x,
            scale_y,
            image_dims,
            elements,
            rendered,
            options_key,
            update_diff_baseline,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_snapshot_with_projection(
        &mut self,
        lease_id: &str,
        snapshot_id: String,
        surface: ObserveSurface,
        root_kind: RootKind,
        window_id: u64,
        window_bounds: Rect,
        scale_x: f64,
        scale_y: f64,
        image_dims: Option<(u32, u32)>,
        elements: &[ElementSummary],
        rendered: RenderedTree,
        options_key: &str,
        update_diff_baseline: bool,
        is_query_projection: bool,
    ) -> Result<(Arc<SnapshotRecord>, Vec<String>), LeaseViolation> {
        let generation = self.validate_lease(lease_id, None, None)?.generation;
        let mut element_map = HashMap::with_capacity(elements.len());
        for el in elements {
            element_map.insert(el.element_id, el.clone());
        }
        let rebind_window = surface == ObserveSurface::Window;
        let (record_rendered, baseline_rendered) =
            if update_diff_baseline { (rendered.clone(), Some(rendered)) } else { (rendered, None) };
        let record = Arc::new(SnapshotRecord {
            snapshot_id,
            lease_id: lease_id.to_string(),
            generation,
            surface,
            root_kind,
            window_id,
            window_bounds,
            scale_x,
            scale_y,
            image_width: image_dims.map(|(w, _)| w),
            image_height: image_dims.map(|(_, h)| h),
            resized_after_capture: false,
            observed_at_ms: now_epoch_ms(),
            elements: element_map,
            rendered: record_rendered,
        });
        if rebind_window && let Some(lease) = self.leases.get_mut(lease_id) {
            lease.window_id = Some(window_id);
        }
        if let Some(baseline) = baseline_rendered {
            self.diff_baselines.insert((lease_id.to_string(), window_id, options_key.to_string()), baseline);
        }
        let ring = self.snapshots.entry(lease_id.to_string()).or_default();
        ring.push_back(RetainedSnapshot { record: Arc::clone(&record), is_query_projection });
        let mut evicted = Vec::new();
        let latest_full = ring.iter().rposition(|s| s.window_id == window_id && !s.is_query_projection);
        if ring.iter().filter(|s| s.window_id == window_id).count() > MAX_RETAINED_SNAPSHOTS_PER_WINDOW
            && let Some(pos) =
                ring.iter().enumerate().position(|(i, s)| s.window_id == window_id && Some(i) != latest_full)
            && let Some(old) = ring.remove(pos)
        {
            evicted.push(old.snapshot_id.clone());
        }
        if ring.len() > MAX_RETAINED_SNAPSHOTS_PER_LEASE {
            let older = ring.iter().take(ring.len() - 1).enumerate();
            let pos = older
                .clone()
                .find(|(i, s)| {
                    s.is_query_projection
                        || ring
                            .iter()
                            .skip(i + 1)
                            .any(|newer| newer.window_id == s.window_id && !newer.is_query_projection)
                })
                .or_else(|| older.into_iter().find(|(_, s)| s.window_id != window_id))
                .map_or(0, |(i, _)| i);
            if let Some(old) = ring.remove(pos) {
                evicted.push(old.snapshot_id.clone());
            }
        }
        Ok((record, evicted))
    }

    #[must_use]
    pub fn previous_baseline(&self, lease_id: &str, window_id: u64, options_key: &str) -> Option<&RenderedTree> {
        self.diff_baselines.get(&(lease_id.to_string(), window_id, options_key.to_string()))
    }

    #[must_use]
    pub fn latest_snapshot(&self, lease_id: &str) -> Option<&SnapshotRecord> {
        self.snapshots.get(lease_id).and_then(VecDeque::back).map(|s| s.record.as_ref())
    }

    #[must_use]
    pub fn latest_snapshot_for_window(
        &self,
        lease_id: &str,
        window_id: u64,
        surface: ObserveSurface,
    ) -> Option<&SnapshotRecord> {
        self.snapshots
            .get(lease_id)?
            .iter()
            .rev()
            .find(|s| s.window_id == window_id && s.surface == surface)
            .map(|s| s.record.as_ref())
    }

    #[must_use]
    pub fn latest_calibrated_snapshot(
        &self,
        lease_id: &str,
        window_id: u64,
        surface: ObserveSurface,
    ) -> Option<&SnapshotRecord> {
        self.snapshots
            .get(lease_id)?
            .iter()
            .rev()
            .find(|s| {
                s.window_id == window_id && s.surface == surface && s.image_width.is_some() && s.image_height.is_some()
            })
            .map(|s| s.record.as_ref())
    }

    /// Validate that an `act` cites a retained snapshot in the ring for a live lease.
    /// Returns a cheap `Arc` handle to the pinned snapshot so callers never deep-clone it under lock.
    pub fn validate_snapshot(
        &self,
        lease_id: &str,
        snapshot_id: &str,
        expected_generation: Option<u64>,
        expected_fingerprint: Option<&str>,
    ) -> Result<(&LeaseRecord, Arc<SnapshotRecord>), LeaseViolation> {
        let lease = self.validate_lease(lease_id, expected_generation, expected_fingerprint)?;
        let ring = self.snapshots.get(lease_id).filter(|r| !r.is_empty()).ok_or_else(|| {
            LeaseViolation::new(
                RefusalCode::StaleSnapshot,
                format!("no active snapshot for lease {lease_id}; call observe first"),
            )
        })?;
        let snapshot = ring.iter().rev().find(|s| s.snapshot_id == snapshot_id).ok_or_else(|| {
            let latest = ring.back().map_or("none", |s| s.snapshot_id.as_str());
            LeaseViolation::new(
                RefusalCode::StaleSnapshot,
                format!("snapshot {snapshot_id} is stale; latest snapshot is {latest}"),
            )
        })?;
        Ok((lease, Arc::clone(&snapshot.record)))
    }

    /// Validate an element reference exists and matches its pinned token in `snapshot`.
    pub fn validate_element<'a>(
        &self,
        snapshot: &'a SnapshotRecord,
        element_id: u32,
        element_token: &str,
    ) -> Result<&'a ElementSummary, LeaseViolation> {
        let el = snapshot.elements.get(&element_id).ok_or_else(|| {
            LeaseViolation::new(
                RefusalCode::StaleElement,
                format!("element [{element_id}] is not present in snapshot {}", snapshot.snapshot_id),
            )
        })?;
        if el.element_token != element_token {
            return Err(LeaseViolation::new(
                RefusalCode::StaleElement,
                format!("element [{element_id}] token mismatch for snapshot {}", snapshot.snapshot_id),
            ));
        }
        Ok(el)
    }

    /// Allocate a unique `non_replayable_id` for a dispatched action's receipt.
    #[must_use]
    pub fn non_replayable_id(&self, lease: &LeaseRecord) -> String {
        let seq = self.next_marker_seq.fetch_add(1, Ordering::Relaxed);
        format!("nr-{}-g{}-{seq}", lease.lease_id, lease.generation)
    }

    /// Verify current window bounds match snapshot bounds within tolerance.
    pub fn check_window_bounds(snapshot: &SnapshotRecord, live_bounds: &Rect) -> Result<(), LeaseViolation> {
        if snapshot.window_bounds.moved_beyond(live_bounds, WINDOW_MOVED_TOLERANCE_PT) {
            return Err(LeaseViolation::new(
                RefusalCode::WindowMoved,
                format!(
                    "window {} moved or resized since snapshot {} ({:?} -> {:?})",
                    snapshot.window_id, snapshot.snapshot_id, snapshot.window_bounds, live_bounds
                ),
            ));
        }
        Ok(())
    }

    /// A closed window must not pin subsequent observations or accept stale input if its ID is reused.
    pub(crate) fn forget_closed_windows(&mut self, lease_id: &str, window: Option<u64>) -> Vec<String> {
        if let Some(lease) = self.leases.get_mut(lease_id)
            && (window.is_none() || lease.window_id == window)
        {
            lease.window_id = None;
        }
        let closed = |id| window.is_none_or(|w| w == id);
        self.diff_baselines.retain(|(id, wid, _), _| id != lease_id || !closed(*wid));
        let mut evicted = Vec::new();
        if let Some(ring) = self.snapshots.get_mut(lease_id) {
            ring.retain(|s| {
                if !closed(s.window_id) { return true; }
                evicted.push(s.snapshot_id.clone());
                false
            });
        }
        evicted
    }

    /// Update pinned `window_bounds` for retained snapshots of `(lease_id, window_id)` after the
    /// driver itself explicitly moved or resized the window via `WindowOperation::SetFrame`.
    /// Pure translations shift cached element bounds by `(dx, dy)` and preserve screenshot
    /// calibration; resizes clear cached element bounds and mark `resized_after_capture = true`
    /// so raw pixel coordinates fail closed until a fresh screenshot is taken, while AX element
    /// refs and keyboard actions remain valid without spurious `WindowMoved` errors.
    pub fn rebind_window_after_set_frame(&mut self, lease_id: &str, window_id: u64, new_bounds: Rect) {
        let Some(ring) = self.snapshots.get_mut(lease_id) else {
            return;
        };
        for retained in ring.iter_mut() {
            if retained.window_id != window_id || retained.surface != ObserveSurface::Window {
                continue;
            }
            let old = retained.window_bounds;
            let resized = (new_bounds.width - old.width).abs() > WINDOW_MOVED_TOLERANCE_PT
                || (new_bounds.height - old.height).abs() > WINDOW_MOVED_TOLERANCE_PT;
            let dx = new_bounds.x - old.x;
            let dy = new_bounds.y - old.y;
            let mut updated = (*retained.record).clone();
            updated.window_bounds = new_bounds;
            if resized {
                updated.image_width = None;
                updated.image_height = None;
                updated.resized_after_capture = true;
                for el in updated.elements.values_mut() {
                    el.bounds = None;
                }
            } else if dx.abs() > f64::EPSILON || dy.abs() > f64::EPSILON {
                for el in updated.elements.values_mut() {
                    if let Some(b) = &mut el.bounds {
                        b.x += dx;
                        b.y += dy;
                    }
                }
            }
            retained.record = Arc::new(updated);
        }
    }

    /// Map screenshot-space pixel coordinates back to logical window/screen points.
    pub fn map_screenshot_point(snapshot: &SnapshotRecord, x: f64, y: f64) -> Result<(f64, f64), LeaseViolation> {
        if snapshot.resized_after_capture {
            return Err(LeaseViolation::new(
                RefusalCode::WindowMoved,
                format!(
                    "window {} was resized since snapshot {}; take a fresh screenshot before using pixel coordinates",
                    snapshot.window_id, snapshot.snapshot_id
                ),
            ));
        }
        if !x.is_finite() || !y.is_finite() || x < 0.0 || y < 0.0 {
            return Err(LeaseViolation::new(
                RefusalCode::InvalidCoordinate,
                format!("coordinate ({x}, {y}) is negative or non-finite"),
            ));
        }
        if let (Some(img_w), Some(img_h)) = (snapshot.image_width, snapshot.image_height)
            && (x > f64::from(img_w) || y > f64::from(img_h))
        {
            return Err(LeaseViolation::new(
                RefusalCode::InvalidCoordinate,
                format!("coordinate ({x}, {y}) exceeds captured image bounds ({img_w}x{img_h})"),
            ));
        }
        let wx = snapshot.window_bounds.x + x * snapshot.scale_x;
        let wy = snapshot.window_bounds.y + y * snapshot.scale_y;
        snapshot.window_bounds.contained_point((wx, wy)).ok_or_else(|| {
            LeaseViolation::new(
                RefusalCode::InvalidCoordinate,
                format!("mapped point ({wx:.1}, {wy:.1}) falls outside window bounds {:?}", snapshot.window_bounds),
            )
        })
    }

    fn remove_lease_internal(&mut self, lease_id: &str) -> (Option<LeaseRecord>, Vec<String>, Option<ForegroundLock>) {
        let evicted_snaps = self
            .snapshots
            .remove(lease_id)
            .map(|ring| ring.into_iter().map(|s| s.snapshot_id.clone()).collect())
            .unwrap_or_default();
        self.diff_baselines.retain(|(id, _, _), _| id != lease_id);
        let released_fg = if self.foreground_lock().is_some_and(|lock| lock.lease_id == lease_id) {
            self.take_foreground()
        } else {
            None
        };
        self.revoke_fences(|id, _| id == lease_id);
        (self.leases.remove(lease_id), evicted_snaps, released_fg)
    }
}

fn generate_boot_id() -> String {
    static INSTANCE_COUNTER: AtomicU64 = AtomicU64::new(1);
    let inst = INSTANCE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u32(pid);
    hasher.write_u64(inst);
    hasher.write_u128(nanos);
    let nonce = hasher.finish() & 0x0000_ffff_ffff_ffff;
    format!("p{pid}-{nonce:012x}")
}

/// Monotonic wall-clock epoch milliseconds helper.
#[must_use]
pub fn now_epoch_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_app(app_id: &str, name: &str, pid: u32) -> AppInfo {
        AppInfo { app_id: app_id.into(), name: name.into(), pid, bundle_path: None, code_identity: None, active: false, hidden: false }
    }

    #[test]
    fn rebind_window_after_set_frame_handles_translation_and_resize_safely() -> Result<(), String> {
        let mut mgr = LeaseManager::new();
        let app = test_app("com.example.app", "Example", 4242);
        let started = mgr
            .start_lease("s1".to_string(), app, None, "fp".to_string(), DeliveryMode::Background, false)
            .map_err(|v| v.reason)?;
        let lease_id = started.lease.lease_id.clone();
        let snap_id = mgr.allocate_snapshot_id(&lease_id, started.lease.generation);
        let initial_bounds = Rect { x: 100.0, y: 100.0, width: 800.0, height: 600.0 };
        let el = ElementSummary {
            element_id: 7,
            element_token: "tok-7".to_string(),
            role: "AXButton".to_string(),
            label: "Save".to_string(),
            depth: 1,
            value: None,
            bounds: Some(Rect { x: 120.0, y: 140.0, width: 80.0, height: 30.0 }),
            secure: false,
            sensitive: false,
            shortcut: None,
            flags: Vec::new(),
            verbs: Vec::new(),
            secondary_actions: Vec::new(),
        };
        let empty_tree = RenderedTree {
            markdown: String::new(),
            lines: Vec::new(),
            line_by_id: HashMap::new(),
            root_children: Vec::new(),
            focused_id: None,
            total_nodes: 1,
            shown_nodes: 1,
            truncated: false,
            traversal_complete: true,
        };
        let _ = mgr
            .record_snapshot(
                &lease_id,
                snap_id.clone(),
                ObserveSurface::Window,
                RootKind::Window,
                99,
                initial_bounds,
                1.0,
                1.0,
                Some((800, 600)),
                &[el],
                empty_tree,
                "k",
                true,
            )
            .map_err(|v| v.reason)?;

        // 1. Pure translation (e.g. moving to another monitor): bounds and cached element bounds shift,
        //    and window-relative screenshot coordinates stay valid.
        let moved = Rect { x: -1600.0, y: -1300.0, width: 800.0, height: 600.0 };
        mgr.rebind_window_after_set_frame(&lease_id, 99, moved);
        let snap = mgr.latest_snapshot(&lease_id).ok_or("snapshot missing")?;
        LeaseManager::check_window_bounds(snap, &moved).map_err(|v| v.reason)?;
        let shifted_el = snap.elements.get(&7).and_then(|e| e.bounds).ok_or("element bounds missing")?;
        assert_eq!(shifted_el, Rect { x: -1580.0, y: -1260.0, width: 80.0, height: 30.0 });
        let pt = LeaseManager::map_screenshot_point(snap, 50.0, 60.0).map_err(|v| v.reason)?;
        assert_eq!(pt, (-1550.0, -1240.0));

        // 2. Resize: bounds update so AX element refs keep working, cached element bounds clear,
        //    and raw pixel coordinates fail closed with WindowMoved until a fresh screenshot is taken.
        let resized = Rect { x: -1600.0, y: -1300.0, width: 1000.0, height: 700.0 };
        mgr.rebind_window_after_set_frame(&lease_id, 99, resized);
        let snap = mgr.latest_snapshot(&lease_id).ok_or("snapshot missing")?;
        LeaseManager::check_window_bounds(snap, &resized).map_err(|v| v.reason)?;
        assert!(snap.elements.get(&7).and_then(|e| e.bounds).is_none(), "cached bounds must clear on resize");
        let Err(err) = LeaseManager::map_screenshot_point(snap, 50.0, 60.0) else {
            return Err("pixel click after resize must fail".to_string());
        };
        assert_eq!(err.code, RefusalCode::WindowMoved);

        // 3. External move without SetFrame still fails closed with WindowMoved.
        let external = Rect { x: 500.0, y: 500.0, width: 1000.0, height: 700.0 };
        let Err(ext_err) = LeaseManager::check_window_bounds(snap, &external) else {
            return Err("external move must fail".to_string());
        };
        assert_eq!(ext_err.code, RefusalCode::WindowMoved);
        Ok(())
    }

    #[test]
    fn renew_foreground_on_activity_extends_normal_lock_and_preserves_short_ttl() -> Result<(), String> {
        let mut mgr = LeaseManager::new();
        let app = test_app("com.example.fg", "FG", 5151);
        let lease_id = mgr
            .start_lease("sess-fg".into(), app, None, "fp".into(), DeliveryMode::Background, false)
            .map_err(|v| v.reason)?
            .lease
            .lease_id;
        let acquire = |mgr: &mut LeaseManager, reason: &str, ms| match mgr.acquire_foreground(&lease_id, reason.into(), ms) {
            Ok(ForegroundAcquisition::Acquired(lock)) => Ok(lock),
            Ok(_) => Err("expected Acquired".to_string()),
            Err(v) => Err(v.reason),
        };
        // Normal (>= 5 s) foreground lock stays unpublished while engaging, then renews once active.
        let lock = acquire(&mut mgr, "work", 60_000)?;
        let peer_id = mgr
            .start_lease("sess-fg".into(), test_app("com.example.peer", "Peer", 5152), None, "fp".into(), DeliveryMode::Background, false)
            .map_err(|v| v.reason)?
            .lease
            .lease_id;
        assert_eq!(mgr.foreground_lease_id(), None);
        assert!(mgr.is_foreground_engaging(&lease_id));
        assert!(mgr.renew_foreground_on_activity(&lease_id).is_none());
        assert_eq!(mgr.arm_fence(&lease_id, false).err().map(|v| v.code), Some(RefusalCode::ForegroundBusy));
        assert_eq!(mgr.arm_fence(&lease_id, true).err().map(|v| v.code), Some(RefusalCode::ForegroundBusy));
        for target in [&lease_id, &peer_id] {
            assert_eq!(mgr.acquire_foreground(target, "dup".into(), 60_000).err().map(|v| v.code), Some(RefusalCode::ForegroundBusy));
        }
        assert_eq!(mgr.activate_foreground(&lock.foreground_id), ForegroundCommit::Activated);
        assert_eq!(mgr.foreground_lease_id(), Some(lease_id.as_str()));
        std::thread::sleep(Duration::from_millis(10));
        let Some((_id, renewed_exp)) = mgr.renew_foreground_on_activity(&lease_id) else {
            return Err("expected foreground renewal for 60s lock".to_string());
        };
        assert!(renewed_exp > lock.expires_at);
        // Other lease IDs cannot renew someone else's foreground lock.
        assert!(mgr.renew_foreground_on_activity("other-lease").is_none());
        // Short (< 5 s) explicit TTL locks are never extended by activity; expired locks never activate.
        mgr.release_foreground(&lease_id);
        let short = acquire(&mut mgr, "short", 2_000)?;
        assert_eq!(mgr.activate_foreground(&short.foreground_id), ForegroundCommit::Activated);
        assert!(mgr.renew_foreground_on_activity(&lease_id).is_none());
        mgr.release_foreground(&lease_id);
        let exp = acquire(&mut mgr, "exp", 0)?;
        assert_eq!(mgr.activate_foreground(&exp.foreground_id), ForegroundCommit::Expired);
        assert!(mgr.foreground_lock().is_none());
        assert_eq!(mgr.activate_foreground(&exp.foreground_id), ForegroundCommit::Revoked);
        let fresh = acquire(&mut mgr, "again", 2_000)?;
        assert_ne!(fresh.foreground_id, exp.foreground_id);
        Ok(())
    }
}
