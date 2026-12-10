use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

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

/// Write-ahead marker persisted *before* any irreversible OS input is dispatched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NonReplayableMarker {
    pub marker_id: String,
    pub lease_id: String,
    pub generation: u64,
    pub snapshot_id: String,
    pub tool_call_id: String,
    pub action_summary: String,
    pub persisted_at_ms: u64,
}

/// Persistence interface for pre-input `non_replayable` markers.
pub trait NonReplayableJournal: Send + Sync {
    fn persist(&self, marker: &NonReplayableMarker) -> Result<(), String>;
}

const JOURNAL_SEGMENT_BYTES: usize = 512 * 1024;
const JOURNAL_SEGMENT_COUNT: usize = 4;
type SegmentStamp = (u64, usize);

/// Synced write-ahead log with a bounded replay horizon. IDs remain reserved while their
/// segment is retained. A fixed file lock serializes rotation and append across helpers.
#[derive(Debug, Clone)]
pub struct AtomicFileJournal {
    dir: PathBuf,
    index: Arc<Mutex<Option<JournalIndex>>>,
}

#[derive(Debug, Default)]
struct JournalIndex {
    segments: Vec<JournalSegment>,
    ids: HashSet<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct JournalSegment {
    seq: u64,
    len: usize,
    committed: usize,
}

impl AtomicFileJournal {
    #[must_use]
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, index: Arc::default() }
    }

    fn persist_frame(&self, marker_id: &str, frame: &[u8]) -> io::Result<()> {
        if !self.dir.is_dir() {
            fs::create_dir_all(&self.dir)?;
            if let Some(parent) = self.dir.parent() {
                sync_journal_dir(if parent.as_os_str().is_empty() { Path::new(".") } else { parent })?;
            }
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.dir.join("journal.lock"))?;
        lock.lock()?;

        let mut cache = self.index.lock().map_err(|_| io::Error::other("journal lock poisoned"))?;
        let (segments, legacy) = self.scan_directory()?;
        let mut index = match cache.take() {
            Some(index) if index.segments.iter().map(|s| (s.seq, s.len)).eq(segments.iter().copied()) => index,
            _ => {
                sync_journal_dir(&self.dir)?;
                self.load_index(segments)?
            }
        };

        if index.ids.contains(marker_id)
            || legacy.iter().any(|path| path.file_stem().is_some_and(|name| name == marker_id))
        {
            *cache = Some(index);
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("non-replayable marker {marker_id} already exists"),
            ));
        }

        if !legacy.is_empty() {
            index = self.migrate_legacy(index, legacy)?;
        }
        if let Some(current) = index.segments.last_mut()
            && current.committed + frame.len() <= JOURNAL_SEGMENT_BYTES
        {
            let path = self.segment_path(current.seq);
            if current.committed != current.len {
                // A crash can leave a prefix of the last append. Never append past that prefix.
                OpenOptions::new().write(true).open(&path)?.set_len(current.committed as u64)?;
            }
            let mut file = OpenOptions::new().append(true).open(path)?;
            file.write_all(frame)?;
            file.sync_all()?;
            current.committed += frame.len();
            current.len = current.committed;
            index.ids.insert(marker_id.to_string());
            *cache = Some(index);
        } else {
            self.rotate(&mut index.segments, frame)?;
            // Rotation may evict IDs, so reload the bounded index before the next append.
        }
        Ok(())
    }

    fn segment_path(&self, seq: u64) -> PathBuf {
        self.dir.join(format!("journal-{seq:020}.jsonl"))
    }

    fn scan_directory(&self) -> io::Result<(Vec<SegmentStamp>, Vec<PathBuf>)> {
        let mut segments = Vec::new();
        let mut legacy = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if let Some(seq) = name
                .strip_prefix("journal-")
                .and_then(|s| s.strip_suffix(".jsonl"))
                .filter(|s| s.len() == 20)
                .and_then(|s| s.parse::<u64>().ok())
            {
                let len = entry.metadata()?.len();
                if len > JOURNAL_SEGMENT_BYTES as u64 {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "oversized journal segment"));
                }
                segments.push((seq, len as usize));
            } else if name.ends_with(".json") {
                legacy.push(entry.path());
            } else if name == ".journal-pending" || (name.starts_with(".nr-") && name.ends_with(".tmp")) {
                fs::remove_file(entry.path())?;
            }
        }
        segments.sort_unstable();
        Ok((segments, legacy))
    }

    fn load_index(&self, segments: Vec<SegmentStamp>) -> io::Result<JournalIndex> {
        let mut index = JournalIndex::default();
        for (seq, len) in segments {
            let bytes = fs::read(self.segment_path(seq))?;
            let committed = bytes.iter().rposition(|byte| *byte == b'\n').map_or(0, |i| i + 1);
            for line in bytes[..committed].split_inclusive(|byte| *byte == b'\n') {
                let marker: NonReplayableMarker = serde_json::from_slice(line)?;
                index.ids.insert(marker.marker_id);
            }
            index.segments.push(JournalSegment { seq, len, committed });
        }
        Ok(index)
    }

    fn migrate_legacy(&self, mut index: JournalIndex, legacy: Vec<PathBuf>) -> io::Result<JournalIndex> {
        let mut files = legacy
            .into_iter()
            .map(|path| {
                let metadata = fs::metadata(&path)?;
                Ok((metadata.modified()?, path, metadata.len()))
            })
            .collect::<io::Result<Vec<_>>>()?;
        files.sort_unstable();

        // Carry forward the newest segment's worth of legacy records. If a crash left the
        // migration partially cleaned up, skip IDs already synced in the published segment.
        let mut migrated_segments: Vec<Vec<u8>> = Vec::new();
        let mut retired = Vec::new();
        let mut current_batch: Vec<u8> = Vec::new();
        let max_legacy_bytes = JOURNAL_SEGMENT_BYTES * JOURNAL_SEGMENT_COUNT;
        let mut kept_bytes = 0usize;
        for (_, path, len) in files.into_iter().rev() {
            if len > (2 * crate::protocol::MAX_NDJSON_LINE_BYTES) as u64 {
                continue;
            }
            let Ok(marker) = serde_json::from_slice::<NonReplayableMarker>(&fs::read(&path)?) else {
                continue;
            };
            if path.file_stem().is_none_or(|name| name != marker.marker_id.as_str()) {
                continue;
            }
            retired.push(path);
            if let Ok(frame) = journal_frame(&marker)
                && !index.ids.contains(&marker.marker_id)
                && kept_bytes + frame.len() <= max_legacy_bytes
            {
                kept_bytes += frame.len();
                if !current_batch.is_empty() && current_batch.len() + frame.len() > JOURNAL_SEGMENT_BYTES {
                    migrated_segments.push(std::mem::take(&mut current_batch));
                }
                current_batch.extend_from_slice(&frame);
            }
        }
        if !current_batch.is_empty() {
            migrated_segments.push(current_batch);
        }
        // Publish oldest-to-newest so retention keeps the newest legacy markers if truncated.
        for batch in migrated_segments.into_iter().rev() {
            self.rotate(&mut index.segments, &batch)?;
        }
        if !index.segments.is_empty() {
            index = self.load_index(index.segments.iter().map(|s| (s.seq, s.len)).collect())?;
        }
        if !retired.is_empty() {
            for path in retired {
                fs::remove_file(path)?;
            }
            sync_journal_dir(&self.dir)?;
        }
        Ok(index)
    }

    fn rotate(&self, segments: &mut Vec<JournalSegment>, frame: &[u8]) -> io::Result<()> {
        let seq = match segments.last() {
            Some(segment) => {
                segment.seq.checked_add(1).ok_or_else(|| io::Error::other("journal sequence exhausted"))?
            }
            None => 1,
        };
        let pending = self.dir.join(".journal-pending");
        let mut file = OpenOptions::new().create_new(true).write(true).open(&pending)?;
        file.write_all(frame)?;
        file.sync_all()?;
        drop(file);

        // Publish and sync the replacement segment BEFORE pruning older segments so a crash or
        // failed rename never shrinks committed history without committing its replacement.
        fs::rename(&pending, self.segment_path(seq))?;
        sync_journal_dir(&self.dir)?;
        segments.push(JournalSegment { seq, len: frame.len(), committed: frame.len() });

        let mut pruned = false;
        while segments.len() > JOURNAL_SEGMENT_COUNT {
            fs::remove_file(self.segment_path(segments.remove(0).seq))?;
            pruned = true;
        }
        if pruned {
            sync_journal_dir(&self.dir)?;
        }
        Ok(())
    }
}

fn journal_frame(marker: &NonReplayableMarker) -> io::Result<Vec<u8>> {
    let mut frame = serde_json::to_vec(marker)?;
    frame.push(b'\n');
    if frame.len() > JOURNAL_SEGMENT_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "non-replayable marker exceeds journal segment limit"));
    }
    Ok(frame)
}

fn sync_journal_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    fs::File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

impl NonReplayableJournal for AtomicFileJournal {
    fn persist(&self, marker: &NonReplayableMarker) -> Result<(), String> {
        journal_frame(marker)
            .and_then(|frame| self.persist_frame(&marker.marker_id, &frame))
            .map_err(|err| format!("failed to persist non-replayable marker: {err}"))
    }
}

/// In-memory journal suitable for ephemeral helper sessions without disk persistence.
#[derive(Debug, Default)]
pub struct MemoryJournal {
    records: std::sync::Mutex<Vec<NonReplayableMarker>>,
}

impl MemoryJournal {
    #[must_use]
    pub fn snapshot(&self) -> Vec<NonReplayableMarker> {
        self.records.lock().map(|guard| guard.clone()).unwrap_or_default()
    }
}

impl NonReplayableJournal for MemoryJournal {
    fn persist(&self, marker: &NonReplayableMarker) -> Result<(), String> {
        let mut guard = self.records.lock().map_err(|_| "journal lock poisoned".to_string())?;
        guard.push(marker.clone());
        Ok(())
    }
}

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

/// Active machine-wide foreground screen lock.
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
    foreground: Option<ForegroundLock>,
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
        self.foreground.as_ref()
    }

    #[must_use]
    pub fn foreground_lease_id(&self) -> Option<&str> {
        self.foreground.as_ref().map(|f| f.lease_id.as_str())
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

    /// Acquire exclusive machine-wide foreground control for `lease_id`.
    /// - Idempotent when `lease_id` already holds the live foreground lock: renews its expiry in place.
    /// - Cleanly hands off when another lease in the same session holds the live foreground lock.
    /// - Refuses with `ForegroundBusy` when a different session holds the foreground lock.
    pub fn acquire_foreground(
        &mut self,
        lease_id: &str,
        reason: String,
        max_duration_ms: u64,
    ) -> Result<ForegroundAcquisition, LeaseViolation> {
        let requester_session = self.validate_lease(lease_id, None, None)?.session_id.clone();
        let mut handed_off_from: Option<ForegroundLock> = None;
        if let Some(existing) = &mut self.foreground {
            if existing.lease_id == lease_id {
                existing.reason = reason;
                existing.max_duration_ms = max_duration_ms;
                existing.expires_at = Instant::now() + Duration::from_millis(max_duration_ms);
                let renewed = existing.clone();
                if let Some(lease) = self.leases.get_mut(lease_id) {
                    lease.delivery_mode = DeliveryMode::Foreground;
                }
                return Ok(ForegroundAcquisition::AlreadyHeld(renewed));
            }
            let same_session =
                self.leases.get(&existing.lease_id).is_some_and(|holder| holder.session_id == requester_session);
            if same_session {
                handed_off_from = self.release_foreground_any();
            } else {
                return Err(LeaseViolation::new(
                    RefusalCode::ForegroundBusy,
                    format!(
                        "foreground control is already held by lease {} as {} ({})",
                        existing.lease_id, existing.foreground_id, existing.reason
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
        if let Some(lease) = self.leases.get_mut(lease_id) {
            lease.delivery_mode = DeliveryMode::Foreground;
        }
        self.foreground = Some(lock.clone());
        match handed_off_from {
            Some(previous) => Ok(ForegroundAcquisition::HandedOff { previous, current: lock }),
            None => Ok(ForegroundAcquisition::Acquired(lock)),
        }
    }

    /// Renew an active foreground lock's inactivity deadline when its owning lease performs an
    /// observe/act call, so long foreground workflows never silently drop back to background mode
    /// while the agent is actively driving the app. Explicit short TTLs (`< 5 s`, used by timeout
    /// tests and bounded reservations) are left untouched.
    pub fn renew_foreground_on_activity(&mut self, lease_id: &str) -> Option<(String, Instant)> {
        let existing = self.foreground.as_mut()?;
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
        let matches = self.foreground.as_ref().is_some_and(|lock| lease_id.is_empty() || lock.lease_id == lease_id);
        if !matches {
            return None;
        }
        self.release_foreground_any()
    }

    /// Release whichever lease currently holds foreground control.
    pub fn release_foreground_any(&mut self) -> Option<ForegroundLock> {
        let lock = self.take_foreground()?;
        if let Some(lease) = self.leases.get_mut(&lock.lease_id) {
            lease.delivery_mode = DeliveryMode::Background;
        }
        Some(lock)
    }

    /// End the reservation: remember its owner, then trip every fence armed under it.
    fn take_foreground(&mut self) -> Option<ForegroundLock> {
        let lock = self.foreground.take()?;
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
        let live = self.foreground.as_ref().filter(|lock| lock.foreground_id == foreground_id);
        live.map(|lock| lock.lease_id.as_str()).or_else(|| {
            self.ended_foregrounds.iter().find(|(id, _)| id == foreground_id).map(|(_, lease)| lease.as_str())
        })
    }

    /// True while `foreground_id` is still the live foreground reservation.
    #[must_use]
    pub fn foreground_is_live(&self, foreground_id: &str) -> bool {
        self.foreground.as_ref().is_some_and(|lock| lock.foreground_id == foreground_id)
    }

    /// Arm an in-flight revocation fence for one `act` on `lease_id`. Foreground fences also trip
    /// when the foreground reservation held by `lease_id` right now is released.
    pub fn arm_fence(&mut self, lease_id: &str, foreground: bool) -> Result<RevocationFence, LeaseViolation> {
        self.validate_lease(lease_id, None, None)?;
        let fg_id = if foreground {
            match &self.foreground {
                Some(lock) if lock.lease_id == lease_id => Some(lock.foreground_id.clone()),
                _ => {
                    return Err(LeaseViolation::new(
                        RefusalCode::ForegroundBusy,
                        "foreground lock was released before dispatch",
                    ));
                }
            }
        } else {
            // Even a background override by the foreground owner attaches to its Escape latch.
            self.foreground.as_ref().filter(|lock| lock.lease_id == lease_id).map(|lock| lock.foreground_id.clone())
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
        let matches = self.foreground.as_ref().is_some_and(|lock| lock.foreground_id == foreground_id);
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

    /// Allocate a monotonic write-ahead non-replayable marker.
    #[must_use]
    pub fn build_non_replayable_marker(
        &self,
        lease: &LeaseRecord,
        snapshot_id: &str,
        tool_call_id: Option<&str>,
        action_summary: &str,
    ) -> NonReplayableMarker {
        let seq = self.next_marker_seq.fetch_add(1, Ordering::Relaxed);
        NonReplayableMarker {
            marker_id: format!("nr-{}-g{}-{seq}", lease.lease_id, lease.generation),
            lease_id: lease.lease_id.clone(),
            generation: lease.generation,
            snapshot_id: snapshot_id.to_string(),
            tool_call_id: tool_call_id.unwrap_or("unspecified").to_string(),
            action_summary: action_summary.to_string(),
            persisted_at_ms: now_epoch_ms(),
        }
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
        let released_fg = if self.foreground.as_ref().is_some_and(|lock| lock.lease_id == lease_id) {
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

    struct TempJournal(PathBuf);

    impl Drop for TempJournal {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.0));
        }
    }

    #[test]
    fn reopened_journal_migrates_legacy_and_discards_only_uncommitted_tail() -> Result<(), String> {
        let dir = TempJournal(std::env::temp_dir().join(format!("computah-journal-test-{}", generate_boot_id())));
        fs::create_dir(&dir.0).map_err(|e| e.to_string())?;
        let mut marker = NonReplayableMarker {
            marker_id: "legacy".into(),
            lease_id: "lease-test".into(),
            generation: 1,
            snapshot_id: "snap-test".into(),
            tool_call_id: "call-test".into(),
            action_summary: "paste".into(),
            persisted_at_ms: 1,
        };
        let legacy_path = dir.0.join("legacy.json");
        let unrelated = dir.0.join("settings.json");
        fs::write(&unrelated, b"{}").map_err(|e| e.to_string())?;
        fs::write(&legacy_path, serde_json::to_vec(&marker).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;

        let journal = AtomicFileJournal::new(dir.0.clone());
        assert!(journal.persist(&marker).is_err());
        marker.marker_id = "before-restart".into();
        journal.persist(&marker)?;
        assert!(!legacy_path.exists());
        assert!(unrelated.exists());
        let path = journal.segment_path(1);
        OpenOptions::new()
            .append(true)
            .open(&path)
            .and_then(|mut file| file.write_all(br#"{"marker_id":"interrupted"#).and_then(|()| file.sync_all()))
            .map_err(|e| e.to_string())?;
        fs::write(dir.0.join(".journal-pending"), b"incomplete rotation").map_err(|e| e.to_string())?;

        let reopened = AtomicFileJournal::new(dir.0.clone());
        assert!(reopened.persist(&marker).is_err());
        marker.marker_id = "legacy".into();
        assert!(reopened.persist(&marker).is_err());
        marker.marker_id = "after-restart".into();
        reopened.persist(&marker)?;
        let bytes = fs::read(path).map_err(|e| e.to_string())?;
        let ids = bytes
            .split_inclusive(|&byte| byte == b'\n')
            .map(|line| serde_json::from_slice::<NonReplayableMarker>(line).map(|marker| marker.marker_id))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        assert_eq!(ids, ["legacy", "before-restart", "after-restart"]);
        assert!(!dir.0.join(".journal-pending").exists());
        assert!(journal.persist(&marker).is_err(), "an already-open journal must see other writers");
        Ok(())
    }

    #[test]
    fn journal_retention_is_bounded_and_durable_across_reopen() -> Result<(), String> {
        let dir = TempJournal(std::env::temp_dir().join(format!("computah-journal-test-{}", generate_boot_id())));
        let journal = AtomicFileJournal::new(dir.0.clone());
        let mut marker = NonReplayableMarker {
            marker_id: String::new(),
            lease_id: "lease-test".into(),
            generation: 1,
            snapshot_id: "snap-test".into(),
            tool_call_id: "call-test".into(),
            action_summary: "paste".repeat(300),
            persisted_at_ms: 1,
        };
        for i in 0..2505 {
            marker.marker_id = format!("marker-{i}");
            journal.persist(&marker)?;
        }
        assert!(journal.persist(&marker).is_err());
        let reopened = AtomicFileJournal::new(dir.0.clone());
        assert!(reopened.persist(&marker).is_err());

        let mut files = 0;
        let mut bytes = 0;
        for entry in fs::read_dir(&dir.0).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            files += 1;
            bytes += entry.metadata().map_err(|e| e.to_string())?.len();
            if entry.path().extension().is_some_and(|ext| ext == "jsonl") {
                let payload = fs::read(entry.path()).map_err(|e| e.to_string())?;
                assert!(payload.ends_with(b"\n"));
                for line in payload.split_inclusive(|byte| *byte == b'\n') {
                    let saved: NonReplayableMarker = serde_json::from_slice(line).map_err(|e| e.to_string())?;
                    assert!(saved.marker_id.starts_with("marker-"));
                }
            }
        }
        assert_eq!(files, JOURNAL_SEGMENT_COUNT + 1, "rotated segments plus lock file");
        assert!(bytes <= (JOURNAL_SEGMENT_COUNT * JOURNAL_SEGMENT_BYTES) as u64, "retained {bytes} bytes");
        Ok(())
    }

    #[test]
    fn rebind_window_after_set_frame_handles_translation_and_resize_safely() -> Result<(), String> {
        let mut mgr = LeaseManager::new();
        let app = crate::protocol::AppInfo {
            app_id: "com.example.app".to_string(),
            name: "Example".to_string(),
            pid: 4242,
            bundle_path: None,
            code_identity: None,
            active: false,
            hidden: false,
        };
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
        let app = AppInfo {
            app_id: "com.example.fg".to_string(),
            name: "FG".to_string(),
            pid: 5151,
            bundle_path: None,
            code_identity: None,
            active: false,
            hidden: false,
        };
        let lease_id = mgr
            .start_lease("sess-fg".into(), app, None, "fp".into(), DeliveryMode::Background, false)
            .map_err(|v| v.reason)?
            .lease
            .lease_id;
        // Normal (>= 5 s) foreground lock renews on activity.
        let acq = mgr.acquire_foreground(&lease_id, "work".into(), 60_000).map_err(|v| v.reason)?;
        let initial_exp = match acq {
            ForegroundAcquisition::Acquired(lock) => lock.expires_at,
            _ => return Err("expected Acquired".to_string()),
        };
        std::thread::sleep(Duration::from_millis(10));
        let Some((_id, renewed_exp)) = mgr.renew_foreground_on_activity(&lease_id) else {
            return Err("expected foreground renewal for 60s lock".to_string());
        };
        assert!(renewed_exp > initial_exp);
        // Other lease IDs cannot renew someone else's foreground lock.
        assert!(mgr.renew_foreground_on_activity("other-lease").is_none());
        // Short (< 5 s) explicit TTL locks are never extended by activity.
        mgr.release_foreground(&lease_id);
        let _ = mgr.acquire_foreground(&lease_id, "short".into(), 2_000).map_err(|v| v.reason)?;
        assert!(mgr.renew_foreground_on_activity(&lease_id).is_none());
        Ok(())
    }
}
