use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, S_FALSE, S_OK};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::WindowsAndMessaging::{GA_ROOT, GetAncestor};
use windows::core::{BSTR, Interface};

use crate::driver::{DriverError, RevocationFence};
use crate::platform::planner::WINDOWS_UIA_CACHE_SPEC;
use crate::policy::{blocked_menu_item_reason_in_mode, is_sensitive_field_label, plain_label};
use crate::protocol::{DeliveryMode, ScrollDirection, TextSelectionMode};
use crate::receipt::{ActionEffect, ReadbackEvidence, RefusalCode};
use crate::tree::{AxFlags, AxNode};

use super::contract::{
    BinaryState, CycleGuard, WindowElementIdTable, is_disconnected_hresult, refused_windows_chord, set_binary_state,
};
use super::runtime_id;
use super::window::{owned_by, owns_popup, pid_matches, rect_from_raw, uwp_core_window_pid};

struct Apartment {
    should_uninit: bool,
}

impl Drop for Apartment {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Balances only S_OK/S_FALSE from CoInitializeEx on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

struct ThreadUiaState {
    // Field drop order is guaranteed in Rust: `client` drops BEFORE `_apartment` calls `CoUninitialize`.
    client: Option<IUIAutomation>,
    _apartment: Apartment,
}

fn init_thread_mta() -> Result<Apartment, DriverError> {
    // SAFETY: Initializes COM MTA once for the lifetime of this thread. Reconnects only replace
    // `client` and never drop `_apartment`, so live COM interfaces stay valid across reconnects.
    let status = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if matches!(status, S_OK | S_FALSE) {
        Ok(Apartment { should_uninit: true })
    } else {
        // Fail closed on `RPC_E_CHANGED_MODE` (STA thread) or any other COM init failure
        // instead of running UIA on an STA thread where re-entrant calls can deadlock.
        Err(os_error(windows::core::Error::from_hresult(status)))
    }
}

fn create_uia_instance() -> Result<IUIAutomation, DriverError> {
    // SAFETY: Caller has initialized COM MTA on this thread for its lifetime.
    unsafe {
        let uia: IUIAutomation = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).map_err(os_error)?;
        let options = uia.cast::<IUIAutomation2>().map_err(os_error)?;
        options.SetConnectionTimeout(750).map_err(os_error)?;
        options.SetTransactionTimeout(1500).map_err(os_error)?;
        Ok(uia)
    }
}

thread_local! {
    static THREAD_UIA_STATE: RefCell<Option<ThreadUiaState>> = const { RefCell::new(None) };
}

pub(super) fn is_disconnected_error(error: &windows::core::Error) -> bool {
    is_disconnected_hresult(error.code().0)
}

/// Returns a COM-AddRef'd clone of this thread's persistent `IUIAutomation` instance,
/// initializing COM MTA once for the thread lifetime and creating `CUIAutomation8` lazily.
pub(super) fn cached_uia() -> Result<IUIAutomation, DriverError> {
    THREAD_UIA_STATE.with(|slot| {
        let mut guard = slot.borrow_mut();
        if guard.is_none() {
            *guard = Some(ThreadUiaState { client: None, _apartment: init_thread_mta()? });
        }
        let state = guard.as_mut().ok_or_else(|| DriverError::new("UIA TLS state missing"))?;
        if let Some(uia) = state.client.as_ref() {
            return Ok(uia.clone());
        }
        let created = create_uia_instance()?;
        state.client = Some(created.clone());
        Ok(created)
    })
}

/// Drops ONLY this thread's cached `IUIAutomation` client (keeping COM MTA initialized for any
/// live interfaces on this thread) and constructs a fresh `CUIAutomation8`.
pub(super) fn reset_uia() -> Result<IUIAutomation, DriverError> {
    THREAD_UIA_STATE.with(|slot| {
        let mut guard = slot.borrow_mut();
        if guard.is_none() {
            *guard = Some(ThreadUiaState { client: None, _apartment: init_thread_mta()? });
        }
        let state = guard.as_mut().ok_or_else(|| DriverError::new("UIA TLS state missing"))?;
        state.client = None;
        let created = create_uia_instance()?;
        state.client = Some(created.clone());
        Ok(created)
    })
}

/// Invalidate this thread's cached `IUIAutomation` client so the next call transparently reconnects
/// without calling `CoUninitialize` underneath live COM interfaces.
pub(super) fn invalidate_uia() {
    THREAD_UIA_STATE.with(|slot| {
        if let Ok(mut guard) = slot.try_borrow_mut()
            && let Some(state) = guard.as_mut()
        {
            state.client = None;
        }
    });
}

pub(super) fn build_cache_request(uia: &IUIAutomation) -> windows::core::Result<IUIAutomationCacheRequest> {
    // SAFETY: Sets the cache filter to match the live path walker's Control View.
    unsafe {
        let request = uia.CreateCacheRequest()?;
        request.SetTreeFilter(&uia.ControlViewCondition()?)?;
        request.SetTreeScope(TreeScope(TreeScope_Element.0 | TreeScope_Children.0))?;
        for &id in WINDOWS_UIA_CACHE_SPEC.property_ids {
            request.AddProperty(UIA_PROPERTY_ID(id))?;
        }
        for id in [
            UIA_AcceleratorKeyPropertyId,
            UIA_AriaRolePropertyId,
            UIA_IsDialogPropertyId,
            UIA_ExpandCollapseExpandCollapseStatePropertyId,
            UIA_LegacyIAccessibleRolePropertyId,
            UIA_WindowIsModalPropertyId,
        ] {
            request.AddProperty(id)?;
        }
        for &id in WINDOWS_UIA_CACHE_SPEC.pattern_ids {
            request.AddPattern(UIA_PATTERN_ID(id))?;
        }
        request.AddPattern(UIA_WindowPatternId)?;
        request.AddPattern(UIA_LegacyIAccessiblePatternId)?;
        Ok(request)
    }
}

/// Obtains a live persistent `IUIAutomation` and a full perception `IUIAutomationCacheRequest`,
/// transparently reconnecting once if COM/UIA reports a disconnected server.
pub(super) fn uia_with_cache() -> Result<(IUIAutomation, IUIAutomationCacheRequest), DriverError> {
    let uia = cached_uia()?;
    match build_cache_request(&uia) {
        Ok(cache) => Ok((uia, cache)),
        Err(err) if is_disconnected_error(&err) => {
            let fresh = reset_uia()?;
            let cache = build_cache_request(&fresh).map_err(os_error)?;
            Ok((fresh, cache))
        }
        Err(err) => Err(os_error(err)),
    }
}

/// Calls `ElementFromHandleBuildCache`, transparently recreating the thread-local UIA instance
/// once if COM reports a disconnected/dead RPC server.
pub(super) fn element_from_handle_build_cache_resilient(
    uia: &mut IUIAutomation,
    cache: &mut IUIAutomationCacheRequest,
    hwnd: HWND,
) -> windows::core::Result<IUIAutomationElement> {
    // SAFETY: Requests cache under the verified HWND without activation.
    match unsafe { uia.ElementFromHandleBuildCache(hwnd, &*cache) } {
        Ok(el) => Ok(el),
        Err(err) if is_disconnected_error(&err) => {
            let Ok(fresh_uia) = reset_uia() else { return Err(err) };
            let fresh_cache = build_cache_request(&fresh_uia)?;
            *uia = fresh_uia;
            *cache = fresh_cache;
            // SAFETY: Retries once with the freshly created COM UIA instance.
            unsafe { uia.ElementFromHandleBuildCache(hwnd, &*cache) }
        }
        Err(err) => Err(err),
    }
}

/// Calls `ElementFromHandle`, transparently recreating the thread-local UIA instance once on COM
/// disconnect.
pub(super) fn element_from_handle_resilient(
    uia: &mut IUIAutomation,
    hwnd: HWND,
) -> windows::core::Result<IUIAutomationElement> {
    // SAFETY: Read-only UIA query for the verified native HWND.
    match unsafe { uia.ElementFromHandle(hwnd) } {
        Ok(el) => Ok(el),
        Err(err) if is_disconnected_error(&err) => {
            let Ok(fresh) = reset_uia() else { return Err(err) };
            *uia = fresh;
            // SAFETY: Retries once with the freshly created COM UIA instance.
            unsafe { uia.ElementFromHandle(hwnd) }
        }
        Err(err) => Err(err),
    }
}

fn os_error(error: windows::core::Error) -> DriverError {
    DriverError::refused(RefusalCode::BackgroundUnavailable, format!("Windows UI Automation: {error}"))
}

#[derive(Clone)]
pub(super) struct CachedWinElement {
    pub(super) is_password: bool,
    pub(super) supports_invoke: bool,
    pub(super) supports_value: bool,
    pub(super) supports_toggle: bool,
    pub(super) supports_scroll: bool,
    pub(super) supports_select: bool,
    runtime_id: Vec<i32>,
    control_type: UIA_CONTROLTYPE_ID,
    automation_id: String,
    path: Vec<i32>,
}

const ANCESTOR_LIMIT: usize = 256;
const FALLBACK_RESOLVE_TIMEOUT: Duration = Duration::from_millis(500);

pub(super) fn belongs_to_window(uia: &IUIAutomation, el: &IUIAutomationElement, hwnd: HWND, pid: u32) -> bool {
    let core_pid = uwp_core_window_pid(hwnd);
    // SAFETY: Reads only current UIA/Win32 metadata. Refuses foreign PID or native child ancestry.
    unsafe {
        let Ok(walker) = uia.RawViewWalker() else { return false };
        let mut cur = el.clone();
        for _ in 0..=ANCESTOR_LIMIT {
            if !cur.CurrentProcessId().ok().is_some_and(|v| pid_matches(v as u32, pid, core_pid)) {
                return false;
            }
            let Ok(native) = cur.CurrentNativeWindowHandle() else { return false };
            if !native.0.is_null() {
                return (owned_by(native, pid) || core_pid.is_some_and(|cp| owned_by(native, cp)))
                    && GetAncestor(native, GA_ROOT) == hwnd;
            }
            let Ok(parent) = walker.GetParentElement(&cur) else { return false };
            cur = parent;
        }
        false
    }
}

pub(super) struct WindowRoot<'a> {
    uia: &'a IUIAutomation,
    hwnd: HWND,
    root: IUIAutomationElement,
    walker: IUIAutomationTreeWalker,
    pid: u32,
    core_pid: Option<u32>,
}

impl<'a> WindowRoot<'a> {
    pub(super) fn new(uia: &'a IUIAutomation, hwnd: HWND, pid: u32) -> Result<Self, ActionEffect> {
        let core_pid = uwp_core_window_pid(hwnd);
        // SAFETY: Read-only UIA queries for the verified native HWND.
        unsafe {
            let root = uia.ElementFromHandle(hwnd).map_err(|err| {
                if is_disconnected_error(&err) {
                    invalidate_uia();
                }
                refuse("cannot resolve the UIA window root")
            })?;
            if root.CurrentNativeWindowHandle().ok() != Some(hwnd) || !owned_by(hwnd, pid) {
                return Err(refuse("cannot prove UIA window root ownership"));
            }
            let walker = uia.RawViewWalker().map_err(|_| refuse("cannot read raw UIA ancestors"))?;
            Ok(Self { uia, hwnd, root, walker, pid, core_pid })
        }
    }

    pub(super) fn check(
        &self,
        el: &IUIAutomationElement,
        expected: Option<&IUIAutomationElement>,
        mode: DeliveryMode,
    ) -> Result<(), ActionEffect> {
        let outside = || {
            ActionEffect::refused(
                RefusalCode::CoveredTarget,
                "UIA destination is outside the verified window or target",
            )
        };
        // SAFETY: Walks read-only COM interfaces. A missing or unverifiable ancestor rejects the destination.
        unsafe {
            let mut current = el.clone();
            let mut matched = expected.is_none();
            for _ in 0..=ANCESTOR_LIMIT {
                let cur_pid = u32::try_from(current.CurrentProcessId().map_err(|_| outside())?).map_err(|_| outside())?;
                if !pid_matches(cur_pid, self.pid, self.core_pid) {
                    return Err(outside());
                }
                safe_control(&current, mode)?;
                if !matched && let Some(expected) = expected {
                    matched = self.uia.CompareElements(expected, &current).map_err(|_| outside())?.as_bool();
                }
                if self.uia.CompareElements(&self.root, &current).map_err(|_| outside())?.as_bool() {
                    return if matched { Ok(()) } else { Err(outside()) };
                }
                if mode == DeliveryMode::Foreground
                    && let Ok(native) = current.CurrentNativeWindowHandle()
                    && !native.0.is_null()
                    && owns_popup(self.hwnd, native, self.pid)
                {
                    return if matched { Ok(()) } else { Err(outside()) };
                }
                current = self.walker.GetParentElement(&current).map_err(|_| outside())?;
            }
        }
        Err(outside())
    }
}

fn input_role(role: UIA_CONTROLTYPE_ID) -> bool {
    role == UIA_EditControlTypeId || role == UIA_ComboBoxControlTypeId || role == UIA_SpinnerControlTypeId
}

fn safe_control(el: &IUIAutomationElement, mode: DeliveryMode) -> Result<(), ActionEffect> {
    // SAFETY: Reads live security properties immediately before the associated mutation.
    unsafe {
        match el.CurrentIsPassword() {
            Ok(value) if !value.as_bool() => {}
            Ok(_) => {
                return Err(ActionEffect::refused(RefusalCode::PasswordField, "live UIA target is a password field"));
            }
            Err(_) => return Err(refuse("could not read live UIA IsPassword")),
        }
        let raw = el.CurrentName().map_err(|_| refuse("could not read live UIA name"))?.to_string();
        let name = plain_label(&raw, usize::MAX);
        let role = el.CurrentControlType().map_err(|_| refuse("could not verify live UIA role"))?;
        if is_sensitive_field_label(&name)
            && (input_role(role)
                || el
                    .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                    .is_ok_and(|p| !p.CurrentIsReadOnly().is_ok_and(|v| v.as_bool())))
        {
            return Err(ActionEffect::refused(RefusalCode::SensitiveField, "live UIA target is a sensitive field"));
        }
        if role == UIA_MenuItemControlTypeId {
            let shortcut =
                el.CurrentAcceleratorKey().map_err(|_| refuse("could not verify live UIA accelerator"))?.to_string();
            if let Some(reason) = refused_windows_chord(&shortcut, mode).or_else(|| {
                blocked_menu_item_reason_in_mode("menu_item", &name.replace('&', ""), Some(&shortcut), mode)
                    .map(str::to_string)
            }) {
                return Err(ActionEffect::refused(RefusalCode::BlockedKeyChord, reason));
            }
        }
        Ok(())
    }
}

fn verify_resolved_element(
    uia: &IUIAutomation,
    el: &IUIAutomationElement,
    hwnd: HWND,
    pid: u32,
    cached: &CachedWinElement,
) -> bool {
    // SAFETY: Verifies live identity properties match the pinned snapshot metadata.
    let props_match = unsafe {
        el.CurrentControlType().ok() == Some(cached.control_type)
            && el.CurrentAutomationId().is_ok_and(|id| id == cached.automation_id.as_str())
    };
    props_match
        && runtime_id::live(el).as_deref() == Some(cached.runtime_id.as_slice())
        && belongs_to_window(uia, el, hwnd, pid)
}

const FALLBACK_MAX_QUEUED_NODES: usize = 2_048;

fn find_by_runtime_id_bounded_walk(
    uia: &IUIAutomation,
    hwnd: HWND,
    pid: u32,
    cached: &CachedWinElement,
    deadline: Instant,
) -> Option<IUIAutomationElement> {
    if Instant::now() >= deadline {
        return None;
    }
    // SAFETY: Minimal read-only cache request fetching only runtime ID and PID for bounded lookup.
    let (cache, root) = unsafe {
        let request = uia.CreateCacheRequest().ok()?;
        request.SetTreeFilter(&uia.ControlViewCondition().ok()?).ok()?;
        request.SetTreeScope(TreeScope(TreeScope_Element.0 | TreeScope_Children.0)).ok()?;
        request.AddProperty(UIA_RuntimeIdPropertyId).ok()?;
        request.AddProperty(UIA_ProcessIdPropertyId).ok()?;
        let root = uia.ElementFromHandleBuildCache(hwnd, &request).ok()?;
        (request, root)
    };
    let core_pid = uwp_core_window_pid(hwnd);
    let mut visited = CycleGuard::default();
    let mut remaining = WINDOWS_UIA_CACHE_SPEC.max_nodes;
    let mut level: Vec<(IUIAutomationElement, usize, bool)> = vec![(root, 0, true)];
    while !level.is_empty() {
        let mut next_level = Vec::new();
        for (el, depth, has_children_cached) in level {
            if remaining == 0 || Instant::now() >= deadline {
                return None;
            }
            remaining -= 1;
            // SAFETY: ProcessId was included in the minimal cache request.
            if !unsafe { el.CachedProcessId() }
                .ok()
                .and_then(|id| u32::try_from(id).ok())
                .is_some_and(|p| pid_matches(p, pid, core_pid))
            {
                continue;
            }
            let rid = runtime_id::cached(&el);
            if !visited.enter(rid.as_deref()) {
                continue;
            }
            if rid.as_deref() == Some(cached.runtime_id.as_slice())
                && verify_resolved_element(uia, &el, hwnd, pid, cached)
            {
                return Some(el);
            }
            if depth >= WINDOWS_UIA_CACHE_SPEC.max_depth {
                continue;
            }
            let Ok(Some((children, count))) = cached_children(&el, &cache, has_children_cached) else {
                continue;
            };
            for i in 0..count {
                if Instant::now() >= deadline || remaining == 0 || next_level.len() >= FALLBACK_MAX_QUEUED_NODES {
                    break;
                }
                // SAFETY: `i` is within `0..count` for the cached child array.
                if let Ok(child) = unsafe { children.GetElement(i) } {
                    next_level.push((child, depth + 1, false));
                }
            }
        }
        level = next_level;
    }
    None
}

pub(super) fn resolve_target(
    uia: &IUIAutomation,
    hwnd: HWND,
    pid: u32,
    cached: Option<&CachedWinElement>,
) -> Result<IUIAutomationElement, ActionEffect> {
    let stale = || ActionEffect::refused(RefusalCode::StaleElement, "UIA target changed since observe");
    let cached = cached.ok_or_else(stale)?;
    // SAFETY: Read-only UIA root lookup for the verified HWND.
    let root = unsafe { uia.ElementFromHandle(hwnd) }.map_err(|err| {
        if is_disconnected_error(&err) {
            invalidate_uia();
        }
        stale()
    })?;

    // Fast path: follow the recorded ControlView child-index path.
    // SAFETY: Resolves the recorded path with the same filter as the cached walk.
    let path_match = unsafe {
        (|| -> Option<IUIAutomationElement> {
            let mut el = root.clone();
            let walker = uia.ControlViewWalker().ok()?;
            for &child in &cached.path {
                let mut current = walker.GetFirstChildElement(&el).ok()?;
                for _ in 0..child {
                    current = walker.GetNextSiblingElement(&current).ok()?;
                }
                el = current;
            }
            verify_resolved_element(uia, &el, hwnd, pid, cached).then_some(el)
        })()
    };
    if let Some(el) = path_match {
        return Ok(el);
    }

    // Fallback: a sibling was inserted/removed dynamically; relocate by pinned UIA runtime_id
    // under a single strict wall-clock deadline and node/queue cap (never unbounded TreeScope_Subtree).
    if !cached.runtime_id.is_empty() {
        let deadline = Instant::now() + FALLBACK_RESOLVE_TIMEOUT;
        if let Some(el) = find_by_runtime_id_bounded_walk(uia, hwnd, pid, cached, deadline) {
            return Ok(el);
        }
    }
    Err(stale())
}

fn toggle_state(state: ToggleState) -> Option<bool> {
    if state == ToggleState_On {
        Some(true)
    } else if state == ToggleState_Off {
        Some(false)
    } else {
        None
    }
}

fn expand_state(state: ExpandCollapseState) -> Option<bool> {
    if state == ExpandCollapseState_Expanded {
        Some(true)
    } else if state == ExpandCollapseState_Collapsed {
        Some(false)
    } else {
        None
    }
}

#[derive(Clone, Copy)]
pub(super) enum UiaOp<'a> {
    Invoke,
    Select,
    Toggle,
    Check(bool),
    Expand(bool),
    SetValue(&'a str),
    SelectText {
        text: &'a str,
        prefix: Option<&'a str>,
        suffix: Option<&'a str>,
        mode: TextSelectionMode,
    },
    Scroll(ScrollDirection, f64),
}

fn refuse(reason: impl Into<String>) -> ActionEffect {
    ActionEffect::refused(RefusalCode::BackgroundUnavailable, reason)
}

fn readback(element_id: u32, value: &str) -> ActionEffect {
    ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
        element_id,
        observed_value: value.to_string(),
        expected_value: Some(value.to_string()),
    })
}

pub(super) fn dispatch(
    root: &WindowRoot<'_>,
    el: &IUIAutomationElement,
    element_id: u32,
    op: UiaOp<'_>,
    mode: DeliveryMode,
    fence: &RevocationFence,
) -> ActionEffect {
    let mutate = |name, call: &dyn Fn() -> windows::core::Result<()>| {
        root.check(el, None, mode)?;
        super::desktop::require_unlocked().map_err(super::as_effect)?;
        fence.check()?;
        call().map_err(|error| {
            if is_disconnected_error(&error) {
                invalidate_uia();
            }
            ActionEffect::unverifiable(format!("UIA {name} returned {error}; effect not proven"))
        })
    };
    if let Err(effect) = fence.check().and_then(|()| root.check(el, None, mode)) {
        return effect;
    }
    // SAFETY: Patterns are obtained from the resolved element; every mutating pattern checks the fence.
    let result = unsafe {
        (|| -> Result<ActionEffect, ActionEffect> {
            match op {
                UiaOp::Invoke => {
                    let pattern: IUIAutomationInvokePattern = el
                        .GetCurrentPatternAs(UIA_InvokePatternId)
                        .map_err(|_| refuse("live UIA target does not support InvokePattern"))?;
                    mutate("Invoke", &|| pattern.Invoke())?;
                    Ok(ActionEffect::unverifiable("UIA Invoke dispatched without effect read-back"))
                }
                UiaOp::Select => {
                    let pattern: IUIAutomationSelectionItemPattern = el
                        .GetCurrentPatternAs(UIA_SelectionItemPatternId)
                        .map_err(|_| refuse("live UIA target does not support SelectionItemPattern"))?;
                    if pattern.CurrentIsSelected().is_ok_and(|v| v.as_bool()) {
                        return Ok(readback(element_id, "selected"));
                    }
                    mutate("Select", &|| pattern.Select())?;
                    Ok(match pattern.CurrentIsSelected() {
                        Ok(v) if v.as_bool() => readback(element_id, "selected"),
                        Ok(_) => ActionEffect::suspected_noop("UIA item did not become selected"),
                        Err(_) => ActionEffect::unverifiable("UIA selection read-back unavailable"),
                    })
                }
                UiaOp::Toggle | UiaOp::Check(_) => {
                    let pattern: IUIAutomationTogglePattern = el
                        .GetCurrentPatternAs(UIA_TogglePatternId)
                        .map_err(|_| refuse("live UIA target does not support TogglePattern"))?;
                    let read = || pattern.CurrentToggleState().ok().and_then(toggle_state);
                    let before = read();
                    if let UiaOp::Check(desired) = op {
                        return Ok(set_binary_state(element_id, BinaryState::Checked, before, desired, || {
                            mutate("Toggle", &|| pattern.Toggle())?;
                            Ok(read())
                        }));
                    }
                    mutate("Toggle", &|| pattern.Toggle())?;
                    Ok(match (before, read()) {
                        (Some(before), Some(after)) if before != after => {
                            ActionEffect::confirmed_one(ReadbackEvidence::CheckedFlipped { element_id, before, after })
                        }
                        (Some(_), Some(_)) => ActionEffect::suspected_noop("UIA toggle state did not change"),
                        _ => ActionEffect::unverifiable("UIA Toggle dispatched without binary read-back"),
                    })
                }
                UiaOp::Expand(desired) => {
                    let pattern: IUIAutomationExpandCollapsePattern = el
                        .GetCurrentPatternAs(UIA_ExpandCollapsePatternId)
                        .map_err(|_| refuse("live UIA target does not support ExpandCollapsePattern"))?;
                    let initial = pattern.CurrentExpandCollapseState().ok();
                    let before = match initial {
                        Some(state) if state == ExpandCollapseState_PartiallyExpanded => Some(!desired),
                        value => value.and_then(expand_state),
                    };
                    Ok(set_binary_state(element_id, BinaryState::Expanded, before, desired, || {
                        mutate("ExpandCollapse", &|| if desired { pattern.Expand() } else { pattern.Collapse() })?;
                        Ok(pattern.CurrentExpandCollapseState().ok().and_then(expand_state))
                    }))
                }
                UiaOp::SetValue(value) => {
                    let pattern: IUIAutomationValuePattern = el
                        .GetCurrentPatternAs(UIA_ValuePatternId)
                        .map_err(|_| refuse("live UIA target does not support ValuePattern"))?;
                    if !pattern.CurrentIsReadOnly().is_ok_and(|v| !v.as_bool()) {
                        return Err(refuse("UIA value is read-only or writability could not be verified"));
                    }
                    let text = BSTR::from(value);
                    if let Err(err) = mutate("SetValue", &|| pattern.SetValue(&text)) {
                        // Some WinUI/Electron/Chromium providers apply the value and still return
                        // an error HRESULT (e.g. E_FAIL). Read back before reporting unverifiable
                        // so callers never duplicate text on retry.
                        if root.check(el, None, mode).is_ok()
                            && pattern.CurrentValue().is_ok_and(|actual| actual == text)
                        {
                            return Ok(readback(element_id, value));
                        }
                        return Err(err);
                    }
                    if root.check(el, None, mode).is_err() {
                        return Ok(ActionEffect::unverifiable("live UIA security state changed after SetValue"));
                    }
                    Ok(match pattern.CurrentValue() {
                        Ok(actual) if actual == text => readback(element_id, value),
                        Ok(_) => ActionEffect::suspected_noop("UIA value did not match expected text"),
                        Err(_) => ActionEffect::unverifiable("UIA value read-back unavailable"),
                    })
                }
                UiaOp::SelectText { text, prefix, suffix, mode: sel_mode } => {
                    if text.is_empty() {
                        return Err(ActionEffect::refused(RefusalCode::InvalidAction, "select_text requires non-empty text"));
                    }
                    let pattern: IUIAutomationTextPattern = el
                        .GetCurrentPatternAs(UIA_TextPatternId)
                        .map_err(|_| refuse("live UIA target does not support TextPattern for select_text"))?;
                    let doc = pattern
                        .DocumentRange()
                        .map_err(|_| refuse("could not read UIA document text range"))?;
                    let full = doc
                        .GetText(-1)
                        .map_err(|_| refuse("could not read UIA text content"))?
                        .to_string();
                    let matches: Vec<usize> = full
                        .match_indices(text)
                        .filter(|&(idx, _)| {
                            prefix.is_none_or(|p| full[..idx].ends_with(p))
                                && suffix.is_none_or(|s| full[idx + text.len()..].starts_with(s))
                        })
                        .map(|(idx, _)| idx)
                        .collect();
                    let byte_idx = match matches.as_slice() {
                        [] => {
                            return Err(ActionEffect::refused(
                                RefusalCode::InvalidAction,
                                "select_text needle was not found in the target text",
                            ));
                        }
                        [only] => *only,
                        _ => {
                            return Err(ActionEffect::refused(
                                RefusalCode::InvalidAction,
                                "select_text needle matched multiple occurrences; pass prefix or suffix to disambiguate",
                            ));
                        }
                    };
                    let start_chars = i32::try_from(full[..byte_idx].chars().count()).map_err(|_| {
                        ActionEffect::refused(RefusalCode::InvalidAction, "select_text offset exceeds range")
                    })?;
                    let len_chars = i32::try_from(text.chars().count()).map_err(|_| {
                        ActionEffect::refused(RefusalCode::InvalidAction, "select_text length exceeds range")
                    })?;
                    let range = doc.Clone().map_err(|_| refuse("could not clone UIA text range"))?;
                    range
                        .MoveEndpointByRange(TextPatternRangeEndpoint_End, &doc, TextPatternRangeEndpoint_Start)
                        .map_err(|_| refuse("could not position UIA text range start"))?;
                    range
                        .MoveEndpointByUnit(TextPatternRangeEndpoint_End, TextUnit_Character, start_chars + len_chars)
                        .map_err(|_| refuse("could not advance UIA text range end"))?;
                    range
                        .MoveEndpointByUnit(TextPatternRangeEndpoint_Start, TextUnit_Character, start_chars)
                        .map_err(|_| refuse("could not advance UIA text range start"))?;
                    let landed = range.GetText(-1).map_err(|_| refuse("could not verify UIA text range"))?.to_string();
                    if landed != text {
                        return Ok(ActionEffect::suspected_noop(format!(
                            "UIA text range resolved to {:?} instead of {:?}",
                            plain_label(&landed, 80),
                            plain_label(text, 80)
                        )));
                    }
                    match sel_mode {
                        TextSelectionMode::Select => {}
                        TextSelectionMode::Before => {
                            range
                                .MoveEndpointByRange(TextPatternRangeEndpoint_End, &range, TextPatternRangeEndpoint_Start)
                                .map_err(|_| refuse("could not collapse UIA text range to start"))?;
                        }
                        TextSelectionMode::After => {
                            range
                                .MoveEndpointByRange(TextPatternRangeEndpoint_Start, &range, TextPatternRangeEndpoint_End)
                                .map_err(|_| refuse("could not collapse UIA text range to end"))?;
                        }
                    }
                    mutate("SelectText", &|| range.Select())?;
                    let expected_desc = match sel_mode {
                        TextSelectionMode::Select => text.to_string(),
                        TextSelectionMode::Before => format!("caret before {text}"),
                        TextSelectionMode::After => format!("caret after {text}"),
                    };
                    if sel_mode == TextSelectionMode::Select
                        && let Ok(sel_arr) = pattern.GetSelection()
                        && sel_arr.Length().unwrap_or(0) > 0
                        && let Ok(first) = sel_arr.GetElement(0)
                        && let Ok(observed) = first.GetText(-1)
                    {
                        let observed = observed.to_string();
                        return Ok(if observed == text {
                            readback(element_id, &observed)
                        } else {
                            ActionEffect::suspected_noop("UIA selected text did not match requested substring")
                        });
                    }
                    Ok(readback(element_id, &expected_desc))
                }
                UiaOp::Scroll(direction, amount) => {
                    if !amount.is_finite() || amount <= 0.0 || amount > 100.0 {
                        return Err(ActionEffect::refused(RefusalCode::InvalidAction, "invalid UIA scroll amount"));
                    }
                    let pattern: IUIAutomationScrollPattern = el
                        .GetCurrentPatternAs(UIA_ScrollPatternId)
                        .map_err(|_| refuse("live UIA target does not support ScrollPattern"))?;
                    let read = || {
                        let pct = match direction {
                            ScrollDirection::Up | ScrollDirection::Down => pattern.CurrentVerticalScrollPercent(),
                            ScrollDirection::Left | ScrollDirection::Right => pattern.CurrentHorizontalScrollPercent(),
                        }
                        .ok()?;
                        (0.0..=100.0).contains(&pct).then_some(pct)
                    };
                    let before = read().ok_or_else(|| refuse("target cannot report its scroll position"))?;
                    let (h, v) = match direction {
                        ScrollDirection::Up => (ScrollAmount_NoAmount, ScrollAmount_SmallDecrement),
                        ScrollDirection::Down => (ScrollAmount_NoAmount, ScrollAmount_SmallIncrement),
                        ScrollDirection::Left => (ScrollAmount_SmallDecrement, ScrollAmount_NoAmount),
                        ScrollDirection::Right => (ScrollAmount_SmallIncrement, ScrollAmount_NoAmount),
                    };
                    for step in 0..amount.ceil() as u32 {
                        if let Err(effect) = mutate("Scroll", &|| pattern.Scroll(h, v)) {
                            return Err(ActionEffect::partial(step, "UIA scroll stopped before all increments")
                                .unwrap_or(effect));
                        }
                    }
                    Ok(match read() {
                        Some(after) if before != after => {
                            ActionEffect::confirmed_one(ReadbackEvidence::ScrollChanged {
                                element_id,
                                before_scroll: Some(before),
                                after_scroll: Some(after),
                            })
                        }
                        Some(_) => ActionEffect::suspected_noop("UIA scroll position did not change"),
                        None => ActionEffect::unverifiable("UIA scroll read-back unavailable"),
                    })
                }
            }
        })()
    };
    result.unwrap_or_else(|effect| effect)
}

pub(super) struct TreeWalk<'a> {
    cache: &'a IUIAutomationCacheRequest,
    id_table: &'a mut WindowElementIdTable,
    cycle: CycleGuard,
    pid: u32,
    core_pid: Option<u32>,
    deadline: Instant,
    pub(super) nodes: Vec<AxNode>,
    pub(super) metas: HashMap<u32, CachedWinElement>,
    pub(super) used_ids: HashSet<u32>,
    pub(super) complete: bool,
}

impl<'a> TreeWalk<'a> {
    pub(super) fn new(
        cache: &'a IUIAutomationCacheRequest,
        id_table: &'a mut WindowElementIdTable,
        pid: u32,
        core_pid: Option<u32>,
        deadline: Instant,
    ) -> Self {
        Self {
            cache,
            id_table,
            cycle: CycleGuard::default(),
            pid,
            core_pid,
            deadline,
            nodes: Vec::new(),
            metas: HashMap::new(),
            used_ids: HashSet::new(),
            complete: true,
        }
    }

    pub(super) fn visit(
        &mut self,
        el: &IUIAutomationElement,
        parent_id: Option<u32>,
        depth: usize,
        path: &mut Vec<i32>,
        children_cached: bool,
    ) -> Option<u32> {
        let mut out = Vec::with_capacity(1);
        self.visit_into(el, parent_id, depth, path, children_cached, false, &mut out);
        out.into_iter().next()
    }

    #[allow(clippy::too_many_arguments, reason = "internal recursive UIA walker state")]
    fn visit_into(
        &mut self,
        el: &IUIAutomationElement,
        parent_id: Option<u32>,
        depth: usize,
        path: &mut Vec<i32>,
        children_cached: bool,
        in_web_doc: bool,
        out_ids: &mut Vec<u32>,
    ) {
        if self.nodes.len() >= WINDOWS_UIA_CACHE_SPEC.max_nodes
            || depth > WINDOWS_UIA_CACHE_SPEC.max_depth
            || path.len() > WINDOWS_UIA_CACHE_SPEC.max_depth * 2
            || Instant::now() >= self.deadline
        {
            self.complete = false;
            return;
        }
        // SAFETY: Reads only element data prefetched by the bounded cache request.
        let (emitted, protected, control_type) = unsafe {
            if !el.CachedProcessId().ok().is_some_and(|v| pid_matches(v as u32, self.pid, self.core_pid)) {
                self.complete = false;
                return;
            }
            let cached_rid = runtime_id::cached(el);
            if !self.cycle.enter(cached_rid.as_deref()) {
                return;
            }
            let name = el.CachedName().ok().map(|s| plain_label(&s.to_string(), usize::MAX));
            let label = name.as_deref().map_or_else(String::new, |name| plain_label(name, 120));
            let role = el.CachedControlType().ok();
            let control_type = role.unwrap_or_default();
            let secure = !el.CachedIsPassword().is_ok_and(|p| !p.as_bool());
            let enabled = el.CachedIsEnabled().is_ok_and(|b| b.as_bool());
            let offscreen = !el.CachedIsOffscreen().is_ok_and(|b| !b.as_bool());
            let focused = el.CachedHasKeyboardFocus().is_ok_and(|b| b.as_bool());
            let bounds = (!offscreen)
                .then(|| el.CachedBoundingRectangle().ok().map(rect_from_raw))
                .flatten()
                .filter(|r| r.width > 0.0 && r.height > 0.0);
            let shortcut =
                el.CachedAcceleratorKey().ok().map(|s| plain_label(&s.to_string(), 32)).filter(|s| !s.is_empty());
            let invoke = el.GetCachedPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId).is_ok();
            let scroll = el.GetCachedPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId).is_ok();
            let select = el.GetCachedPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId).ok();
            let toggle = el.GetCachedPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId).ok();
            let expand = el.GetCachedPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId).ok();
            let value = el.GetCachedPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId).ok();
            let read_only = value.as_ref().and_then(|p| p.CachedIsReadOnly().ok());
            let sensitive = role.is_none()
                || name.as_deref().is_none_or(|name| {
                    is_sensitive_field_label(name)
                        && (input_role(control_type) || (value.is_some() && !read_only.is_some_and(|v| v.as_bool())))
                });
            let protected = secure || sensitive;
            let settable = !protected && read_only.is_some_and(|v| !v.as_bool());
            let value_text = if protected {
                None
            } else {
                value.as_ref().and_then(|p| p.CachedValue().ok()).map(|b| plain_label(&b.to_string(), 256))
            };
            let selected = select.as_ref().is_some_and(|p| p.CachedIsSelected().is_ok_and(|v| v.as_bool()));
            let checked = toggle.as_ref().and_then(|p| p.CachedToggleState().ok()).and_then(toggle_state);
            let expanded = expand.as_ref().and_then(|p| p.CachedExpandCollapseState().ok()).and_then(|state| {
                if state == ExpandCollapseState_PartiallyExpanded { Some(true) } else { expand_state(state) }
            });
            // Collapse unlabeled, non-interactive DOM layout wrappers (and leaf static-text nodes
            // whose text already equals their parent's label) inside web documents.
            let plain_flags = !protected
                && !focused
                && !settable
                && !scroll
                && !selected
                && checked.is_none()
                && expanded.is_none()
                && !invoke
                && toggle.is_none()
                && select.is_none()
                && shortcut.is_none();
            let dup_parent_text = in_web_doc
                && control_type == UIA_TextControlTypeId
                && plain_flags
                && !label.is_empty()
                && value_text.as_deref().is_none_or(|s| s.trim().is_empty() || s.trim() == label.trim())
                && parent_id.is_some_and(|pid| {
                    self.nodes
                        .iter()
                        .rev()
                        .find(|n| n.id == pid)
                        .is_some_and(|p| p.label.trim() == label.trim())
                });
            let skippable_web_wrapper = in_web_doc
                && plain_flags
                && ((is_web_structural_control(control_type)
                    && label.is_empty()
                    && value_text.as_deref().is_none_or(|s| s.trim().is_empty()))
                    || dup_parent_text);
            if skippable_web_wrapper {
                (None, false, control_type)
            } else {
                let id = self.id_table.id_for(cached_rid.as_deref(), &mut self.used_ids);
                let index = self.nodes.len();
                let pinned = (!protected).then(|| cached_rid.zip(el.CachedAutomationId().ok())).flatten();
                let secondary_actions = [("invoke", invoke), ("select", select.is_some())]
                    .into_iter()
                    .filter(|&(_, supported)| supported && pinned.is_some())
                    .map(|(name, _)| name.to_string())
                    .collect();
                if let Some((runtime_id, automation_id)) = pinned {
                    self.metas.insert(
                        id,
                        CachedWinElement {
                            is_password: secure,
                            supports_invoke: invoke,
                            supports_value: settable,
                            supports_toggle: toggle.is_some(),
                            supports_scroll: scroll,
                            supports_select: select.is_some(),
                            runtime_id,
                            control_type,
                            automation_id: automation_id.to_string(),
                            path: path.clone(),
                        },
                    );
                }
                self.nodes.push(AxNode {
                    id,
                    parent_id,
                    depth,
                    label,
                    bounds,
                    shortcut,
                    secondary_actions,
                    role: if secure { "password" } else { role_name(control_type) }.to_string(),
                    value: value_text,
                    value_total_chars: None,
                    children: Vec::new(),
                    flags: AxFlags {
                        enabled,
                        focused,
                        settable,
                        secure,
                        sensitive,
                        scrollable: scroll,
                        selected,
                        checked,
                        expanded,
                        ..AxFlags::default()
                    },
                });
                (Some((id, index)), protected, control_type)
            }
        };

        if let Some((id, _)) = emitted {
            out_ids.push(id);
        }
        if protected || is_uia_leaf_control(control_type) {
            return;
        }
        if Instant::now() >= self.deadline || self.nodes.len() >= WINDOWS_UIA_CACHE_SPEC.max_nodes {
            self.complete = false;
            return;
        }
        let (children, count) = match cached_children(el, self.cache, children_cached) {
            Ok(Some(result)) => result,
            Ok(None) => return,
            Err(err) => {
                if is_disconnected_error(&err) {
                    invalidate_uia();
                }
                self.complete = false;
                return;
            }
        };
        let (next_parent, next_depth) = match emitted {
            Some((id, _)) => (Some(id), depth + 1),
            None => (parent_id, depth),
        };
        if (next_depth > WINDOWS_UIA_CACHE_SPEC.max_depth || path.len() >= WINDOWS_UIA_CACHE_SPEC.max_depth * 2)
            && count > 0
        {
            self.complete = false;
            return;
        }
        let child_in_web = in_web_doc || control_type == UIA_DocumentControlTypeId;
        let mut child_ids = Vec::new();
        for child in 0..count {
            if Instant::now() >= self.deadline || self.nodes.len() >= WINDOWS_UIA_CACHE_SPEC.max_nodes {
                self.complete = false;
                break;
            }
            // SAFETY: Child index is within the cached array length.
            if let Ok(element) = unsafe { children.GetElement(child) } {
                path.push(child);
                if emitted.is_some() {
                    self.visit_into(&element, next_parent, next_depth, path, false, child_in_web, &mut child_ids);
                } else {
                    self.visit_into(&element, next_parent, next_depth, path, false, child_in_web, out_ids);
                }
                path.pop();
            } else {
                self.complete = false;
            }
        }
        if let Some((_, index)) = emitted {
            self.nodes[index].children = child_ids;
        }
    }
}

pub(super) fn cached_children(
    el: &IUIAutomationElement,
    cache: &IUIAutomationCacheRequest,
    children_cached: bool,
) -> windows::core::Result<Option<(IUIAutomationElementArray, i32)>> {
    // SAFETY: A refreshed cache contains only the element and its immediate children. Distinguish
    // a successful null child array (no children) from a COM error before wrapping the interface.
    unsafe {
        let updated;
        let source = if children_cached {
            el
        } else {
            updated = el.BuildUpdatedCache(cache)?;
            &updated
        };
        let mut raw = std::ptr::null_mut();
        (source.vtable().GetCachedChildren)(source.as_raw(), &mut raw).ok()?;
        if raw.is_null() {
            return Ok(None);
        }
        let children = IUIAutomationElementArray::from_raw(raw);
        let count = children.Length()?;
        Ok(Some((children, count)))
    }
}

/// Pure non-container UIA leaf controls whose `BuildUpdatedCache(TreeScope_Children)` round-trip
/// never yields interactive descendants.
#[allow(non_upper_case_globals, reason = "Win32 UIA SDK constant names")]
fn is_uia_leaf_control(id: UIA_CONTROLTYPE_ID) -> bool {
    matches!(
        id,
        UIA_TextControlTypeId
            | UIA_ImageControlTypeId
            | UIA_SeparatorControlTypeId
            | UIA_ThumbControlTypeId
            | UIA_ProgressBarControlTypeId
            | UIA_ScrollBarControlTypeId
    )
}

#[allow(non_upper_case_globals, reason = "Win32 UIA SDK constant names")]
fn is_web_structural_control(id: UIA_CONTROLTYPE_ID) -> bool {
    matches!(
        id,
        UIA_GroupControlTypeId
            | UIA_PaneControlTypeId
            | UIA_TableControlTypeId
            | UIA_ListControlTypeId
            | UIA_CustomControlTypeId
    )
}

#[allow(non_upper_case_globals, reason = "Win32 UIA SDK constant names")]
fn role_name(id: UIA_CONTROLTYPE_ID) -> &'static str {
    match id {
        UIA_WindowControlTypeId => "window",
        UIA_ButtonControlTypeId | UIA_SplitButtonControlTypeId => "button",
        UIA_CheckBoxControlTypeId => "check_box",
        UIA_ComboBoxControlTypeId => "combo_box",
        UIA_EditControlTypeId => "edit",
        UIA_DocumentControlTypeId => "document",
        UIA_HyperlinkControlTypeId => "link",
        UIA_ImageControlTypeId => "image",
        UIA_ListControlTypeId => "list",
        UIA_ListItemControlTypeId => "list_item",
        UIA_MenuControlTypeId => "menu",
        UIA_MenuBarControlTypeId => "menu_bar",
        UIA_MenuItemControlTypeId => "menu_item",
        UIA_RadioButtonControlTypeId => "radio_button",
        UIA_SliderControlTypeId => "slider",
        UIA_SpinnerControlTypeId => "spin_button",
        UIA_TabControlTypeId => "tab_group",
        UIA_TabItemControlTypeId => "tab",
        UIA_TextControlTypeId => "static_text",
        UIA_ToolBarControlTypeId => "toolbar",
        UIA_ToolTipControlTypeId => "tooltip",
        UIA_TreeControlTypeId => "tree",
        UIA_TreeItemControlTypeId => "tree_item",
        UIA_TableControlTypeId | UIA_DataGridControlTypeId => "table",
        UIA_GroupControlTypeId | UIA_PaneControlTypeId => "group",
        _ => "control",
    }
}
