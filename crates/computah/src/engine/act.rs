//! `ComputerEngine::act`: snapshot-pinned validation, write-ahead marker, fenced dispatch, receipt.

use std::time::Instant;

use crate::driver::ActionContext;
use crate::lease::LeaseManager;
use crate::policy::blocked_app_info_reason;
use crate::protocol::{ActRequest, DeliveryMode, ObserveRequest, ObserveSurface};
use crate::receipt::{ActionEffect, ActionReceipt, RefusalCode};

use super::ComputerEngine;
use super::validate::{action_label, elapsed_ms, refuse, validate_action_targets};

impl ComputerEngine {
    pub fn act(&self, req: &ActRequest) -> ActionReceipt {
        self.inner.touch_activity();
        let started = Instant::now();
        let req_mode = req.delivery_mode.unwrap_or(DeliveryMode::Background);

        self.inner.check_expired_foreground_now();

        // Escape is attributed to the reservation whose lock saw it, never to whichever lease acts next.
        if let Some(fg_id) = self.inner.driver.take_escape_triggered()
            && self.inner.handle_escape_abort(&fg_id).as_deref() == Some(req.lease_id.as_str())
        {
            return refuse(req, 0, req_mode, RefusalCode::LeaseRevoked, "user pressed Escape", started, None);
        }

        let (lease, snapshot, fg_holder, renewed_fg) = match self.inner.leases.lock() {
            Ok(mut guard) => match guard.validate_snapshot(
                &req.lease_id,
                &req.snapshot_id,
                req.generation,
                req.permission_fingerprint.as_deref(),
            ) {
                Ok((l, s)) => {
                    let lease = l.clone();
                    let fg_holder = guard.foreground_lease_id().map(ToString::to_string);
                    let renewed = guard.renew_foreground_on_activity(&lease.lease_id);
                    (lease, s, fg_holder, renewed)
                }
                Err(v) => return refuse(req, 0, req_mode, v.code, v.reason, started, None),
            },
            Err(_) => {
                return refuse(req, 0, req_mode, RefusalCode::LeaseRevoked, "lease lock poisoned", started, None);
            }
        };
        if let Some((fg_id, expires_at)) = renewed_fg {
            self.inner.arm_watchdog(fg_id, expires_at);
        }

        let mode = req.delivery_mode.unwrap_or(lease.delivery_mode);
        if mode == DeliveryMode::Foreground && fg_holder.as_deref() != Some(lease.lease_id.as_str()) {
            return refuse(
                req,
                lease.generation,
                mode,
                RefusalCode::ForegroundBusy,
                "foreground delivery requires an explicit foreground lock first",
                started,
                None,
            );
        }

        if let Some(reason) = blocked_app_info_reason(&lease.app) {
            return refuse(
                req,
                lease.generation,
                mode,
                RefusalCode::BlockedApp,
                format!("application {} is blocked: {reason}", lease.app.app_id),
                started,
                None,
            );
        }
        let (screen_locked, secure_input_active) = self.inner.driver.session_security();
        if screen_locked {
            return refuse(req, lease.generation, mode, RefusalCode::ScreenLocked, "screen is locked", started, None);
        }
        if secure_input_active {
            return refuse(
                req,
                lease.generation,
                mode,
                RefusalCode::SecureInput,
                "OS Secure Event Input is active; input refused",
                started,
                None,
            );
        }
        if let Err(code) = self.inner.driver.verify_app_identity(&lease.app) {
            return refuse(
                req,
                lease.generation,
                mode,
                code,
                "application code identity changed since lease started",
                started,
                None,
            );
        }

        let resolved = match self.inner.leases.lock() {
            Ok(guard) => match validate_action_targets(
                &guard,
                &snapshot,
                &req.kind,
                mode,
                !matches!(self.inner.driver.platform_name(), "windows" | "linux"),
            ) {
                Ok(res) => res,
                Err(v) => return refuse(req, lease.generation, mode, v.code, v.reason, started, None),
            },
            Err(_) => {
                return refuse(
                    req,
                    lease.generation,
                    mode,
                    RefusalCode::LeaseRevoked,
                    "lease lock poisoned",
                    started,
                    None,
                );
            }
        };

        if !(snapshot.surface == ObserveSurface::Menubar && snapshot.window_id == 0) {
            match self.inner.driver.window_bounds(lease.app.pid, snapshot.window_id) {
                Ok(Some(live_bounds)) => {
                    if !matches!(req.kind, crate::protocol::ActionKind::WindowOp { .. })
                        && let Err(v) = LeaseManager::check_window_bounds(&snapshot, &live_bounds)
                    {
                        return refuse(req, lease.generation, mode, v.code, v.reason, started, None);
                    }
                }
                Ok(None) => {
                    return refuse(
                        req,
                        lease.generation,
                        mode,
                        RefusalCode::WindowMoved,
                        format!("window {} is no longer present", snapshot.window_id),
                        started,
                        None,
                    );
                }
                Err(err) => {
                    return refuse(
                        req,
                        lease.generation,
                        mode,
                        err.refusal.unwrap_or(RefusalCode::WindowMoved),
                        err.message,
                        started,
                        None,
                    );
                }
            }
        }

        if self.inner.driver.human_interacted_since(lease.app.pid, snapshot.window_id, snapshot.observed_at_ms) {
            // Only auto-refresh Window snapshots; transient surfaces (Sheet/Popover/Alert/Menu/Menubar/Focused)
            // must never trigger a default Window observe that could rebind lease.window_id or the indicator.
            let fresh = if snapshot.surface == ObserveSurface::Window {
                self.observe(&ObserveRequest {
                    lease_id: lease.lease_id.clone(),
                    generation: Some(lease.generation),
                    permission_fingerprint: Some(lease.permission_fingerprint.clone()),
                    window_id: Some(snapshot.window_id),
                    surface: snapshot.surface,
                    ..ObserveRequest::default()
                })
                .ok()
                .map(Box::new)
            } else {
                None
            };
            return refuse(
                req,
                lease.generation,
                mode,
                RefusalCode::UserActive,
                format!("human interacted with {} after last observe; input aborted", lease.app.name),
                started,
                fresh,
            );
        }

        // Arm the in-flight fence under the lease lock: a stop, replacement, Escape, `-3817`, or
        // foreground release from here on trips it and the driver stops posting native input.
        let fence = match self.inner.leases.lock() {
            Ok(mut guard) => match guard.arm_fence(&lease.lease_id, mode == DeliveryMode::Foreground) {
                Ok(fence) => fence,
                Err(v) => return refuse(req, lease.generation, mode, v.code, v.reason, started, None),
            },
            Err(_) => {
                return refuse(
                    req,
                    lease.generation,
                    mode,
                    RefusalCode::LeaseRevoked,
                    "lease lock poisoned",
                    started,
                    None,
                );
            }
        };
        let ctx = ActionContext {
            lease: &lease,
            snapshot: &snapshot,
            delivery_mode: mode,
            kind: &req.kind,
            resolved_element: resolved.element,
            resolved_point: resolved.point,
            secondary_element: resolved.secondary_element,
            secondary_point: resolved.secondary_point,
            fence: &fence,
        };
        if let Err(err) = self.inner.driver.preflight_action(&ctx) {
            return refuse(
                req,
                lease.generation,
                mode,
                err.refusal.unwrap_or(RefusalCode::InvalidAction),
                err.message,
                started,
                None,
            );
        }

        let marker = match self.inner.leases.lock() {
            Ok(guard) => guard.build_non_replayable_marker(
                &lease,
                &snapshot.snapshot_id,
                req.tool_call_id.as_deref(),
                action_label(&req.kind),
            ),
            Err(_) => {
                return refuse(
                    req,
                    lease.generation,
                    mode,
                    RefusalCode::NonReplayableWriteFailed,
                    "failed to allocate non-replayable marker",
                    started,
                    None,
                );
            }
        };
        if let Err(err) = self.inner.journal.persist(&marker) {
            return refuse(
                req,
                lease.generation,
                mode,
                RefusalCode::NonReplayableWriteFailed,
                format!("native input refused: non-replayable marker write failed ({err})"),
                started,
                None,
            );
        }

        let mut effect = self.inner.driver.perform_action(&ctx);
        if fence.is_revoked() && effect.refusal_code().is_none() {
            effect = ActionEffect::refused(
                RefusalCode::LeaseRevoked,
                "lease or foreground lock was revoked during dispatch; input may be partially delivered, do not replay",
            );
        } else if effect.refusal_code().is_none()
            && matches!(
                req.kind,
                crate::protocol::ActionKind::WindowOp {
                    operation: crate::protocol::WindowOperation::SetFrame { .. }
                }
            )
            && let Ok(Some(new_bounds)) = self.inner.driver.window_bounds(lease.app.pid, snapshot.window_id)
            && let Ok(mut guard) = self.inner.leases.lock()
        {
            guard.rebind_window_after_set_frame(&lease.lease_id, snapshot.window_id, new_bounds);
        }

        ActionReceipt {
            snapshot_id: snapshot.snapshot_id.clone(),
            lease_id: lease.lease_id,
            generation: lease.generation,
            delivery_mode: mode,
            effect,
            non_replayable_id: Some(marker.marker_id),
            elapsed_ms: elapsed_ms(started),
            fresh_observe: None,
        }
    }
}
