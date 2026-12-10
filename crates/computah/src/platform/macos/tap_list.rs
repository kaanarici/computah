//! Public Quartz `CGGetEventTapList` read-back proving a just-created tap kept the keyboard event
//! bits it asked for (Quartz strips them silently without Input Monitoring) before it reports ready.

#![allow(unsafe_code, reason = "isolated macOS Quartz event-tap list FFI")]

use std::ptr;
use std::thread;
use std::time::{Duration, Instant};

use crate::platform::planner::{EventTapRow, new_event_tap_grants};

use super::ffi::{CGEventTapInformation, CGGetEventTapList, K_CG_EVENT_KEY_DOWN, K_CG_EVENT_KEY_UP};

/// `kCGEventKeyDown | kCGEventKeyUp`: required for Escape abort and stray-keystroke redirection.
const KEYBOARD_EVENTS_MASK: u64 = (1u64 << K_CG_EVENT_KEY_DOWN) | (1u64 << K_CG_EVENT_KEY_UP);

/// Wait briefly for any just-stopped tap owned by this process at `tap_point` to disappear from
/// `CGGetEventTapList` so WindowServer cannot recycle its `event_tap_id` into `before`.
pub(super) fn wait_for_own_tap_drain(tap_point: u32, budget: Duration) {
    let self_pid = i32::try_from(std::process::id()).unwrap_or(-1);
    let deadline = Instant::now() + budget;
    loop {
        let still_listed = event_tap_rows().is_some_and(|rows| {
            rows.iter().any(|&(_, point, owner, tapped, _)| owner == self_pid && point == tap_point && tapped == 0)
        });
        if !still_listed || Instant::now() >= deadline {
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// Every installed event tap, or `None` when Quartz refuses the query.
pub fn event_tap_rows() -> Option<Vec<EventTapRow>> {
    let mut count: u32 = 0;
    // SAFETY: A null list with capacity 0 only reports the current tap count.
    if unsafe { CGGetEventTapList(0, ptr::null_mut(), &raw mut count) } != 0 {
        return None;
    }
    let cap = count.saturating_add(8);
    let mut list = vec![CGEventTapInformation::default(); usize::try_from(cap).ok()?];
    let mut filled: u32 = 0;
    // SAFETY: `list` holds `cap` writable `CGEventTapInformation` entries.
    if unsafe { CGGetEventTapList(cap, list.as_mut_ptr(), &raw mut filled) } != 0 {
        return None;
    }
    list.truncate(usize::try_from(filled.min(cap)).ok()?);
    Some(
        list.iter()
            .map(|t| (t.event_tap_id, t.tap_point, t.tapping_process, t.process_being_tapped, t.events_of_interest))
            .collect(),
    )
}

/// IDs of every tap installed before ours, or `None` when Quartz refuses the query (fail closed).
pub(super) fn tap_ids_before() -> Option<Vec<u32>> {
    event_tap_rows().map(|rows| rows.into_iter().map(|row| row.0).collect())
}

/// True when the tap this process just created at `tap_point` still receives key down/up events.
pub(super) fn new_tap_keeps_keyboard_events(before: &[u32], tap_point: u32) -> bool {
    let self_pid = i32::try_from(std::process::id()).unwrap_or(-1);
    event_tap_rows().is_some_and(|rows| new_event_tap_grants(before, &rows, self_pid, tap_point, KEYBOARD_EVENTS_MASK))
}
