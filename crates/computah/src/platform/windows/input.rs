use std::mem::size_of;
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::Accessibility::{IUIAutomation, IUIAutomationElement};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect, GetCursorPos, GetLastActivePopup, GetPropW, GetSystemMetrics, IsIconic, IsWindowVisible,
    PostMessageW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WHEEL_DELTA,
    WM_CANCELMODE, WM_COMMAND, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
};

use crate::driver::ActionContext;
use crate::lease::WINDOW_MOVED_TOLERANCE_PT;
use crate::platform::planner::{drag_duration_secs, smootherstep};
use crate::protocol::{ActionKind, DeliveryMode, MouseButton, NewlineMode, Rect, ScrollDirection};
use crate::receipt::{ActionEffect, RefusalCode};

use super::contract::{
    absolute_axis, background_key_spec, chord_to_vk, cursor_within_tolerance, is_background_postable_key,
    refused_windows_chord, win32_key_lparam,
};
use super::logic::{
    WIN_ES_PASSWORD, can_background_post_click, clickable_window_bounds, is_native_win32_edit_class,
    point_in_rect_with_tolerance, point_to_screen_pixel,
};
use super::uia::{self, WindowRoot};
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

pub(crate) fn emergency_release(r: crate::input_batch::Release) {
    use crate::input_batch::Release;
    let held = match r {
        Release::Key(code) => Held::Key(VIRTUAL_KEY(code)),
        Release::Button(b) => Held::Mouse(b),
    };
    send_native(&[held.event(true)]);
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
                    if uia::live_bounds(el).is_some() {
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
            ActionKind::Input { events } => {
                use crate::input_batch::{self, Event, Release};
                activate(&session)?;
                return input_batch::run(ctx, events, |guard, event| {
                    let (release, held, down) = match event {
                        Event::Move(p) => {
                            let point = resolve_point(Some(p), None)?;
                            guard.check()?;
                            return session.move_to(point);
                        }
                        Event::Button(b, down, p) => {
                            if down {
                                let actual = check_cursor(ctx, resolve_point(Some(p), None)?)?;
                                check_pointer(actual, None)?;
                            }
                            (Release::Button(b), Held::Mouse(b), down)
                        }
                        Event::Key(key, down) => {
                            let code = match key.as_str() {
                                "shift" => VK_SHIFT, "ctrl" => VK_CONTROL, "alt" => VK_MENU,
                                "cmd" => return Err(invalid_action("Windows shell keys are blocked")),
                                _ => VIRTUAL_KEY(chord_to_vk(&key).map_err(invalid_action)?[0]),
                            };
                            if down {
                                verify_focus(None)?;
                                // SAFETY: Query the individual virtual key without disturbing held modifiers.
                                if unsafe { GetAsyncKeyState(i32::from(code.0)) } < 0 { return Err(covered()); }
                            }
                            (Release::Key(code.0), Held::Key(code), down)
                        }
                    };
                    if down { session.check_foreground()?; }
                    guard.change(release, down, || {
                        if send_native(&[held.event(!down)]) == 1 { Ok(()) } else { Err(denied()) }
                    })
                });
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
                drag_frames(start, end, |point| {
                    ctx.fence.check()?;
                    session.move_to(point)
                })?;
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
                if text.parts().1.is_empty() {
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
                    // Our data is handed over only when the app asks for it, so no request means nothing was pasted.
                    return Ok(ActionEffect::suspected_noop("the app ignored Ctrl+V, so nothing was pasted; the clipboard is as the user left it"));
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

fn window_framework_id(uia: &IUIAutomation, hwnd: HWND) -> Option<String> {
    // SAFETY: Read-only UIA FrameworkId query on the verified HWND.
    unsafe { uia.ElementFromHandle(hwnd).ok()?.CurrentFrameworkId().ok().map(|id| id.to_string()) }
}

fn visible_control(root: &WindowRoot<'_>, el: &IUIAutomationElement) -> Option<HWND> {
    uia::verified_native_control_hwnd(root, el).filter(|&native| window_state(native).0)
}

fn client_hit(native: HWND, mut point: POINT) -> Option<(HWND, POINT)> {
    let mut rect = RECT::default();
    // SAFETY: Client coordinate conversion on the verified same-PID child HWND.
    unsafe {
        (ScreenToClient(native, &mut point).as_bool()
            && GetClientRect(native, &mut rect).is_ok()
            && (rect.left..rect.right).contains(&point.x)
            && (rect.top..rect.bottom).contains(&point.y))
            .then_some((native, point))
    }
}

fn snapshot_point_protection_refusal(ctx: &ActionContext<'_>, point: POINT) -> Option<ActionEffect> {
    let pt = (f64::from(point.x), f64::from(point.y));
    for el in ctx.snapshot.elements.values() {
        let Some(bounds) = el.bounds else { continue };
        if !point_in_rect_with_tolerance(pt, bounds, 2.0) {
            continue;
        }
        if el.secure || el.role == "password" {
            return Some(ActionEffect::refused(RefusalCode::PasswordField, "target coordinate lies inside a password field"));
        }
        if el.sensitive {
            return Some(ActionEffect::refused(RefusalCode::SensitiveField, "target coordinate lies inside a sensitive field"));
        }
        if ctx.resolved_element.is_none() && matches!(ctx.kind, ActionKind::Click { .. })
            && el.role == "button" && bounds.contains(pt.0, pt.1) && el.flags.iter().any(|flag| flag == "disabled")
        {
            return Some(ActionEffect::refused(RefusalCode::BackgroundUnavailable, "target button is disabled"));
        }
    }
    None
}

pub(super) fn background_endpoint(
    hwnd: HWND,
    ctx: &ActionContext<'_>,
    uia: &IUIAutomation,
    expected: Option<&IUIAutomationElement>,
    fallback: Option<(f64, f64)>,
) -> Delivery<(HWND, POINT, POINT)> {
    let pid = ctx.lease.app.pid;
    let core_pid = window::uwp_core_window_pid(hwnd);
    let bounds = ctx.snapshot.window_bounds;
    let root = WindowRoot::new(uia, hwnd, pid)?;
    let point = if let Some(el) = expected {
        root.check(el, None, ctx.delivery_mode)?;
        if matches!(ctx.kind, ActionKind::Drag { .. } | ActionKind::Hover { .. }) {
            uia::live_element_point(el, bounds, true).ok_or_else(invalid_point)?
        } else {
            match uia::resolve_live_element_point(&root, el, bounds, ctx.delivery_mode, ctx.fence)? {
                Some(pt) => pt,
                None => screen_point(fallback, bounds)?,
            }
        }
    } else {
        screen_point(fallback, bounds)?
    };
    if let Some(refusal) = snapshot_point_protection_refusal(ctx, point) {
        return Err(refusal);
    }
    if root.point_hits_password_control(point, expected.is_some())? {
        return Err(ActionEffect::refused(
            RefusalCode::PasswordField,
            "live UIA target at background pointer coordinate is a password field",
        ));
    }
    // When uncovered, run an additional live UIA hit check to catch sensitive/blocked controls;
    // when occluded, never call global `ElementFromPoint` (which hits the occluding foreground app).
    if expected.is_none() && window::hit_is_in_window(hwnd, pid, point) {
        // SAFETY: Read-only UIA hit-test on an uncovered point inside `hwnd`.
        if let Ok(hit) = unsafe { uia.ElementFromPoint(point) }
            && let Err(err) = root.check(&hit, None, ctx.delivery_mode)
            && matches!(
                err.refusal_code(),
                Some(RefusalCode::PasswordField | RefusalCode::SensitiveField | RefusalCode::BlockedKeyChord)
            )
        {
            return Err(err);
        }
    }
    let (target_hwnd, client) = expected
        .filter(|_| !matches!(ctx.kind, ActionKind::Drag { .. }))
        .and_then(|el| visible_control(&root, el))
        .and_then(|native| client_hit(native, point))
        .or_else(|| window::resolve_child_hwnd_at_point(hwnd, pid, core_pid, point))
        .ok_or_else(invalid_point)?;
    let framework = window_framework_id(uia, hwnd);
    let uwp = window::is_uwp_or_winui3_window(hwnd, framework.as_deref(), Some(target_hwnd));
    let (visible, minimized, enabled) = window_state(hwnd);
    let count = match ctx.kind {
        ActionKind::Click { button: MouseButton::Left, click_count, modifiers, .. } if modifiers.is_empty() => *click_count,
        ActionKind::Drag { .. } | ActionKind::Hover { .. } => 1,
        _ => return Err(invalid_point()),
    };
    if !can_background_post_click(uwp, visible, minimized, enabled, false, true, count, true) {
        return Err(ActionEffect::refused(RefusalCode::BackgroundUnavailable, "unsupported Windows pointer target"));
    }
    Ok((target_hwnd, client, point))
}

fn window_state(hwnd: HWND) -> (bool, bool, bool) {
    // SAFETY: Read-only Win32 window state queries on the verified HWND.
    unsafe { (IsWindowVisible(hwnd).as_bool(), IsIconic(hwnd).as_bool(), IsWindowEnabled(hwnd).as_bool()) }
}

/// True when `hwnd` can receive a safe background `PostMessageW` navigation/submit key press.
pub(super) fn background_key_eligible(
    hwnd: HWND,
    ctx: &ActionContext<'_>,
    uia: &IUIAutomation,
    chord: &str,
) -> bool {
    if !is_background_postable_key(chord) || refused_windows_chord(chord, ctx.delivery_mode).is_some() {
        return false;
    }
    window_state(hwnd) == (true, false, true)
        && !window::is_uwp_or_winui3_window(hwnd, window_framework_id(uia, hwnd).as_deref(), None)
}

pub(super) fn local_drag_only(hwnd: HWND) -> bool {
    // SAFETY: Read-only Win32 window state queries on the verified HWND.
    unsafe { GetPropW(hwnd, windows::core::w!("Computah.LocalDragOnly.v1")).0 as usize == 1 }
}

struct PostedDown {
    hwnd: HWND,
    pid: u32,
    core_pid: Option<u32>,
    pressed: bool,
}

impl Drop for PostedDown {
    fn drop(&mut self) {
        if self.pressed && window::owned_by_frame_or_core(self.hwnd, self.pid, self.core_pid) {
            // SAFETY: Cancels the accepted button-down for the same HWND/PID without posting a click-completing up.
            let _cancel = unsafe { PostMessageW(Some(self.hwnd), WM_CANCELMODE, WPARAM(0), LPARAM(0)) };
        }
    }
}

fn drag_frames(start: POINT, end: POINT, mut send: impl FnMut(POINT) -> Delivery) -> Delivery {
    let dx = f64::from(end.x) - f64::from(start.x);
    let dy = f64::from(end.y) - f64::from(start.y);
    let duration = Duration::from_secs_f64(drag_duration_secs(dx.hypot(dy)));
    let steps = duration.as_millis().div_ceil(8) as u32;
    let started = Instant::now();
    for step in 1..=steps {
        let progress = f64::from(step) / f64::from(steps);
        let frame_at = started + duration.mul_f64(progress);
        thread::sleep(frame_at.saturating_duration_since(Instant::now()));
        let t = smootherstep(progress);
        send(POINT {
            x: (f64::from(start.x) + dx * t).round() as i32,
            y: (f64::from(start.y) + dy * t).round() as i32,
        })?;
    }
    Ok(())
}

fn packed_point(point: POINT) -> Delivery<LPARAM> {
    let x = i16::try_from(point.x).map_err(|_| invalid_point())?;
    let y = i16::try_from(point.y).map_err(|_| invalid_point())?;
    Ok(LPARAM(((u32::from(y as u16) << 16) | u32::from(x as u16)) as isize))
}

pub(super) fn background_pointer(
    hwnd: HWND,
    ctx: &ActionContext<'_>,
    uia: &IUIAutomation,
    expected: Option<&IUIAutomationElement>,
    secondary: Option<&IUIAutomationElement>,
    click_count: u8,
) -> ActionEffect {
    let result = (|| -> Delivery<&'static str> {
        let pid = ctx.lease.app.pid;
        let core_pid = window::uwp_core_window_pid(hwnd);
        let (target_hwnd, start, origin) = background_endpoint(hwnd, ctx, uia, expected, ctx.resolved_point)?;
        let end = if matches!(ctx.kind, ActionKind::Drag { .. }) {
            let (child, end, _) = background_endpoint(hwnd, ctx, uia, secondary, ctx.secondary_point)?;
            if child != target_hwnd {
                return Err(ActionEffect::refused(RefusalCode::BackgroundUnavailable, "drag spans different child windows"));
            }
            Some(end)
        } else {
            None
        };
        let from = packed_point(start)?;
        let to = packed_point(end.unwrap_or(start))?;
        let post_to = |recipient, message, wparam, position| -> Delivery {
            if !window::owned_by_frame_or_core(target_hwnd, pid, core_pid) || !window::owned_by(hwnd, pid) {
                return Err(covered());
            }
            if window::bounds(hwnd)
                .is_none_or(|bounds| bounds.moved_beyond(&ctx.snapshot.window_bounds, WINDOW_MOVED_TOLERANCE_PT))
            {
                return Err(ActionEffect::refused(RefusalCode::WindowMoved, "target HWND moved after observe"));
            }
            if (end.is_some() && !local_drag_only(target_hwnd))
                || ((end.is_some() || message == WM_COMMAND)
                    && window::resolve_child_hwnd_at_point(hwnd, pid, core_pid, origin) != Some((target_hwnd, start)))
            {
                return Err(covered());
            }
            super::desktop::require_unlocked().map_err(super::as_effect)?;
            ctx.fence.check()?;
            // SAFETY: Carries only client coordinates or a verified control notification (no pointers).
            unsafe { PostMessageW(Some(recipient), message, wparam, position) }.map_err(|_| denied())
        };
        if matches!(ctx.kind, ActionKind::Hover { .. }) {
            post_to(target_hwnd, WM_MOUSEMOVE, WPARAM(0), from)?;
            return Ok("WM_MOUSEMOVE queued to child HWND");
        }
        if end.is_none() && expected.is_none() && target_hwnd != hwnd
            && !window::hit_is_in_window(hwnd, pid, origin)
            && super::logic::is_winforms_button_class(&window::class_name(target_hwnd))
        {
            let root = WindowRoot::new(uia, hwnd, pid)?;
            let bounds = window::bounds(target_hwnd).ok_or_else(covered)?;
            if click_count != 1 || !ctx.snapshot.elements.values().any(|el| el.role == "button" && el.bounds == Some(bounds)) {
                return Err(ActionEffect::refused(RefusalCode::BackgroundUnavailable, "cannot verify covered WinForms click"));
            }
            let (parent, command) = uia::covered_button_command(&root, target_hwnd, bounds, origin)?;
            post_to(parent, WM_COMMAND, command, LPARAM(target_hwnd.0 as isize))?;
            return Ok(uia::BUTTON_POSTED);
        }
        let post = |message, buttons, position| post_to(target_hwnd, message, WPARAM(buttons), position);
        post(WM_MOUSEMOVE, 0, from)?;
        for index in 0..click_count {
            post(if index == 0 { WM_LBUTTONDOWN } else { WM_LBUTTONDBLCLK }, 1, from)?;
            let mut down = PostedDown { hwnd: target_hwnd, pid, core_pid, pressed: true };
            let finish = || -> Delivery {
                if let Some(end) = end {
                    drag_frames(start, end, |point| post(WM_MOUSEMOVE, 1, packed_point(point)?))?;
                }
                post(WM_LBUTTONUP, 0, to)
            };
            finish().map_err(|effect| {
                ActionEffect::partial(1, format!("Win32 pointer interrupted after button down: {effect:?}"))
                    .unwrap_or(effect)
            })?;
            down.pressed = false;
        }
        Ok("pointer messages queued to child HWND without application read-back")
    })();
    result.map_or_else(|effect| effect, ActionEffect::unverifiable)
}

pub(super) fn background_press_key(
    hwnd: HWND,
    ctx: &ActionContext<'_>,
    uia: &IUIAutomation,
    expected: Option<&IUIAutomationElement>,
    chord: &str,
) -> ActionEffect {
    let result = (|| -> Delivery {
        if let Some(reason) = refused_windows_chord(chord, ctx.delivery_mode) {
            return Err(ActionEffect::refused(RefusalCode::BlockedKeyChord, reason));
        }
        let spec = background_key_spec(chord).ok_or_else(|| {
            ActionEffect::refused(
                RefusalCode::BackgroundUnavailable,
                "key chord requires Windows foreground SendInput delivery",
            )
        })?;
        let pid = ctx.lease.app.pid;
        let core_pid = window::uwp_core_window_pid(hwnd);
        if !window::owned_by(hwnd, pid)
            || window::bounds(hwnd)
                .is_none_or(|b| b.moved_beyond(&ctx.snapshot.window_bounds, WINDOW_MOVED_TOLERANCE_PT))
        {
            return Err(ActionEffect::refused(RefusalCode::WindowMoved, "target HWND moved after observe"));
        }
        if window_state(hwnd) != (true, false, true) {
            return Err(ActionEffect::refused(
                RefusalCode::BackgroundUnavailable,
                "target HWND is hidden, minimized, or disabled",
            ));
        }
        let framework_id = window_framework_id(uia, hwnd);
        if window::is_uwp_or_winui3_window(hwnd, framework_id.as_deref(), None) {
            return Err(ActionEffect::refused(
                RefusalCode::BackgroundUnavailable,
                "UWP/WinUI3 windows require foreground mode for key presses",
            ));
        }
        let root = WindowRoot::new(uia, hwnd, pid)?;
        let target_hwnd = if let Some(el) = expected {
            root.check(el, None, ctx.delivery_mode)?;
            visible_control(&root, el)
                .or_else(|| {
                    uia::live_element_point(el, ctx.snapshot.window_bounds, false)
                        .and_then(|pt| window::resolve_child_hwnd_at_point(hwnd, pid, core_pid, pt))
                        .map(|(h, _)| h)
                })
                .or_else(|| uia::element_nearest_hwnd_for(uia, el, pid, core_pid))
                .unwrap_or(hwnd)
        } else {
            let focused_child = window::focused_child_hwnd_in_window(hwnd, pid, core_pid);
            if let Some(focus_hwnd) = focused_child {
                // SAFETY: Read-only UIA lookup on the thread-focused child HWND to block password/sensitive targets.
                if let Ok(focus_el) = unsafe { uia.ElementFromHandle(focus_hwnd) } {
                    root.check(&focus_el, None, ctx.delivery_mode)?;
                }
            }
            focused_child.unwrap_or(hwnd)
        };
        if window::is_uwp_or_winui3_window(hwnd, framework_id.as_deref(), Some(target_hwnd)) {
            return Err(ActionEffect::refused(
                RefusalCode::BackgroundUnavailable,
                "XAML island child HWND requires foreground mode for key presses",
            ));
        }
        let target_cls = window::class_name(target_hwnd);
        if is_native_win32_edit_class(&target_cls) && (window::window_styles(target_hwnd).0 & WIN_ES_PASSWORD) != 0 {
            return Err(ActionEffect::refused(
                RefusalCode::PasswordField,
                "target Win32 Edit control is a password field",
            ));
        }
        // SAFETY: Pure virtual-key to hardware scan-code lookup.
        let scan = unsafe { MapVirtualKeyW(u32::from(spec.vk), MAPVK_VK_TO_VSC) as u8 };
        let lparam_down = LPARAM(win32_key_lparam(scan, spec.extended, false));
        let lparam_up = LPARAM(win32_key_lparam(scan, spec.extended, true));

        let check_live = || -> Delivery {
            if !window::owned_by_frame_or_core(target_hwnd, pid, core_pid) {
                return Err(covered());
            }
            super::desktop::require_unlocked().map_err(super::as_effect)?;
            ctx.fence.check()
        };
        check_live()?;
        // SAFETY: Posts primitive virtual-key messages (no pointers) to the verified same-PID HWND.
        unsafe { PostMessageW(Some(target_hwnd), WM_KEYDOWN, WPARAM(usize::from(spec.vk)), lparam_down) }
            .map_err(|_| denied())?;
        check_live().map_err(|e| ActionEffect::partial(1, format!("key stopped before WM_KEYUP: {e:?}")).unwrap_or(e))?;
        // SAFETY: Balances WM_KEYDOWN posted above to the same HWND.
        unsafe { PostMessageW(Some(target_hwnd), WM_KEYUP, WPARAM(usize::from(spec.vk)), lparam_up) }
            .map_err(|_| denied())?;
        Ok(())
    })();
    result.map_or_else(
        |effect| effect,
        |()| ActionEffect::unverifiable("Win32 WM_KEYDOWN/WM_KEYUP queued in background without application read-back"),
    )
}
