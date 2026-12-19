use computah::platform::foreground_lease::{ForegroundNow, foreground_held};
use computah::policy;
use computah::{ActionEffect, AxFlags, AxNode, ObserveSurface, ReadbackEvidence, Rect, RevocationFence, WindowInfo};

mod protocol {
    pub use computah::{AppInfo, ObserveSurface, Rect, WindowInfo};
}

mod receipt {
    pub use computah::{ActionEffect, ReadbackEvidence, TextWant, text_readback};
}

mod tree {
    pub use computah::AxNode;
}

#[path = "../src/platform/windows/logic.rs"]
mod logic;

use logic::{
    CHROMIUM_WARMUP_BACKOFF_MS, CHROMIUM_WARMUP_BUDGET_MS, REBIND_MAX_CENTER_DISTANCE_PX, RebindCandidate,
    ProcessLink, RebindTarget, UNPAINTED_BGRA, WIN_WS_CAPTION, WIN_WS_DLGFRAME, WIN_WS_EX_NOACTIVATE, WIN_WS_EX_TOOLWINDOW,
    WIN_WS_POPUP, WindowCandidate, WindowRootParentKind, WindowStyleInfo, ancestor_chain, background_type_text_next_value,
    build_windows_apps, can_accept_container_ancestor_hit, can_dispatch_semantic_click,
    can_fallback_semantic_click_for_chrome_obstruction, chromium_needs_warmup, classify_window_style,
    clickable_window_bounds, composite_bgra_overlay, evaluate_value_pattern_readback,
    has_populated_document, hwnd_matches_target, is_generic_windows_runtime, is_overlay_popup_candidate,
    is_tiny_ghost_window,
    is_uia_container_control_type, normalize_uia_name, option_label_matches, point_in_rect_with_tolerance,
    point_to_screen_pixel, rect_intersection, resolve_windows_open_target, select_default_window,
    select_fallback_observe_window, select_observe_window, select_rebind_candidate, splice_char_range,
    splice_text_pattern_selection, split_windows_command_line, strip_pid_suffix, visible_point_in_window,
    window_root_identity_valid, windows_exe_file_and_stem, windows_launch_command, windows_open_documents_command,
};

fn win(window_id: u64, pid: u32, title: &str, layer: i32, focused: bool, bounds: Rect) -> WindowInfo {
    WindowInfo {
        window_id, pid, title: title.to_string(), bounds, focused, layer,
        selectable: true, minimized: false, off_space: false, on_screen: true,
    }
}

#[allow(clippy::too_many_arguments)]
fn style_info<'a>(
    layer: i32,
    title: &'a str,
    class_name: &'a str,
    style: u32,
    ex_style: u32,
    bounds: Rect,
    focused: bool,
    owner_disabled: bool,
) -> WindowStyleInfo<'a> {
    WindowStyleInfo { layer, title, class_name, style, ex_style, bounds, focused, owner_disabled }
}

#[allow(clippy::too_many_arguments)]
fn cand(
    control_type: i32,
    name: &str,
    automation_id: &str,
    bounds: Option<Rect>,
    is_password: bool,
    is_offscreen: bool,
    is_input_role: bool,
    is_writable_value: bool,
) -> RebindCandidate {
    RebindCandidate {
        control_type, name: name.to_string(), automation_id: automation_id.to_string(), bounds,
        is_password, is_offscreen, is_input_role, is_writable_value,
    }
}

fn rtarget(
    control_type: i32,
    name: &str,
    automation_id: &str,
    bounds: Option<Rect>,
    is_password: bool,
) -> RebindTarget {
    RebindTarget { control_type, name: name.to_string(), automation_id: automation_id.to_string(), bounds, is_password }
}

fn rect(x: f64, y: f64, width: f64, height: f64) -> Rect {
    Rect { x, y, width, height }
}

fn ax_node(id: u32, role: &str, children: Vec<u32>) -> AxNode {
    AxNode {
        id,
        parent_id: None,
        depth: 0,
        role: role.to_string(),
        label: String::new(),
        value: None,
        value_total_chars: None,
        bounds: None,
        shortcut: None,
        secondary_actions: Vec::new(),
        flags: AxFlags::default(),
        children,
    }
}

// 1. Generic runtime disambiguation & Windows app identity

#[test]
fn generic_runtime_hosts_disambiguate_single_and_multi_instance_by_pid_and_title() {
    assert!(is_generic_windows_runtime("C:\\Apps\\ELECTRON.EXE"), "path and case insensitive");
    assert!(!is_generic_windows_runtime("notepad.exe"));
    assert!(!is_generic_windows_runtime("C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe"));
    assert!(!is_generic_windows_runtime("ApplicationFrameHost.exe"));

    // Single Electron instance still emits `<exe>#<pid>` and window-title-derived `name`.
    let single_wins = vec![
        win(101, 4100, "Dialog Prompt", 1, false, rect(100.0, 100.0, 300.0, 200.0)),
        win(102, 4100, "Acme Workspace \u{0007}\n", 0, true, rect(0.0, 0.0, 1280.0, 800.0)),
    ];
    let single_apps = build_windows_apps(&single_wins, |pid| match pid {
        4100 => Some(("C:\\Apps\\Electron\\electron.exe".to_string(), 111)),
        _ => None,
    }, |_| None);
    assert_eq!(single_apps.len(), 1);
    assert_eq!(single_apps[0].app_id, "electron.exe#4100");
    assert_eq!(single_apps[0].name, "Acme Workspace");
    assert!(single_apps[0].active);

    // Multiple Electron + Python + standard + UWP processes on one desktop.
    let multi_wins = vec![
        win(201, 5001, "Alpha Reader", 0, false, rect(0.0, 0.0, 1200.0, 760.0)),
        win(202, 5002, "Beta Notes", 0, true, rect(100.0, 100.0, 1100.0, 700.0)),
        win(203, 5003, "", 0, false, rect(50.0, 50.0, 640.0, 480.0)), // untitled pythonw
        win(204, 6001, "Untitled - Notepad", 0, false, rect(10.0, 10.0, 800.0, 600.0)),
        win(205, 6002, "New Tab - Google Chrome", 0, false, rect(20.0, 20.0, 1200.0, 900.0)),
        win(206, 7000, "Calculator", 0, false, rect(30.0, 30.0, 320.0, 500.0)),
        win(207, 7000, "Settings", 0, false, rect(40.0, 40.0, 1024.0, 720.0)),
    ];
    let apps = build_windows_apps(&multi_wins, |pid| match pid {
        5001 => Some(("C:\\Runtime\\electron.exe".to_string(), 10)),
        5002 => Some(("C:\\Runtime\\electron.exe".to_string(), 20)),
        5003 => Some(("C:\\Python312\\pythonw.exe".to_string(), 30)),
        6001 => Some(("C:\\Windows\\System32\\notepad.exe".to_string(), 40)),
        6002 => Some(("C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe".to_string(), 50)),
        7000 => Some(("C:\\Windows\\System32\\ApplicationFrameHost.exe".to_string(), 60)),
        _ => None,
    }, |pid| (pid == 5001).then(|| "Alpha Desk".to_string()));

    assert_eq!(apps.len(), 7);
    // An unpacked Electron app gets an immutable package-derived `<slug>#<pid>` app_id and product name,
    // while untrusted generic runtime instances without a package manifest keep `<exe>#<pid>`.
    assert!(apps.iter().any(|a| a.app_id == "alpha-desk#5001" && a.name == "Alpha Desk"));
    assert!(apps.iter().any(|a| a.app_id == "electron.exe#5002" && a.name == "Beta Notes"));
    assert!(apps.iter().any(|a| a.app_id == "pythonw.exe#5003" && a.name == "pythonw.exe"));

    // Colliding non-generic executables also get `#pid` and the window title; a single one stays plain.
    let colliding_wins = vec![
        win(1, 501, "Inbox — Mail", 0, true, rect(0.0, 0.0, 1000.0, 700.0)),
        win(2, 502, "Team Chat", 0, false, rect(100.0, 50.0, 1000.0, 700.0)),
        win(3, 600, "Notes.txt - Notepad", 0, false, rect(200.0, 100.0, 800.0, 600.0)),
    ];
    let colliding = build_windows_apps(&colliding_wins, |pid| match pid {
        501 => Some((r"C:\Apps\custom-shell.exe".to_string(), 10)),
        502 => Some((r"C:\Apps\custom-shell.exe".to_string(), 20)),
        600 => Some((r"C:\Windows\notepad.exe".to_string(), 30)),
        _ => None,
    }, |_| None);
    assert_eq!(colliding.len(), 3);
    assert!(colliding.iter().any(|a| a.app_id == "custom-shell.exe#501" && a.name == "Inbox — Mail"));
    assert!(colliding.iter().any(|a| a.app_id == "custom-shell.exe#502" && a.name == "Team Chat"));
    assert!(colliding.iter().any(|a| a.app_id == "notepad.exe" && a.name == "notepad"));

    // PE FileDescription/ProductName upgrades standard `.exe` display names (e.g. Chrome for Testing),
    // and multiple Electron instances sharing one package.json disambiguate via primary window title.
    let pe_and_shared_wins = vec![
        win(10, 701, "Archive - Google Chrome for Testing", 0, false, rect(0.0, 0.0, 1000.0, 700.0)),
        win(11, 702, "Alpha Mail", 0, false, rect(10.0, 10.0, 900.0, 650.0)),
        win(12, 703, "Beta Chat", 0, false, rect(20.0, 20.0, 900.0, 650.0)),
    ];
    let pe_and_shared = build_windows_apps(&pe_and_shared_wins, |pid| match pid {
        701 => Some((r"C:\Tools\chrome-win64\chrome.exe".to_string(), 10)),
        702 => Some((r"C:\Tools\electron\electron.exe".to_string(), 20)),
        703 => Some((r"C:\Tools\electron\electron.exe".to_string(), 30)),
        _ => None,
    }, |pid| match pid {
        701 => Some("Google Chrome for Testing".to_string()),
        702 | 703 => Some("Shared Suite".to_string()),
        _ => None,
    });
    assert!(pe_and_shared.iter().any(|a| a.app_id == "chrome.exe" && a.name == "Google Chrome for Testing"));
    assert!(pe_and_shared.iter().any(|a| a.app_id == "shared-suite#702" && a.name == "Alpha Mail"));
    assert!(pe_and_shared.iter().any(|a| a.app_id == "shared-suite#703" && a.name == "Beta Chat"));

    // Launch command preserves UWP AUMIDs, standard `.exe`, and strips `#pid` suffixes cleanly.
    assert_eq!(
        windows_launch_command("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"),
        "explorer.exe shell:AppsFolder\\Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"
    );
    assert_eq!(windows_launch_command("notepad.exe"), "notepad.exe");
    assert_eq!(windows_launch_command("electron.exe#5001"), "electron.exe");
    assert_eq!(strip_pid_suffix("electron.exe#5001"), "electron.exe");
    assert_eq!(strip_pid_suffix("my#app.exe"), "my#app.exe");
    assert_eq!(windows_exe_file_and_stem("C:\\Dir\\node.exe"), (Some("node.exe"), Some("node")));
    // Security blocklist strips `#<pid>` cleanly so disambiguated IDs never bypass blocked apps.
    assert!(policy::blocked_app_reason("electron.exe#5001").is_none());
    assert!(policy::blocked_app_reason("keepassxc.exe#5001").is_some());
}

// 2. Popup overlay classification & BGRA composition math/clipping

#[test]
fn overlay_popup_classifier_includes_popups_and_excludes_sibling_main_windows() {
    let base = rect(100.0, 100.0, 800.0, 600.0);
    let inside = rect(200.0, 200.0, 180.0, 40.0);
    let outside = rect(1200.0, 200.0, 180.0, 40.0);

    // Owned dialog, tooltip, ComboLBox, Win32 menu, and captionless popup all qualify when intersecting.
    assert!(is_overlay_popup_candidate(true, "#32770", WIN_WS_CAPTION, 0, base, inside));
    assert!(is_overlay_popup_candidate(false, "tooltips_class32", WIN_WS_POPUP, 0, base, inside));
    assert!(is_overlay_popup_candidate(false, "ComboLBox", WIN_WS_POPUP, 0, base, inside));
    assert!(is_overlay_popup_candidate(false, "#32768", WIN_WS_POPUP, 0, base, inside));
    assert!(is_overlay_popup_candidate(false, "Chrome_WidgetWin_1", WIN_WS_POPUP, 0, base, inside));
    assert!(is_overlay_popup_candidate(false, "CustomPopover", 0, WIN_WS_EX_TOOLWINDOW, base, inside));

    // Non-overlapping popups do not qualify.
    assert!(!is_overlay_popup_candidate(true, "tooltips_class32", WIN_WS_POPUP, 0, base, outside));

    // Unrelated sibling main window (unowned + has WS_CAPTION) must NEVER be composited onto base.
    assert!(!is_overlay_popup_candidate(false, "Chrome_WidgetWin_1", WIN_WS_CAPTION, 0, base, inside));
    assert!(!is_overlay_popup_candidate(false, "Notepad", WIN_WS_CAPTION | WIN_WS_POPUP, 0, base, inside));
}

#[test]
fn bgra_overlay_compositor_handles_gdi_clipping_negative_offsets_alpha_and_dpi() {
    // 1. GDI opaque tooltip (alpha=0) with UNPAINTED_BGRA transparent corners, clipped at negative X/Y.
    let base_bounds = rect(100.0, 100.0, 4.0, 4.0);
    let mut base = vec![10u8; 4 * 4 * 4]; // B=10, G=10, R=10, A=10
    let mut gdi_ov = vec![0u8; 3 * 3 * 4];
    for (idx, px) in gdi_ov.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        // Make top-left/bottom-right corners unpainted sentinel; others painted green (B=0,G=200,R=0,A=0).
        *px = if idx == 4 { UNPAINTED_BGRA } else { [0, 200, 0, 0] };
    }
    // Placed at (99, 99): top row and left column clip off negative edge; visible region is base (0..2, 0..2).
    let written = composite_bgra_overlay(&mut base, (4, 4), base_bounds, &gdi_ov, (3, 3), rect(99.0, 99.0, 3.0, 3.0));
    // Visible 2x2 area has 4 pixels, minus 1 UNPAINTED_BGRA at src (1,1) -> dst (0,0) = 3 pixels written.
    assert_eq!(written, 3);
    assert_eq!(&base[0..4], &[10, 10, 10, 10], "unpainted sentinel pixel must preserve base");
    assert_eq!(&base[4..8], &[0, 200, 0, 255], "painted GDI pixel overwrites base");
    assert_eq!(&base[(4) * 4..(4) * 4 + 4], &[0, 200, 0, 255]);
    assert_eq!(&base[(4 + 1) * 4..(4 + 1) * 4 + 4], &[0, 200, 0, 255]);
    assert_eq!(&base[(2 * 4 + 2) * 4..(2 * 4 + 2) * 4 + 4], &[10, 10, 10, 10], "outside overlay untouched");

    // 2. Right/bottom clipping + premultiplied DWM alpha blending (50% red over solid blue).
    let mut base2 = vec![0u8; 4 * 4 * 4];
    for px in base2.as_chunks_mut::<4>().0 {
        *px = [200, 0, 0, 255]; // blue background
    }
    let mut dwm_ov = vec![0u8; 3 * 3 * 4];
    for px in dwm_ov.as_chunks_mut::<4>().0 {
        *px = [0, 0, 128, 128]; // premultiplied ~50% red
    }
    // Placed at (103, 103): only 1x1 pixel fits inside 4x4 base.
    let written2 =
        composite_bgra_overlay(&mut base2, (4, 4), base_bounds, &dwm_ov, (3, 3), rect(103.0, 103.0, 3.0, 3.0));
    assert_eq!(written2, 1);
    let corner = &base2[(3 * 4 + 3) * 4..(3 * 4 + 3) * 4 + 4];
    assert_eq!(corner[0], 100, "blue channel attenuated by (255-128)/255");
    assert_eq!(corner[2], 128, "premultiplied red added");
    assert_eq!(corner[3], 255);

    // 3. DPI-scaled composition: base rect is 2x2 logical, buffer is 4x4 physical (2.0x scale).
    let mut dpi_base = vec![0u8; 4 * 4 * 4];
    let dpi_ov = vec![255u8; 2 * 2 * 4]; // solid white opaque
    let written3 = composite_bgra_overlay(
        &mut dpi_base,
        (4, 4),
        rect(0.0, 0.0, 2.0, 2.0),
        &dpi_ov,
        (2, 2),
        rect(1.0, 1.0, 1.0, 1.0),
    );
    assert_eq!(written3, 4, "1x1 logical overlay at 2x DPI maps to 2x2 physical pixels at (2..4, 2..4)");
    assert_eq!(&dpi_base[0..4], &[0, 0, 0, 0]);
    assert_eq!(&dpi_base[(2 * 4 + 2) * 4..(2 * 4 + 2) * 4 + 4], &[255, 255, 255, 255]);

    // 4. Completely off-canvas or mismatched buffer lengths are safe no-ops.
    assert_eq!(
        composite_bgra_overlay(
            &mut dpi_base,
            (4, 4),
            rect(0.0, 0.0, 2.0, 2.0),
            &dpi_ov,
            (2, 2),
            rect(10.0, 10.0, 1.0, 1.0)
        ),
        0
    );
    // 5. Painter's order stacking (dialog then tooltip) + straight-alpha blending.
    let mut stack_base = vec![0u8; 4 * 4 * 4];
    let dialog_ov = [100u8, 100, 100, 255].repeat(4 * 4);
    let tooltip_ov = [0u8, 0, 200, 128].repeat(2 * 2); // straight alpha (200 > 128)
    assert_eq!(composite_bgra_overlay(&mut stack_base, (4, 4), base_bounds, &dialog_ov, (4, 4), base_bounds), 16);
    assert_eq!(
        composite_bgra_overlay(&mut stack_base, (4, 4), base_bounds, &tooltip_ov, (2, 2), rect(101.0, 101.0, 2.0, 2.0)),
        4
    );
    let blended = &stack_base[5 * 4..5 * 4 + 4];
    assert_eq!(blended[0], 50);
    assert_eq!(blended[2], 150);
    assert_eq!(blended[3], 255);
}

// 3. Owned modal/floating dialog surfacing (`layer == 1`) & noise filtering

fn candidate_from_style(window_id: u64, info: WindowStyleInfo<'_>, enabled: bool, z_index: usize) -> WindowCandidate {
    let (is_dialog_like, is_noise_strip) = classify_window_style(info);
    WindowCandidate {
        window_id, layer: info.layer, selectable: true, focused: info.focused, enabled,
        owner_disabled: info.owner_disabled, is_dialog_like, is_noise_strip, z_index,
    }
}

#[test]
fn owned_modal_dialogs_surface_over_obscured_parents_while_filtering_ghosts_and_toolstrips() {
    // 1. Background modal dialog (owner_disabled=true, neither window focused): modal wins!
    let bg_modal_candidates = vec![
        candidate_from_style(
            200,
            style_info(
                1,
                "Confirm Save",
                "#32770",
                WIN_WS_CAPTION | WIN_WS_DLGFRAME,
                0,
                rect(300.0, 250.0, 420.0, 220.0),
                false,
                true,
            ),
            true,
            0,
        ),
        candidate_from_style(
            100,
            style_info(
                0,
                "Main Document",
                "Chrome_WidgetWin_1",
                WIN_WS_CAPTION,
                0,
                rect(0.0, 0.0, 1280.0, 800.0),
                false,
                false,
            ),
            false,
            1,
        ),
    ];
    assert_eq!(select_default_window(&bg_modal_candidates, ObserveSurface::Window), Some(200));
    // Menubar still targets the primary layer=0 window.
    assert_eq!(select_default_window(&bg_modal_candidates, ObserveSurface::Menubar), Some(100));

    // 2. Nested modal dialogs: topmost enabled modal (300) wins over disabled middle modal (200) and parent (100).
    let nested_modals = vec![
        candidate_from_style(
            300,
            style_info(1, "Overwrite?", "#32770", WIN_WS_DLGFRAME, 0, rect(350.0, 300.0, 340.0, 160.0), false, true),
            true,
            0,
        ),
        candidate_from_style(
            200,
            style_info(1, "Save As", "#32770", WIN_WS_CAPTION, 0, rect(250.0, 200.0, 600.0, 420.0), false, true),
            false,
            1,
        ),
        candidate_from_style(
            100,
            style_info(0, "Editor", "AppMain", WIN_WS_CAPTION, 0, rect(0.0, 0.0, 1280.0, 800.0), false, false),
            false,
            2,
        ),
    ];
    assert_eq!(select_default_window(&nested_modals, ObserveSurface::Window), Some(300));

    // 3. Tooltips, ComboLBox, tiny helpers, WS_EX_NOACTIVATE toasts, and narrow tool strips are filtered out.
    let noisy_candidates = vec![
        candidate_from_style(
            201,
            style_info(1, "", "tooltips_class32", WIN_WS_POPUP, 0, rect(200.0, 200.0, 180.0, 30.0), false, false),
            true,
            0,
        ),
        candidate_from_style(
            202,
            style_info(1, "", "ComboLBox", WIN_WS_POPUP, 0, rect(200.0, 240.0, 200.0, 140.0), false, false),
            true,
            1,
        ),
        candidate_from_style(
            203,
            style_info(
                1,
                "Tools",
                "FloatingBar",
                WIN_WS_POPUP,
                WIN_WS_EX_TOOLWINDOW,
                rect(10.0, 10.0, 140.0, 90.0),
                false,
                false,
            ),
            true,
            2,
        ),
        candidate_from_style(
            204,
            style_info(
                1,
                "Notification",
                "ToastClass",
                WIN_WS_POPUP,
                WIN_WS_EX_NOACTIVATE,
                rect(900.0, 600.0, 320.0, 110.0),
                false,
                false,
            ),
            true,
            3,
        ),
        candidate_from_style(
            205,
            style_info(1, "", "GhostHelper", WIN_WS_POPUP, 0, rect(0.0, 0.0, 40.0, 40.0), false, false),
            true,
            4,
        ),
        candidate_from_style(
            100,
            style_info(
                0,
                "Main App",
                "Chrome_WidgetWin_1",
                WIN_WS_CAPTION,
                0,
                rect(0.0, 0.0, 1280.0, 800.0),
                true,
                false,
            ),
            true,
            5,
        ),
    ];
    assert_eq!(select_default_window(&noisy_candidates, ObserveSurface::Window), Some(100));

    // 4. Focused main window beats unfocused modeless floating dialog stacked behind it.
    let modeless_behind = vec![
        candidate_from_style(
            100,
            style_info(0, "Main App", "AppMain", WIN_WS_CAPTION, 0, rect(0.0, 0.0, 1280.0, 800.0), true, false),
            true,
            0,
        ),
        candidate_from_style(
            200,
            style_info(
                1,
                "Find & Replace",
                "#32770",
                WIN_WS_CAPTION,
                0,
                rect(200.0, 200.0, 360.0, 180.0),
                false,
                false,
            ),
            true,
            1,
        ),
    ];
    assert_eq!(select_default_window(&modeless_behind, ObserveSurface::Window), Some(100));

    // 4b. Unfocused owned toolkit dialog stacked ABOVE an enabled parent (z_index 0 < 1) surfaces over parent.
    let unfocused_toolkit_modal = vec![
        candidate_from_style(
            210,
            style_info(
                1,
                "Confirm Action",
                "Chrome_WidgetWin_1",
                WIN_WS_POPUP,
                0,
                rect(300.0, 250.0, 400.0, 240.0),
                false,
                false,
            ),
            true,
            0,
        ),
        candidate_from_style(
            100,
            style_info(
                0,
                "Main App",
                "Chrome_WidgetWin_1",
                WIN_WS_CAPTION,
                0,
                rect(0.0, 0.0, 1280.0, 800.0),
                false,
                false,
            ),
            true,
            1,
        ),
    ];
    assert_eq!(select_default_window(&unfocused_toolkit_modal, ObserveSurface::Window), Some(210));

    // 5. Sub-8px untitled owned ghost windows are dropped from list_windows; real dialogs & tooltips stay.
    assert!(is_tiny_ghost_window(true, "", rect(0.0, 0.0, 1.0, 1.0)));
    assert!(is_tiny_ghost_window(true, "   ", rect(0.0, 0.0, 4.0, 100.0)));
    assert!(!is_tiny_ghost_window(true, "", rect(100.0, 100.0, 80.0, 24.0)));
    assert!(!is_tiny_ghost_window(false, "", rect(0.0, 0.0, 1.0, 1.0)));
}

// 4. UIA stale-element rebind & fail-closed security invariants

#[test]
fn stale_element_rebind_matches_role_name_bounds_and_fails_closed_on_security_or_ambiguity() {
    const BUTTON: i32 = 50000;
    const EDIT: i32 = 50004;

    assert_eq!(normalize_uia_name("  Save\t Changes\n "), "save changes");

    // 1. Rebinds cleanly after DOM re-render shifted position slightly (< 120px) and changed whitespace/case.
    let target = rtarget(BUTTON, "Submit Order", "", Some(rect(400.0, 300.0, 120.0, 36.0)), false);
    let candidates = vec![
        cand(EDIT, "Submit Order", "", Some(rect(400.0, 300.0, 120.0, 36.0)), false, false, true, true),
        cand(BUTTON, "  submit   order ", "", Some(rect(410.0, 330.0, 120.0, 36.0)), false, false, false, false),
    ];
    assert_eq!(select_rebind_candidate(&target, &candidates), Some(1));

    // 2. Rejects out-of-range bounds drift (> REBIND_MAX_CENTER_DISTANCE_PX).
    let far = vec![RebindCandidate {
        bounds: Some(rect(400.0 + REBIND_MAX_CENTER_DISTANCE_PX + 25.0, 300.0, 120.0, 36.0)),
        ..candidates[1].clone()
    }];
    assert_eq!(select_rebind_candidate(&target, &far), None);

    // 3. Fail-closed on password target OR password/sensitive candidate!
    let pw_target = RebindTarget { is_password: true, ..target.clone() };
    assert_eq!(select_rebind_candidate(&pw_target, &candidates), None);

    let pw_candidate = vec![RebindCandidate { is_password: true, ..candidates[1].clone() }];
    assert_eq!(select_rebind_candidate(&target, &pw_candidate), None);

    let sensitive_target = rtarget(EDIT, "Credit Card Number", "", Some(rect(200.0, 200.0, 240.0, 30.0)), false);
    let sensitive_cand =
        vec![cand(EDIT, "Credit Card Number", "", Some(rect(200.0, 200.0, 240.0, 30.0)), false, false, true, true)];
    assert_eq!(select_rebind_candidate(&sensitive_target, &sensitive_cand), None);

    // 4. Duplicate "Delete" buttons: picks clearly closest tight match, fails closed when ambiguous.
    let del_target = rtarget(BUTTON, "Delete", "", Some(rect(500.0, 100.0, 80.0, 30.0)), false);
    let clear_winner = vec![
        RebindCandidate {
            bounds: Some(rect(500.0, 108.0, 80.0, 30.0)),
            name: "Delete".into(),
            ..candidates[1].clone()
        },
        RebindCandidate {
            bounds: Some(rect(500.0, 180.0, 80.0, 30.0)),
            name: "Delete".into(),
            ..candidates[1].clone()
        },
    ];
    assert_eq!(select_rebind_candidate(&del_target, &clear_winner), Some(0));

    let ambiguous = vec![
        RebindCandidate {
            bounds: Some(rect(500.0, 120.0, 80.0, 30.0)),
            name: "Delete".into(),
            ..candidates[1].clone()
        },
        RebindCandidate {
            bounds: Some(rect(500.0, 128.0, 80.0, 30.0)),
            name: "Delete".into(),
            ..candidates[1].clone()
        },
    ];
    assert_eq!(select_rebind_candidate(&del_target, &ambiguous), None);

    // 5. Conflicting AutomationId must never rebind.
    let auto_target = RebindTarget { automation_id: "btn-save".to_string(), ..target.clone() };
    let wrong_auto = vec![RebindCandidate { automation_id: "btn-cancel".to_string(), ..candidates[1].clone() }];
    assert_eq!(select_rebind_candidate(&auto_target, &wrong_auto), None);

    // 6. Unlabeled control requires tight geometric overlap (<= 12px and IoU >= 0.5) and never jumps to a named control.
    let unlabeled_target = rtarget(EDIT, "", "", Some(rect(100.0, 100.0, 200.0, 32.0)), false);
    let tight_unlabeled = vec![cand(EDIT, "", "", Some(rect(104.0, 102.0, 200.0, 32.0)), false, false, true, true)];
    assert_eq!(select_rebind_candidate(&unlabeled_target, &tight_unlabeled), Some(0));

    let shifted_unlabeled =
        vec![RebindCandidate { bounds: Some(rect(130.0, 100.0, 200.0, 32.0)), ..tight_unlabeled[0].clone() }];
    assert_eq!(select_rebind_candidate(&unlabeled_target, &shifted_unlabeled), None);

    let named_hijack = vec![RebindCandidate { name: "Other Field".to_string(), ..tight_unlabeled[0].clone() }];
    assert_eq!(select_rebind_candidate(&unlabeled_target, &named_hijack), None);
}

// 5. Chromium warm-up, ComboBox matching, & ValuePattern background TypeText

#[test]
fn chromium_warmup_triggers_on_bare_chrome_shell_and_stops_once_document_populates() {
    let bare_shell = vec![ax_node(1, "window", vec![2]), ax_node(2, "group", vec![])];
    let populated = vec![ax_node(1, "window", vec![2]), ax_node(2, "document", vec![3]), ax_node(3, "button", vec![])];

    assert!(!has_populated_document(&bare_shell));
    assert!(has_populated_document(&populated));

    assert!(chromium_needs_warmup(true, ObserveSurface::Window, true, true, &bare_shell));
    // Even after the first walk, a bare titlebar-only shell (<= 8 nodes, no document) still wakes.
    assert!(chromium_needs_warmup(false, ObserveSurface::Window, true, true, &bare_shell));
    // Once populated document appears, never sleep.
    assert!(!chromium_needs_warmup(true, ObserveSurface::Window, true, true, &populated));
    assert!(!chromium_needs_warmup(false, ObserveSurface::Window, true, true, &populated));
    // Non-Chromium or non-Window surfaces never run Chromium warm-up.
    assert!(!chromium_needs_warmup(true, ObserveSurface::Window, true, false, &bare_shell));
    assert!(!chromium_needs_warmup(true, ObserveSurface::Menu, true, true, &bare_shell));
    // Total backoff stays bounded within CHROMIUM_WARMUP_BUDGET_MS.
    assert!(CHROMIUM_WARMUP_BACKOFF_MS.iter().sum::<u64>() <= CHROMIUM_WARMUP_BUDGET_MS);
}

#[test]
fn combobox_option_matching_and_value_pattern_readback_enforce_fail_closed_contract() {
    assert!(option_label_matches("  United   States ", "united states"));
    assert!(!option_label_matches("Canada", "United States"));
    assert!(!option_label_matches("Anything", "   "));

    // Read-back confirmation on exact match and Win32 CRLF normalization.
    let exact = evaluate_value_pattern_readback(7, "hello", None, Some("hello"), None);
    assert_eq!(
        exact,
        ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
            element_id: 7,
            observed_value: "hello".to_string(),
            expected_value: Some("hello".to_string()),
        })
    );
    assert!(evaluate_value_pattern_readback(7, "line1\nline2", None, Some("line1\r\nline2"), None).is_confirmed());
    // RichEdit (Windows Notepad) ends each paragraph with a bare \r.
    assert!(evaluate_value_pattern_readback(7, "line1\nline2", None, Some("line1\rline2"), None).is_confirmed());
    assert!(evaluate_value_pattern_readback(7, "line1\nline2", None, Some("line1\rline2\r"), None).is_confirmed());
    assert!(!evaluate_value_pattern_readback(7, "line1\nline2", None, Some("line1\rline2\r\r"), None).is_confirmed());
    assert!(!evaluate_value_pattern_readback(7, "line1\nline2", None, Some("line1 line2"), None).is_confirmed());

    // Provider error HRESULT that still applied the value confirms instead of risking duplicate retries.
    let quirk_err = ActionEffect::unverifiable("UIA SetValue returned E_FAIL");
    assert!(evaluate_value_pattern_readback(7, "applied", None, Some("applied"), Some(quirk_err)).is_confirmed());

    // Never a false confirm: unchanged or other text is suspected_noop and cut short is partial (both pause a plan); a
    // reformat (auto-capitalisation, an input mask) is unverifiable.
    let judge = |before, observed| evaluate_value_pattern_readback(7, "new text", before, Some(observed), None);
    assert!(matches!(judge(Some("old text"), "old text"), ActionEffect::SuspectedNoop { .. }));
    assert!(matches!(judge(Some(""), ""), ActionEffect::SuspectedNoop { .. }));
    assert!(matches!(judge(None, "old text"), ActionEffect::SuspectedNoop { .. }));
    assert!(matches!(judge(Some(""), "new t"), ActionEffect::Partial { .. }));
    assert!(matches!(judge(Some("old text"), "New text"), ActionEffect::Unverifiable { .. }));

    // Unavailable read-back returns unverifiable; write error with mismatched read-back propagates error.
    assert!(matches!(evaluate_value_pattern_readback(7, "hello", None, None, None), ActionEffect::Unverifiable { .. }));
    let err_effect = ActionEffect::unverifiable("COM error");
    assert_eq!(evaluate_value_pattern_readback(7, "hello", None, Some("old"), Some(err_effect.clone())), err_effect);
}

#[test]
fn splice_char_range_handles_unicode_selection_and_rejects_out_of_bounds() {
    assert_eq!(splice_char_range("Alpha 🚀 beta gamma", 8, 12, "OMEGA").as_deref(), Some("Alpha 🚀 OMEGA gamma"));
    assert_eq!(splice_char_range("hello", 5, 5, "!").as_deref(), Some("hello!"));
    assert_eq!(splice_char_range("hello", 0, 5, "world").as_deref(), Some("world"));
    assert_eq!(splice_char_range("hello", 4, 2, "x"), None);
    assert_eq!(splice_char_range("hello", 0, 6, "x"), None);
}

// 6. Modal dismissal fallback, owned-modal HWND matching, viewport & type_text

#[test]
fn observe_window_falls_back_after_modal_dismissal_and_stays_strict_when_explicit() {
    let main_win = candidate_from_style(
        100,
        style_info(0, "Main App", "AppMain", WIN_WS_CAPTION, 0, rect(0.0, 0.0, 1280.0, 800.0), true, false),
        true,
        0,
    );
    let second_main = candidate_from_style(
        101,
        style_info(0, "Secondary Window", "AppMain", WIN_WS_CAPTION, 0, rect(80.0, 80.0, 1024.0, 720.0), false, false),
        true,
        1,
    );
    let modal_win = candidate_from_style(
        200,
        style_info(
            1,
            "Confirm",
            "#32770",
            WIN_WS_CAPTION | WIN_WS_DLGFRAME,
            0,
            rect(300.0, 250.0, 400.0, 220.0),
            true,
            true,
        ),
        true,
        0,
    );
    let disabled_main = WindowCandidate { enabled: false, focused: false, z_index: 1, ..main_win.clone() };

    // 1. After modal (200) closes, unpinned observe (`explicit_window = false`) falls back to main (100).
    let after_dismiss = vec![main_win.clone()];
    assert_eq!(select_observe_window(&after_dismiss, Some(200), false, ObserveSurface::Window), Some(100));
    assert_eq!(select_observe_window(&after_dismiss, Some(200), false, ObserveSurface::Menubar), Some(100));

    // 2. Explicit pin (`explicit_window = true`) to the closed modal MUST fail closed (`None`).
    assert_eq!(select_observe_window(&after_dismiss, Some(200), true, ObserveSurface::Window), None);
    assert_eq!(select_observe_window(&after_dismiss, Some(100), true, ObserveSurface::Window), Some(100));

    // 3. When main (100) is disabled by an active owned modal (200), unpinned observe surfaces modal (200),
    //    while explicit observe of main (100) stays pinned to 100 and Menubar stays on layer-0 main (100).
    let with_modal = vec![modal_win, disabled_main];
    assert_eq!(select_observe_window(&with_modal, Some(100), false, ObserveSurface::Window), Some(200));
    assert_eq!(select_observe_window(&with_modal, Some(100), true, ObserveSurface::Window), Some(100));
    assert_eq!(select_observe_window(&with_modal, Some(100), false, ObserveSurface::Menubar), Some(100));

    // 4. Unpinned observe keeps the previously leased enabled window (101) instead of jumping to sibling (100).
    let two_mains = vec![main_win, second_main];
    assert_eq!(select_observe_window(&two_mains, Some(101), false, ObserveSurface::Window), Some(101));
}

#[test]
fn owned_modal_dialog_hwnd_verification_accepts_owned_popup_and_rejects_foreign_or_sibling() {
    // Exact HWND always matches when non-zero.
    assert!(hwnd_matches_target(100, 100, false, false));
    assert!(hwnd_matches_target(100, 100, false, true));
    // Verified owned modal dialog matches when owned popups are permitted (resolve/verify path).
    assert!(hwnd_matches_target(200, 100, true, true));
    // Strict mode (surface root matching / legacy PostMessageW) refuses distinct owned popup HWNDs.
    assert!(!hwnd_matches_target(200, 100, true, false));
    // Unowned sibling or foreign-PID window NEVER matches even when owned popups are permitted.
    assert!(!hwnd_matches_target(300, 100, false, true));
    // Null HWNDs always fail closed.
    assert!(!hwnd_matches_target(0, 100, true, true));
    assert!(!hwnd_matches_target(100, 0, true, true));
}

#[test]
fn viewport_clipping_and_screen_pixel_conversion_handle_partially_scrolled_and_offscreen_elements() {
    let win_bounds = rect(100.0, 100.0, 400.0, 300.0); // valid pixels: x in [100, 499], y in [100, 399]

    // Fully onscreen button -> exact center pixel.
    assert_eq!(visible_point_in_window(rect(150.0, 200.0, 80.0, 30.0), win_bounds), Some((190, 215)));

    // Partially scrolled off bottom edge: raw center is y=400 (outside!), but visible slice is y in [385, 400).
    let partial_bottom = rect(150.0, 385.0, 80.0, 30.0);
    assert_eq!(rect_intersection(partial_bottom, win_bounds), Some(rect(150.0, 385.0, 80.0, 15.0)));
    assert_eq!(visible_point_in_window(partial_bottom, win_bounds), Some((190, 393)));

    // Completely scrolled below the fold -> None (triggers ScrollIntoView).
    assert_eq!(visible_point_in_window(rect(150.0, 420.0, 80.0, 30.0), win_bounds), None);

    // Interior sub-pixel near exclusive right/bottom edge clamps cleanly inside, while exact outer edge is rejected.
    assert_eq!(point_to_screen_pixel((499.6, 399.7), win_bounds), Some((499, 399)));
    assert_eq!(point_to_screen_pixel((500.0, 200.0), win_bounds), None);
    assert_eq!(point_to_screen_pixel((200.0, 400.0), win_bounds), None);
    assert_eq!(point_to_screen_pixel((99.9, 200.0), win_bounds), None);

    // Negative multi-monitor coordinates work identically.
    let left_mon = rect(-1920.0, -100.0, 1000.0, 800.0);
    assert_eq!(visible_point_in_window(rect(-1500.0, 680.0, 120.0, 60.0), left_mon), Some((-1440, 690)));
    assert_eq!(visible_point_in_window(rect(-1500.0, 720.0, 120.0, 60.0), left_mon), None);
}

#[test]
fn container_ancestor_pointer_hit_and_semantic_click_enforce_security_and_occlusion_invariants() {
    const BUTTON: i32 = 50000;
    const EDIT: i32 = 50004;
    const MENU_ITEM: i32 = 50011;
    const GROUP: i32 = 50026;
    const DOCUMENT: i32 = 50030;
    const WINDOW: i32 = 50032;
    const PANE: i32 = 50033;

    let btn_rect = rect(200.0, 200.0, 100.0, 32.0);
    assert!(is_uia_container_control_type(PANE));
    assert!(is_uia_container_control_type(DOCUMENT));
    assert!(is_uia_container_control_type(GROUP));
    assert!(is_uia_container_control_type(WINDOW));
    assert!(!is_uia_container_control_type(BUTTON));
    assert!(!is_uia_container_control_type(EDIT));
    assert!(!is_uia_container_control_type(MENU_ITEM));

    assert!(point_in_rect_with_tolerance((250.0, 216.0), btn_rect, 1.0));
    assert!(point_in_rect_with_tolerance((199.0, 200.0), btn_rect, 1.0));
    assert!(!point_in_rect_with_tolerance((198.0, 200.0), btn_rect, 1.0));

    // Container ancestor of live, enabled, onscreen button at an in-bounds point -> accepted.
    assert!(can_accept_container_ancestor_hit(true, PANE, true, false, Some(btn_rect), (250.0, 216.0)));
    assert!(can_accept_container_ancestor_hit(true, DOCUMENT, true, false, Some(btn_rect), (250.0, 216.0)));
    // Covering sibling or modal dialog (not an ancestor!) -> rejected.
    assert!(!can_accept_container_ancestor_hit(false, PANE, true, false, Some(btn_rect), (250.0, 216.0)));
    // Non-container hit (e.g. another button or menu item) -> rejected.
    assert!(!can_accept_container_ancestor_hit(true, BUTTON, true, false, Some(btn_rect), (250.0, 216.0)));
    // Offscreen, disabled, or out-of-bounds expected element -> rejected.
    assert!(!can_accept_container_ancestor_hit(true, PANE, false, false, Some(btn_rect), (250.0, 216.0)));
    assert!(!can_accept_container_ancestor_hit(true, PANE, true, true, Some(btn_rect), (250.0, 216.0)));
    assert!(!can_accept_container_ancestor_hit(true, PANE, true, false, Some(btn_rect), (350.0, 216.0)));

    // Semantic click fallback allows enabled, non-password plain single left clicks with semantic patterns.
    assert!(can_dispatch_semantic_click(true, true, false, false, true, false, false, false, false));
    assert!(can_dispatch_semantic_click(true, true, false, true, false, false, false, false, false));
    assert!(can_dispatch_semantic_click(true, true, false, false, false, true, false, false, false));
    assert!(can_dispatch_semantic_click(true, true, false, false, false, false, true, false, false));
    assert!(can_dispatch_semantic_click(true, true, false, false, false, false, false, true, false));
    // Refuses combo-box expand-only, password fields, disabled controls, modified/multi clicks, and patternless controls.
    assert!(!can_dispatch_semantic_click(true, true, false, false, false, false, false, true, true));
    assert!(!can_dispatch_semantic_click(true, true, true, false, true, false, false, false, false));
    assert!(!can_dispatch_semantic_click(true, false, false, false, true, false, false, false, false));
    assert!(!can_dispatch_semantic_click(false, true, false, false, true, false, false, false, false));
    assert!(!can_dispatch_semantic_click(true, true, false, false, false, false, false, false, false));
}

#[test]
fn background_type_text_splices_text_pattern_selection_and_preserves_non_empty_refusal() {
    // RichEdit trailing `\r` in DocumentRange vs ValuePattern without `\r` splices cleanly without corrupting value.
    assert_eq!(splice_text_pattern_selection(Some("hello\r"), Some("hello"), 5, 0, "!").as_deref(), Some("hello!"));
    // CRLF in DocumentRange vs LF in ValuePattern splices using DocumentRange's exact offsets.
    assert_eq!(
        splice_text_pattern_selection(Some("line1\r\nline2"), Some("line1\nline2"), 7, 5, "updated").as_deref(),
        Some("line1\r\nupdated")
    );
    // Fallback to ValuePattern when DocumentRange text is unavailable.
    assert_eq!(splice_text_pattern_selection(None, Some("alpha beta"), 6, 4, "gamma").as_deref(), Some("alpha gamma"));

    // Background type_text accepts surgical selection splice on non-empty field and direct write on empty field.
    assert_eq!(
        background_type_text_next_value(Some("alpha gamma".into()), Some("alpha beta"), "gamma").as_deref(),
        Some("alpha gamma")
    );
    assert_eq!(background_type_text_next_value(None, Some(""), "fresh").as_deref(), Some("fresh"));
    // Non-empty field without prior select_text MUST fail closed (`None`) so set_value stays explicit.
    assert_eq!(background_type_text_next_value(None, Some("existing"), "new"), None);
    // Unknown field value without active selection also fails closed.
    assert_eq!(background_type_text_next_value(None, None, "new"), None);
}

#[test]
fn mid_observe_modal_close_retry_and_window_root_identity_stay_strict_on_cross_pid_and_explicit_pins() {
    let main_win = candidate_from_style(
        100,
        style_info(0, "Main App", "Chrome_WidgetWin_1", WIN_WS_CAPTION, 0, rect(0.0, 0.0, 1280.0, 800.0), false, false),
        false,
        1,
    );
    let closing_modal = candidate_from_style(
        200,
        style_info(
            1,
            "Dialog",
            "#32770",
            WIN_WS_CAPTION | WIN_WS_DLGFRAME,
            0,
            rect(300.0, 250.0, 400.0, 220.0),
            true,
            true,
        ),
        true,
        0,
    );
    let candidates = vec![closing_modal.clone(), main_win.clone()];

    // When implicitly chosen modal (200) closes mid-ElementFromHandle, one-shot fallback picks main (100).
    assert_eq!(select_fallback_observe_window(&candidates, 200, false, ObserveSurface::Window), Some(100));
    assert_eq!(select_fallback_observe_window(&candidates, 200, false, ObserveSurface::Menubar), Some(100));
    // Explicit window pin MUST fail closed (`None`) instead of silently switching windows.
    assert_eq!(select_fallback_observe_window(&candidates, 200, true, ObserveSurface::Window), None);
    // No remaining window -> None.
    assert_eq!(select_fallback_observe_window(&[closing_modal], 200, false, ObserveSurface::Window), None);

    // Window root identity:
    // 1. Direct same-PID HWND match -> valid.
    assert!(window_root_identity_valid(200, true, true, Some(200), true, Some(200), WindowRootParentKind::Other,));
    // 2. Same-PID child HWND whose GA_ROOT equals target_hwnd -> valid.
    assert!(window_root_identity_valid(200, true, true, Some(205), true, Some(200), WindowRootParentKind::Other,));
    // 3. Custom provider / owned dialog omitting NativeWindowHandle (null/0) with verified same-PID
    //    Desktop or GW_OWNER parent -> valid without false SurfaceIdentityUnproven rejection.
    assert!(window_root_identity_valid(200, true, true, None, false, None, WindowRootParentKind::DesktopOrNone,));
    assert!(window_root_identity_valid(
        200,
        true,
        true,
        Some(0),
        false,
        None,
        WindowRootParentKind::SamePidOwnerWindow,
    ));
    // 4. Strictly fail-closed on closed/unowned target HWND, cross-PID element, mismatched top-level
    //    HWND, foreign native HWND, null HWND, or unrelated raw parent.
    assert!(!window_root_identity_valid(
        200,
        false,
        true,
        Some(200),
        true,
        Some(200),
        WindowRootParentKind::DesktopOrNone,
    ));
    assert!(!window_root_identity_valid(
        200,
        true,
        false,
        Some(200),
        true,
        Some(200),
        WindowRootParentKind::DesktopOrNone,
    ));
    assert!(!window_root_identity_valid(
        200,
        true,
        true,
        Some(100),
        true,
        Some(100),
        WindowRootParentKind::SamePidOwnerWindow,
    ));
    assert!(!window_root_identity_valid(
        200,
        true,
        true,
        Some(200),
        false,
        Some(200),
        WindowRootParentKind::DesktopOrNone,
    ));
    assert!(!window_root_identity_valid(200, true, true, None, false, None, WindowRootParentKind::Other,));
    assert!(!window_root_identity_valid(0, true, true, Some(0), true, Some(0), WindowRootParentKind::DesktopOrNone,));
}

#[test]
fn chromium_button_chrome_obstruction_virtual_desktop_clip_and_offscreen_rebind_preserve_security() {
    const BUTTON: i32 = 50000;
    const EDIT: i32 = 50004;
    const HYPERLINK: i32 = 50005;
    const LIST_ITEM: i32 = 50007;
    const MENU_ITEM: i32 = 50011;
    const STATUS_BAR: i32 = 50017;
    const TAB_ITEM: i32 = 50019;
    const TOOLBAR: i32 = 50021;
    const GROUP: i32 = 50026;
    const DOCUMENT: i32 = 50030;
    const PANE: i32 = 50033;

    // 1. Virtual-desktop clipping handles maximized DWM borders (-8,-8) and windows extending past the screen.
    let desktop = rect(0.0, 0.0, 1280.0, 720.0);
    let maximized = rect(-8.0, -8.0, 1296.0, 736.0);
    assert_eq!(clickable_window_bounds(maximized, desktop), Some(desktop));
    let tall_window = rect(0.0, 0.0, 1280.0, 960.0);
    let Some(clipped) = clickable_window_bounds(tall_window, desktop) else {
        panic!("expected desktop intersection");
    };
    assert_eq!(clipped, desktop);
    // Button below the 720px monitor edge is excluded from clickable_bounds -> triggers ScrollIntoView / semantic fallback.
    assert_eq!(visible_point_in_window(rect(200.0, 780.0, 120.0, 36.0), clipped), None);
    // Completely off-desktop window yields None.
    assert_eq!(clickable_window_bounds(rect(2000.0, 0.0, 800.0, 600.0), desktop), None);

    // 2. Container ancestor hit accepts ListItem / TabItem / StatusBar while rejecting interactive controls.
    let btn_rect = rect(200.0, 200.0, 100.0, 32.0);
    assert!(is_uia_container_control_type(LIST_ITEM));
    assert!(is_uia_container_control_type(TAB_ITEM));
    assert!(is_uia_container_control_type(STATUS_BAR));
    assert!(!is_uia_container_control_type(HYPERLINK));
    assert!(can_accept_container_ancestor_hit(true, LIST_ITEM, true, false, Some(btn_rect), (250.0, 216.0)));
    // 1-2px cursor quantization tolerance inside button bounds passes cleanly.
    assert!(can_accept_container_ancestor_hit(true, DOCUMENT, true, false, Some(btn_rect), (198.5, 216.0)));
    assert!(!can_accept_container_ancestor_hit(true, DOCUMENT, true, false, Some(btn_rect), (195.0, 216.0)));

    // 3. Semantic click fallback on container-chrome CoveredTarget enforces ALL occlusion & security gates.
    for chrome_ct in [PANE, DOCUMENT, GROUP, TOOLBAR, LIST_ITEM] {
        assert!(can_fallback_semantic_click_for_chrome_obstruction(true, true, true, true, false, chrome_ct));
    }
    // Foreign window occlusion -> refused.
    assert!(!can_fallback_semantic_click_for_chrome_obstruction(true, false, true, true, false, PANE));
    // Separate owned modal dialog HWND -> refused.
    assert!(!can_fallback_semantic_click_for_chrome_obstruction(true, true, false, true, false, PANE));
    // Unsafe / password / sensitive control -> refused.
    assert!(!can_fallback_semantic_click_for_chrome_obstruction(true, true, true, false, false, PANE));
    // In-DOM / native dialog overlay -> refused.
    assert!(!can_fallback_semantic_click_for_chrome_obstruction(true, true, true, true, true, GROUP));
    // Another interactive sibling control on top -> refused.
    for interactive_ct in [BUTTON, EDIT, HYPERLINK, MENU_ITEM] {
        assert!(!can_fallback_semantic_click_for_chrome_obstruction(true, true, true, true, false, interactive_ct));
    }
    // No semantic click pattern -> refused.
    assert!(!can_fallback_semantic_click_for_chrome_obstruction(false, true, true, true, false, PANE));

    // 4. Stale rebind handles offscreen-observed named buttons and fold buttons while failing closed on ambiguity/security.
    let offscreen_observed = rtarget(BUTTON, "Export Report", "", None, false);
    let offscreen_cand =
        cand(BUTTON, "Export Report", "", Some(rect(100.0, 950.0, 140.0, 36.0)), false, true, false, false);
    assert_eq!(select_rebind_candidate(&offscreen_observed, std::slice::from_ref(&offscreen_cand)), Some(0));
    // Duplicate offscreen buttons with same name -> ambiguous -> fails closed.
    assert_eq!(select_rebind_candidate(&offscreen_observed, &[offscreen_cand.clone(), offscreen_cand.clone()]), None);
    // Unlabeled offscreen control -> never rebinds.
    let unlabeled_offscreen = RebindTarget { name: String::new(), ..offscreen_observed.clone() };
    let unlabeled_cand = RebindCandidate { name: String::new(), ..offscreen_cand.clone() };
    assert_eq!(select_rebind_candidate(&unlabeled_offscreen, &[unlabeled_cand]), None);
    // Fold button with onscreen observed bounds whose candidate has is_offscreen=true within 120px -> rebinds cleanly.
    let fold_target = RebindTarget { bounds: Some(rect(100.0, 900.0, 140.0, 36.0)), ..offscreen_observed };
    assert_eq!(select_rebind_candidate(&fold_target, &[offscreen_cand]), Some(0));
}

#[test]
fn ancestor_chain_walks_parents_and_stops_at_loops_and_unknown_pids() {
    let table = |pid: u32| match pid {
        30 => Some((20, "node.exe".to_string())),
        20 => Some((10, "Code.exe".to_string())),
        10 => Some((5, "explorer.exe".to_string())),
        5 => Some((30, "loop.exe".to_string())),
        _ => None,
    };
    let path = |pid: u32| (pid != 10).then(|| format!("C:\\{pid}.exe"));
    let chain = ancestor_chain(30, table, path);
    assert_eq!(chain.iter().map(|l| l.pid).collect::<Vec<_>>(), vec![30, 20, 10, 5], "stops before revisiting 30");
    assert_eq!(chain[1], ProcessLink { pid: 20, ppid: 10, name: "Code.exe".into(), exe: Some("C:\\20.exe".into()) });
    assert_eq!(chain[2].exe, None, "a process that cannot be opened keeps its snapshot name");
    assert_eq!(ancestor_chain(20, |pid| (pid == 20).then(|| (99, "a.exe".into())), path).len(), 1, "dead parent ends the chain");
    assert!(ancestor_chain(99, table, path).is_empty());
}

#[test]
fn background_focus_distinguishes_dialogs_shared_frames_and_renderers() {
    let restore = |prior, now, target, core| {
        logic::should_restore_background_focus(true, Some((1, prior)), Some((2, now)), (3, target), core, true)
    };
    assert!(!restore(0, 20, 20, None));
    assert!(!restore(10, 0, 20, Some(0)));
    assert!(!restore(10, 20, 0, Some(20)));
    assert!(!restore(10, 20, 20, Some(21)), "another app shares the UWP host");
    assert!(restore(10, 21, 20, Some(21)), "hosted app took foreground");
    assert!(restore(10, 20, 20, None), "dismissed dialog activated its owner");
    assert!(logic::is_chromium_class("Chrome_WidgetWin_1"));
    assert!(logic::is_chromium_class("chrome_renderwidgethosthwnd"));
    assert!(!logic::is_chromium_class("ChromeSettings"));
    for framework in ["WinUI3", "WinUI 3", "Microsoft.UI.Xaml", "Windows.UI.Xaml"] {
        assert!(logic::is_uwp_or_winui3_target("Host", Some(framework), None), "{framework}");
    }
}

#[test]
fn delayed_focus_watch_yields_to_input_expiry_refusal_and_unrelated_windows() {
    use std::time::{Duration, Instant};
    let start = Instant::now();
    let (prior, target) = ((1, 10), (2, 20));
    let run = |dispatched, first, input, delay, revoke| {
        let fence = RevocationFence::for_foreground("background override");
        let mut pending = vec![logic::FocusWatch {
            action: "click".into(), prior, target, core: None, input: 7, fence: fence.clone(), until: None,
        }];
        assert_eq!(logic::check_focus(&mut pending, Some(prior), Some(7), start, Some(("click", dispatched))), None);
        assert_eq!(logic::check_focus(&mut pending, first, Some(input), start, None), None);
        if revoke { fence.revoke(); }
        let later = start + Duration::from_millis(delay);
        let restore = logic::check_focus(&mut pending, Some(target), Some(7), later, None);
        assert!(pending.is_empty());
        restore
    };
    assert_eq!(run(true, None, 7, 40, false), Some(prior));
    assert_eq!(run(true, Some(prior), 7, 249, false), Some(prior));
    assert_eq!(run(true, Some(prior), 7, 250, false), None);
    assert_eq!(run(true, Some((3, 30)), 7, 1, false), None);
    assert_eq!(run(true, None, 8, 1, false), None);
    assert_eq!(run(false, None, 7, 1, false), None);
    assert_eq!(run(true, None, 7, 1, true), None);
}

#[test]
fn foreground_counts_as_taken_only_when_it_holds() {
    use std::cell::Cell;
    use std::time::Duration;
    use ForegroundNow::{Nobody, Other, Target};
    // Who holds the foreground at each poll after one SetForegroundWindow; the last entry repeats.
    let run = |polls: &[ForegroundNow]| {
        let i = Cell::new(0);
        foreground_held(4, Duration::ZERO, || {
            let now = polls[i.get().min(polls.len() - 1)];
            i.set(i.get() + 1);
            now
        })
    };
    assert_eq!(run(&[Target]), Some(true));
    assert_eq!(run(&[Nobody, Nobody, Target]), Some(true), "the target activates after a gap");
    assert_eq!(run(&[Other]), None, "the foreground never moved: a retry may help");
    assert_eq!(run(&[Target, Other]), Some(false), "another window took it straight back: stop, no retry");
    assert_eq!(run(&[Nobody, Other]), Some(false), "taken back before the target activated");
    assert_eq!(run(&[Target, Target, Target, Other]), Some(false), "lost before the last poll");
    assert_eq!(run(&[Nobody]), None, "never activated");
}

#[test]
fn windows_open_documents_command_quotes_args_and_resolves_running_targets() {
    let apps = vec![
        protocol::AppInfo {
            app_id: "libreoffice".into(),
            name: "LibreOffice Calc".into(),
            pid: 4001,
            bundle_path: Some(r"C:\Program Files\LibreOffice\program\soffice.bin".into()),
            code_identity: None,
            active: false,
            hidden: false,
        },
        protocol::AppInfo {
            app_id: "notepad.exe#4002".into(),
            name: "Notes.txt - Notepad".into(),
            pid: 4002,
            bundle_path: Some(r"C:\Windows\System32\notepad.exe".into()),
            code_identity: None,
            active: false,
            hidden: false,
        },
    ];
    // Matches running app by app_id, PID-stripped app_id, or display name (case-insensitive), else falls back.
    assert_eq!(
        resolve_windows_open_target(&apps, "LIBREOFFICE"),
        (r"C:\Program Files\LibreOffice\program\soffice.bin".into(), vec![4001])
    );
    assert_eq!(
        resolve_windows_open_target(&apps, "libreoffice calc"),
        (r"C:\Program Files\LibreOffice\program\soffice.bin".into(), vec![4001])
    );
    assert_eq!(
        resolve_windows_open_target(&apps, "notepad.exe"),
        (r"C:\Windows\System32\notepad.exe".into(), vec![4002])
    );
    assert_eq!(resolve_windows_open_target(&apps, "chrome.exe"), ("chrome.exe".into(), vec![]));
    assert_eq!(
        resolve_windows_open_target(&apps, "Microsoft.WindowsNotepad_8wekyb3d8bbwe!App"),
        (r"explorer.exe shell:AppsFolder\Microsoft.WindowsNotepad_8wekyb3d8bbwe!App".into(), vec![])
    );

    // Command quoting handles spaces, trailing backslashes, embedded quotes, multiple paths, and `\\?\` prefixes.
    let docs = vec![
        r"C:\Users\Alice\My Sheet.ods".into(),
        r"C:\Trailing\Slash\".into(),
        r#"C:\Has\"Quote"\And\Two\\"#.into(),
        r"\\?\C:\Users\Alice\Canonical.txt".into(),
    ];
    let cmd = windows_open_documents_command(r"C:\Program Files\LibreOffice\program\soffice.bin", &docs);
    let argv = split_windows_command_line(&cmd);
    assert_eq!(
        argv,
        [
            r"C:\Program Files\LibreOffice\program\soffice.bin",
            r"C:\Users\Alice\My Sheet.ods",
            r"C:\Trailing\Slash\",
            r#"C:\Has\"Quote"\And\Two\\"#,
            r"C:\Users\Alice\Canonical.txt",
        ]
    );
}

#[test]
fn small_owner_disabled_modal_dialog_wins_over_disabled_parent() {
    let parent = candidate_from_style(
        100,
        style_info(0, "Parent", "AppClass", WIN_WS_CAPTION, 0, rect(0.0, 0.0, 900.0, 600.0), false, false),
        false,
        1,
    );
    let small_modal = candidate_from_style(
        200,
        style_info(1, "Confirm", "#32770", WIN_WS_DLGFRAME, 0, rect(200.0, 200.0, 110.0, 70.0), false, true),
        true,
        0,
    );
    assert!(small_modal.is_dialog_like && !small_modal.is_noise_strip);
    let cands = vec![small_modal, parent];
    assert_eq!(select_default_window(&cands, ObserveSurface::Window), Some(200));
    assert_eq!(select_observe_window(&cands, Some(100), false, ObserveSurface::Window), Some(200));
}
