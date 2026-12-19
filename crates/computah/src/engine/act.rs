//! `ComputerEngine::act`: snapshot-pinned validation, write-ahead marker, fenced dispatch, receipt.

use std::time::Instant;

use crate::driver::ActionContext;
use crate::lease::LeaseManager;
use crate::policy::blocked_app_info_reason;
use crate::server::{ActionWatch, Watches};
use crate::protocol::{ActRequest, ActionKind, DeliveryMode, ObserveRequest, ObserveSurface};
use crate::receipt::{ActionEffect, ActionReceipt, RefusalCode};

use super::ComputerEngine;
use super::validate::{elapsed_ms, refuse, validate_action_targets};

impl ComputerEngine {
    pub fn act(&self, req: &ActRequest) -> ActionReceipt {
        self.act_watched(req, None)
    }

    pub(crate) fn act_watched(&self, req: &ActRequest, watches: Option<&Watches>) -> ActionReceipt {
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

        let (lease, snapshot, fg_holder, fg_engaging) = match self.inner.leases.lock() {
            Ok(mut guard) => match guard.validate_snapshot(
                &req.lease_id,
                &req.snapshot_id,
                req.generation,
                req.permission_fingerprint.as_deref(),
            ) {
                Ok((l, s)) => {
                    let lease = l.clone();
                    let fg_holder = guard.foreground_lease_id().map(ToString::to_string);
                    let fg_engaging = guard.is_foreground_engaging(&lease.lease_id);
                    guard.renew_foreground_on_activity(&lease.lease_id);
                    (lease, s, fg_holder, fg_engaging)
                }
                Err(v) => return refuse(req, 0, req_mode, v.code, v.reason, started, None),
            },
            Err(_) => {
                return refuse(req, 0, req_mode, RefusalCode::LeaseRevoked, "lease lock poisoned", started, None);
            }
        };
        let owns_foreground = fg_holder.as_deref() == Some(lease.lease_id.as_str());
        let mode = req.delivery_mode.unwrap_or(if owns_foreground { DeliveryMode::Foreground } else { lease.delivery_mode });
        let fail = |code, reason: String| refuse(req, lease.generation, mode, code, reason, started, None);
        if fg_engaging {
            return fail(RefusalCode::ForegroundBusy, "foreground lock is still engaging".to_string());
        }
        if mode == DeliveryMode::Foreground && !owns_foreground {
            return fail(
                RefusalCode::ForegroundBusy,
                "foreground delivery requires an explicit foreground lock first".to_string(),
            );
        }

        if let Some(reason) = blocked_app_info_reason(&lease.app) {
            return fail(RefusalCode::BlockedApp, format!("application {} is blocked: {reason}", lease.app.app_id));
        }
        let (screen_locked, secure_input_active) = self.inner.driver.session_security();
        if screen_locked {
            return fail(RefusalCode::ScreenLocked, "screen is locked".to_string());
        }
        if secure_input_active {
            return fail(RefusalCode::SecureInput, "OS Secure Event Input is active; input refused".to_string());
        }
        if let Err(code) = self.inner.driver.verify_app_identity(&lease.app) {
            return fail(code, "application code identity changed since lease started".to_string());
        }

        let mut resolved = match self.inner.leases.lock() {
            Ok(guard) => match validate_action_targets(
                &guard,
                &snapshot,
                &req.kind,
                mode,
                !matches!(self.inner.driver.platform_name(), "windows" | "linux"),
            ) {
                Ok(res) => res,
                Err(v) => return fail(v.code, v.reason),
            },
            Err(_) => return fail(RefusalCode::LeaseRevoked, "lease lock poisoned".to_string()),
        };

        // Subscribe before the final bounds, human-activity and dispatch checks, never
        // between the last preflight and input. A failed subscription grants no authority.
        let watch = (snapshot.window_id != 0 && self.inner.driver.supports_window_watch())
            .then(|| ActionWatch::arm(watches, &lease.lease_id, lease.app.pid, snapshot.window_id));

        let uses_point_target = (resolved.point.is_some() && resolved.element.is_none())
            || (resolved.secondary_point.is_some() && resolved.secondary_element.is_none());
        if !(snapshot.surface == ObserveSurface::Menubar && snapshot.window_id == 0) {
            match self.inner.driver.window_bounds(lease.app.pid, snapshot.window_id) {
                Ok(Some(live_bounds)) => {
                    if !matches!(req.kind, crate::protocol::ActionKind::WindowOp { .. }) {
                        if uses_point_target {
                            if let Err(v) = LeaseManager::check_window_bounds(&snapshot, &live_bounds) {
                                return fail(v.code, v.reason);
                            }
                        } else if LeaseManager::check_window_bounds(&snapshot, &live_bounds).is_err() {
                            let same_size = (live_bounds.width - snapshot.window_bounds.width).abs() <= 2.5
                                && (live_bounds.height - snapshot.window_bounds.height).abs() <= 2.5;
                            let translate = |pt: (f64, f64)| {
                                same_size.then(|| {
                                    (
                                        pt.0 + (live_bounds.x - snapshot.window_bounds.x),
                                        pt.1 + (live_bounds.y - snapshot.window_bounds.y),
                                    )
                                })
                            };
                            resolved.point = resolved.point.and_then(translate);
                            resolved.secondary_point = resolved.secondary_point.and_then(translate);
                        }
                    }
                }
                Ok(None) => {
                    return fail(RefusalCode::WindowMoved, format!("window {} is no longer present", snapshot.window_id));
                }
                Err(err) => return fail(err.refusal.unwrap_or(RefusalCode::WindowMoved), err.message),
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
                Err(v) => return fail(v.code, v.reason),
            },
            Err(_) => return fail(RefusalCode::LeaseRevoked, "lease lock poisoned".to_string()),
        };
        let Ok(marker_id) = self.inner.leases.lock().map(|guard| guard.non_replayable_id(&lease)) else {
            return fail(RefusalCode::LeaseRevoked, "lease lock poisoned".to_string());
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
            action_id: &marker_id,
        };
        if let Err(err) = self.inner.driver.preflight_action(&ctx) {
            return fail(err.refusal.unwrap_or(RefusalCode::InvalidAction), err.message);
        }

        let since = Instant::now();
        let mut effect = self.inner.driver.perform_action(&ctx);
        let settle = watch.filter(|_| effect.refusal_code().is_none() && !fence.is_revoked()).map(|watch| {
            watch.finish(since, matches!(req.kind, ActionKind::Click { .. } | ActionKind::PressKey { .. }
                | ActionKind::SecondaryAction { .. } | ActionKind::SelectOption { .. } | ActionKind::SetExpanded { .. }))
        });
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

        // Focus notices of this session: this action's, and later ones about earlier actions, each named.
        let notices: Vec<String> = self
            .inner
            .driver
            .take_focus_notices(&lease.session_id)
            .into_iter()
            .map(|(action, text)| if action == marker_id { text } else { format!("after action {action}, {text}") })
            .collect();
        let note = (!notices.is_empty()).then(|| format!("focus: {}", notices.join("; ")));
        let summary = note.filter(|n| !effect.append_reason(n));

        ActionReceipt {
            snapshot_id: snapshot.snapshot_id.clone(),
            lease_id: lease.lease_id,
            generation: lease.generation,
            delivery_mode: mode,
            effect,
            non_replayable_id: Some(marker_id),
            summary,
            settle,
            elapsed_ms: elapsed_ms(started),
            fresh_observe: None,
        }
    }
}
