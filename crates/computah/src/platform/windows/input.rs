use std::mem::size_of;
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::Accessibility::{IUIAutomation, IUIAutomationElement};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect, GetCursorPos, GetLastActivePopup, GetSystemMetrics, IsIconic, IsWindowVisible, PostMessageW,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WHEEL_DELTA, WM_CANCELMODE,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WindowFromPoint,
};

use crate::driver::ActionContext;
use crate::lease::WINDOW_MOVED_TOLERANCE_PT;
use crate::platform::planner::{drag_duration_secs, smootherstep};
use crate::protocol::{ActionKind, DeliveryMode, MouseButton, NewlineMode, Rect, ScrollDirection};
use crate::receipt::{ActionEffect, RefusalCode};

use super::contract::{absolute_axis, chord_to_vk, cursor_within_tolerance, refused_windows_chord};
use super::logic::{clickable_window_bounds, point_to_screen_pixel};
use super::uia::{self, WindowRoot, belongs_to_window};
use super::window;

type Delivery<T = ()> = Result<T, ActionEffect>;

fn covered() -> ActionEffect {
    ActionEffect::refused(RefusalCode::CoveredTarget, "the verified HWND does not own the input destination")
}

fn denied() -> ActionEffect {
    ActionEffect::refused(RefusalCode::PermissionDenied, "Win32 did not accept the injected input (UIPI or desktop)")
}

fn invalid_point() -> ActionEffect {
    ActionEffect::refused(RefusalCode::InvalidCoordinate, "point is outside the verified window or virtual desktop")
}

fn invalid_action(message: impl Into<String>) -> ActionEffect {
    ActionEffect::refused(RefusalCode::InvalidAction, message)
}

fn mouse(flags: MOUSE_EVENT_FLAGS, x: i32, y: i32, data: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: MOUSEINPUT { dx: x, dy: y, mouseData: data, dwFlags: flags, ..Default::default() } },
    }
}

fn keyboard(key: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    let scan = if key.0 == 0 {
        scan
    } else {
        // SAFETY: Converts a Win32 virtual key to its hardware scan code without side effects.
        unsafe { MapVirtualKeyW(u32::from(key.0), MAPVK_VK_TO_VSC) as u16 }
    };
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: key, wScan: scan, dwFlags: flags, ..Default::default() } },
    }
}

#[derive(Clone, Copy)]
enum Held {
    Mouse(MouseButton),
    Key(VIRTUAL_KEY),
    Unicode(u16),
}

impl Held {
    fn event(self, up: bool) -> INPUT {
        let release = if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS::default() };
        match self {
            Self::Mouse(button) => mouse(
                match (button, up) {
                    (MouseButton::Left, false) => MOUSEEVENTF_LEFTDOWN,
                    (MouseButton::Left, true) => MOUSEEVENTF_LEFTUP,
                    (MouseButton::Right, false) => MOUSEEVENTF_RIGHTDOWN,
                    (MouseButton::Right, true) => MOUSEEVENTF_RIGHTUP,
                    (MouseButton::Middle, false) => MOUSEEVENTF_MIDDLEDOWN,
                    (MouseButton::Middle, true) => MOUSEEVENTF_MIDDLEUP,
                },
                0,
                0,
                0,
            ),
            Self::Key(vk) => {
                let extended = match vk {
                    VK_LWIN | VK_INSERT | VK_LEFT | VK_RIGHT | VK_UP | VK_DOWN | VK_HOME | VK_END | VK_DELETE
                    | VK_PRIOR | VK_NEXT => KEYEVENTF_EXTENDEDKEY,
                    _ => KEYBD_EVENT_FLAGS::default(),
                };
                keyboard(vk, 0, extended | release)
            }
            Self::Unicode(unit) => keyboard(VIRTUAL_KEY(0), unit, KEYEVENTF_UNICODE | release),
        }
    }
}

fn send_native(inputs: &[INPUT]) -> usize {
    // SAFETY: Every INPUT is initialized using its matching union field, and the slice lives for the call.
    unsafe { SendInput(inputs, size_of::<INPUT>() as i32) as usize }
}

struct Session<'a, 'b> {
    hwnd: HWND,
    target_hwnd: HWND,
    ctx: &'a ActionContext<'b>,
    held: Vec<Held>,
    delivered: u32,
}

impl Session<'_, '_> {
    fn check_window(&self) -> Delivery {
        self.ctx.fence.check()?;
        if super::desktop::screen_locked() {
            return Err(ActionEffect::refused(RefusalCode::ScreenLocked, "Windows input desktop changed"));
        }
        let pid = self.ctx.lease.app.pid;
        if !window::owned_by(self.hwnd, pid) {
            return Err(ActionEffect::refused(RefusalCode::SurfaceIdentityUnproven, "HWND owner changed"));
        }
        if window::bounds(self.hwnd)
            .is_none_or(|b| b.moved_beyond(&self.ctx.snapshot.window_bounds, WINDOW_MOVED_TOLERANCE_PT))
        {
            return Err(ActionEffect::refused(RefusalCode::WindowMoved, "target HWND moved after observe"));
        }
        if self.target_hwnd != self.hwnd && !window::owns_popup(self.hwnd, self.target_hwnd, pid) {
            return Err(ActionEffect::refused(RefusalCode::SurfaceIdentityUnproven, "owned dialog HWND changed"));
        }
        // SAFETY: Uses verified HWND in read-only Win32 queries.
        if unsafe { IsIconic(self.target_hwnd).as_bool() || !IsWindowVisible(self.target_hwnd).as_bool() } {
            return Err(covered());
        }
        // SAFETY: `self.target_hwnd` is verified; if disabled by an owned modal dialog, name the modal's windowId.
        if !unsafe { IsWindowEnabled(self.target_hwnd).as_bool() } {
            // SAFETY: `GetLastActivePopup` is a read-only HWND query on the verified window.
            let popup = unsafe { GetLastActivePopup(self.target_hwnd) };
            if !popup.0.is_null()
                && popup != self.target_hwnd
                && window::owned_by(popup, pid)
                // SAFETY: `popup` belongs to the leased PID.
                && unsafe { IsWindowVisible(popup).as_bool() }
            {
                let modal_id = popup.0 as usize as u64;
                let modal_title = window::title(popup);
                return Err(ActionEffect::refused(
                    RefusalCode::CoveredTarget,
                    format!(
                        "window is disabled by same-app modal dialog {modal_id} (\"{modal_title}\"); call \
                         read({{ windowId: {modal_id} }}) to inspect or dismiss it"
                    ),
                ));
            }
            return Err(covered());
        }
        self.ctx.fence.check()
    }

    fn activate(&self) -> Delivery {
        self.check_window()?;
        if !window::activate_hwnd(self.target_hwnd, self.ctx.lease.app.pid, || self.ctx.fence.check().is_ok()) {
            return Err(covered());
        }
        Ok(())
    }

    fn check_foreground(&self) -> Delivery {
        self.check_window()?;
        if !window::is_foreground_for(self.target_hwnd, self.ctx.lease.app.pid) {
            return Err(covered());
        }
        self.ctx.fence.check()
    }

    fn send(&self, inputs: &[INPUT]) -> Delivery<usize> {
        self.check_foreground()?;
        let sent = send_native(inputs);
        if sent == 0 { Err(denied()) } else { Ok(sent) }
    }

    fn press(&mut self, held: Held) -> Delivery {
        self.send(&[held.event(false)])?;
        self.held.push(held);
        Ok(())
    }

    fn release(&mut self) -> Delivery {
        if let Some(held) = self.held.last() {
            if send_native(&[held.event(true)]) == 0 {
                return Err(denied());
            }
            self.held.pop();
        }
        Ok(())
    }

    fn unicode(&mut self, units: &[u16], events: &mut Vec<INPUT>) -> Delivery {
        events.clear();
        for &unit in units {
            let key = Held::Unicode(unit);
            events.extend([key.event(false), key.event(true)]);
        }
        let sent = self.send(events)?;
        self.delivered = self.delivered.saturating_add(sent.div_ceil(2) as u32);
        if sent != events.len() {
            if sent % 2 == 1 {
                self.held.push(Held::Unicode(units[sent / 2]));
            }
            return Err(denied());
        }
        Ok(())
    }

    fn move_to(&self, point: POINT) -> Delivery {
        if !window::hit_is_in_window_or_owned_popup(self.target_hwnd, self.ctx.lease.app.pid, point) {
            return Err(covered());
        }
        // SAFETY: Queries virtual-desktop metrics in the thread's physical-pixel context.
        let (ox, oy, w, h) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        };
        let x = absolute_axis(point.x, ox, w).ok_or_else(invalid_point)?;
        let y = absolute_axis(point.y, oy, h).ok_or_else(invalid_point)?;
        self.send(&[mouse(
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK | MOUSEEVENTF_MOVE_NOCOALESCE,
            x,
            y,
            0,
        )])?;
        Ok(())
    }
}

impl Drop for Session<'_, '_> {
    fn drop(&mut self) {
        // Only balance already injected downs. Cleanup must still run after revocation or focus loss.
        for held in self.held.drain(..).rev() {
            send_native(&[held.event(true)]);
        }
    }
}

fn virtual_desktop_rect() -> Option<Rect> {
    // SAFETY: Queries virtual-desktop metrics in the thread's physical-pixel context.
    let (ox, oy, w, h) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    (w > 0 && h > 0).then_some(Rect { x: f64::from(ox), y: f64::from(oy), width: f64::from(w), height: f64::from(h) })
}

pub(super) fn screen_point(point: Option<(f64, f64)>, bounds: Rect) -> Delivery<POINT> {
    let pt = point.ok_or_else(invalid_point)?;
    let (x, y) = point_to_screen_pixel(pt, bounds).ok_or_else(invalid_point)?;
    Ok(POINT { x, y })
}

fn check_cursor(ctx: &ActionContext<'_>, point: POINT) -> Delivery<POINT> {
    let deadline = Instant::now() + Duration::from_millis(20);
    loop {
        ctx.fence.check()?;
        let mut cursor = POINT::default();
        // SAFETY: Synchronously writes the current cursor location to an initialized POINT.
        if unsafe { GetCursorPos(&mut cursor) }.is_err() {
            return Err(covered());
        }
        if cursor_within_tolerance((cursor.x, cursor.y), (point.x, point.y)) {
            return Ok(cursor);
        }
        if Instant::now() >= deadline {
            return Err(covered());
        }
        thread::sleep(Duration::from_millis(1));
    }
}

fn pointer_control(
    uia: &IUIAutomation,
    root: &WindowRoot<'_>,
    hwnd: HWND,
    ctx: &ActionContext<'_>,
    point: POINT,
    expected: Option<&IUIAutomationElement>,
) -> Delivery {
    let hit_ok = if ctx.delivery_mode == DeliveryMode::Foreground {
        window::hit_is_in_window_or_owned_popup(hwnd, ctx.lease.app.pid, point)
    } else {
        window::hit_is_in_window(hwnd, ctx.lease.app.pid, point)
    };
    if !hit_ok {
        return Err(covered());
    }
    // SAFETY: Read-only UIA hit-test, followed by the complete raw ancestor check.
    let hit = unsafe { uia.ElementFromPoint(point) }.map_err(|_| covered())?;
    root.check_pointer_hit(&hit, expected, point, ctx.delivery_mode)
}

fn keyboard_control(
    uia: &IUIAutomation,
    root: &WindowRoot<'_>,
    ctx: &ActionContext<'_>,
    expected: Option<&IUIAutomationElement>,
) -> Delivery<IUIAutomationElement> {
    // SAFETY: Checks current keyboard focus through UIA without mutating the focused element.
    let focus = unsafe { uia.GetFocusedElement() }.map_err(|_| covered())?;
    root.check(&focus, expected, ctx.delivery_mode)?;
    Ok(focus)
}

fn require_idle(keys: &[VIRTUAL_KEY]) -> Delivery {
    if physical_input_active(keys) {
        return Err(ActionEffect::refused(RefusalCode::UserActive, "physical input interrupted Win32 input"));
    }
    Ok(())
}

fn type_text(
    session: &mut Session<'_, '_>,
    text: &str,
    newline_mode: NewlineMode,
    mut focus: IUIAutomationElement,
    primary: Option<&IUIAutomationElement>,
    verify_focus: impl Fn(Option<&IUIAutomationElement>) -> Delivery<IUIAutomationElement>,
) -> Delivery {
    const UTF16_CHUNK: usize = 32;
    let mut units = Vec::with_capacity(UTF16_CHUNK);
    let mut events = Vec::with_capacity(2 * UTF16_CHUNK);
    let mut chars = text.chars().peekable();
    while let Some(scalar) = chars.next() {
        let control = match scalar {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                Some((VK_RETURN, newline_mode == NewlineMode::ShiftEnter))
            }
            '\n' => Some((VK_RETURN, newline_mode == NewlineMode::ShiftEnter)),
            '\t' => Some((VK_TAB, false)),
            _ => None,
        };
        if !units.is_empty() && (control.is_some() || units.len() + scalar.len_utf16() > UTF16_CHUNK) {
            verify_focus(Some(&focus))?;
            require_idle(&[])?;
            session.unicode(&units, &mut events)?;
            units.clear();
        }
        if let Some((vk, with_shift)) = control {
            verify_focus(Some(&focus))?;
            if with_shift {
                require_idle(&[VK_SHIFT, vk])?;
                session.press(Held::Key(VK_SHIFT))?;
                session.press(Held::Key(vk))?;
                session.delivered += 1;
                session.release()?;
                session.release()?;
            } else {
                require_idle(&[vk])?;
                session.press(Held::Key(vk))?;
                session.delivered += 1;
                session.release()?;
            }
            focus = verify_focus(primary)?;
        } else {
            units.extend_from_slice(scalar.encode_utf16(&mut [0; 2]));
        }
    }
    if !units.is_empty() {
        verify_focus(Some(&focus))?;
        require_idle(&[])?;
        session.unicode(&units, &mut events)?;
    }
    Ok(())
}

fn physical_input_active(keys: &[VIRTUAL_KEY]) -> bool {
    keys.iter().chain(&[VK_CONTROL, VK_MENU, VK_SHIFT, VK_LWIN, VK_RWIN, VK_LBUTTON, VK_RBUTTON, VK_MBUTTON]).any(
        |key| {
            // SAFETY: Read-only query of the current high bit (key down); ignores the shared transition bit.
            unsafe { GetAsyncKeyState(i32::from(key.0)) < 0 }
        },
    )
}

pub(super) fn foreground(
    hwnd: HWND,
    ctx: &ActionContext<'_>,
    uia: &IUIAutomation,
    primary: Option<&IUIAutomationElement>,
    secondary: Option<&IUIAutomationElement>,
    activated: impl Fn(),
) -> ActionEffect {
    let pid = ctx.lease.app.pid;
    let core_pid = window::uwp_core_window_pid(hwnd);
    // If `primary` lives inside an enabled owned modal dialog/popup of `hwnd`, target and activate
    // that owned HWND cleanly even when the parent `hwnd` is disabled behind it.
    let target_hwnd = primary
        .and_then(|el| uia::element_root_hwnd(uia, el, pid, core_pid))
        .filter(|&el_hwnd| {
            el_hwnd != hwnd
                && window::owns_popup(hwnd, el_hwnd, pid)
                // SAFETY: Read-only Win32 queries on the verified owned popup HWND.
                && unsafe {
                    IsWindowVisible(el_hwnd).as_bool()
                        && !IsIconic(el_hwnd).as_bool()
                        && IsWindowEnabled(el_hwnd).as_bool()
                }
        })
        .unwrap_or(hwnd);
    let effective_bounds = if target_hwnd != hwnd {
        window::bounds(target_hwnd).unwrap_or(ctx.snapshot.window_bounds)
    } else {
        ctx.snapshot.window_bounds
    };
    let clickable_bounds = match virtual_desktop_rect() {
        Some(desk) => clickable_window_bounds(effective_bounds, desk),
        None => Some(effective_bounds),
    };
    let mut session = Session { hwnd, target_hwnd, ctx, held: Vec::with_capacity(8), delivered: 0 };
    let result = (|| -> Delivery<ActionEffect> {
        require_idle(&[])?;
        let root = WindowRoot::new(uia, hwnd, pid)?;
        for el in [primary, secondary].into_iter().flatten() {
            root.check(el, None, ctx.delivery_mode)?;
        }
        let resolve_point_with_scroll =
            |cached_pt: Option<(f64, f64)>, el: Option<&IUIAutomationElement>| -> Delivery<(POINT, bool)> {
                let bounds = clickable_bounds.ok_or_else(invalid_point)?;
                if let Some(el) = el {
                    let (pt_opt, did_scroll) = uia::resolve_live_element_point_with_scroll(
                        &root,
                        el,
                        bounds,
                        ctx.delivery_mode,
                        ctx.fence,
                    )?;
                    if let Some(pt) = pt_opt {
                        return Ok((pt, did_scroll));
                    }
                    // SAFETY: Read-only bounding rect query to avoid clicking stale coordinates when live bounds are off-window.
                    let has_live_bounds = unsafe { el.CurrentBoundingRectangle() }
                        .ok()
                        .map(window::rect_from_raw)
                        .is_some_and(|r| r.width > 0.0 && r.height > 0.0);
                    if has_live_bounds {
                        return Err(invalid_point());
                    }
                }
                screen_point(cached_pt, bounds).map(|pt| (pt, false))
            };
        let resolve_point = |cached_pt: Option<(f64, f64)>, el: Option<&IUIAutomationElement>| -> Delivery<POINT> {
            resolve_point_with_scroll(cached_pt, el).map(|(pt, _)| pt)
        };
        let check_pointer = |point, expected| pointer_control(uia, &root, target_hwnd, ctx, point, expected);
        let verify_focus = |expected: Option<&IUIAutomationElement>| keyboard_control(uia, &root, ctx, expected);
        let activate = |session: &Session<'_, '_>| {
            session.activate()?;
            activated();
            Ok(())
        };
        let focus_target = |session: &Session<'_, '_>| {
            activate(session)?;
            if let Some(el) = primary {
                root.check(el, None, ctx.delivery_mode)?;
                if uia::live_element_point(el, effective_bounds, true).is_none() {
                    let _ = uia::try_scroll_into_view(&root, el, ctx.delivery_mode, ctx.fence)?;
                }
                session.check_foreground()?;
                // SAFETY: Mutates focus only for a checked element in the authorized foreground HWND.
                unsafe { el.SetFocus() }.map_err(|_| covered())?;
                let deadline = Instant::now() + Duration::from_millis(80);
                loop {
                    session.check_foreground()?;
                    match verify_focus(primary) {
                        Ok(focus) => return Ok(focus),
                        Err(err) if Instant::now() >= deadline => return Err(err),
                        Err(_) => thread::sleep(Duration::from_millis(8)),
                    }
                }
            }
            verify_focus(primary)
        };
        match ctx.kind {
            ActionKind::Click { button, click_count, modifiers, .. } => {
                if !(1..=3).contains(click_count) {
                    return Err(invalid_action("click_count must be between 1 and 3"));
                }
                let chord = if modifiers.is_empty() { "a".to_string() } else { format!("{}+a", modifiers.join("+")) };
                if let Some(reason) = refused_windows_chord(&chord, ctx.delivery_mode) {
                    return Err(ActionEffect::refused(RefusalCode::BlockedKeyChord, reason));
                }
                let mut keys = chord_to_vk(&chord).map_err(invalid_action)?;
                keys.pop();
                session.check_window()?;
                let is_plain_left = *button == MouseButton::Left && *click_count == 1 && modifiers.is_empty();
                let try_semantic_click = |el: &IUIAutomationElement| -> Option<ActionEffect> {
                    if !is_plain_left {
                        return None;
                    }
                    let op = uia::semantic_click_op_for_live_element(el)?;
                    let el_id = ctx.resolved_element.map_or(0, |e| e.element_id);
                    Some(uia::dispatch(&root, el, el_id, op, ctx.delivery_mode, ctx.fence))
                };
                if primary.is_some() {
                    // Bring the verified window foreground before ScrollIntoView so Chromium/Electron
                    // compositors process the scroll immediately rather than background-throttling.
                    activate(&session)?;
                }
                let (mut point, did_scroll) = match resolve_point_with_scroll(ctx.resolved_point, primary) {
                    Ok(resolved) => resolved,
                    Err(err) if err.refusal_code() == Some(RefusalCode::InvalidCoordinate) => {
                        if let Some(el) = primary
                            && let Some(effect) = try_semantic_click(el)
                        {
                            return Ok(effect);
                        }
                        return Err(err);
                    }
                    Err(err) => return Err(err),
                };
                if primary.is_none() {
                    activate(&session)?;
                }
                if let Err(mut ptr_err) = check_pointer(point, primary) {
                    let mut recovered = false;
                    if ptr_err.refusal_code() == Some(RefusalCode::CoveredTarget)
                        && let Some(el) = primary
                        && window::hit_is_in_window_or_owned_popup(target_hwnd, pid, point)
                    {
                        if !did_scroll
                            && let Some(bounds) = clickable_bounds
                        {
                            let (scrolled_pt, scrolled) = uia::scroll_into_view_and_resolve_point(
                                &root,
                                el,
                                bounds,
                                ctx.delivery_mode,
                                ctx.fence,
                            )?;
                            if let Some(next_pt) = scrolled_pt {
                                point = next_pt;
                                match check_pointer(point, Some(el)) {
                                    Ok(()) => recovered = true,
                                    Err(next_err) => ptr_err = next_err,
                                }
                            } else if scrolled
                                && let Some(effect) = try_semantic_click(el)
                            {
                                session.check_foreground()?;
                                return Ok(effect);
                            }
                        }
                        if !recovered && ptr_err.refusal_code() == Some(RefusalCode::CoveredTarget) && is_plain_left {
                            let in_win = window::hit_is_in_window_or_owned_popup(target_hwnd, pid, point);
                            // SAFETY: Read-only UIA hit-test followed by full same-HWND/non-dialog chrome verification.
                            let hit_opt = if in_win { unsafe { uia.ElementFromPoint(point) }.ok() } else { None };
                            if let Some(hit) = hit_opt
                                && let Some(op) = uia::semantic_click_op_for_live_element(el)
                                && root.is_container_chrome_obstruction(&hit, el, in_win, true, ctx.delivery_mode)
                            {
                                session.check_foreground()?;
                                let el_id = ctx.resolved_element.map_or(0, |e| e.element_id);
                                return Ok(uia::dispatch(&root, el, el_id, op, ctx.delivery_mode, ctx.fence));
                            }
                        }
                    }
                    if !recovered {
                        return Err(ptr_err);
                    }
                }
                session.move_to(point)?;
                for vk in keys {
                    session.press(Held::Key(VIRTUAL_KEY(vk)))?;
                }
                for _ in 0..*click_count {
                    let actual = check_cursor(ctx, point)?;
                    check_pointer(actual, primary)?;
                    session.press(Held::Mouse(*button))?;
                    session.delivered += 1;
                    session.release()?;
                }
            }
            ActionKind::Hover { .. } => {
                let point = resolve_point(ctx.resolved_point, primary)?;
                activate(&session)?;
                check_pointer(point, primary)?;
                session.move_to(point)?;
                session.delivered += 1;
                let actual = check_cursor(ctx, point)?;
                check_pointer(actual, primary)?;
            }
            ActionKind::Drag { .. } => {
                let start = resolve_point(ctx.resolved_point, primary)?;
                let end = resolve_point(ctx.secondary_point, secondary)?;
                activate(&session)?;
                check_pointer(start, primary)?;
                check_pointer(end, secondary)?;
                session.move_to(start)?;
                let actual_start = check_cursor(ctx, start)?;
                check_pointer(actual_start, primary)?;
                session.press(Held::Mouse(MouseButton::Left))?;
                session.delivered += 1;
                let dx = f64::from(end.x) - f64::from(start.x);
                let dy = f64::from(end.y) - f64::from(start.y);
                let duration = Duration::from_secs_f64(drag_duration_secs(dx.hypot(dy)));
                let steps = duration.as_millis().div_ceil(8) as u32;
                let started = Instant::now();
                for step in 1..=steps {
                    let progress = f64::from(step) / f64::from(steps);
                    let frame_at = started + duration.mul_f64(progress);
                    thread::sleep(frame_at.saturating_duration_since(Instant::now()));
                    ctx.fence.check()?;
                    let t = smootherstep(progress);
                    session.move_to(POINT {
                        x: (f64::from(start.x) + dx * t).round() as i32,
                        y: (f64::from(start.y) + dy * t).round() as i32,
                    })?;
                }
                check_pointer(end, secondary)?;
                check_cursor(ctx, end)?;
            }
            ActionKind::Scroll { direction, amount, .. } => {
                let magnitude = (*amount * f64::from(WHEEL_DELTA)).round();
                if !(1.0..=f64::from(i32::MAX)).contains(&magnitude) {
                    return Err(invalid_action("wheel amount is out of range"));
                }
                let (flags, sign) = match direction {
                    ScrollDirection::Up => (MOUSEEVENTF_WHEEL, 1),
                    ScrollDirection::Down => (MOUSEEVENTF_WHEEL, -1),
                    ScrollDirection::Left => (MOUSEEVENTF_HWHEEL, -1),
                    ScrollDirection::Right => (MOUSEEVENTF_HWHEEL, 1),
                };
                let point = resolve_point(ctx.resolved_point, primary)?;
                activate(&session)?;
                check_pointer(point, primary)?;
                session.move_to(point)?;
                check_pointer(point, primary)?;
                check_cursor(ctx, point)?;
                session.send(&[mouse(flags, 0, 0, (sign * magnitude as i32) as u32)])?;
                session.delivered += 1;
            }
            ActionKind::PressKey { chord, .. } => {
                if let Some(reason) = refused_windows_chord(chord, ctx.delivery_mode) {
                    return Err(ActionEffect::refused(RefusalCode::BlockedKeyChord, reason));
                }
                let keys: Vec<_> = chord_to_vk(chord).map_err(invalid_action)?.into_iter().map(VIRTUAL_KEY).collect();
                require_idle(&keys)?;
                let focus = focus_target(&session)?;
                require_idle(&keys)?;
                for vk in keys {
                    verify_focus(Some(&focus))?;
                    session.press(Held::Key(vk))?;
                }
                session.delivered += 1;
            }
            ActionKind::TypeText { text, newline_mode, .. } => {
                if text.is_empty() {
                    return Ok(ActionEffect::suspected_noop("empty text payload"));
                }
                let focus = focus_target(&session)?;
                type_text(&mut session, text, *newline_mode, focus, primary, verify_focus)?;
            }
            ActionKind::Paste { text, .. } => {
                if text.is_empty() {
                    return Ok(ActionEffect::suspected_noop("empty paste payload"));
                }
                let focus = focus_target(&session)?;
                let key = Held::Key(VK_V);
                let ctrl = Held::Key(VK_CONTROL);
                let clipboard = super::clipboard::PasteClipboard::install(text, hwnd, ctx.lease.app.pid, ctx.fence)?;
                verify_focus(Some(&focus))?;
                require_idle(&[VK_V])?;
                clipboard.arm()?;
                let sent = session.send(&[ctrl.event(false), key.event(false), key.event(true), ctrl.event(true)])?;
                if sent < 4 {
                    session.held.push(ctrl);
                }
                if sent == 2 {
                    session.held.push(key);
                }
                session.delivered += u32::from(sent >= 2);
                while !session.held.is_empty() {
                    session.release()?;
                }
                if sent < 4 {
                    return Err(denied());
                }
                if !clipboard.wait_for_read(ctx.fence)? {
                    return Ok(ActionEffect::unverifiable("Ctrl+V sent but Windows did not observe a clipboard read"));
                }
            }
            _ => return Err(invalid_action("action does not use foreground SendInput")),
        }
        while !session.held.is_empty() {
            session.release()?;
        }
        Ok(ActionEffect::unverifiable("Win32 SendInput delivered without application read-back"))
    })();
    result.unwrap_or_else(|effect| {
        ActionEffect::partial(session.delivered, format!("Win32 input stopped mid-action: {effect:?}"))
            .unwrap_or(effect)
    })
}

pub(super) fn legacy_click_target(hwnd: HWND, ctx: &ActionContext<'_>, uia: &IUIAutomation, point: POINT) -> bool {
    // SAFETY: Verifies the hit HWND before querying the UIA provider's framework identifier.
    unsafe {
        if WindowFromPoint(point) != hwnd || !IsWindowEnabled(hwnd).as_bool() {
            return false;
        }
        let framework_is_win32 = |el: &IUIAutomationElement| el.CurrentFrameworkId().is_ok_and(|id| id == "Win32");
        uia.ElementFromHandle(hwnd).is_ok_and(|el| framework_is_win32(&el))
            && uia
                .ElementFromPoint(point)
                .is_ok_and(|el| belongs_to_window(uia, &el, hwnd, ctx.lease.app.pid) && framework_is_win32(&el))
    }
}

struct PostedDown {
    hwnd: HWND,
    pid: u32,
    pressed: bool,
}

impl Drop for PostedDown {
    fn drop(&mut self) {
        if self.pressed && window::owned_by(self.hwnd, self.pid) {
            // SAFETY: Cancels the accepted button-down for the same HWND/PID without posting a click-completing up.
            let _cancel = unsafe { PostMessageW(Some(self.hwnd), WM_CANCELMODE, WPARAM(0), LPARAM(0)) };
        }
    }
}

pub(super) fn background_click(
    hwnd: HWND,
    ctx: &ActionContext<'_>,
    uia: &IUIAutomation,
    expected: Option<&IUIAutomationElement>,
) -> ActionEffect {
    let result = (|| -> Delivery {
        let root = WindowRoot::new(uia, hwnd, ctx.lease.app.pid)?;
        let point = if let Some(el) = expected {
            match uia::resolve_live_element_point(&root, el, ctx.snapshot.window_bounds, ctx.delivery_mode, ctx.fence)?
            {
                Some(pt) => pt,
                None => screen_point(ctx.resolved_point, ctx.snapshot.window_bounds)?,
            }
        } else {
            screen_point(ctx.resolved_point, ctx.snapshot.window_bounds)?
        };
        if window::bounds(hwnd).is_none_or(|b| b.moved_beyond(&ctx.snapshot.window_bounds, WINDOW_MOVED_TOLERANCE_PT))
            || !legacy_click_target(hwnd, ctx, uia, point)
        {
            return Err(covered());
        }
        pointer_control(uia, &root, hwnd, ctx, point, expected)?;
        let mut client = point;
        let mut rect = RECT::default();
        // SAFETY: Uses initialized client POINT/RECT with a verified same-process HWND.
        unsafe {
            if !ScreenToClient(hwnd, &mut client).as_bool()
                || GetClientRect(hwnd, &mut rect).is_err()
                || !(rect.left..rect.right).contains(&client.x)
                || !(rect.top..rect.bottom).contains(&client.y)
            {
                return Err(invalid_point());
            }
        }
        let x = i16::try_from(client.x).map_err(|_| invalid_point())?;
        let y = i16::try_from(client.y).map_err(|_| invalid_point())?;
        let packed = LPARAM(((u32::from(y as u16) << 16) | u32::from(x as u16)) as isize);
        let pid = ctx.lease.app.pid;
        let mut down = PostedDown { hwnd, pid, pressed: false };
        if !window::owned_by(hwnd, pid) {
            return Err(covered());
        }
        super::desktop::require_unlocked().map_err(super::as_effect)?;
        ctx.fence.check()?;
        // SAFETY: These messages carry only coordinates (no pointers) to the verified Win32 client HWND.
        unsafe { PostMessageW(Some(hwnd), WM_LBUTTONDOWN, WPARAM(1), packed) }.map_err(|_| denied())?;
        down.pressed = true;
        let up = ctx.fence.check().and_then(|()| {
            if !window::owned_by(hwnd, pid) {
                return Err(covered());
            }
            super::desktop::require_unlocked().map_err(super::as_effect)?;
            ctx.fence.check()?;
            // SAFETY: Balances the down delivered above to the same HWND.
            unsafe { PostMessageW(Some(hwnd), WM_LBUTTONUP, WPARAM(0), packed) }.map_err(|_| denied())?;
            down.pressed = false;
            Ok(())
        });
        up.map_err(|effect| {
            ActionEffect::partial(1, format!("Win32 click interrupted after button down: {effect:?}")).unwrap_or(effect)
        })
    })();
    result.map_or_else(
        |effect| effect,
        |()| ActionEffect::unverifiable("WM_LBUTTONDOWN/UP queued without application read-back"),
    )
}
