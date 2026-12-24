use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, POINT, S_FALSE, S_OK, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::Input::KeyboardAndMouse::{IsWindowEnabled, VK_BACK};
use windows::Win32::UI::WindowsAndMessaging::{
    CWP_SKIPINVISIBLE, ChildWindowFromPointEx, FindWindowExW, GA_ROOT, GetAncestor, GetDlgCtrlID, GetForegroundWindow, GetParent,
    PostMessageW, SMTO_ABORTIFHUNG, SMTO_BLOCK, SendMessageTimeoutW, WM_ACTIVATE, WM_CHAR, WM_COMMAND, WM_KEYDOWN, WM_KEYUP,
    WM_KILLFOCUS, WM_SETFOCUS,
    WM_SETTEXT, WS_CHILD,
};
use windows::core::{BSTR, Interface, PCWSTR, w};

use crate::driver::{DriverError, RevocationFence};
use crate::platform::planner::WINDOWS_UIA_CACHE_SPEC;
use crate::policy::{blocked_menu_item_reason_in_mode, is_sensitive_field_label, plain_label};
use crate::protocol::{DeliveryMode, Rect, ScrollDirection, TextSelectionMode};
use crate::receipt::{ActionEffect, ReadbackEvidence, RefusalCode};
use crate::tree::{AxFlags, AxNode};

use super::contract::{
    BinaryState, CycleGuard, WindowElementIdTable, is_disconnected_hresult, is_stale_uia_hresult,
    refused_windows_chord, set_binary_state,
};
use super::logic::{
    DWM_BORDER_TOLERANCE_PX, LiveCheckFailure, RebindCandidate, RebindTarget, WindowRootParentKind,
    background_type_text_next_value, can_accept_container_ancestor_hit, can_dispatch_semantic_click,
    can_fallback_semantic_click_for_chrome_obstruction, element_needs_scroll_into_view,
    evaluate_value_pattern_readback, hwnd_matches_target, is_chromium_class, is_native_win32_checkbox, is_native_win32_combobox_class,
    is_native_richedit_class, is_native_win32_edit_class, is_native_win32_pushbutton, is_native_win32_radiobutton,
    is_win32_edit_writable_non_password, normalize_uia_name, option_label_matches, point_in_rect_with_tolerance,
    point_to_screen_pixel_with_dwm_tolerance, select_rebind_candidate, splice_text_pattern_selection,
    values_match_with_newlines, visible_point_in_window_with_tolerance, window_root_identity_valid,
};
use super::runtime_id;
use super::window::{
    bounds as window_bounds, class_name, find_same_pid_combo_lbox, owned_by, owned_by_frame_or_core, owns_popup,
    pid_matches, rect_from_raw, uwp_core_window_pid, window_styles,
};

struct Apartment;

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: Constructed only for S_OK/S_FALSE from CoInitializeEx on this thread.
        unsafe { CoUninitialize() };
    }
}

struct ThreadUiaState {
    // Release requests and client before CoUninitialize, including at thread exit.
    observer: Option<Observer>,
    client: Option<IUIAutomation>,
    _apartment: Apartment,
}

fn init_thread_mta() -> Result<Apartment, DriverError> {
    // SAFETY: Initializes COM MTA once for the lifetime of this thread. Reconnects only replace
    // the client and requests, leaving the apartment alive for outstanding COM interfaces.
    let status = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if matches!(status, S_OK | S_FALSE) {
        Ok(Apartment)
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
        // On by default: every pattern call first focuses its target, which brings a browser's window to the front.
        options.SetAutoSetFocus(false).map_err(os_error)?;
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
            *guard = Some(ThreadUiaState { observer: None, client: None, _apartment: init_thread_mta()? });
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

/// Invalidate this thread's cached `IUIAutomation` client so the next call transparently reconnects
/// without calling `CoUninitialize` underneath live COM interfaces.
pub(super) fn invalidate_uia() {
    THREAD_UIA_STATE.with(|slot| {
        if let Ok(mut guard) = slot.try_borrow_mut()
            && let Some(state) = guard.as_mut()
        {
            state.observer = None;
            state.client = None;
        }
    });
}

fn build_cache_request(uia: &IUIAutomation) -> windows::core::Result<IUIAutomationCacheRequest> {
    // SAFETY: Sets the cache filter to match the live path walker's Control View.
    unsafe {
        let request = uia.CreateCacheRequest()?;
        request.SetTreeFilter(&uia.ControlViewCondition()?)?;
        request.SetTreeScope(TreeScope_Element)?;
        for &id in WINDOWS_UIA_CACHE_SPEC.property_ids {
            request.AddProperty(UIA_PROPERTY_ID(id))?;
        }
        for id in [
            UIA_RuntimeIdPropertyId, // 30000. The shared list starts at BoundingRectangle (30001).
            UIA_AcceleratorKeyPropertyId,
            UIA_AriaRolePropertyId,
            UIA_IsDialogPropertyId,
            UIA_LegacyIAccessibleDefaultActionPropertyId,
            UIA_LegacyIAccessibleStatePropertyId,
            UIA_LegacyIAccessibleValuePropertyId,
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

/// Reads Control View children one provider call at a time. A Children or Subtree scope makes the app build
/// the whole answer in one call that UIA cannot cancel, so a list that never ends hangs the app for good.
#[derive(Clone)]
pub(super) struct ChildReader {
    walker: IUIAutomationTreeWalker,
    pub(super) request: IUIAutomationCacheRequest,
}

impl ChildReader {
    pub(super) fn new(uia: &IUIAutomation, request: IUIAutomationCacheRequest) -> windows::core::Result<Self> {
        // SAFETY: Creates a local read-only walker on this thread's client.
        Ok(Self { walker: unsafe { uia.ControlViewWalker()? }, request })
    }

    /// The first child of `parent`, or the sibling after `previous`. A successful null pointer means no more.
    pub(super) fn next(
        &self, parent: &IUIAutomationElement, previous: Option<&IUIAutomationElement>,
    ) -> windows::core::Result<Option<IUIAutomationElement>> {
        let (table, walker, request) = (self.walker.vtable(), self.walker.as_raw(), self.request.as_raw());
        let mut raw = std::ptr::null_mut();
        // SAFETY: Live COM pointers from one client. A non-null result transfers one reference to us.
        unsafe {
            match previous {
                Some(el) => (table.GetNextSiblingElementBuildCache)(walker, el.as_raw(), request, &mut raw),
                None => (table.GetFirstChildElementBuildCache)(walker, parent.as_raw(), request, &mut raw),
            }
            .ok()?;
            Ok((!raw.is_null()).then(|| IUIAutomationElement::from_raw(raw)))
        }
    }
}

/// Breadth-first Control View search below `root`, stopping at `deadline` or the node limit. `Break` ends it early.
/// Returns whether every descendant was visited.
fn search_descendants(
    reader: &ChildReader, root: &IUIAutomationElement, deadline: Instant,
    mut visit: impl FnMut(IUIAutomationElement) -> std::ops::ControlFlow<()>,
) -> bool {
    let mut queue = std::collections::VecDeque::from([root.clone()]);
    let mut remaining = WINDOWS_UIA_CACHE_SPEC.max_nodes;
    let mut complete = true;
    while let Some(parent) = queue.pop_front() {
        let mut previous = None;
        loop {
            if remaining == 0 || Instant::now() >= deadline {
                return false;
            }
            remaining -= 1;
            let child = match reader.next(&parent, previous.as_ref()) {
                Ok(Some(child)) => child,
                Ok(None) => break,
                Err(_) => {
                    complete = false;
                    break;
                }
            };
            if visit(child.clone()).is_break() {
                return false;
            }
            queue.push_back(child.clone());
            previous = Some(child);
        }
    }
    complete
}

/// Immutable request templates belong to this thread's client. Never retain elements between reads.
#[derive(Clone)]
pub(super) struct Observer {
    pub(super) uia: IUIAutomation,
    pub(super) children: ChildReader,
}

impl Observer {
    pub(super) fn new() -> Result<Self, DriverError> {
        if let Some(observer) = THREAD_UIA_STATE.with_borrow(|s| s.as_ref()?.observer.clone()) {
            return Ok(observer);
        }
        let mut uia = cached_uia()?;
        let request = match build_cache_request(&uia) {
            Err(err) if is_disconnected_error(&err) => {
                invalidate_uia();
                uia = cached_uia()?;
                build_cache_request(&uia).map_err(os_error)?
            }
            result => result.map_err(os_error)?,
        };
        let children = ChildReader::new(&uia, request).map_err(os_error)?;
        let observer = Self { uia, children };
        THREAD_UIA_STATE.with_borrow_mut(|s| {
            if let Some(state) = s {
                state.observer = Some(observer.clone());
            }
        });
        Ok(observer)
    }

    pub(super) fn read<T>(&mut self, query: impl Fn(&Self) -> windows::core::Result<T>) -> Result<T, DriverError> {
        match query(self) {
            Err(err) if is_disconnected_error(&err) => {
                invalidate_uia();
                *self = Self::new()?;
                query(self).map_err(os_error)
            }
            result => result.map_err(os_error),
        }
    }

    pub(super) fn root(&mut self, hwnd: HWND, pid: u32) -> Result<IUIAutomationElement, DriverError> {
        // SAFETY: Read-only Control View request on the verified HWND.
        let root = self.read(|client| unsafe { client.uia.ElementFromHandleBuildCache(hwnd, &client.children.request) })
            .map_err(|_| DriverError::refused(RefusalCode::SurfaceIdentityUnproven, "could not read the UIA HWND subtree"))?;
        if !verify_window_root(&self.uia, &root, hwnd, pid) {
            return Err(DriverError::refused(RefusalCode::SurfaceIdentityUnproven, "UIA window root does not match the native HWND"));
        }
        Ok(root)
    }
}

#[test]
fn observer_reuses_an_element_scoped_request_until_reconnect() -> Result<(), DriverError> {
    let first = Observer::new()?;
    assert_eq!(first.children.request, Observer::new()?.children.request);
    // SAFETY: The request was created in this test thread's MTA.
    assert_eq!(unsafe { first.children.request.TreeScope() }.map_err(os_error)?, TreeScope_Element);
    invalidate_uia();
    assert_ne!(first.children.request, Observer::new()?.children.request);
    Ok(())
}

/// Retry a handle lookup once on disconnect.
pub(super) fn element_from_handle_resilient(
    uia: &mut IUIAutomation,
    hwnd: HWND,
) -> windows::core::Result<IUIAutomationElement> {
    // SAFETY: Read-only UIA query for the verified native HWND.
    match unsafe { uia.ElementFromHandle(hwnd) } {
        Ok(el) => Ok(el),
        Err(err) if is_disconnected_error(&err) => {
            invalidate_uia();
            let Ok(fresh) = cached_uia() else { return Err(err) };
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
    pub(super) supports_expand: bool,
    pub(super) supports_legacy_action: bool,
    pub(super) supports_legacy_value: bool,
    runtime_id: Vec<i32>,
    control_type: UIA_CONTROLTYPE_ID,
    automation_id: String,
    name: String,
    bounds: Option<Rect>,
    path: Vec<i32>,
}

impl CachedWinElement {
    pub(super) fn is_combo_box(&self) -> bool {
        self.control_type == UIA_ComboBoxControlTypeId
    }

    pub(super) fn cached_name(&self) -> &str {
        &self.name
    }
}

const ANCESTOR_LIMIT: usize = 256;
const FALLBACK_RESOLVE_TIMEOUT: Duration = Duration::from_millis(500);

fn belongs_to_window_inner(
    uia: &IUIAutomation,
    el: &IUIAutomationElement,
    hwnd: HWND,
    pid: u32,
    allow_owned_popup: bool,
) -> bool {
    let core_pid = uwp_core_window_pid(hwnd);
    // SAFETY: Reads only current UIA/Win32 metadata. Refuses foreign PID or unowned native child ancestry.
    unsafe {
        let Ok(walker) = uia.RawViewWalker() else { return false };
        let mut cur = el.clone();
        for _ in 0..=ANCESTOR_LIMIT {
            if !cur.CurrentProcessId().ok().is_some_and(|v| pid_matches(v as u32, pid, core_pid)) {
                return false;
            }
            let Ok(native) = cur.CurrentNativeWindowHandle() else { return false };
            if !native.0.is_null() {
                if !(owned_by(native, pid) || core_pid.is_some_and(|cp| owned_by(native, cp))) {
                    return false;
                }
                let root_hwnd = GetAncestor(native, GA_ROOT);
                let is_owned = allow_owned_popup && owns_popup(hwnd, root_hwnd, pid);
                return hwnd_matches_target(
                    root_hwnd.0 as usize as u64,
                    hwnd.0 as usize as u64,
                    is_owned,
                    allow_owned_popup,
                );
            }
            let Ok(parent) = walker.GetParentElement(&cur) else { return false };
            cur = parent;
        }
        false
    }
}

pub(super) fn belongs_to_window(uia: &IUIAutomation, el: &IUIAutomationElement, hwnd: HWND, pid: u32) -> bool {
    belongs_to_window_inner(uia, el, hwnd, pid, false)
}

pub(super) fn belongs_to_window_or_owned_popup(
    uia: &IUIAutomation,
    el: &IUIAutomationElement,
    hwnd: HWND,
    pid: u32,
) -> bool {
    belongs_to_window_inner(uia, el, hwnd, pid, true)
}

/// Verify that a UIA element returned directly by `ElementFromHandle*(hwnd)` validly represents
/// the live, same-PID native `hwnd` (including custom-provider owned dialogs whose root omits
/// `NativeWindowHandle`), while remaining strictly fail-closed on closed/recycled or cross-PID HWNDs.
pub(super) fn verify_window_root(
    uia: &IUIAutomation,
    root: &IUIAutomationElement,
    hwnd: HWND,
    pid: u32,
) -> bool {
    let target_owned = owned_by(hwnd, pid);
    if !target_owned {
        return false;
    }
    let core_pid = uwp_core_window_pid(hwnd);
    // SAFETY: Read-only UIA/Win32 queries validating live PID, native HWND, and raw parent identity.
    unsafe {
        let el_pid_ok = root
            .CurrentProcessId()
            .ok()
            .and_then(|v| u32::try_from(v).ok())
            .is_some_and(|p| pid_matches(p, pid, core_pid));
        if !el_pid_ok {
            return false;
        }
        let Ok(native) = root.CurrentNativeWindowHandle() else {
            return false;
        };
        let (native_id, native_owned, ga_root, parent_kind) = if !native.0.is_null() {
            let owned = owned_by_frame_or_core(native, pid, core_pid);
            let ga = GetAncestor(native, GA_ROOT);
            let ga_id = (!ga.0.is_null()).then_some(ga.0 as usize as u64);
            (Some(native.0 as usize as u64), owned, ga_id, WindowRootParentKind::Other)
        } else {
            let parent_kind = uia
                .RawViewWalker()
                .ok()
                .map_or(WindowRootParentKind::Other, |walker| match walker.GetParentElement(root) {
                    Err(_) => WindowRootParentKind::DesktopOrNone,
                    Ok(parent) => {
                        if uia
                            .GetRootElement()
                            .ok()
                            .is_some_and(|desktop| uia.CompareElements(&desktop, &parent).is_ok_and(|b| b.as_bool()))
                        {
                            WindowRootParentKind::DesktopOrNone
                        } else if let Some(parent_root) = element_root_hwnd(uia, &parent, pid, core_pid)
                            && owns_popup(parent_root, hwnd, pid)
                        {
                            WindowRootParentKind::SamePidOwnerWindow
                        } else {
                            WindowRootParentKind::Other
                        }
                    }
                });
            (None, false, None, parent_kind)
        };
        window_root_identity_valid(
            hwnd.0 as usize as u64,
            owned_by(hwnd, pid),
            el_pid_ok,
            native_id,
            native_owned,
            ga_root,
            parent_kind,
        )
    }
}

/// Resolve the nearest non-null same-PID native HWND hosting `el` (for example `Chrome_RenderWidgetHostHWND`
/// or the top-level window HWND).
pub(super) fn element_nearest_hwnd_for(
    uia: &IUIAutomation,
    el: &IUIAutomationElement,
    pid: u32,
    core_pid: Option<u32>,
) -> Option<HWND> {
    // SAFETY: Read-only raw walker creation on the live UIA instance.
    let walker = unsafe { uia.RawViewWalker() }.ok()?;
    element_nearest_hwnd(&walker, el, pid, core_pid)
}

fn element_nearest_hwnd(
    walker: &IUIAutomationTreeWalker,
    el: &IUIAutomationElement,
    pid: u32,
    core_pid: Option<u32>,
) -> Option<HWND> {
    // SAFETY: Read-only raw ancestor walk verifying same-PID ownership.
    unsafe {
        let mut cur = el.clone();
        for _ in 0..=ANCESTOR_LIMIT {
            if !cur.CurrentProcessId().ok().is_some_and(|v| pid_matches(v as u32, pid, core_pid)) {
                return None;
            }
            let native = cur.CurrentNativeWindowHandle().ok()?;
            if !native.0.is_null() {
                return owned_by_frame_or_core(native, pid, core_pid).then_some(native);
            }
            cur = walker.GetParentElement(&cur).ok()?;
        }
        None
    }
}

/// True when `el` is a live dialog/alertdialog/modal UIA element (native or in-DOM ARIA dialog).
pub(super) fn is_dialog_element(el: &IUIAutomationElement) -> bool {
    // SAFETY: Read-only live UIA property/pattern queries on a verified element.
    unsafe {
        if let Ok(aria) = el.CurrentAriaRole()
            && aria.to_string().split_ascii_whitespace().any(|r| matches!(r, "dialog" | "alertdialog"))
        {
            return true;
        }
        if el.cast::<IUIAutomationElement9>().ok().and_then(|e| e.CurrentIsDialog().ok()).is_some_and(|b| b.as_bool()) {
            return true;
        }
        el.CurrentControlType().ok() == Some(UIA_WindowControlTypeId)
            && el
                .GetCurrentPatternAs::<IUIAutomationWindowPattern>(UIA_WindowPatternId)
                .ok()
                .and_then(|p| p.CurrentIsModal().ok())
                .is_some_and(|b| b.as_bool())
    }
}

/// Resolve the top-level native root HWND (`GA_ROOT`) owning `el` for a verified `pid` / UWP `core_pid`.
pub(super) fn element_root_hwnd(
    uia: &IUIAutomation,
    el: &IUIAutomationElement,
    pid: u32,
    core_pid: Option<u32>,
) -> Option<HWND> {
    // SAFETY: Read-only raw ancestor walk verifying process ownership before returning `GA_ROOT`.
    unsafe {
        let walker = uia.RawViewWalker().ok()?;
        let mut cur = el.clone();
        for _ in 0..=ANCESTOR_LIMIT {
            if !cur.CurrentProcessId().ok().is_some_and(|v| pid_matches(v as u32, pid, core_pid)) {
                return None;
            }
            let native = cur.CurrentNativeWindowHandle().ok()?;
            if !native.0.is_null() {
                if !(owned_by(native, pid) || core_pid.is_some_and(|cp| owned_by(native, cp))) {
                    return None;
                }
                let root = GetAncestor(native, GA_ROOT);
                return (!root.0.is_null()).then_some(root);
            }
            cur = walker.GetParentElement(&cur).ok()?;
        }
        None
    }
}

fn is_ancestor_of(
    uia: &IUIAutomation,
    walker: &IUIAutomationTreeWalker,
    candidate_ancestor: &IUIAutomationElement,
    descendant: &IUIAutomationElement,
) -> bool {
    // SAFETY: Bounded read-only UIA raw ancestor walk comparing COM element identities.
    unsafe {
        let mut cur = descendant.clone();
        for _ in 0..=ANCESTOR_LIMIT {
            let Ok(parent) = walker.GetParentElement(&cur) else {
                return false;
            };
            if uia.CompareElements(candidate_ancestor, &parent).is_ok_and(|b| b.as_bool()) {
                return true;
            }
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
            if !verify_window_root(uia, &root, hwnd, pid) {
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
        let stale_or_outside = |err: windows::core::Error, stale_msg: &'static str| {
            if is_disconnected_error(&err) {
                invalidate_uia();
            }
            if is_stale_uia_hresult(err.code().0) {
                ActionEffect::refused(RefusalCode::StaleElement, stale_msg)
            } else {
                outside()
            }
        };
        // SAFETY: Walks read-only COM interfaces. A missing or unverifiable ancestor rejects the destination.
        unsafe {
            if mode == DeliveryMode::Background && el.CurrentControlType().ok() == Some(UIA_ButtonControlTypeId)
                && (!el.CurrentIsEnabled().is_ok_and(|enabled| enabled.as_bool())
                    || !el.CurrentNativeWindowHandle().is_ok_and(|hwnd| hwnd.0.is_null() || IsWindowEnabled(hwnd).as_bool()))
            {
                return Err(refuse("background button is disabled or its enabled state cannot be verified"));
            }
            let mut current = el.clone();
            let mut matched = expected.is_none();
            for _ in 0..=ANCESTOR_LIMIT {
                let raw_pid = current
                    .CurrentProcessId()
                    .map_err(|err| stale_or_outside(err, "live UIA element became unavailable"))?;
                let cur_pid = u32::try_from(raw_pid).map_err(|_| outside())?;
                if !pid_matches(cur_pid, self.pid, self.core_pid) {
                    return Err(outside());
                }
                safe_control(&current, mode)?;
                if !matched && let Some(expected) = expected {
                    matched = self
                        .uia
                        .CompareElements(expected, &current)
                        .map_err(|err| stale_or_outside(err, "live UIA target comparison became unavailable"))?
                        .as_bool();
                }
                if self
                    .uia
                    .CompareElements(&self.root, &current)
                    .map_err(|err| stale_or_outside(err, "live UIA root comparison became unavailable"))?
                    .as_bool()
                    || current.CurrentNativeWindowHandle().ok() == Some(self.hwnd)
                {
                    return if matched { Ok(()) } else { Err(outside()) };
                }
                let verified_child_hwnd = if let Ok(native) = current.CurrentNativeWindowHandle()
                    && !native.0.is_null()
                    && owned_by_frame_or_core(native, self.pid, self.core_pid)
                {
                    let ga = GetAncestor(native, GA_ROOT);
                    if ga == native && owns_popup(self.hwnd, native, self.pid) {
                        return if matched { Ok(()) } else { Err(outside()) };
                    }
                    ga == self.hwnd || owns_popup(self.hwnd, ga, self.pid)
                } else {
                    false
                };
                match self.walker.GetParentElement(&current) {
                    Ok(parent) => current = parent,
                    Err(err) => {
                        if verified_child_hwnd && matched {
                            safe_control(&self.root, mode)?;
                            return Ok(());
                        }
                        return Err(stale_or_outside(err, "UIA element detached from live tree"));
                    }
                }
            }
        }
        Err(outside())
    }

    /// Occlusion-independent check for whether `point` (physical screen pixels) falls inside any
    /// live UIA password field under `self.root`. Used by occluded background coordinate clicks
    /// instead of global `ElementFromPoint`.
    pub(super) fn point_hits_password_control(&self, point: POINT, element_checked: bool) -> Result<bool, ActionEffect> {
        let pt = (f64::from(point.x), f64::from(point.y));
        let reader = build_rebind_cache_request(self.uia).and_then(|request| ChildReader::new(self.uia, request))
            .map_err(|_| refuse("could not query live UIA password controls"))?;
        let mut hit = false;
        let complete = search_descendants(&reader, &self.root, Instant::now() + Duration::from_millis(1500), |el| {
            // SAFETY: Reads only properties in the element's cache.
            hit = unsafe {
                el.CachedIsPassword().is_ok_and(|v| v.as_bool())
                    && !el.CachedIsOffscreen().is_ok_and(|v| v.as_bool())
                    && el.CachedBoundingRectangle()
                        .is_ok_and(|raw| point_in_rect_with_tolerance(pt, rect_from_raw(raw), 2.0))
            };
            if hit { std::ops::ControlFlow::Break(()) } else { std::ops::ControlFlow::Continue(()) }
        });
        // `expected` was already checked live. A bare point needs the whole window ruled out.
        if !hit && !complete && !element_checked {
            return Err(refuse("window is too large to rule out a password field at this point; target an element instead"));
        }
        Ok(hit)
    }

    /// Verify a pointer hit-test element `hit` at `point` against optional `expected` target:
    /// accepts either `hit` being `expected` / a descendant of `expected` (normal case), OR `hit`
    /// being a verified container ancestor of a live, enabled, onscreen `expected` element whose
    /// live bounding rectangle contains `point` (handling providers whose `ElementFromPoint` stops
    /// at a `Pane`/`Document`/`Window` container without weakening occlusion security).
    pub(super) fn check_pointer_hit(
        &self,
        hit: &IUIAutomationElement,
        expected: Option<&IUIAutomationElement>,
        point: POINT,
        mode: DeliveryMode,
    ) -> Result<(), ActionEffect> {
        let Err(err) = self.check(hit, expected, mode) else {
            return Ok(());
        };
        let Some(exp) = expected else {
            return Err(err);
        };
        if err.refusal_code() != Some(RefusalCode::CoveredTarget) {
            return Err(err);
        }
        // Both `exp` and `hit` must independently pass full PID/window/security checks.
        self.check(exp, None, mode)?;
        self.check(hit, None, mode)?;
        // SAFETY: Read-only UIA queries checking container-ancestor hit invariants.
        let allowed = unsafe {
            let hit_ct = hit.CurrentControlType().map(|ct| ct.0).unwrap_or_default();
            let hit_native = hit.CurrentNativeWindowHandle().ok().filter(|h| !h.0.is_null());
            let hit_hosts_expected_hwnd = hit_native.is_some_and(|hn| {
                let ct = UIA_CONTROLTYPE_ID(hit_ct);
                (ct == UIA_DocumentControlTypeId || ct == UIA_WindowControlTypeId || ct == UIA_PaneControlTypeId)
                    && (hn == self.hwnd || Some(hn) == element_nearest_hwnd(&self.walker, exp, self.pid, self.core_pid))
            });
            let hit_is_ancestor = hit_hosts_expected_hwnd || is_ancestor_of(self.uia, &self.walker, hit, exp);
            let exp_enabled = exp.CurrentIsEnabled().is_ok_and(|b| b.as_bool());
            let exp_offscreen = !exp.CurrentIsOffscreen().is_ok_and(|b| !b.as_bool());
            can_accept_container_ancestor_hit(
                hit_is_ancestor,
                hit_ct,
                exp_enabled,
                exp_offscreen,
                live_bounds(exp),
                (f64::from(point.x), f64::from(point.y)),
            )
        };
        if allowed { Ok(()) } else { Err(err) }
    }

    /// True when `hit` at an in-window point is strictly non-sensitive, non-dialog container chrome
    /// inside the exact same native root HWND as `expected` (never a foreign window, separate modal
    /// dialog HWND, in-DOM dialog overlay, or another interactive control).
    pub(super) fn is_container_chrome_obstruction(
        &self,
        hit: &IUIAutomationElement,
        expected: &IUIAutomationElement,
        hit_in_verified_window: bool,
        has_semantic_click_op: bool,
        mode: DeliveryMode,
    ) -> bool {
        if !hit_in_verified_window || !has_semantic_click_op {
            return false;
        }
        let hit_safe = self.check(hit, None, mode).is_ok();
        if !hit_safe || self.check(expected, None, mode).is_err() {
            return false;
        }
        let hit_root = element_root_hwnd(self.uia, hit, self.pid, self.core_pid);
        let exp_root = element_root_hwnd(self.uia, expected, self.pid, self.core_pid);
        let same_root_hwnd = hit_root.is_some() && hit_root == exp_root;
        // SAFETY: Read-only UIA queries checking dialog ancestry and container control type.
        let (hit_or_ancestor_is_dialog, hit_ct) = unsafe {
            let mut is_dialog = false;
            let mut cur = hit.clone();
            for _ in 0..=ANCESTOR_LIMIT {
                if self.uia.CompareElements(&self.root, &cur).is_ok_and(|b| b.as_bool()) {
                    break;
                }
                if is_dialog_element(&cur) {
                    is_dialog = true;
                    break;
                }
                let Ok(parent) = self.walker.GetParentElement(&cur) else {
                    break;
                };
                cur = parent;
            }
            let hit_ct = hit.CurrentControlType().map(|ct| ct.0).unwrap_or_default();
            (is_dialog, hit_ct)
        };
        can_fallback_semantic_click_for_chrome_obstruction(
            has_semantic_click_op,
            hit_in_verified_window,
            same_root_hwnd,
            hit_safe,
            hit_or_ancestor_is_dialog,
            hit_ct,
        )
    }
}

fn input_role(role: UIA_CONTROLTYPE_ID) -> bool {
    role == UIA_EditControlTypeId || role == UIA_ComboBoxControlTypeId || role == UIA_SpinnerControlTypeId
}

pub(super) fn classify_check_error(effect: &ActionEffect) -> LiveCheckFailure {
    match effect.refusal_code() {
        Some(
            RefusalCode::PasswordField
            | RefusalCode::SensitiveField
            | RefusalCode::BlockedKeyChord
            | RefusalCode::LeaseRevoked
            | RefusalCode::ScreenLocked
            | RefusalCode::PermissionDenied
            | RefusalCode::UserActive
            | RefusalCode::WindowMoved,
        ) => LiveCheckFailure::SecurityRefusal,
        Some(RefusalCode::StaleElement) => LiveCheckFailure::StaleOrDetached,
        Some(RefusalCode::CoveredTarget) => LiveCheckFailure::WindowMismatch,
        _ => LiveCheckFailure::OtherRefusal,
    }
}

fn stale_or_refuse(err: windows::core::Error, fallback_msg: &'static str) -> ActionEffect {
    if is_disconnected_error(&err) {
        invalidate_uia();
    }
    if is_stale_uia_hresult(err.code().0) {
        ActionEffect::refused(RefusalCode::StaleElement, fallback_msg)
    } else {
        refuse(fallback_msg)
    }
}

pub(super) fn safe_control(el: &IUIAutomationElement, mode: DeliveryMode) -> Result<(), ActionEffect> {
    // SAFETY: Reads live security properties immediately before the associated mutation.
    unsafe {
        match el.CurrentIsPassword() {
            Ok(value) if !value.as_bool() => {}
            Ok(_) => {
                return Err(ActionEffect::refused(RefusalCode::PasswordField, "live UIA target is a password field"));
            }
            Err(err) => return Err(stale_or_refuse(err, "could not read live UIA IsPassword")),
        }
        let raw = el
            .CurrentName()
            .map_err(|err| stale_or_refuse(err, "could not read live UIA name"))?
            .to_string();
        let name = plain_label(&raw, usize::MAX);
        let role = el
            .CurrentControlType()
            .map_err(|err| stale_or_refuse(err, "could not verify live UIA role"))?;
        if is_sensitive_field_label(&name)
            && (input_role(role)
                || el
                    .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                    .is_ok_and(|p| !p.CurrentIsReadOnly().is_ok_and(|v| v.as_bool())))
        {
            return Err(ActionEffect::refused(RefusalCode::SensitiveField, "live UIA target is a sensitive field"));
        }
        if role == UIA_MenuItemControlTypeId {
            let shortcut = el
                .CurrentAcceleratorKey()
                .map_err(|err| stale_or_refuse(err, "could not verify live UIA accelerator"))?
                .to_string();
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

fn element_in_verified_window(
    uia: &IUIAutomation,
    verified_root: &IUIAutomationElement,
    el: &IUIAutomationElement,
    hwnd: HWND,
    pid: u32,
) -> bool {
    if belongs_to_window_or_owned_popup(uia, el, hwnd, pid) {
        return true;
    }
    let core_pid = uwp_core_window_pid(hwnd);
    // SAFETY: Fallback ancestor walk anchored strictly to the already-verified `verified_root`
    // (handles custom-provider owned dialogs whose root omits `NativeWindowHandle`).
    unsafe {
        let Ok(walker) = uia.RawViewWalker() else {
            return false;
        };
        let mut cur = el.clone();
        for _ in 0..=ANCESTOR_LIMIT {
            if !cur.CurrentProcessId().ok().is_some_and(|v| pid_matches(v as u32, pid, core_pid)) {
                return false;
            }
            if uia.CompareElements(verified_root, &cur).is_ok_and(|b| b.as_bool()) {
                return owned_by(hwnd, pid);
            }
            let Ok(parent) = walker.GetParentElement(&cur) else {
                return false;
            };
            cur = parent;
        }
        false
    }
}

fn verify_resolved_element(
    uia: &IUIAutomation,
    verified_root: &IUIAutomationElement,
    el: &IUIAutomationElement,
    hwnd: HWND,
    pid: u32,
    cached: &CachedWinElement,
) -> bool {
    // SAFETY: Verifies live identity properties match the pinned snapshot metadata.
    let props_match = unsafe {
        let ct_ok = el.CurrentControlType().ok() == Some(cached.control_type);
        let live_auto = el.CurrentAutomationId().ok().map(|id| id.to_string()).unwrap_or_default();
        let auto_ok = cached.automation_id.is_empty() || live_auto == cached.automation_id;
        let name_ok = if cached.runtime_id.is_empty() {
            let want = normalize_uia_name(&cached.name);
            want.is_empty()
                || el.CurrentName().ok().is_some_and(|n| normalize_uia_name(&n.to_string()) == want)
        } else {
            true
        };
        ct_ok && auto_ok && name_ok
    };
    let rid_ok = cached.runtime_id.is_empty() || runtime_id::live(el).as_deref() == Some(cached.runtime_id.as_slice());
    props_match && rid_ok && element_in_verified_window(uia, verified_root, el, hwnd, pid)
}

const REBIND_MAX_CANDIDATES: usize = 256;
const SUBTREE_FIND_MAX_RESULTS: i32 = 1_024;

fn verify_rebound_element(
    uia: &IUIAutomation,
    verified_root: &IUIAutomationElement,
    el: &IUIAutomationElement,
    hwnd: HWND,
    pid: u32,
    cached: &CachedWinElement,
    mode: DeliveryMode,
) -> bool {
    if cached.is_password
        || !element_in_verified_window(uia, verified_root, el, hwnd, pid)
        || safe_control(el, mode).is_err()
    {
        return false;
    }
    // SAFETY: Verifies live control type, automation ID, and normalized name against the pinned
    // snapshot before accepting a stale-element rebind.
    unsafe {
        if el.CurrentControlType().ok() != Some(cached.control_type) {
            return false;
        }
        let want_auto = cached.automation_id.trim();
        if !want_auto.is_empty()
            && let Ok(live_auto) = el.CurrentAutomationId()
        {
            let live_auto = live_auto.to_string();
            let live_trimmed = live_auto.trim();
            if !live_trimmed.is_empty() && live_trimmed != want_auto {
                return false;
            }
        }
        let want_name = normalize_uia_name(&cached.name);
        if !want_name.is_empty() {
            let Ok(live_name) = el.CurrentName() else { return false };
            if normalize_uia_name(&live_name.to_string()) != want_name {
                return false;
            }
        }
        true
    }
}

fn build_rebind_cache_request(uia: &IUIAutomation) -> windows::core::Result<IUIAutomationCacheRequest> {
    // SAFETY: Read-only UIA cache request for runtime ID, PID, and rebind metadata.
    unsafe {
        let request = uia.CreateCacheRequest()?;
        request.SetTreeFilter(&uia.ControlViewCondition()?)?;
        request.SetTreeScope(TreeScope_Element)?;
        for prop in [
            UIA_RuntimeIdPropertyId,
            UIA_ProcessIdPropertyId,
            UIA_ControlTypePropertyId,
            UIA_NamePropertyId,
            UIA_AutomationIdPropertyId,
            UIA_BoundingRectanglePropertyId,
            UIA_IsPasswordPropertyId,
            UIA_IsOffscreenPropertyId,
            UIA_ValueIsReadOnlyPropertyId,
        ] {
            request.AddProperty(prop)?;
        }
        request.AddPattern(UIA_ValuePatternId)?;
        Ok(request)
    }
}

fn cached_rebind_candidate(el: &IUIAutomationElement, control_type: UIA_CONTROLTYPE_ID) -> RebindCandidate {
    // SAFETY: All properties below were requested in `build_rebind_cache_request`.
    unsafe {
        let is_password = !el.CachedIsPassword().is_ok_and(|p| !p.as_bool());
        let is_offscreen = !el.CachedIsOffscreen().is_ok_and(|o| !o.as_bool());
        let name = el.CachedName().ok().map(|s| s.to_string()).unwrap_or_default();
        let automation_id = el.CachedAutomationId().ok().map(|s| s.to_string()).unwrap_or_default();
        let bounds = el
            .CachedBoundingRectangle()
            .ok()
            .map(rect_from_raw)
            .filter(|r| r.width > 0.0 && r.height > 0.0);
        let is_writable_value = el
            .GetCachedPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            .ok()
            .and_then(|p| p.CachedIsReadOnly().ok())
            .is_some_and(|ro| !ro.as_bool());
        RebindCandidate {
            control_type: control_type.0,
            name,
            automation_id,
            bounds,
            is_password,
            is_offscreen,
            is_input_role: input_role(control_type),
            is_writable_value,
        }
    }
}

/// Fast single-RPC UIA subtree search filtered by `ControlType == cached.control_type`:
/// relocates exact `RuntimeId` matches across deep Chromium/Electron DOMs (even past thousands of
/// wrapper `<div>`s or offscreen scroll offsets) and performs strict fail-closed rebinding when a
/// dynamic re-render replaced `RuntimeId`. Browser windows only: a page's elements all exist already, while a native
/// list can make them up without end, and then this one call would hang the app.
///
/// Returns `Some(found)` when the search completed cleanly (even if `found` is `None`), or `None`
/// if the provider rejected `FindAllBuildCache` or truncated the result set (allowing BFS fallback).
fn find_by_control_type_subtree(
    uia: &IUIAutomation,
    verified_root: &IUIAutomationElement,
    hwnd: HWND,
    pid: u32,
    cached: &CachedWinElement,
    mode: DeliveryMode,
    deadline: Instant,
) -> Option<Option<IUIAutomationElement>> {
    if Instant::now() >= deadline {
        return None;
    }
    let cache = build_rebind_cache_request(uia).ok()?;
    // SAFETY: Read-only subtree search filtered by exact ControlType with cached element properties.
    let matches = unsafe {
        let cond =
            uia.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(cached.control_type.0)).ok()?;
        verified_root.FindAllBuildCache(TreeScope_Subtree, &cond, &cache).ok()?
    };
    // SAFETY: Length query on the returned COM array.
    let count = unsafe { matches.Length().ok()? };
    let core_pid = uwp_core_window_pid(hwnd);
    let mut visited = CycleGuard::default();
    let mut rebind_els: Vec<IUIAutomationElement> = Vec::new();
    let mut rebind_metas: Vec<RebindCandidate> = Vec::new();
    let mut truncated = count > SUBTREE_FIND_MAX_RESULTS;
    let limit = count.min(SUBTREE_FIND_MAX_RESULTS);

    for i in 0..limit {
        if Instant::now() >= deadline {
            truncated = true;
            break;
        }
        // SAFETY: `i` is within `0..limit` of the returned COM array.
        let Ok(el) = (unsafe { matches.GetElement(i) }) else {
            continue;
        };
        // SAFETY: `ProcessId` and `RuntimeId` were prefetched in `cache`.
        let (matches_pid, rid) = unsafe {
            let matches_pid = el
                .CachedProcessId()
                .ok()
                .and_then(|id| u32::try_from(id).ok())
                .is_some_and(|p| pid_matches(p, pid, core_pid));
            let rid = if matches_pid { runtime_id::cached(&el) } else { None };
            (matches_pid, rid)
        };
        if !matches_pid || !visited.enter(rid.as_deref()) {
            continue;
        }
        if !cached.runtime_id.is_empty()
            && rid.as_deref() == Some(cached.runtime_id.as_slice())
            && verify_resolved_element(uia, verified_root, &el, hwnd, pid, cached)
        {
            return Some(Some(el));
        }
        if !cached.is_password {
            if rebind_els.len() >= REBIND_MAX_CANDIDATES {
                truncated = true;
            } else {
                let meta = cached_rebind_candidate(&el, cached.control_type);
                rebind_els.push(el);
                rebind_metas.push(meta);
            }
        }
    }

    if truncated {
        return None;
    }
    if cached.is_password || rebind_metas.is_empty() || Instant::now() >= deadline {
        return Some(None);
    }
    let target = RebindTarget {
        control_type: cached.control_type.0,
        name: cached.name.clone(),
        automation_id: cached.automation_id.clone(),
        bounds: cached.bounds,
        is_password: cached.is_password,
    };
    let Some(winner) = select_rebind_candidate(&target, &rebind_metas) else {
        return Some(None);
    };
    let el = rebind_els.swap_remove(winner);
    Some(verify_rebound_element(uia, verified_root, &el, hwnd, pid, cached, mode).then_some(el))
}

fn find_by_runtime_id_or_rebind_bounded_walk(
    uia: &IUIAutomation,
    verified_root: &IUIAutomationElement,
    hwnd: HWND,
    pid: u32,
    cached: &CachedWinElement,
    mode: DeliveryMode,
    deadline: Instant,
) -> Option<IUIAutomationElement> {
    if Instant::now() >= deadline {
        return None;
    }
    let reader = ChildReader::new(uia, build_rebind_cache_request(uia).ok()?).ok()?;
    // SAFETY: Minimal read-only cache prefetch rooted at the verified HWND.
    let root = unsafe { uia.ElementFromHandleBuildCache(hwnd, &reader.request).ok()? };
    let core_pid = uwp_core_window_pid(hwnd);
    let mut visited = CycleGuard::default();
    let mut remaining = WINDOWS_UIA_CACHE_SPEC.max_nodes;
    let mut level = vec![(root, 0)];
    let mut rebind_els: Vec<IUIAutomationElement> = Vec::new();
    let mut rebind_metas: Vec<RebindCandidate> = Vec::new();

    while !level.is_empty() {
        let mut next_level = Vec::new();
        for (el, depth) in level {
            if remaining == 0 || Instant::now() >= deadline {
                return None;
            }
            remaining -= 1;
            // SAFETY: All properties below were requested in the bounded cache request.
            let (matches_pid, rid, candidate) = unsafe {
                let matches_pid = el
                    .CachedProcessId()
                    .ok()
                    .and_then(|id| u32::try_from(id).ok())
                    .is_some_and(|p| pid_matches(p, pid, core_pid));
                if !matches_pid {
                    (false, None, None)
                } else {
                    let rid = runtime_id::cached(&el);
                    let candidate = (!cached.is_password
                        && rebind_els.len() < REBIND_MAX_CANDIDATES
                        && el.CachedControlType().ok() == Some(cached.control_type))
                    .then(|| cached_rebind_candidate(&el, cached.control_type));
                    (true, rid, candidate)
                }
            };
            if !matches_pid {
                continue;
            }
            if !visited.enter(rid.as_deref()) {
                continue;
            }
            if !cached.runtime_id.is_empty()
                && rid.as_deref() == Some(cached.runtime_id.as_slice())
                && verify_resolved_element(uia, verified_root, &el, hwnd, pid, cached)
            {
                return Some(el);
            }
            if let Some(meta) = candidate {
                rebind_els.push(el.clone());
                rebind_metas.push(meta);
            }
            if depth >= WINDOWS_UIA_CACHE_SPEC.max_depth {
                continue;
            }
            let mut previous = None;
            while Instant::now() < deadline && next_level.len() < remaining {
                let Ok(Some(child)) = reader.next(&el, previous.as_ref()) else { break };
                previous = Some(child.clone());
                next_level.push((child, depth + 1));
            }
        }
        level = next_level;
    }

    if cached.is_password || rebind_metas.is_empty() || Instant::now() >= deadline {
        return None;
    }
    let target = RebindTarget {
        control_type: cached.control_type.0,
        name: cached.name.clone(),
        automation_id: cached.automation_id.clone(),
        bounds: cached.bounds,
        is_password: cached.is_password,
    };
    let winner = select_rebind_candidate(&target, &rebind_metas)?;
    let el = rebind_els.swap_remove(winner);
    verify_rebound_element(uia, verified_root, &el, hwnd, pid, cached, mode).then_some(el)
}

fn resolve_target_inner(
    uia: &IUIAutomation,
    hwnd: HWND,
    pid: u32,
    cached: Option<&CachedWinElement>,
    mode: DeliveryMode,
    allow_fast_path: bool,
) -> Result<IUIAutomationElement, ActionEffect> {
    let stale = || ActionEffect::refused(RefusalCode::StaleElement, "UIA target changed since observe");
    let cached = cached.ok_or_else(stale)?;
    if cached.is_password {
        return Err(ActionEffect::refused(RefusalCode::PasswordField, "UIA target is a password field"));
    }
    // SAFETY: Read-only UIA root lookup for the verified HWND.
    let root = unsafe { uia.ElementFromHandle(hwnd) }.map_err(|err| {
        if is_disconnected_error(&err) {
            invalidate_uia();
        }
        stale()
    })?;
    if !verify_window_root(uia, &root, hwnd, pid) {
        return Err(stale());
    }

    if allow_fast_path {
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
                verify_resolved_element(uia, &root, &el, hwnd, pid, cached).then_some(el)
            })()
        };
        if let Some(el) = path_match {
            match safe_control(&el, mode) {
                Ok(()) => return Ok(el),
                Err(err) if classify_check_error(&err) == LiveCheckFailure::SecurityRefusal => return Err(err),
                Err(_) => {
                    // Live handle went stale right after path traversal; fall through to rebind.
                }
            }
        }
    }

    // Relocate the exact `runtime_id`, or safely rebind after a re-render, one element per call.
    let deadline = Instant::now() + FALLBACK_RESOLVE_TIMEOUT;
    if is_chromium_class(&class_name(hwnd))
        && let Some(found) = find_by_control_type_subtree(uia, &root, hwnd, pid, cached, mode, deadline)
    {
        return found.ok_or_else(stale);
    }
    if let Some(el) = find_by_runtime_id_or_rebind_bounded_walk(uia, &root, hwnd, pid, cached, mode, deadline) {
        return Ok(el);
    }
    Err(stale())
}

pub(super) fn resolve_target(
    uia: &IUIAutomation,
    hwnd: HWND,
    pid: u32,
    cached: Option<&CachedWinElement>,
    mode: DeliveryMode,
) -> Result<IUIAutomationElement, ActionEffect> {
    resolve_target_inner(uia, hwnd, pid, cached, mode, true)
}

/// Force a fresh subtree/BFS rebind for a cached element whose live COM handle went stale
/// (`UIA_E_ELEMENTNOTAVAILABLE` / `E_FAIL` / detached parent) before any mutation was dispatched.
pub(super) fn rebind_target(
    uia: &IUIAutomation,
    hwnd: HWND,
    pid: u32,
    cached: Option<&CachedWinElement>,
    mode: DeliveryMode,
) -> Result<IUIAutomationElement, ActionEffect> {
    resolve_target_inner(uia, hwnd, pid, cached, mode, false)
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
    ExpandToggle,
    SetValue(&'a str),
    TypeTextBackground(&'a str),
    SelectOption(&'a str),
    SelectText {
        text: &'a str,
        prefix: Option<&'a str>,
        suffix: Option<&'a str>,
        mode: TextSelectionMode,
    },
    Scroll(ScrollDirection, f64),
}

pub(super) const CHROMIUM_BACKGROUND_CLICK_HINT: &str = "a background click in a Chromium/Electron window brings it to the front unless the target has an accessible default action; call app.foreground() first";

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

fn fenced_mutate(
    root: &WindowRoot<'_>,
    el: &IUIAutomationElement,
    mode: DeliveryMode,
    fence: &RevocationFence,
    name: &str,
    call: impl FnOnce() -> windows::core::Result<()>,
) -> Result<(), ActionEffect> {
    root.check(el, None, mode)?;
    super::desktop::require_unlocked().map_err(super::as_effect)?;
    fence.check()?;
    call().map_err(|error| {
        if is_disconnected_error(&error) {
            invalidate_uia();
        }
        ActionEffect::unverifiable(format!("UIA {name} returned {error}; effect not proven"))
    })
}

const STATE_SYSTEM_READONLY: u32 = 0x0000_0040;
const WIN32_MSG_TIMEOUT_MS: u32 = 500;
const CB_GETCOUNT: u32 = 0x0146;
const CB_GETCURSEL: u32 = 0x0147;
const CB_GETLBTEXT: u32 = 0x0148;
const CB_GETLBTEXTLEN: u32 = 0x0149;
const CB_SETCURSEL: u32 = 0x014E;
const CB_FINDSTRINGEXACT: u32 = 0x0158;
const CBN_SELCHANGE: u16 = 1;
const CBN_EDITCHANGE: u16 = 5;
const CBN_EDITUPDATE: u16 = 6;
const CBN_SELENDOK: u16 = 9;
const CBS_TYPE_MASK: u32 = 0x0003;
const CBS_DROPDOWNLIST: u32 = 0x0003;
const BM_GETCHECK: u32 = 0x00F0;
const BM_SETCHECK: u32 = 0x00F1;
const BS_CHECKBOX: u32 = 2;
const BS_AUTOCHECKBOX: u32 = 3;
const BS_3STATE: u32 = 5;
const BN_CLICKED: u16 = 0;

fn send_msg_timeout(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<usize> {
    let mut result = 0usize;
    // SAFETY: Bounded synchronous Win32 message dispatch with SMTO_ABORTIFHUNG preventing deadlock.
    let ok = unsafe {
        SendMessageTimeoutW(
            hwnd,
            msg,
            wparam,
            lparam,
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            WIN32_MSG_TIMEOUT_MS,
            Some(&mut result),
        )
    };
    (ok.0 != 0).then_some(result)
}

/// Resolve and verify `el`'s direct native Win32 control HWND when it belongs to `root`'s PID,
/// is enabled, and lives under `root.hwnd` or an owned popup.
pub(super) fn verified_native_control_hwnd(root: &WindowRoot<'_>, el: &IUIAutomationElement) -> Option<HWND> {
    // SAFETY: Read-only UIA/Win32 queries verifying native control ownership and enabled state.
    unsafe {
        let native = el.CurrentNativeWindowHandle().ok()?;
        if native.0.is_null()
            || !owned_by_frame_or_core(native, root.pid, root.core_pid)
            || !IsWindowEnabled(native).as_bool()
        {
            return None;
        }
        let ga = GetAncestor(native, GA_ROOT);
        (ga == root.hwnd || owns_popup(root.hwnd, ga, root.pid)).then_some(native)
    }
}

pub(super) const BUTTON_POSTED: &str = "Win32 WM_COMMAND(BN_CLICKED) posted in background without effect read-back";

pub(super) fn covered_button_command(
    root: &WindowRoot<'_>, button: HWND, bounds: Rect, origin: POINT,
) -> Result<(HWND, WPARAM), ActionEffect> {
    let unproven = || refuse("cannot verify covered WinForms pushbutton");
    // SAFETY: Read-only native handle query on the verified element.
    unsafe {
        let el = root.uia.ElementFromHandle(button).map_err(|_| unproven())?;
        root.check(&el, None, DeliveryMode::Background)?;
        let style = window_styles(button).0;
        if el.CurrentControlType().ok() != Some(UIA_ButtonControlTypeId)
            || el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId).is_err()
            || !el.CurrentIsOffscreen().is_ok_and(|off| !off.as_bool())
            || verified_native_control_hwnd(root, &el) != Some(button)
            || live_bounds(&el) != Some(bounds) || window_bounds(button) != Some(bounds)
            || style & WS_CHILD.0 == 0 || !is_native_win32_pushbutton(&class_name(button), style)
        {
            return Err(unproven());
        }
        let command = parent_command(root, button, BN_CLICKED).ok_or_else(unproven)?;
        let mut child = button;
        for _ in 0..ANCESTOR_LIMIT {
            let parent = verified_parent_hwnd(root, child).ok_or_else(unproven)?;
            let mut point = origin;
            if !IsWindowEnabled(parent).as_bool() || !ScreenToClient(parent, &mut point).as_bool()
                || ChildWindowFromPointEx(parent, point, CWP_SKIPINVISIBLE) != child
            {
                return Err(unproven());
            }
            if parent == root.hwnd {
                return parent_command(root, button, BN_CLICKED).filter(|&live| live == command).ok_or_else(unproven);
            }
            child = parent;
        }
        Err(unproven())
    }
}

fn parent_command(root: &WindowRoot<'_>, control: HWND, code: u16) -> Option<(HWND, WPARAM)> {
    let parent = verified_parent_hwnd(root, control)?;
    // SAFETY: Read-only control ID query on a verified same-PID child HWND.
    let ctrl_id = unsafe { GetDlgCtrlID(control) } as u16;
    Some((parent, WPARAM((usize::from(code) << 16) | usize::from(ctrl_id))))
}

/// Send `WM_COMMAND(MAKEWPARAM(ctrl_id, code), control)` to a verified control's same-PID parent.
fn notify_parent(root: &WindowRoot<'_>, control: HWND, code: u16) -> bool {
    parent_command(root, control, code).is_some_and(|(parent, wparam)| {
        send_msg_timeout(parent, WM_COMMAND, wparam, LPARAM(control.0 as isize)).is_some()
    })
}

fn verified_parent_hwnd(root: &WindowRoot<'_>, child: HWND) -> Option<HWND> {
    // SAFETY: Read-only parent query on a verified same-PID child control HWND.
    let parent = unsafe { GetParent(child) }.ok()?;
    (!parent.0.is_null() && owned_by_frame_or_core(parent, root.pid, root.core_pid)).then_some(parent)
}

fn click_win32_checkbox(
    root: &WindowRoot<'_>,
    el: &IUIAutomationElement,
    button: HWND,
    before: Option<bool>,
    fence: &RevocationFence,
) -> Result<(), ActionEffect> {
    let command = parent_command(root, button, BN_CLICKED).ok_or_else(|| refuse("cannot verify checkbox parent"))?;
    let style = window_styles(button).0;
    if style & WS_CHILD.0 == 0 || !matches!(style & 0x0f, BS_CHECKBOX | BS_AUTOCHECKBOX | BS_3STATE) {
        return Err(refuse("this native checkbox requires foreground()"));
    }
    let verify = || {
        root.check(el, None, DeliveryMode::Background)?;
        if verified_native_control_hwnd(root, el) != Some(button)
            || parent_command(root, button, BN_CLICKED) != Some(command)
            || !class_name(button).eq_ignore_ascii_case("Button")
            || window_styles(button).0 != style
        {
            return Err(refuse("checkbox changed before activation"));
        }
        super::desktop::require_unlocked().map_err(super::as_effect)?;
        fence.check()
    };
    verify()?;
    if style & 0x0f == BS_AUTOCHECKBOX {
        let checked = before.ok_or_else(|| refuse("checkbox state is unavailable"))?;
        let state = || send_msg_timeout(button, BM_GETCHECK, WPARAM(0), LPARAM(0));
        if state() != Some(usize::from(checked)) {
            return Err(refuse("checkbox changed before activation"));
        }
        verify()?;
        let desired = usize::from(!checked);
        if send_msg_timeout(button, BM_SETCHECK, WPARAM(desired), LPARAM(0)).is_none()
            || state() != Some(desired)
            || verify().is_err()
        {
            return Err(ActionEffect::unverifiable("checkbox activation interrupted; verify the current state"));
        }
    }
    let (parent, wparam) = command;
    if send_msg_timeout(parent, WM_COMMAND, wparam, LPARAM(button.0 as isize)).is_none() {
        return Err(ActionEffect::unverifiable("checkbox notification was not acknowledged"));
    }
    Ok(())
}

pub(super) fn current_editable_value(el: &IUIAutomationElement) -> Option<String> {
    // SAFETY: Read-only UIA queries on a verified element.
    unsafe {
        if let Ok(pattern) = el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            && let Ok(val) = pattern.CurrentValue()
        {
            return Some(val.to_string());
        }
        if let Ok(legacy) =
            el.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId)
            && let Ok(val) = legacy.CurrentValue()
        {
            return Some(val.to_string());
        }
        None
    }
}

const COMBO_BACKGROUND_HINT: &str =
    "use select(comboBox, option) to pick a listed option, or foreground() to type into it";

/// The `Edit` child of an editable native combo box (`CBS_SIMPLE`/`CBS_DROPDOWN`), looking through
/// `ComboBoxEx32` to its inner `ComboBox`. Refuses a drop-down list, which has no text to write.
fn native_combo_edit_hwnd(root: &WindowRoot<'_>, combo: HWND, cls: &str) -> Result<HWND, ActionEffect> {
    let child = |parent: HWND, class: PCWSTR| {
        // SAFETY: Read-only direct child lookup on a verified same-PID HWND.
        unsafe { FindWindowExW(Some(parent), None, class, None) }
            .ok()
            .filter(|h| !h.0.is_null() && owned_by_frame_or_core(*h, root.pid, root.core_pid))
    };
    let inner = if cls.eq_ignore_ascii_case("ComboBoxEx32") { child(combo, w!("ComboBox")).unwrap_or(combo) } else { combo };
    if window_styles(inner).0 & CBS_TYPE_MASK == CBS_DROPDOWNLIST {
        return Err(refuse("drop-down list has no editable text; use select(comboBox, option) with a listed option"));
    }
    child(inner, w!("Edit")).ok_or_else(|| {
        refuse(format!("editable combo box has no native Edit child to write in the background; {COMBO_BACKGROUND_HINT}"))
    })
}

/// In background mode, update native Win32/WinForms `Edit` controls, and the `Edit` inside an
/// editable native combo box, via `WM_SETTEXT` so `UIAutomationCore`'s `SetValue` proxies never
/// call `SetFocus()` or steal foreground. A plain edit falls back to UIA `ValuePattern::SetValue`
/// if read-back does not confirm the new value; a combo box never does, since its proxy focuses it.
fn try_native_win32_edit_set_value(
    root: &WindowRoot<'_>,
    el: &IUIAutomationElement,
    element_id: u32,
    value: &str,
    mode: DeliveryMode,
    fence: &RevocationFence,
) -> Result<Option<ActionEffect>, ActionEffect> {
    if mode != DeliveryMode::Background {
        return Ok(None);
    }
    let Some(hwnd) = verified_native_control_hwnd(root, el) else {
        return Ok(None);
    };
    let cls = class_name(hwnd);
    let combo = is_native_win32_combobox_class(&cls);
    let edit_hwnd = if combo { native_combo_edit_hwnd(root, hwnd, &cls)? } else { hwnd };
    if !combo && !is_native_win32_edit_class(&cls) && !is_native_richedit_class(&cls) {
        return Ok(None);
    }
    let (style, _) = window_styles(edit_hwnd);
    if !is_win32_edit_writable_non_password(style) {
        return if combo { Err(refuse("combo box text is read-only")) } else { Ok(None) };
    }
    // SAFETY: Read-only writability check against UIA before sending WM_SETTEXT.
    let uia_readonly = unsafe {
        if let Ok(pattern) = el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) {
            pattern.CurrentIsReadOnly().is_ok_and(|ro| ro.as_bool())
        } else if let Ok(legacy) =
            el.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId)
        {
            legacy.CurrentState().is_ok_and(|st| (st & STATE_SYSTEM_READONLY) != 0)
        } else {
            false
        }
    };
    if uia_readonly {
        return Err(refuse("UIA value is read-only or writability could not be verified"));
    }
    root.check(el, None, mode)?;
    super::desktop::require_unlocked().map_err(super::as_effect)?;
    fence.check()?;
    let before = current_editable_value(el);
    let wide: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
    if send_msg_timeout(edit_hwnd, WM_SETTEXT, WPARAM(0), LPARAM(wide.as_ptr() as isize)).is_none() {
        return if combo {
            Err(refuse(format!("combo box did not accept WM_SETTEXT; {COMBO_BACKGROUND_HINT}")))
        } else {
            Ok(None)
        };
    }
    if combo {
        // A combo does not forward WM_SETTEXT on its Edit to its parent; send what typing would,
        // so the app's text-changed handlers run.
        notify_parent(root, hwnd, CBN_EDITUPDATE);
        notify_parent(root, hwnd, CBN_EDITCHANGE);
    }
    if root.check(el, None, mode).is_err() {
        return Ok(Some(ActionEffect::unverifiable("live UIA security state changed after WM_SETTEXT")));
    }
    let observed = current_editable_value(el);
    let effect = evaluate_value_pattern_readback(element_id, value, before.as_deref(), observed.as_deref(), None);
    if combo || effect.is_confirmed() { Ok(Some(effect)) } else { Ok(None) }
}

fn is_chromium_edit(el: &IUIAutomationElement) -> bool {
    // SAFETY: Read-only UIA queries on a verified element.
    unsafe { el.CurrentFrameworkId().is_ok_and(|id| id == "Chrome") && el.CurrentControlType() == Ok(UIA_EditControlTypeId) }
}

/// Chromium lists the text of a rich text box as children. A plain text field has none, a date field has spinners.
fn holds_rich_text(root: &WindowRoot<'_>, el: &IUIAutomationElement) -> bool {
    // SAFETY: Read-only UIA queries on a verified element.
    unsafe {
        is_chromium_edit(el)
            && build_rebind_cache_request(root.uia)
                .and_then(|request| ChildReader::new(root.uia, request)?.next(el, None))
                .is_ok_and(|child| child.is_some_and(|c| c.CurrentControlType() != Ok(UIA_SpinnerControlTypeId)))
    }
}

/// Fill the day, month and year of a Chromium date field, which ignores `SetValue`, by key messages.
fn type_date(
    root: &WindowRoot<'_>, el: &IUIAutomationElement, element_id: u32, date: &str, mode: DeliveryMode, fence: &RevocationFence,
) -> Option<Result<ActionEffect, ActionEffect>> {
    if !is_chromium_edit(el) {
        return None;
    }
    let [year, month, day] = crate::platform::planner::iso_date(date)?;
    let reader = build_rebind_cache_request(root.uia).and_then(|request| ChildReader::new(root.uia, request)).ok()?;
    let mut parts = Vec::new();
    let mut previous = None;
    for _ in 0..8 {
        let Some(child) = reader.next(el, previous.as_ref()).ok()? else { break };
        // SAFETY: Read-only range query on a child of the verified element.
        if let Ok(range) = unsafe { child.GetCurrentPatternAs::<IUIAutomationRangeValuePattern>(UIA_RangeValuePatternId) }
            && let Ok(max) = unsafe { range.CurrentMaximum() }
        {
            let number = if max <= 12.0 { month } else if max <= 31.0 { day } else { year };
            parts.push((child.clone(), range, number));
        }
        previous = Some(child);
    }
    if parts.len() != 3 {
        return None;
    }
    if mode == DeliveryMode::Background {
        return Some(Err(refuse("a date field in this browser needs foreground()")));
    }
    Some((|| {
        for (part, range, number) in &parts {
            // SAFETY: Moves the caret into this part of a window that is already in front.
            fenced_mutate(root, part, mode, fence, "FocusDatePart", || unsafe { part.SetFocus() })?;
            if !wait_until(fence, || has_keyboard(part)) {
                return Err(refuse("the window's keyboard is not in this date field; call foreground() and click it first"));
            }
            for digit in number.to_string().encode_utf16() {
                post_key(root, WM_CHAR, digit)?;
            }
            // SAFETY: Read-only range query on the same part.
            if !wait_until(fence, || unsafe { range.CurrentValue() }.is_ok_and(|v| v == f64::from(*number))) {
                return Ok(ActionEffect::suspected_noop("the date field did not take the date; read it before retrying"));
            }
        }
        Ok(ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
            element_id, observed_value: date.to_owned(), expected_value: Some(date.to_owned()),
        }))
    })())
}

/// Tells a Chromium window behind others that it is active, for as long as this lives. Chromium drops key messages once
/// its window has been left. Nothing moves, and the user's window keeps the real keyboard.
struct Awake(Option<HWND>);

impl Awake {
    fn new(hwnd: HWND) -> Self {
        // SAFETY: Read-only foreground query.
        if unsafe { GetForegroundWindow() } == hwnd {
            return Self(None);
        }
        send_msg_timeout(hwnd, WM_ACTIVATE, WPARAM(1), LPARAM(0));
        send_msg_timeout(hwnd, WM_SETFOCUS, WPARAM(0), LPARAM(0));
        Self(Some(hwnd))
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        // SAFETY: Read-only foreground query. A window the user has since opened is really active.
        if let Some(hwnd) = self.0.filter(|&hwnd| unsafe { GetForegroundWindow() } != hwnd) {
            send_msg_timeout(hwnd, WM_KILLFOCUS, WPARAM(0), LPARAM(0));
            send_msg_timeout(hwnd, WM_ACTIVATE, WPARAM(0), LPARAM(0));
        }
    }
}

/// Whether key messages to this window would reach `el`. True behind other windows too.
fn has_keyboard(el: &IUIAutomationElement) -> bool {
    // SAFETY: Read-only UIA query on a verified element.
    unsafe { el.CurrentHasKeyboardFocus() }.is_ok_and(|v| v.as_bool())
}

fn post_key(root: &WindowRoot<'_>, message: u32, code: u16) -> Result<(), ActionEffect> {
    let recipient = super::window::find_chromium_render_child(root.hwnd, root.pid).unwrap_or(root.hwnd);
    // SAFETY: Posts one key message to the verified window.
    unsafe { PostMessageW(Some(recipient), message, WPARAM(code.into()), LPARAM(1)) }
        .map_err(|_| ActionEffect::unverifiable("the window stopped taking key messages"))
}

fn wait_until(fence: &RevocationFence, done: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(1);
    while !done() {
        if Instant::now() >= deadline || fence.is_revoked() {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

/// Enter would send a half-typed chat message and Tab would leave the box.
const NOT_BY_KEY: [char; 3] = ['\r', '\n', '\t'];

/// Replace a Chromium rich text box by key messages. `SetValue` shows text there without telling the page, so an
/// editor would lose it. Messages reach a window behind others, but go to whatever has its keyboard: prove that first.
fn type_rich_text(
    root: &WindowRoot<'_>,
    el: &IUIAutomationElement,
    element_id: u32,
    value: &str,
    before: Option<&str>,
    mode: DeliveryMode,
    fence: &RevocationFence,
) -> Result<ActionEffect, ActionEffect> {
    const CHUNK: usize = 32;
    if value.contains(NOT_BY_KEY) {
        return Err(refuse(
            "this rich text box takes line breaks and tabs only as a paste; call foreground() and paste the text",
        ));
    }
    let observed = || current_editable_value(el).unwrap_or_default().replace('\u{a0}', " ");
    let _awake = Awake::new(root.hwnd);
    fenced_mutate(root, el, mode, fence, "SelectAll", || {
        // SAFETY: Selects this element's own text, which also moves the page's caret into it.
        unsafe { el.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)?.DocumentRange()?.Select() }
    })?;
    if !wait_until(fence, || has_keyboard(el)) {
        return Err(refuse("the window's keyboard is not in this rich text box; call foreground() and click it first"));
    }
    if value.is_empty() {
        post_key(root, WM_KEYDOWN, VK_BACK.0)?;
        post_key(root, WM_KEYUP, VK_BACK.0)?;
        wait_until(fence, || observed().trim().is_empty());
    }
    let mut sent = String::new();
    let mut chars = value.chars().peekable();
    while chars.peek().is_some() {
        root.check(el, None, mode)?;
        fence.check()?;
        if !has_keyboard(el) {
            break;
        }
        // The first one alone: it must replace the selection before the rest may follow.
        let count = if sent.is_empty() { 1 } else { CHUNK };
        for ch in chars.by_ref().take(count) {
            sent.push(ch);
            for unit in ch.encode_utf16(&mut [0; 2]) {
                post_key(root, WM_CHAR, *unit)?;
            }
        }
        if !wait_until(fence, || observed().trim_end() == sent.trim_end()) {
            break;
        }
    }
    let observed = observed();
    Ok(evaluate_value_pattern_readback(element_id, value, before, Some(observed.as_str()), None))
}

fn set_value_with_readback(
    root: &WindowRoot<'_>,
    el: &IUIAutomationElement,
    element_id: u32,
    value: &str,
    mode: DeliveryMode,
    fence: &RevocationFence,
) -> Result<ActionEffect, ActionEffect> {
    if let Some(effect) = try_native_win32_edit_set_value(root, el, element_id, value, mode, fence)? {
        return Ok(effect);
    }
    if let Some(typed) = type_date(root, el, element_id, value, mode, fence) {
        return typed;
    }
    let settle = |before: Option<&str>, write_err: &Option<ActionEffect>, read: &dyn Fn() -> Option<String>| {
        let check = || {
            root.check(el, None, mode)
                .map_err(|_| ActionEffect::unverifiable("live UIA security state changed after SetValue"))
        };
        check()?;
        let mut observed = read();
        if write_err.is_none()
            && before.is_some()
            && observed.as_deref() == before
            && !observed.as_deref().is_some_and(|a| values_match_with_newlines(a, value))
        {
            let deadline = Instant::now() + Duration::from_millis(150);
            while Instant::now() < deadline && !fence.is_revoked() {
                std::thread::sleep(Duration::from_millis(15));
                check()?;
                observed = read();
                if observed.as_deref() != before
                    || observed.as_deref().is_some_and(|a| values_match_with_newlines(a, value))
                {
                    break;
                }
            }
        }
        Ok(observed)
    };
    // SAFETY: Reads live ValuePattern (or LegacyIAccessiblePattern) writability and invokes SetValue with fenced read-back.
    unsafe {
        if let Ok(pattern) = el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) {
            if !pattern.CurrentIsReadOnly().is_ok_and(|v| !v.as_bool()) {
                return Err(refuse("UIA value is read-only or writability could not be verified"));
            }
            let before = pattern.CurrentValue().ok().map(|v| v.to_string());
            if holds_rich_text(root, el) {
                return type_rich_text(root, el, element_id, value, before.as_deref(), mode, fence);
            }
            let text = BSTR::from(value);
            let write_err = fenced_mutate(root, el, mode, fence, "SetValue", || pattern.SetValue(&text)).err();
            let observed = match settle(before.as_deref(), &write_err, &|| pattern.CurrentValue().ok().map(|v| v.to_string())) {
                Ok(obs) => obs,
                Err(unverifiable) => return Ok(unverifiable),
            };
            // An empty rich box looks like a plain one until it holds something.
            if holds_rich_text(root, el) {
                if value.contains(NOT_BY_KEY) {
                    // Refused below. Do not leave text on screen that the page never heard of.
                    fenced_mutate(root, el, mode, fence, "SetValue", || pattern.SetValue(&BSTR::new()))?;
                }
                return type_rich_text(root, el, element_id, value, observed.as_deref(), mode, fence);
            }
            return Ok(evaluate_value_pattern_readback(element_id, value, before.as_deref(), observed.as_deref(), write_err));
        }
        let legacy: IUIAutomationLegacyIAccessiblePattern = el
            .GetCurrentPatternAs(UIA_LegacyIAccessiblePatternId)
            .map_err(|_| refuse("live UIA target supports neither ValuePattern nor LegacyIAccessiblePattern"))?;
        let role = el.CurrentControlType().unwrap_or_default();
        if !(input_role(role) || role == UIA_DocumentControlTypeId) {
            return Err(refuse("live UIA target is not an editable text control"));
        }
        if !legacy.CurrentState().is_ok_and(|st| (st & STATE_SYSTEM_READONLY) == 0) {
            return Err(refuse("LegacyIAccessible value is read-only or writability could not be verified"));
        }
        let before = legacy.CurrentValue().ok().map(|v| v.to_string());
        let text = BSTR::from(value);
        let write_err =
            fenced_mutate(root, el, mode, fence, "LegacyIAccessible.SetValue", || legacy.SetValue(&text)).err();
        let observed = match settle(before.as_deref(), &write_err, &|| legacy.CurrentValue().ok().map(|v| v.to_string())) {
            Ok(obs) => obs,
            Err(unverifiable) => return Ok(unverifiable),
        };
        Ok(evaluate_value_pattern_readback(element_id, value, before.as_deref(), observed.as_deref(), write_err))
    }
}

/// Best-effort, fenced `IUIAutomationScrollItemPattern::ScrollIntoView()` for scrolled/off-viewport
/// live UIA elements. Returns `Ok(true)` if `ScrollIntoView` succeeded, `Ok(false)` if unavailable
/// or rejected by the provider, and `Err(effect)` on security/revocation refusal.
pub(super) fn try_scroll_into_view(
    root: &WindowRoot<'_>,
    el: &IUIAutomationElement,
    mode: DeliveryMode,
    fence: &RevocationFence,
) -> Result<bool, ActionEffect> {
    root.check(el, None, mode)?;
    super::desktop::require_unlocked().map_err(super::as_effect)?;
    fence.check()?;
    // SAFETY: Queries optional ScrollItemPattern and calls ScrollIntoView on the verified element.
    unsafe {
        let Ok(pattern) = el.GetCurrentPatternAs::<IUIAutomationScrollItemPattern>(UIA_ScrollItemPatternId) else {
            return Ok(false);
        };
        match pattern.ScrollIntoView() {
            Ok(()) => Ok(true),
            Err(err) => {
                if is_disconnected_error(&err) {
                    invalidate_uia();
                }
                Ok(false)
            }
        }
    }
}

pub(super) fn live_bounds(el: &IUIAutomationElement) -> Option<Rect> {
    // SAFETY: Read-only bounding rect query to avoid clicking stale coordinates when live bounds are off-window.
    unsafe { el.CurrentBoundingRectangle() }.ok().map(rect_from_raw).filter(|rect| rect.width > 0.0 && rect.height > 0.0)
}

/// Read an in-window physical screen pixel for `el` from its live `GetClickablePoint` or
/// `CurrentBoundingRectangle` clipped to `target_bounds`.
pub(super) fn live_element_point(
    el: &IUIAutomationElement,
    target_bounds: Rect,
    require_onscreen: bool,
) -> Option<POINT> {
    // SAFETY: Read-only live geometry queries on the verified UIA element.
    unsafe {
        if require_onscreen && el.CurrentIsOffscreen().is_ok_and(|b| b.as_bool()) {
            return None;
        }
        let live_rect = live_bounds(el);
        let mut clickable = POINT::default();
        if el.GetClickablePoint(&mut clickable).is_ok_and(|ok| ok.as_bool()) {
            let pt = (f64::from(clickable.x), f64::from(clickable.y));
            if let Some((px, py)) = point_to_screen_pixel_with_dwm_tolerance(pt, target_bounds, DWM_BORDER_TOLERANCE_PX)
                && live_rect.is_none_or(|r| {
                    point_in_rect_with_tolerance((f64::from(px), f64::from(py)), r, DWM_BORDER_TOLERANCE_PX)
                })
            {
                return Some(POINT { x: px, y: py });
            }
        }
        live_rect
            .and_then(|r| visible_point_in_window_with_tolerance(r, target_bounds, DWM_BORDER_TOLERANCE_PX))
            .map(|(x, y)| POINT { x, y })
    }
}

/// Scroll `el` into view via `ScrollItemPattern::ScrollIntoView()` and poll within a bounded
/// 350 ms window until its live onscreen point enters `target_bounds` and settles across two
/// consecutive samples (preventing mid-smooth-scroll pointer misses).
pub(super) fn scroll_into_view_and_resolve_point(
    root: &WindowRoot<'_>,
    el: &IUIAutomationElement,
    target_bounds: Rect,
    mode: DeliveryMode,
    fence: &RevocationFence,
) -> Result<(Option<POINT>, bool), ActionEffect> {
    if !try_scroll_into_view(root, el, mode, fence)? {
        return Ok((live_element_point(el, target_bounds, false), false));
    }
    let deadline = Instant::now() + Duration::from_millis(350);
    let mut last_pt: Option<POINT> = None;
    loop {
        fence.check()?;
        if let Some(pt) = live_element_point(el, target_bounds, true) {
            if last_pt.is_some_and(|prev| (prev.x - pt.x).abs() <= 2 && (prev.y - pt.y).abs() <= 2) {
                return Ok((Some(pt), true));
            }
            last_pt = Some(pt);
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    Ok((last_pt.or_else(|| live_element_point(el, target_bounds, false)), true))
}

/// Resolve an in-window screen pixel for a live UIA element, attempting bounded
/// `ScrollItemPattern::ScrollIntoView()` when the element is currently offscreen or outside
/// `target_bounds`. Also reports whether `ScrollIntoView()` was executed.
pub(super) fn resolve_live_element_point_with_scroll(
    root: &WindowRoot<'_>,
    el: &IUIAutomationElement,
    target_bounds: Rect,
    mode: DeliveryMode,
    fence: &RevocationFence,
) -> Result<(Option<POINT>, bool), ActionEffect> {
    if let Some(pt) = live_element_point(el, target_bounds, true) {
        return Ok((Some(pt), false));
    }
    scroll_into_view_and_resolve_point(root, el, target_bounds, mode, fence)
}

/// Resolve an in-window screen pixel for a live UIA element, attempting bounded
/// `ScrollItemPattern::ScrollIntoView()` when the element is currently offscreen or outside
/// `target_bounds`.
pub(super) fn resolve_live_element_point(
    root: &WindowRoot<'_>,
    el: &IUIAutomationElement,
    target_bounds: Rect,
    mode: DeliveryMode,
    fence: &RevocationFence,
) -> Result<Option<POINT>, ActionEffect> {
    resolve_live_element_point_with_scroll(root, el, target_bounds, mode, fence).map(|(pt, _)| pt)
}

/// Pick a semantic UIA click operation for a live, enabled, non-password element when a plain
/// single left click can execute purely semantically without requiring an onscreen pointer point.
pub(super) fn semantic_click_op_for_live_element(el: &IUIAutomationElement) -> Option<UiaOp<'static>> {
    // SAFETY: Read-only live UIA property/pattern queries on the verified element.
    unsafe {
        let is_password = !el.CurrentIsPassword().is_ok_and(|p| !p.as_bool());
        let is_enabled = el.CurrentIsEnabled().is_ok_and(|e| e.as_bool());
        let is_combo_box = el.CurrentControlType().ok() == Some(UIA_ComboBoxControlTypeId);
        let supports_toggle = el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId).is_ok();
        let supports_invoke = el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId).is_ok();
        let supports_select =
            el.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId).is_ok();
        let supports_legacy_action = el
            .GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId)
            .ok()
            .and_then(|p| p.CurrentDefaultAction().ok())
            .is_some_and(|a| !a.to_string().trim().is_empty());
        let supports_expand =
            el.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId).is_ok();
        if !can_dispatch_semantic_click(
            true,
            is_enabled,
            is_password,
            supports_toggle,
            supports_invoke,
            supports_select,
            supports_legacy_action,
            supports_expand,
            is_combo_box,
        ) {
            return None;
        }
        if supports_toggle {
            Some(UiaOp::Toggle)
        } else if supports_invoke {
            Some(UiaOp::Invoke)
        } else if supports_select {
            Some(UiaOp::Select)
        } else if supports_legacy_action {
            Some(UiaOp::Invoke)
        } else if supports_expand && !is_combo_box {
            Some(UiaOp::ExpandToggle)
        } else {
            None
        }
    }
}

fn type_text_background(
    root: &WindowRoot<'_>,
    el: &IUIAutomationElement,
    element_id: u32,
    text: &str,
    mode: DeliveryMode,
    fence: &RevocationFence,
) -> Result<ActionEffect, ActionEffect> {
    if text.is_empty() {
        return Ok(ActionEffect::suspected_noop("empty text payload"));
    }
    let current_val = current_editable_value(el);
    // 1. If the element exposes TextPattern with an active selection (e.g. after select_text),
    //    splice `text` into the selected range and commit via ValuePattern/LegacyIAccessible.
    // SAFETY: Read-only UIA TextPattern selection inspection on the verified element.
    let spliced: Option<String> = unsafe {
        el.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId).ok().and_then(|tp| {
            let sel_arr = tp.GetSelection().ok()?;
            if sel_arr.Length().ok()? <= 0 {
                return None;
            }
            let sel = sel_arr.GetElement(0).ok()?;
            let doc = tp.DocumentRange().ok()?;
            let doc_text = doc.GetText(-1).ok().map(|b| b.to_string());
            let prefix_range = doc.Clone().ok()?;
            prefix_range
                .MoveEndpointByRange(TextPatternRangeEndpoint_End, &sel, TextPatternRangeEndpoint_Start)
                .ok()?;
            let start_chars = prefix_range.GetText(-1).ok()?.to_string().chars().count();
            let sel_chars = sel.GetText(-1).ok()?.to_string().chars().count();
            splice_text_pattern_selection(doc_text.as_deref(), current_val.as_deref(), start_chars, sel_chars, text)
        })
    };
    let effective_val = if current_val.as_deref() == Some("\r")
        && verified_native_control_hwnd(root, el).is_some_and(|h| is_native_richedit_class(&class_name(h)))
    {
        Some("")
    } else {
        current_val.as_deref()
    };
    if let Some(next_value) = background_type_text_next_value(spliced, effective_val, text) {
        return set_value_with_readback(root, el, element_id, &next_value, mode, fence);
    }
    Err(refuse(
        "Windows background type_text requires an empty field or prior select_text; use set_value for full-field \
         replacement or request foreground mode",
    ))
}

fn combo_selection_matches(el: &IUIAutomationElement, wanted: &str) -> Option<bool> {
    // SAFETY: Read-only UIA queries checking current SelectionPattern / ValuePattern on the combo.
    unsafe {
        if let Ok(sel_pat) = el.GetCurrentPatternAs::<IUIAutomationSelectionPattern>(UIA_SelectionPatternId)
            && let Ok(arr) = sel_pat.GetCurrentSelection()
            && let Ok(len) = arr.Length()
            && len > 0
        {
            for i in 0..len {
                if let Ok(item) = arr.GetElement(i)
                    && let Ok(name) = item.CurrentName()
                    && option_label_matches(&name.to_string(), wanted)
                {
                    return Some(true);
                }
            }
            return Some(false);
        }
        if let Ok(val_pat) = el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            && let Ok(actual) = val_pat.CurrentValue()
        {
            return Some(option_label_matches(&actual.to_string(), wanted));
        }
        None
    }
}

fn find_option_in_subtree(
    uia: &IUIAutomation,
    subtree_root: &IUIAutomationElement,
    pid: u32,
    core_pid: Option<u32>,
    wanted: &str,
    deadline: Instant,
) -> (Option<IUIAutomationElement>, bool) {
    // SAFETY: Bounded read-only BFS walk over immediate combo / ComboLBox descendants.
    let Ok(reader) = (unsafe {
        let req = uia.CreateCacheRequest();
        req.and_then(|req| {
            req.SetTreeFilter(&uia.ControlViewCondition()?)?;
            req.SetTreeScope(TreeScope_Element)?;
            req.AddProperty(UIA_RuntimeIdPropertyId)?;
            req.AddProperty(UIA_ProcessIdPropertyId)?;
            req.AddProperty(UIA_ControlTypePropertyId)?;
            req.AddProperty(UIA_NamePropertyId)?;
            req.AddPattern(UIA_SelectionItemPatternId)?;
            req.AddPattern(UIA_InvokePatternId)?;
            req.AddPattern(UIA_LegacyIAccessiblePatternId)?;
            ChildReader::new(uia, req)
        })
    }) else {
        return (None, false);
    };
    let mut visited = CycleGuard::default();
    let mut remaining = 256usize;
    let mut saw_any_option = false;
    let mut level: Vec<(IUIAutomationElement, usize)> = vec![(subtree_root.clone(), 0)];
    while !level.is_empty() {
        let mut next = Vec::new();
        for (node, depth) in level {
            if remaining == 0 || Instant::now() >= deadline {
                return (None, saw_any_option);
            }
            remaining -= 1;
            let mut previous = None;
            loop {
                if Instant::now() >= deadline || next.len() >= WINDOWS_UIA_CACHE_SPEC.max_nodes {
                    return (None, saw_any_option);
                }
                let Ok(Some(child)) = reader.next(&node, previous.as_ref()) else { break };
                previous = Some(child.clone());
                // SAFETY: Properties/patterns were requested in the reader's cache request.
                let (same_pid, rid, is_item_candidate, name) = unsafe {
                    let same_pid = child
                        .CachedProcessId()
                        .ok()
                        .and_then(|id| u32::try_from(id).ok())
                        .is_some_and(|p| pid_matches(p, pid, core_pid));
                    let rid = runtime_id::cached(&child);
                    let ct = child.CachedControlType().unwrap_or_default();
                    let has_sel = child
                        .GetCachedPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
                        .is_ok();
                    let has_inv = child.GetCachedPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId).is_ok();
                    let has_legacy = child
                        .GetCachedPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId)
                        .is_ok();
                    let is_option_role = ct == UIA_ListItemControlTypeId
                        || ct == UIA_MenuItemControlTypeId
                        || ct == UIA_TreeItemControlTypeId;
                    let is_item_candidate = has_sel || ((has_inv || has_legacy) && is_option_role);
                    let name = child.CachedName().ok().map(|b| b.to_string()).unwrap_or_default();
                    (same_pid, rid, is_item_candidate, name)
                };
                if !same_pid || !visited.enter(rid.as_deref()) {
                    continue;
                }
                if is_item_candidate {
                    saw_any_option = true;
                    if option_label_matches(&name, wanted) {
                        return (Some(child), true);
                    }
                }
                if depth < 4 {
                    next.push((child, depth + 1));
                }
            }
        }
        level = next;
    }
    (None, saw_any_option)
}

struct CollapseOnDrop<'a> {
    pattern: &'a IUIAutomationExpandCollapsePattern,
    active: bool,
}

impl Drop for CollapseOnDrop<'_> {
    fn drop(&mut self) {
        if self.active {
            // SAFETY: Best-effort cleanup collapsing the combo box we expanded.
            unsafe {
                if self
                    .pattern
                    .CurrentExpandCollapseState()
                    .ok()
                    .and_then(expand_state)
                    == Some(true)
                {
                    drop(self.pattern.Collapse());
                }
            }
        }
    }
}

fn try_native_win32_combobox_select(
    root: &WindowRoot<'_>,
    el: &IUIAutomationElement,
    element_id: u32,
    wanted: &str,
    mode: DeliveryMode,
    fence: &RevocationFence,
) -> Result<Option<ActionEffect>, ActionEffect> {
    let Some(cb_hwnd) = verified_native_control_hwnd(root, el) else {
        return Ok(None);
    };
    let cls = class_name(cb_hwnd);
    if !is_native_win32_combobox_class(&cls) {
        return Ok(None);
    }
    // For ComboBoxEx32, operate on the inner standard ComboBox child HWND when available.
    let inner_cb = if cls.eq_ignore_ascii_case("ComboBoxEx32") {
        // SAFETY: Read-only direct child lookup on the verified ComboBoxEx32 HWND.
        unsafe { FindWindowExW(Some(cb_hwnd), None, w!("ComboBox"), None) }
            .ok()
            .filter(|h| !h.0.is_null() && owned_by_frame_or_core(*h, root.pid, root.core_pid))
            .unwrap_or(cb_hwnd)
    } else {
        cb_hwnd
    };
    let send = |msg, index, data| send_msg_timeout(inner_cb, msg, WPARAM(index), LPARAM(data));
    let count = send(CB_GETCOUNT, 0, 0)
        .filter(|&count| count <= i32::MAX as usize)
        .ok_or_else(|| refuse("could not read the combo box options; inspect the current window before retrying"))?;
    let label = |index| {
        let len = send(CB_GETLBTEXTLEN, index, 0).filter(|&len| len <= 4096)?;
        let mut buf = vec![0u16; len + 1];
        let copied = send(CB_GETLBTEXT, index, buf.as_mut_ptr() as isize)?;
        Some(String::from_utf16_lossy(buf.get(..copied)?))
    };
    let wide: Vec<u16> = wanted.trim().encode_utf16().chain(std::iter::once(0)).collect();
    let index = send(CB_FINDSTRINGEXACT, usize::MAX, wide.as_ptr() as isize)
        .filter(|&index| index < count)
        .or_else(|| {
            (0..count.min(2048)).find(|&index| label(index).is_some_and(|text| option_label_matches(&text, wanted)))
        });
    let Some(index) = index else {
        return Err(ActionEffect::refused(
            RefusalCode::InvalidAction,
            format!("option {:?} was not found in combo box; check the listed labels", plain_label(wanted, 80)),
        ));
    };

    let command = parent_command(root, cb_hwnd, CBN_SELCHANGE).ok_or_else(|| refuse("cannot verify combo box parent"))?;
    let verify = || {
        root.check(el, None, mode)?;
        if verified_native_control_hwnd(root, el) != Some(cb_hwnd)
            || parent_command(root, cb_hwnd, CBN_SELCHANGE) != Some(command)
            || (inner_cb != cb_hwnd && verified_parent_hwnd(root, inner_cb) != Some(cb_hwnd))
        {
            return Err(refuse("combo box changed before selection"));
        }
        super::desktop::require_unlocked().map_err(super::as_effect)?;
        fence.check()
    };
    verify()?;
    if send(CB_SETCURSEL, index, 0) != Some(index) {
        return Ok(Some(ActionEffect::unverifiable("combo box did not confirm selection; read it before retrying")));
    }
    for code in [CBN_SELENDOK, CBN_SELCHANGE] {
        if send(CB_GETCURSEL, 0, 0) != Some(index) || combo_selection_matches(el, wanted) == Some(false) {
            return Ok(Some(ActionEffect::suspected_noop("combo box selection changed before notification")));
        }
        if verify().is_err() || !notify_parent(root, inner_cb, code) {
            return Ok(Some(ActionEffect::unverifiable("combo box notification interrupted; verify the current state")));
        }
    }
    if inner_cb != cb_hwnd && (verify().is_err() || !notify_parent(root, cb_hwnd, CBN_SELCHANGE)) {
        return Ok(Some(ActionEffect::unverifiable("combo box parent notification interrupted")));
    }
    Ok(Some(match combo_selection_matches(el, wanted) {
        Some(true) => readback(element_id, wanted),
        Some(false) => ActionEffect::suspected_noop("combo box selection did not stick after notification"),
        None => ActionEffect::unverifiable("combo box selected without label confirmation"),
    }))
}

fn select_option_dispatch(
    root: &WindowRoot<'_>,
    el: &IUIAutomationElement,
    element_id: u32,
    wanted: &str,
    mode: DeliveryMode,
    fence: &RevocationFence,
) -> Result<ActionEffect, ActionEffect> {
    if wanted.trim().is_empty() {
        return Err(ActionEffect::refused(RefusalCode::InvalidAction, "select_option requires a non-empty option"));
    }
    if combo_selection_matches(el, wanted) == Some(true) {
        return Ok(readback(element_id, wanted));
    }

    // Fast path: native Win32/WinForms ComboBox selection without expanding a focus-stealing ComboLBox.
    if let Some(effect) = try_native_win32_combobox_select(root, el, element_id, wanted, mode, fence)? {
        return Ok(effect);
    }

    // SAFETY: Queries live ExpandCollapsePattern and same-PID list items on the verified combo.
    let expand_pattern = unsafe { el.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId) }.ok();
    let Some(expand) = expand_pattern else {
        return set_value_with_readback(root, el, element_id, wanted, mode, fence);
    };

    let search_all = |deadline: Instant| -> (Option<IUIAutomationElement>, bool) {
        let (found, saw_in_el) = find_option_in_subtree(root.uia, el, root.pid, root.core_pid, wanted, deadline);
        if found.is_some() {
            return (found, true);
        }
        let mut saw_any = saw_in_el;
        for lbox in find_same_pid_combo_lbox(root.hwnd, root.pid) {
            // SAFETY: Read-only UIA lookup on a verified same-PID ComboLBox HWND.
            if let Ok(lbox_el) = unsafe { root.uia.ElementFromHandle(lbox) } {
                let (found_lbox, saw_lbox) =
                    find_option_in_subtree(root.uia, &lbox_el, root.pid, root.core_pid, wanted, deadline);
                saw_any |= saw_lbox;
                if found_lbox.is_some() {
                    return (found_lbox, true);
                }
            }
        }
        (None, saw_any)
    };

    let search_deadline = Instant::now() + Duration::from_millis(400);
    let (mut found_item, mut saw_options) = search_all(search_deadline);
    let mut collapse_guard = CollapseOnDrop { pattern: &expand, active: false };

    if found_item.is_none() {
        // SAFETY: Read-only state check before expanding the combo box.
        let already_expanded = unsafe { expand.CurrentExpandCollapseState().ok().and_then(expand_state) } == Some(true);
        if !already_expanded {
            fenced_mutate(root, el, mode, fence, "Expand", || {
                // SAFETY: Expands the verified same-PID combo box.
                unsafe { expand.Expand() }
            })?;
            collapse_guard.active = true;
        }
        let poll_deadline = Instant::now() + Duration::from_millis(180);
        loop {
            fence.check()?;
            let (item, saw) = search_all(Instant::now() + Duration::from_millis(250));
            saw_options |= saw;
            if item.is_some() {
                found_item = item;
                break;
            }
            if Instant::now() >= poll_deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    if let Some(item) = found_item {
        // Verify live security and PID invariants on the option element before selecting it.
        // SAFETY: Read-only PID check on the candidate option element.
        let item_pid_ok = unsafe { item.CurrentProcessId() }
            .ok()
            .and_then(|id| u32::try_from(id).ok())
            .is_some_and(|p| pid_matches(p, root.pid, root.core_pid));
        if !item_pid_ok {
            return Err(ActionEffect::refused(
                RefusalCode::CoveredTarget,
                "combo box option element belongs to a different process",
            ));
        }
        safe_control(&item, mode)?;

        // SAFETY: Queries SelectionItemPattern / InvokePattern on the verified same-PID option.
        if let Ok(sel) = unsafe { item.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId) }
        {
            fenced_mutate(root, el, mode, fence, "SelectOption", || {
                // SAFETY: Selects the verified option element.
                unsafe { sel.Select() }
            })?;
            drop(collapse_guard);
            // SAFETY: Read-back verification of selection state.
            let is_selected = unsafe { sel.CurrentIsSelected() }.ok().map(|b| b.as_bool());
            let combo_matches = combo_selection_matches(el, wanted);
            return Ok(if is_selected == Some(true) || combo_matches == Some(true) {
                readback(element_id, wanted)
            } else if is_selected == Some(false) || combo_matches == Some(false) {
                ActionEffect::suspected_noop("combo box option did not become selected")
            } else {
                ActionEffect::unverifiable("combo box option selected without read-back confirmation")
            });
        }
        // SAFETY: Queries InvokePattern on the verified same-PID option.
        if let Ok(inv) = unsafe { item.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) } {
            fenced_mutate(root, el, mode, fence, "InvokeOption", || {
                // SAFETY: Invokes the verified option element.
                unsafe { inv.Invoke() }
            })?;
            drop(collapse_guard);
            return Ok(match combo_selection_matches(el, wanted) {
                Some(true) => readback(element_id, wanted),
                Some(false) => ActionEffect::suspected_noop("combo box value did not change to requested option"),
                None => ActionEffect::unverifiable("combo box option invoked without read-back confirmation"),
            });
        }
        let legacy_opt =
            // SAFETY: Queries LegacyIAccessiblePattern on the verified same-PID option.
            unsafe { item.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId) };
        if let Ok(legacy) = legacy_opt {
            fenced_mutate(root, el, mode, fence, "LegacyDoDefaultActionOption", || {
                // SAFETY: Executes default action on the verified option element.
                unsafe { legacy.DoDefaultAction() }
            })?;
            drop(collapse_guard);
            return Ok(match combo_selection_matches(el, wanted) {
                Some(true) => readback(element_id, wanted),
                Some(false) => ActionEffect::suspected_noop("combo box value did not change to requested option"),
                None => ActionEffect::unverifiable("combo box option legacy action dispatched without read-back"),
            });
        }
    }

    drop(collapse_guard);
    // If editable combobox exposes writable ValuePattern, fall back to ValuePattern::SetValue.
    // SAFETY: Read-only writability check on ValuePattern.
    let writable_value = unsafe { el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) }
        .ok()
        .and_then(|p| unsafe { p.CurrentIsReadOnly().ok() })
        .is_some_and(|ro| !ro.as_bool());
    if writable_value {
        return set_value_with_readback(root, el, element_id, wanted, mode, fence);
    }
    if saw_options {
        return Err(ActionEffect::refused(
            RefusalCode::InvalidAction,
            format!("option {:?} was not found in combo box", plain_label(wanted, 80)),
        ));
    }
    Err(refuse("combo box exposed no selectable UIA options and no writable ValuePattern"))
}

pub(super) fn invoke_menu(
    root: &WindowRoot<'_>, menu: IUIAutomationElement, path: &[String], ctx: &crate::driver::ActionContext<'_>,
) -> Result<ActionEffect, ActionEffect> {
    use crate::platform::menu::{invalid, resolve, windows_label};
    let mode = ctx.delivery_mode;
    let deadline = Instant::now() + Duration::from_secs(3);
    let stale = || ActionEffect::refused(RefusalCode::StaleElement, "Could not verify the complete UIA menu level");
    let mut opened = Vec::new();
    // SAFETY: Only direct children of the pinned UIA menu are queried. All mutations recheck window ownership and fence.
    unsafe {
        let expected = if ctx.snapshot.surface == crate::protocol::ObserveSurface::Menubar {
            UIA_MenuBarControlTypeId
        } else { UIA_MenuControlTypeId };
        if menu.CurrentControlType().ok() != Some(expected) { return Err(stale()); }
        let reader = build_rebind_cache_request(root.uia).and_then(|request| ChildReader::new(root.uia, request))
            .map_err(|_| stale())?;
        let items = |parent: &IUIAutomationElement| {
            let mut container = parent.clone();
            for depth in 0..=1 {
                let mut items = Vec::new();
                let (mut submenu, mut previous) = (None, None);
                for count in 0.. {
                    if count > 512 || Instant::now() >= deadline { return Err(stale()); }
                    let Some(child) = reader.next(&container, previous.as_ref()).map_err(|_| stale())? else { break };
                    previous = Some(child.clone());
                    let role = child.CurrentControlType().map_err(|_| stale())?;
                    if role == UIA_MenuControlTypeId {
                        if submenu.replace(child).is_some() || depth != 0 { return Err(stale()); }
                    } else if role == UIA_MenuItemControlTypeId {
                        let name = child.CurrentName().map_err(|_| stale())?.to_string();
                        items.push((windows_label(&name), child));
                    }
                }
                let Some(sub) = submenu else { return Ok(items) };
                if !items.is_empty() { return Err(stale()); }
                container = sub;
            }
            Err(stale())
        };
        let children = |parent: &IUIAutomationElement, level| {
            ctx.fence.check()?;
            let found = items(parent)?;
            if level == 0 || !found.is_empty() { return Ok(found); }
            let Ok(pattern) = parent.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
                else { return Ok(found); };
            if pattern.CurrentExpandCollapseState().ok() != Some(ExpandCollapseState_Collapsed) { return Ok(found); }
            if mode == DeliveryMode::Background {
                return Err(refuse("This UIA submenu needs foreground() to expand"));
            }
            fenced_mutate(root, parent, mode, ctx.fence, "Expand", || pattern.Expand())?;
            opened.push((parent.clone(), pattern));
            for _ in 0..10 {
                std::thread::sleep(Duration::from_millis(25));
                let found = items(parent)?;
                if !found.is_empty() { return Ok(found); }
            }
            Ok(found)
        };
        let result = resolve(menu, path, mode, children, |item, label, leaf| {
            root.check(item, None, mode)?;
            if item.CurrentControlType().ok() != Some(UIA_MenuItemControlTypeId)
                || windows_label(&item.CurrentName().map_err(|_| stale())?.to_string()) != label { return Err(stale()); }
            if !item.CurrentIsEnabled().is_ok_and(|v| v.as_bool()) {
                return Err(invalid(format!("Menu item {label:?} is disabled or unreadable")));
            }
            if leaf && let Ok(p) = item.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
                && p.CurrentExpandCollapseState().ok() != Some(ExpandCollapseState_LeafNode) {
                return Err(invalid("The path ends at a submenu. Specify its command."));
            }
            Ok(())
        });
        if result.is_err() {
            for (parent, pattern) in opened.into_iter().rev() {
                let _collapsed = fenced_mutate(root, &parent, mode, ctx.fence, "Collapse", || pattern.Collapse());
            }
        }
        let (_, leaf) = result?;
        Ok(dispatch(root, &leaf, ctx.resolved_element.map_or(0, |e| e.element_id), UiaOp::Invoke, mode, ctx.fence))
    }
}

pub(super) fn dispatch(
    root: &WindowRoot<'_>,
    el: &IUIAutomationElement,
    element_id: u32,
    op: UiaOp<'_>,
    mode: DeliveryMode,
    fence: &RevocationFence,
) -> ActionEffect {
    let mutate = |name, call: &dyn Fn() -> windows::core::Result<()>| fenced_mutate(root, el, mode, fence, name, call);
    if let Err(effect) = fence.check().and_then(|()| root.check(el, None, mode)) {
        return effect;
    }
    // Best-effort scroll into view for offscreen or out-of-viewport semantic controls.
    if matches!(op, UiaOp::Invoke | UiaOp::Select | UiaOp::Toggle | UiaOp::Check(_) | UiaOp::Expand(_) | UiaOp::ExpandToggle) {
        // SAFETY: Read-only offscreen and bounding-rect queries on the verified element.
        let is_offscreen = unsafe { el.CurrentIsOffscreen() }.is_ok_and(|off| off.as_bool());
        let el_bounds = live_bounds(el);
        let needs_scroll = window_bounds(root.hwnd)
            .map_or(is_offscreen, |wb| element_needs_scroll_into_view(is_offscreen, el_bounds, wb));
        if needs_scroll {
            match try_scroll_into_view(root, el, mode, fence) {
                Ok(true) => {
                    // Brief settle so Chromium/Electron updates layout after ScrollIntoView.
                    std::thread::sleep(Duration::from_millis(20));
                    // SAFETY: Read-only post-scroll bounding rectangle refresh on the verified element.
                    drop(unsafe { el.CurrentBoundingRectangle() });
                }
                Ok(false) => {}
                Err(effect) => return effect,
            }
        }
    }
    // SAFETY: Patterns are obtained from the resolved element; every mutating pattern checks the fence.
    let result = unsafe {
        let default_action = |hint: &str| {
            let legacy = el
                .GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId)
                .ok()
                .filter(|pattern| pattern.CurrentDefaultAction().is_ok_and(|action| !action.to_string().trim().is_empty()))
                .ok_or_else(|| refuse(hint))?;
            mutate("LegacyIAccessible.DoDefaultAction", &|| legacy.DoDefaultAction())
        };
        (|| -> Result<ActionEffect, ActionEffect> {
            match op {
                UiaOp::Invoke => {
                    // In background mode, UIA InvokePattern on native Win32/WinForms pushbuttons
                    // sends BM_CLICK, which MSDN documents fails on inactive dialogs and calls
                    // SetFocus/SetCapture. Post WM_COMMAND(BN_CLICKED) directly to the parent HWND.
                    let background_button = mode == DeliveryMode::Background
                        && el.CurrentControlType().ok() == Some(UIA_ButtonControlTypeId);
                    if background_button
                        && let Some(btn_hwnd) = verified_native_control_hwnd(root, el)
                        && is_native_win32_pushbutton(&class_name(btn_hwnd), window_styles(btn_hwnd).0)
                        && let Some((parent_hwnd, wparam)) = parent_command(root, btn_hwnd, BN_CLICKED)
                    {
                        mutate("Win32.WM_COMMAND(BN_CLICKED)", &|| {
                            PostMessageW(Some(parent_hwnd), WM_COMMAND, wparam, LPARAM(btn_hwnd.0 as isize))
                        })?;
                        return Ok(ActionEffect::unverifiable(BUTTON_POSTED));
                    }
                    // Chromium's UIA Invoke (through the MSAA proxy) focuses the renderer HWND, which brings a
                    // background window to the front; accDoDefaultAction clicks without activating it.
                    if mode == DeliveryMode::Background && super::window::is_chromium_window(root.hwnd) {
                        default_action(CHROMIUM_BACKGROUND_CLICK_HINT)?;
                        return Ok(ActionEffect::unverifiable(
                            "Chromium accDoDefaultAction dispatched without effect read-back",
                        ));
                    }
                    if background_button
                        && let Ok(parent) = root.walker.GetParentElement(el)
                        && parent.CurrentControlType().ok() == Some(UIA_ComboBoxControlTypeId)
                        && verified_native_control_hwnd(root, &parent)
                            .is_some_and(|hwnd| is_native_win32_combobox_class(&class_name(hwnd)))
                    {
                        return Err(refuse("opening a native combo box can take focus; use select(comboBox, option)"));
                    }
                    if let Ok(pattern) = el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) {
                        mutate("Invoke", &|| pattern.Invoke())?;
                        Ok(ActionEffect::unverifiable("UIA Invoke dispatched without effect read-back"))
                    } else if let Ok(legacy) = el.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(
                        UIA_LegacyIAccessiblePatternId,
                    ) {
                        mutate("LegacyIAccessible.DoDefaultAction", &|| legacy.DoDefaultAction())?;
                        Ok(ActionEffect::unverifiable(
                            "UIA LegacyIAccessible DoDefaultAction dispatched without effect read-back",
                        ))
                    } else {
                        Err(refuse("live UIA target supports neither InvokePattern nor LegacyIAccessiblePattern"))
                    }
                }
                UiaOp::Select => {
                    let pattern: IUIAutomationSelectionItemPattern = el
                        .GetCurrentPatternAs(UIA_SelectionItemPatternId)
                        .map_err(|_| refuse("live UIA target does not support SelectionItemPattern"))?;
                    if pattern.CurrentIsSelected().is_ok_and(|v| v.as_bool()) {
                        return Ok(readback(element_id, "selected"));
                    }
                    mutate("Select", &|| pattern.Select())?;
                    let mut selected_now = pattern.CurrentIsSelected();
                    if mode == DeliveryMode::Background
                        && selected_now.as_ref().is_ok_and(|v| !v.as_bool())
                        && let Some(btn_hwnd) = verified_native_control_hwnd(root, el)
                        && is_native_win32_radiobutton(&class_name(btn_hwnd), window_styles(btn_hwnd).0)
                        && let Some((parent_hwnd, wparam)) = parent_command(root, btn_hwnd, BN_CLICKED)
                    {
                        let _ = send_msg_timeout(btn_hwnd, BM_SETCHECK, WPARAM(1), LPARAM(0));
                        drop(PostMessageW(Some(parent_hwnd), WM_COMMAND, wparam, LPARAM(btn_hwnd.0 as isize)));
                        selected_now = pattern.CurrentIsSelected();
                    }
                    Ok(match selected_now {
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
                    let toggle = || -> Result<Option<bool>, ActionEffect> {
                        let native = if mode == DeliveryMode::Background
                            && el.CurrentControlType().ok() == Some(UIA_CheckBoxControlTypeId)
                        {
                            verified_native_control_hwnd(root, el).map(|button| (button, class_name(button)))
                        } else {
                            None
                        };
                        match native {
                            Some((button, class)) if class.eq_ignore_ascii_case("Button") => {
                                if !root.uia
                                    .ElementFromHandle(button)
                                    .and_then(|native| root.uia.CompareElements(el, &native))
                                    .is_ok_and(|same| same.as_bool())
                                {
                                    return Err(refuse("checkbox is not the native button itself"));
                                }
                                click_win32_checkbox(root, el, button, before, fence)?;
                            }
                            Some((button, class)) if is_native_win32_checkbox(&class, window_styles(button).0) => {
                                default_action("WinForms checkbox has no accessible background action")?;
                            }
                            _ => mutate("Toggle", &|| pattern.Toggle())?,
                        }
                        let deadline = Instant::now() + Duration::from_millis(350);
                        let mut after = read();
                        while mode == DeliveryMode::Background && before.is_some() && after == before && Instant::now() < deadline
                        {
                            std::thread::sleep(Duration::from_millis(15));
                            fence.check()?;
                            after = read();
                        }
                        Ok(after)
                    };
                    let desired = match (op, before) {
                        (UiaOp::Check(desired), _) => desired,
                        (_, Some(checked)) => !checked,
                        (_, None) => {
                            toggle()?;
                            return Ok(ActionEffect::unverifiable("UIA Toggle dispatched without binary read-back"));
                        }
                    };
                    Ok(set_binary_state(element_id, BinaryState::Checked, before, desired, toggle))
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
                UiaOp::ExpandToggle => {
                    let pattern: IUIAutomationExpandCollapsePattern = el
                        .GetCurrentPatternAs(UIA_ExpandCollapsePatternId)
                        .map_err(|_| refuse("live UIA target does not support ExpandCollapsePattern"))?;
                    let before = pattern.CurrentExpandCollapseState().ok().and_then(expand_state);
                    let desired = !before.unwrap_or(false);
                    Ok(set_binary_state(element_id, BinaryState::Expanded, before, desired, || {
                        mutate("ExpandCollapse", &|| if desired { pattern.Expand() } else { pattern.Collapse() })?;
                        Ok(pattern.CurrentExpandCollapseState().ok().and_then(expand_state))
                    }))
                }
                UiaOp::SetValue(value) => set_value_with_readback(root, el, element_id, value, mode, fence),
                UiaOp::TypeTextBackground(text) => type_text_background(root, el, element_id, text, mode, fence),
                UiaOp::SelectOption(value) => select_option_dispatch(root, el, element_id, value, mode, fence),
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
                    let mut matches = full.match_indices(text).filter(|&(idx, _)| {
                        prefix.is_none_or(|p| full[..idx].ends_with(p))
                            && suffix.is_none_or(|s| full[idx + text.len()..].starts_with(s))
                    });
                    let invalid = |reason| ActionEffect::refused(RefusalCode::InvalidAction, reason);
                    let (byte_idx, _) = matches.next().ok_or_else(|| {
                        invalid("select_text needle was not found in the target text")
                    })?;
                    if matches.next().is_some() {
                        return Err(invalid("select_text needle matched multiple occurrences; pass prefix or suffix to disambiguate"));
                    }
                    let rich_edit = verified_native_control_hwnd(root, el).is_some_and(|hwnd| is_native_richedit_class(&class_name(hwnd)));
                    let offset = |part: &str| {
                        let units = if rich_edit { part.encode_utf16().count() } else { part.chars().count() };
                        i32::try_from(units).map_err(|_| invalid("select_text offset exceeds range"))
                    };
                    let start_chars = offset(&full[..byte_idx])?;
                    let end_chars = offset(&full[..byte_idx + text.len()])?;
                    let range = doc.Clone().map_err(|_| refuse("could not clone UIA text range"))?;
                    range
                        .MoveEndpointByRange(TextPatternRangeEndpoint_End, &doc, TextPatternRangeEndpoint_Start)
                        .map_err(|_| refuse("could not position UIA text range start"))?;
                    range
                        .MoveEndpointByUnit(TextPatternRangeEndpoint_End, TextUnit_Character, end_chars)
                        .map_err(|_| refuse("could not advance UIA text range end"))?;
                    range
                        .MoveEndpointByUnit(TextPatternRangeEndpoint_Start, TextUnit_Character, start_chars)
                        .map_err(|_| refuse("could not advance UIA text range start"))?;
                    let preceding = doc.Clone().map_err(|_| refuse("could not clone UIA text range"))?;
                    preceding.MoveEndpointByRange(TextPatternRangeEndpoint_End, &range, TextPatternRangeEndpoint_Start)
                        .map_err(|_| refuse("could not locate UIA text range"))?;
                    if preceding.GetText(-1).map_err(|_| refuse("could not verify UIA text offset"))? != full[..byte_idx] {
                        return Err(refuse("UIA text range did not start at the requested occurrence"));
                    }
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
    children: &'a ChildReader,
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
        children: &'a ChildReader,
        id_table: &'a mut WindowElementIdTable,
        pid: u32,
        core_pid: Option<u32>,
        deadline: Instant,
    ) -> Self {
        Self {
            children, id_table, pid, core_pid, deadline, cycle: CycleGuard::default(),
            nodes: Vec::new(), metas: HashMap::new(), used_ids: HashSet::new(), complete: true,
        }
    }

    pub(super) fn visit(
        &mut self, el: &IUIAutomationElement, path: &mut Vec<i32>, parent: Option<usize>, in_web_doc: bool,
    ) {
        // The emitted parent skips flattened DOM wrappers. The Control View path never skips them.
        let depth = parent.map_or(0, |i| self.nodes[i].depth + 1);
        if self.nodes.len() >= WINDOWS_UIA_CACHE_SPEC.max_nodes
            || depth > WINDOWS_UIA_CACHE_SPEC.max_depth
            || path.len() > WINDOWS_UIA_CACHE_SPEC.max_depth * 2
            || Instant::now() >= self.deadline
        {
            self.complete = false;
            return;
        }
        // SAFETY: Reads only element data prefetched by the bounded cache request.
        let (next_parent, protected, control_type) = unsafe {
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
            let legacy = el
                .GetCachedPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId)
                .ok();
            let read_only = value.as_ref().and_then(|p| p.CachedIsReadOnly().ok());
            let legacy_state = legacy.as_ref().and_then(|p| p.CachedState().ok());
            let legacy_input = input_role(control_type) || control_type == UIA_DocumentControlTypeId;
            let legacy_writable = legacy_input && legacy_state.is_some_and(|st| (st & STATE_SYSTEM_READONLY) == 0);
            let sensitive = role.is_none()
                || name.as_deref().is_none_or(|name| {
                    is_sensitive_field_label(name)
                        && (input_role(control_type)
                            || (value.is_some() && !read_only.is_some_and(|v| v.as_bool()))
                            || legacy_writable)
                });
            let protected = secure || sensitive;
            let supports_legacy_action = !protected
                && legacy
                    .as_ref()
                    .and_then(|p| p.CachedDefaultAction().ok())
                    .is_some_and(|a| !a.to_string().trim().is_empty());
            let supports_legacy_value = !protected && legacy_writable;
            let settable = !protected && (read_only.is_some_and(|v| !v.as_bool()) || supports_legacy_value);
            let value_text = if protected {
                None
            } else {
                value.as_ref().and_then(|p| p.CachedValue().ok())
                    .or_else(|| legacy.as_ref().filter(|_| legacy_input).and_then(|p| p.CachedValue().ok()))
                    .map(|b| plain_label(&b.to_string(), 256))
            };
            let selected = select.as_ref().is_some_and(|p| p.CachedIsSelected().is_ok_and(|v| v.as_bool()));
            let checked = toggle.as_ref().and_then(|p| p.CachedToggleState().ok()).and_then(toggle_state);
            let expanded = expand.as_ref().and_then(|p| p.CachedExpandCollapseState().ok()).and_then(|state| {
                if state == ExpandCollapseState_PartiallyExpanded { Some(true) } else { expand_state(state) }
            });
            // Collapse unlabeled, non-interactive DOM layout wrappers (and leaf static-text nodes
            // whose text already equals their parent's label) inside web documents.
            let plain_flags = !protected && !focused && !settable && !scroll && !selected
                && checked.is_none() && expanded.is_none() && !invoke && !supports_legacy_action
                && toggle.is_none() && select.is_none() && shortcut.is_none();
            let dup_parent_text = in_web_doc && plain_flags && control_type == UIA_TextControlTypeId && !label.is_empty()
                && parent.is_some_and(|i| self.nodes[i].label.trim() == label.trim())
                && value_text.as_deref().is_none_or(|s| s.trim().is_empty() || s.trim() == label.trim());
            let skippable_web_wrapper = in_web_doc
                && plain_flags
                && ((is_web_structural_control(control_type)
                    && label.is_empty()
                    && value_text.as_deref().is_none_or(|s| s.trim().is_empty()))
                    || dup_parent_text);
            if skippable_web_wrapper {
                (parent, false, control_type)
            } else {
                let id = self.id_table.id_for(cached_rid.as_deref(), &mut self.used_ids);
                let index = self.nodes.len();
                let automation_id = el.CachedAutomationId().ok().map(|s| s.to_string()).unwrap_or_default();
                let secondary_actions = [("invoke", invoke || supports_legacy_action), ("select", select.is_some())]
                    .into_iter()
                    .filter(|&(_, supported)| supported && !protected)
                    .map(|(name, _)| name.to_string())
                    .collect();
                self.metas.insert(
                    id,
                    CachedWinElement {
                        is_password: secure,
                        supports_invoke: !protected && invoke,
                        supports_value: !protected && settable,
                        supports_toggle: !protected && toggle.is_some(),
                        supports_scroll: !protected && scroll,
                        supports_select: !protected && select.is_some(),
                        supports_expand: !protected && expand.is_some(),
                        supports_legacy_action: !protected && supports_legacy_action,
                        supports_legacy_value: !protected && supports_legacy_value,
                        runtime_id: cached_rid.unwrap_or_default(),
                        control_type,
                        automation_id,
                        bounds,
                        path: path.clone(),
                        name: name.as_deref().map_or_else(String::new, |s| plain_label(s, 256)),
                    },
                );
                if let Some(i) = parent {
                    self.nodes[i].children.push(id);
                }
                self.nodes.push(AxNode {
                    id,
                    parent_id: parent.map(|i| self.nodes[i].id),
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
                (Some(index), protected, control_type)
            }
        };

        if protected || is_uia_leaf_control(control_type) {
            return;
        }
        let at_max_depth = path.len() >= WINDOWS_UIA_CACHE_SPEC.max_depth * 2
            || next_parent.is_some_and(|i| self.nodes[i].depth >= WINDOWS_UIA_CACHE_SPEC.max_depth);
        let child_in_web = in_web_doc || control_type == UIA_DocumentControlTypeId;
        let mut previous = None;
        for index in 0.. {
            // Checked before every request, so a spent budget ends the app's work and not only our wait.
            if Instant::now() >= self.deadline || self.nodes.len() >= WINDOWS_UIA_CACHE_SPEC.max_nodes {
                self.complete = false;
                return;
            }
            let child = match self.children.next(el, previous.as_ref()) {
                Ok(Some(child)) => child,
                Ok(None) => return,
                Err(err) => {
                    if is_disconnected_error(&err) {
                        invalidate_uia();
                    }
                    self.complete = false;
                    return;
                }
            };
            // Half the budget per native parent: controls after a list that never ends still get read.
            if at_max_depth || (!child_in_web && index as usize >= WINDOWS_UIA_CACHE_SPEC.max_nodes / 2) {
                self.complete = false;
                return;
            }
            path.push(index);
            self.visit(&child, path, next_parent, child_in_web);
            path.pop();
            previous = Some(child);
        }
    }
}

/// Pure non-container UIA leaf controls whose child request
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
pub(super) fn role_name(id: UIA_CONTROLTYPE_ID) -> &'static str {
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

fn scroll_pattern_matches_axis(el: &IUIAutomationElement, direction: ScrollDirection) -> Option<bool> {
    // SAFETY: Read-only UIA ScrollPattern query on a verified same-window element.
    unsafe {
        let pattern = el.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId).ok()?;
        let scrollable = match direction {
            ScrollDirection::Up | ScrollDirection::Down => {
                pattern.CurrentVerticallyScrollable().ok().is_some_and(|b| b.as_bool())
            }
            ScrollDirection::Left | ScrollDirection::Right => {
                pattern.CurrentHorizontallyScrollable().ok().is_some_and(|b| b.as_bool())
            }
        };
        Some(scrollable)
    }
}

/// Resolve a UIA scrollable container inside `root` for background `scroll`:
/// 1. If `start` is given, walk up its raw ancestors inside `root` for the nearest `ScrollPattern`.
/// 2. Otherwise (e.g. window-center point scroll), query `UIA_IsScrollPatternAvailablePropertyId`
///    under `root` and pick the smallest axis-scrollable container covering `point` (or the largest
///    axis-scrollable container in the window).
pub(super) fn find_scrollable_target(
    uia: &IUIAutomation,
    root: &WindowRoot<'_>,
    start: Option<&IUIAutomationElement>,
    point: Option<(f64, f64)>,
    direction: ScrollDirection,
) -> Option<IUIAutomationElement> {
    // SAFETY: Read-only UIA ancestor walk and bounded descendant search within the verified window root.
    unsafe {
        let mut fallback: Option<IUIAutomationElement> = None;
        if let Some(el) = start {
            let mut cur = el.clone();
            for _ in 0..32 {
                if let Some(axis_ok) = scroll_pattern_matches_axis(&cur, direction) {
                    if axis_ok {
                        return Some(cur);
                    }
                    if fallback.is_none() {
                        fallback = Some(cur.clone());
                    }
                }
                if uia.CompareElements(&root.root, &cur).is_ok_and(|b| b.as_bool()) {
                    break;
                }
                let Ok(parent) = root.walker.GetParentElement(&cur) else {
                    break;
                };
                cur = parent;
            }
            if fallback.is_some() {
                return fallback;
            }
        }

        let request = uia.CreateCacheRequest().ok()?;
        request.SetTreeScope(TreeScope_Element).ok()?;
        request.AddProperty(UIA_IsScrollPatternAvailablePropertyId).ok()?;
        let reader = ChildReader::new(uia, request).ok()?;
        let mut candidates = Vec::new();
        search_descendants(&reader, &root.root, Instant::now() + Duration::from_millis(1500), |el| {
            if el.GetCachedPropertyValue(UIA_IsScrollPatternAvailablePropertyId).is_ok_and(|v| bool::try_from(&v).unwrap_or(false)) {
                candidates.push(el);
            }
            if candidates.len() < 64 { std::ops::ControlFlow::Continue(()) } else { std::ops::ControlFlow::Break(()) }
        });
        let mut best_containing: Option<(bool, f64, IUIAutomationElement)> = None;
        let mut best_largest: Option<(bool, f64, IUIAutomationElement)> = None;
        for cand in candidates {
            let pid_ok = cand
                .CurrentProcessId()
                .ok()
                .and_then(|v| u32::try_from(v).ok())
                .is_some_and(|p| pid_matches(p, root.pid, root.core_pid));
            if !pid_ok || cand.CurrentIsOffscreen().is_ok_and(|b| b.as_bool()) {
                continue;
            }
            let Some(axis_ok) = scroll_pattern_matches_axis(&cand, direction) else {
                continue;
            };
            let rect = cand.CurrentBoundingRectangle().ok().map(rect_from_raw);
            let area = rect.map_or(0.0, |r| r.width.max(0.0) * r.height.max(0.0));
            if area <= 0.0 {
                continue;
            }
            if let (Some(pt), Some(r)) = (point, rect)
                && r.contained_point(pt).is_some()
            {
                let replace = match &best_containing {
                    None => true,
                    Some((prev_axis, prev_area, _)) => (axis_ok && !*prev_axis) || (axis_ok == *prev_axis && area < *prev_area),
                };
                if replace {
                    best_containing = Some((axis_ok, area, cand.clone()));
                }
            }
            let replace_large = match &best_largest {
                None => true,
                Some((prev_axis, prev_area, _)) => (axis_ok && !*prev_axis) || (axis_ok == *prev_axis && area > *prev_area),
            };
            if replace_large {
                best_largest = Some((axis_ok, area, cand));
            }
        }
        best_containing.map(|(_, _, el)| el).or_else(|| best_largest.map(|(_, _, el)| el))
    }
}

/// A real UIA provider whose list never ends, like the one in Paint's "Edit colours" dialog.
#[cfg(test)]
#[allow(non_upper_case_globals, reason = "Win32 UIA SDK constant names")]
mod endless_list {
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::sync::mpsc;

    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::Com::SAFEARRAY;
    use windows::Win32::System::Ole::{SafeArrayCreateVector, SafeArrayPutElement};
    use windows::Win32::System::Variant::{VARIANT, VT_I4};
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::{IUnknown, Result, implement, w};

    use super::*;

    static CALLS: AtomicI32 = AtomicI32::new(0);

    /// Index -1 is the list itself.
    #[implement(IRawElementProviderSimple, IRawElementProviderFragment, IRawElementProviderFragmentRoot)]
    struct Node(isize, i32);

    impl IRawElementProviderSimple_Impl for Node_Impl {
        fn ProviderOptions(&self) -> Result<ProviderOptions> {
            Ok(ProviderOptions_ServerSideProvider | ProviderOptions_UseComThreading)
        }
        fn GetPatternProvider(&self, _: UIA_PATTERN_ID) -> Result<IUnknown> {
            Err(windows::core::Error::empty())
        }
        fn GetPropertyValue(&self, id: UIA_PROPERTY_ID) -> Result<VARIANT> {
            Ok(match id {
                UIA_ControlTypePropertyId if self.1 < 0 => UIA_ListControlTypeId.0.into(),
                UIA_ControlTypePropertyId => UIA_ListItemControlTypeId.0.into(),
                UIA_IsControlElementPropertyId => true.into(),
                UIA_NamePropertyId => "Empty".into(),
                _ => VARIANT::default(),
            })
        }
        fn HostRawElementProvider(&self) -> Result<IRawElementProviderSimple> {
            if self.1 >= 0 {
                return Err(windows::core::Error::empty());
            }
            // SAFETY: The test window outlives its provider.
            unsafe { UiaHostProviderFromHwnd(HWND(self.0 as *mut _)) }
        }
    }

    impl IRawElementProviderFragment_Impl for Node_Impl {
        fn Navigate(&self, direction: NavigateDirection) -> Result<IRawElementProviderFragment> {
            let index = match direction {
                NavigateDirection_Parent if self.1 >= 0 => -1,
                NavigateDirection_FirstChild if self.1 < 0 => 0,
                NavigateDirection_NextSibling if self.1 >= 0 => self.1 + 1,
                _ => return Err(windows::core::Error::empty()),
            };
            CALLS.fetch_add(1, Ordering::SeqCst);
            Ok(Node(self.0, index).into())
        }
        fn GetRuntimeId(&self) -> Result<*mut SAFEARRAY> {
            if self.1 < 0 {
                return Ok(std::ptr::null_mut());
            }
            // SAFETY: Fills a two-integer array that UIA then owns.
            unsafe {
                let ids = SafeArrayCreateVector(VT_I4, 0, 2);
                for (at, value) in [UiaAppendRuntimeId as i32, self.1].iter().enumerate() {
                    SafeArrayPutElement(ids, &(at as i32), std::ptr::from_ref(value).cast())?;
                }
                Ok(ids)
            }
        }
        fn BoundingRectangle(&self) -> Result<UiaRect> {
            Ok(UiaRect::default())
        }
        fn GetEmbeddedFragmentRoots(&self) -> Result<*mut SAFEARRAY> {
            Ok(std::ptr::null_mut())
        }
        fn SetFocus(&self) -> Result<()> {
            Ok(())
        }
        fn FragmentRoot(&self) -> Result<IRawElementProviderFragmentRoot> {
            Ok(Node(self.0, -1).into())
        }
    }

    impl IRawElementProviderFragmentRoot_Impl for Node_Impl {
        fn ElementProviderFromPoint(&self, _: f64, _: f64) -> Result<IRawElementProviderFragment> {
            Err(windows::core::Error::empty())
        }
        fn GetFocus(&self) -> Result<IRawElementProviderFragment> {
            Err(windows::core::Error::empty())
        }
    }

    unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        // SAFETY: Standard window procedure on the test's own window.
        unsafe {
            if msg == WM_GETOBJECT && lp.0 as i32 == UiaRootObjectId {
                let list: IRawElementProviderSimple = Node(hwnd.0 as isize, -1).into();
                return UiaReturnRawElementProvider(hwnd, wp, lp, &list);
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
    }

    #[test]
    fn reading_a_list_that_never_ends_leaves_the_app_responsive() -> std::result::Result<(), DriverError> {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            // SAFETY: Creates and pumps one window on this thread until the test process exits.
            unsafe {
                let _com = CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
                let class = WNDCLASSW { lpfnWndProc: Some(window_proc), lpszClassName: w!("ComputahEndless"), ..Default::default() };
                RegisterClassW(&class);
                let hwnd = CreateWindowExW(WS_EX_NOACTIVATE, w!("ComputahEndless"), w!("Endless"),
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE, 50, 50, 300, 200, None, None, None, None);
                drop(tx.send(hwnd.map(|h| h.0 as isize)));
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    DispatchMessageW(&msg);
                }
            }
        });
        let hwnd = HWND(rx.recv().map_err(|e| DriverError::new(e.to_string()))?.map_err(os_error)? as *mut _);
        let pid = std::process::id();
        let mut observer = Observer::new()?;
        let root = observer.root(hwnd, pid)?;
        let mut table = WindowElementIdTable::default();
        let mut walk = TreeWalk::new(&observer.children, &mut table, pid, None, Instant::now() + Duration::from_millis(400));
        walk.visit(&root, &mut Vec::new(), None, false);
        assert!(walk.nodes.len() > 2 && !walk.complete, "{} nodes", walk.nodes.len());
        assert!(walk.nodes.len() < WINDOWS_UIA_CACHE_SPEC.max_nodes * 3 / 4, "one list used the whole budget");

        let deadline = Instant::now() + Duration::from_millis(200);
        assert!(!search_descendants(&observer.children, &root, deadline, |_| std::ops::ControlFlow::Continue(())));

        let after_read = CALLS.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(CALLS.load(Ordering::SeqCst), after_read, "the app is still building the list");
        assert!(send_msg_timeout(hwnd, WM_NULL, WPARAM(0), LPARAM(0)).is_some(), "the app stopped answering");
        Ok(())
    }
}
