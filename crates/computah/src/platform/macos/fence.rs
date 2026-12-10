//! Per-dispatch revocation fence installed on the dispatching thread for one `perform_action`.
//!
//! Every native post (mouse press/step, key event, Cmd+V, AX mutation) calls `check_fence` first;
//! mouse-up releases deliberately skip it so a pressed button is always released.

use std::cell::RefCell;

use crate::driver::RevocationFence;
use crate::receipt::ActionEffect;

thread_local! {
    static ACTIVE: RefCell<Option<RevocationFence>> = const { RefCell::new(None) };
}

pub(super) struct FenceScope;

impl FenceScope {
    pub(super) fn install(fence: &RevocationFence) -> Self {
        ACTIVE.with(|active| *active.borrow_mut() = Some(fence.clone()));
        Self
    }
}

impl Drop for FenceScope {
    fn drop(&mut self) {
        ACTIVE.with(|active| *active.borrow_mut() = None);
    }
}

pub(super) fn active_fence() -> Option<RevocationFence> {
    ACTIVE.with(|active| active.borrow().clone())
}

/// Refuse with `LeaseRevoked` once the in-flight action's lease or foreground lock is revoked.
pub(super) fn check_fence() -> Result<(), ActionEffect> {
    ACTIVE.with(|active| active.borrow().as_ref().map_or(Ok(()), RevocationFence::check))
}
