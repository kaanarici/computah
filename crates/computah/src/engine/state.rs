//! Shared `EngineInner` state, foreground watchdog lifecycle, and Escape abort handler.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Instant;

use crate::driver::SurfaceDriver;
use crate::lease::{LeaseManager, NonReplayableJournal};
use crate::protocol::AsyncEvent;

pub(super) type EventSink = Arc<dyn Fn(AsyncEvent) + Send + Sync>;
pub(super) type WatchdogCancel = Arc<(Mutex<bool>, Condvar)>;
/// The armed watchdog and the `foreground_id` it guards.
pub(super) type Watchdog = (String, WatchdogCancel);

pub(super) struct EngineInner {
    pub(super) driver: Arc<dyn SurfaceDriver>,
    pub(super) journal: Arc<dyn NonReplayableJournal>,
    pub(super) leases: Mutex<LeaseManager>,
    /// Serializes per-PID native lifecycle callbacks (`on_lease_started` / `on_app_unleased`) strictly
    /// outside `leases` so a stale unlease callback can never wipe a newly leased PID.
    pub(super) pid_lifecycle: Mutex<()>,
    pub(super) event_sink: Mutex<Option<EventSink>>,
    pub(super) extra_event_sinks: Mutex<Vec<(u64, EventSink)>>,
    pub(super) next_event_sink_id: AtomicU64,
    pub(super) pending_events: Mutex<Vec<AsyncEvent>>,
    pub(super) last_activity: Mutex<Instant>,
    pub(super) fg_watchdog: Mutex<Option<Watchdog>>,
    /// Set by `shutdown_all` so bounded waits (e.g. a background app launch) stop early.
    pub(super) shutting_down: AtomicBool,
}

impl Drop for EngineInner {
    fn drop(&mut self) {
        self.cancel_watchdog(None);
        let foreground = self.leases.get_mut().ok().and_then(LeaseManager::release_foreground_any);
        if let Some(fg) = foreground {
            self.driver.leave_foreground(&fg.foreground_id);
        }
    }
}

impl EngineInner {
    pub(super) fn touch_activity(&self) {
        if let Ok(mut guard) = self.last_activity.lock() {
            *guard = Instant::now();
        }
    }

    pub(super) fn emit_event(&self, event: AsyncEvent) {
        let primary = self.event_sink.lock().ok().and_then(|g| g.clone());
        let extras: Vec<EventSink> = self
            .extra_event_sinks
            .lock()
            .ok()
            .map(|g| g.iter().map(|(_, cb)| Arc::clone(cb)).collect())
            .unwrap_or_default();
        if primary.is_none() && extras.is_empty() {
            if let Ok(mut pending) = self.pending_events.lock() {
                pending.push(event);
            }
            return;
        }
        if let Some(cb) = primary {
            cb(event.clone());
        }
        for cb in extras {
            cb(event.clone());
        }
    }

    pub(super) fn add_event_sink(&self, sink: EventSink) -> u64 {
        let id = self.next_event_sink_id.fetch_add(1, Ordering::Relaxed) + 1;
        if let Ok(mut guard) = self.extra_event_sinks.lock() {
            guard.push((id, sink));
        }
        id
    }

    pub(super) fn remove_event_sink(&self, id: u64) {
        if let Ok(mut guard) = self.extra_event_sinks.lock() {
            guard.retain(|(existing, _)| *existing != id);
        }
    }

    /// Cancel the watchdog guarding `foreground_id` (any watchdog when `None`); a release for an
    /// older reservation never cancels a newer reservation's watchdog.
    pub(super) fn cancel_watchdog(&self, foreground_id: Option<&str>) {
        let taken = self.fg_watchdog.lock().ok().and_then(|mut guard| {
            let matches = guard.as_ref().is_some_and(|(id, _)| foreground_id.is_none_or(|want| want == id));
            if matches { guard.take() } else { None }
        });
        if let Some((_, cancel)) = taken {
            if let Ok(mut done) = cancel.0.lock() {
                *done = true;
            }
            cancel.1.notify_all();
        }
    }

    /// Arm the watchdog for `foreground_id` to fire at its absolute reservation `expires_at`.
    /// Callers hold the lease lock with `foreground_id` live, so any other watchdog is stale.
    pub(super) fn arm_watchdog(self: &Arc<Self>, foreground_id: String, expires_at: Instant) {
        self.cancel_watchdog(None);
        let cancel: WatchdogCancel = Arc::new((Mutex::new(false), Condvar::new()));
        if let Ok(mut guard) = self.fg_watchdog.lock() {
            *guard = Some((foreground_id.clone(), Arc::clone(&cancel)));
        }
        let weak = Arc::downgrade(self);
        drop(thread::Builder::new().name("computah-fg-watchdog".to_string()).spawn(move || {
            let (lock, cvar) = &*cancel;
            let Ok(guard) = lock.lock() else {
                return;
            };
            let remaining = expires_at.saturating_duration_since(Instant::now());
            let Ok((done, _)) = cvar.wait_timeout_while(guard, remaining, |cancelled| !*cancelled) else {
                return;
            };
            let was_cancelled = *done;
            drop(done);
            if !was_cancelled && let Some(engine) = weak.upgrade() {
                let _ = engine.expire_foreground(&foreground_id, "foreground_timeout");
            }
        }));
    }

    pub(super) fn expire_foreground(&self, foreground_id: &str, reason: &str) -> bool {
        let released = match self.leases.lock() {
            Ok(mut guard) => guard.release_foreground_matching(foreground_id),
            Err(_) => None,
        };
        if let Some(lock) = released {
            self.cancel_watchdog(Some(&lock.foreground_id));
            self.driver.leave_foreground(&lock.foreground_id);
            self.emit_event(AsyncEvent::ForegroundEnded {
                lease_id: lock.lease_id,
                foreground_id: lock.foreground_id,
                reason: reason.to_string(),
            });
            return true;
        }
        false
    }

    /// Abort exactly the reservation `foreground_id` whose lock saw Escape, and user-stop the lease
    /// that owns (or, if it already ended, owned) it; another lease's reservation is never touched.
    /// Returns the stopped lease ID, if any.
    pub(super) fn handle_escape_abort(&self, foreground_id: &str) -> Option<String> {
        let (fg_lock, owner, mut stop_outcome) = {
            let Ok(mut guard) = self.leases.lock() else {
                return None;
            };
            let owner = guard.foreground_owner(foreground_id)?.to_string();
            let fg_lock = guard.release_foreground_matching(foreground_id);
            let outcome = guard.stop_lease(&owner, true);
            (fg_lock, owner, outcome)
        };
        // Stopping the owner also ends any newer reservation it holds: tear that native lock down too.
        if let Some(fg_lock) = fg_lock.or_else(|| stop_outcome.released_foreground.take()) {
            self.cancel_watchdog(Some(&fg_lock.foreground_id));
            self.driver.leave_foreground(&fg_lock.foreground_id);
            self.emit_event(AsyncEvent::ForegroundEnded {
                lease_id: fg_lock.lease_id,
                foreground_id: fg_lock.foreground_id,
                reason: "escape_pressed".to_string(),
            });
        }
        if !stop_outcome.stopped {
            return None;
        }
        self.driver.on_lease_stopped(&owner);
        for snap_id in stop_outcome.evicted_snapshots {
            self.driver.release_snapshot(&snap_id);
        }
        if let Some(pid) = stop_outcome.unleased_pid {
            self.reconcile_unleased_pid(pid);
        }
        self.emit_event(AsyncEvent::LeaseStopped { lease_id: owner.clone(), reason: "escape_pressed".to_string() });
        Some(owner)
    }

    /// Stop a lease when the OS reports window sharing was stopped by the user (e.g. macOS `-3817`).
    pub(super) fn handle_sharing_stopped(&self, lease_id: &str, reason: &str) {
        let outcome = {
            let Ok(mut guard) = self.leases.lock() else {
                return;
            };
            guard.stop_lease(lease_id, true)
        };
        if !outcome.stopped {
            return;
        }
        self.driver.on_lease_stopped(lease_id);
        if let Some(fg) = outcome.released_foreground {
            self.cancel_watchdog(Some(&fg.foreground_id));
            self.driver.leave_foreground(&fg.foreground_id);
            self.emit_event(AsyncEvent::ForegroundEnded {
                lease_id: fg.lease_id,
                foreground_id: fg.foreground_id,
                reason: reason.to_string(),
            });
        }
        for snap_id in outcome.evicted_snapshots {
            self.driver.release_snapshot(&snap_id);
        }
        if let Some(pid) = outcome.unleased_pid {
            self.reconcile_unleased_pid(pid);
        }
        self.emit_event(AsyncEvent::LeaseStopped { lease_id: lease_id.to_string(), reason: reason.to_string() });
    }

    /// Run `on_app_unleased(pid)` only after confirming under `pid_lifecycle` that no newer lease
    /// re-acquired `pid` after the lease lock was released.
    pub(super) fn reconcile_unleased_pid(&self, pid: u32) {
        let _lifecycle = self.pid_lifecycle.lock().unwrap_or_else(|err| err.into_inner());
        let still_leased = self.leases.lock().is_ok_and(|g| g.has_active_lease_for_pid(pid));
        if !still_leased {
            self.driver.on_app_unleased(pid);
        }
    }

    pub(super) fn check_expired_foreground_now(&self) {
        let expired_id = self.leases.lock().ok().and_then(|guard| {
            guard
                .foreground_lock()
                .and_then(|lock| (Instant::now() >= lock.expires_at).then(|| lock.foreground_id.clone()))
        });
        if let Some(fg_id) = expired_id {
            let _ = self.expire_foreground(&fg_id, "foreground_timeout");
        }
    }
}
