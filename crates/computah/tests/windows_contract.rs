use computah::policy;
use computah::{ActionEffect, AxFlags, AxNode, ObserveSurface, ReadbackEvidence, Rect, WindowInfo};

mod protocol {
    pub use computah::{AppInfo, ObserveSurface, Rect, WindowInfo};
}

mod receipt {
    pub use computah::{ActionEffect, ReadbackEvidence};
}

mod tree {
    pub use computah::AxNode;
}

#[path = "../src/platform/windows/logic.rs"]
mod logic;

use logic::{
    CHROMIUM_WARMUP_BACKOFF_MS, CHROMIUM_WARMUP_BUDGET_MS, GENERIC_WINDOWS_RUNTIMES, REBIND_MAX_CENTER_DISTANCE_PX,
    RebindCandidate, RebindTarget, UNPAINTED_BGRA, WIN_WS_CAPTION, WIN_WS_DLGFRAME, WIN_WS_EX_NOACTIVATE,
    WIN_WS_EX_TOOLWINDOW, WIN_WS_POPUP, WindowCandidate, WindowStyleInfo, build_windows_apps,
    chromium_needs_warmup, classify_window_style, composite_bgra_overlay, evaluate_value_pattern_readback,
    has_populated_document, is_generic_windows_runtime, is_overlay_popup_candidate, is_tiny_ghost_window,
    normalize_uia_name, option_label_matches, resolve_windows_app_query, select_default_window,
    select_rebind_candidate, splice_char_range, strip_pid_suffix, windows_exe_file_and_stem, windows_launch_command,
};

fn win(window_id: u64, pid: u32, title: &str, layer: i32, focused: bool, bounds: Rect) -> WindowInfo {
    WindowInfo {
        window_id,
        pid,
        title: title.to_string(),
        bounds,
        focused,
        selectable: true,
        minimized: false,
        off_space: false,
        on_screen: true,
        layer,
    }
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

// ============================================================================
// 1. Generic runtime disambiguation & Windows app identity
// ============================================================================

#[test]
fn generic_runtime_hosts_disambiguate_single_and_multi_instance_by_pid_and_title() {
    for rt in GENERIC_WINDOWS_RUNTIMES {
        assert!(is_generic_windows_runtime(rt), "expected generic runtime: {rt}");
        assert!(is_generic_windows_runtime(&format!("C:\\Apps\\{rt}")));
        assert!(is_generic_windows_runtime(&rt.to_ascii_uppercase()));
    }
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
    });
    assert_eq!(single_apps.len(), 1);
    assert_eq!(single_apps[0].app_id, "electron.exe#4100");
    assert_eq!(single_apps[0].name, "Acme Workspace");
    assert!(single_apps[0].active);

    // Query resolution accepts `<exe>#<pid>`, window-title name, and unambiguous plain `<exe>`.
    assert_eq!(resolve_windows_app_query(&single_apps, "electron.exe#4100").map(|a| a.pid), Some(4100));
    assert_eq!(resolve_windows_app_query(&single_apps, "Acme Workspace").map(|a| a.pid), Some(4100));
    assert_eq!(resolve_windows_app_query(&single_apps, "electron.exe").map(|a| a.pid), Some(4100));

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
    });

    assert_eq!(apps.len(), 7);
    assert_eq!(resolve_windows_app_query(&apps, "electron.exe#5001").map(|a| a.name.as_str()), Some("Alpha Reader"));
    assert_eq!(resolve_windows_app_query(&apps, "electron.exe#5002").map(|a| a.name.as_str()), Some("Beta Notes"));
    assert_eq!(resolve_windows_app_query(&apps, "Alpha Reader").map(|a| a.pid), Some(5001));
    assert_eq!(resolve_windows_app_query(&apps, "Beta Notes").map(|a| a.pid), Some(5002));
    // Plain `electron.exe` is ambiguous across 2 running instances -> refuses cleanly (`None`).
    assert!(resolve_windows_app_query(&apps, "electron.exe").is_none());
    // Untitled `pythonw.exe` falls back cleanly to `<exe>` for `name` while keeping `#pid` `app_id`.
    let py = resolve_windows_app_query(&apps, "pythonw.exe#5003");
    assert_eq!(py.map(|a| a.name.as_str()), Some("pythonw.exe"));
    assert_eq!(resolve_windows_app_query(&apps, "pythonw.exe").map(|a| a.pid), Some(5003));
    // Standard `.exe` and UWP apps keep their exact existing IDs.
    assert_eq!(resolve_windows_app_query(&apps, "notepad.exe").map(|a| a.app_id.as_str()), Some("notepad.exe"));
    assert_eq!(resolve_windows_app_query(&apps, "chrome.exe").map(|a| a.app_id.as_str()), Some("chrome.exe"));
    assert_eq!(resolve_windows_app_query(&apps, "uwp:calculator").map(|a| a.name.as_str()), Some("Calculator"));
    assert_eq!(resolve_windows_app_query(&apps, "uwp:settings").map(|a| a.name.as_str()), Some("Settings"));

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

// ============================================================================
// 2. Popup overlay classification & BGRA composition math/clipping
// ============================================================================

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
        composite_bgra_overlay(&mut dpi_base, (4, 4), rect(0.0, 0.0, 2.0, 2.0), &dpi_ov, (2, 2), rect(10.0, 10.0, 1.0, 1.0)),
        0
    );
    // 5. Painter's order stacking (dialog then tooltip) + straight-alpha blending.
    let mut stack_base = vec![0u8; 4 * 4 * 4];
    let dialog_ov = [100u8, 100, 100, 255].repeat(4 * 4);
    let tooltip_ov = [0u8, 0, 200, 128].repeat(2 * 2); // straight alpha (200 > 128)
    assert_eq!(
        composite_bgra_overlay(&mut stack_base, (4, 4), base_bounds, &dialog_ov, (4, 4), base_bounds),
        16
    );
    assert_eq!(
        composite_bgra_overlay(&mut stack_base, (4, 4), base_bounds, &tooltip_ov, (2, 2), rect(101.0, 101.0, 2.0, 2.0)),
        4
    );
    let blended = &stack_base[5 * 4..5 * 4 + 4];
    assert_eq!(blended[0], 50);
    assert_eq!(blended[2], 150);
    assert_eq!(blended[3], 255);
}

// ============================================================================
// 3. Owned modal/floating dialog surfacing (`layer == 1`) & noise filtering
// ============================================================================

fn candidate_from_style(window_id: u64, info: WindowStyleInfo<'_>, enabled: bool, z_index: usize) -> WindowCandidate {
    let (is_dialog_like, is_noise_strip) = classify_window_style(info);
    WindowCandidate {
        window_id,
        layer: info.layer,
        selectable: true,
        focused: info.focused,
        enabled,
        owner_disabled: info.owner_disabled,
        is_dialog_like,
        is_noise_strip,
        z_index,
    }
}

#[test]
fn owned_modal_dialogs_surface_over_obscured_parents_while_filtering_ghosts_and_toolstrips() {
    // 1. Background modal dialog (owner_disabled=true, neither window focused): modal wins!
    let bg_modal_candidates = vec![
        candidate_from_style(
            200,
            WindowStyleInfo {
                layer: 1,
                title: "Confirm Save",
                class_name: "#32770",
                style: WIN_WS_CAPTION | WIN_WS_DLGFRAME,
                ex_style: 0,
                bounds: rect(300.0, 250.0, 420.0, 220.0),
                focused: false,
                owner_disabled: true,
            },
            true,
            0,
        ),
        candidate_from_style(
            100,
            WindowStyleInfo {
                layer: 0,
                title: "Main Document",
                class_name: "Chrome_WidgetWin_1",
                style: WIN_WS_CAPTION,
                ex_style: 0,
                bounds: rect(0.0, 0.0, 1280.0, 800.0),
                focused: false,
                owner_disabled: false,
            },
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
            WindowStyleInfo {
                layer: 1,
                title: "Overwrite?",
                class_name: "#32770",
                style: WIN_WS_DLGFRAME,
                ex_style: 0,
                bounds: rect(350.0, 300.0, 340.0, 160.0),
                focused: false,
                owner_disabled: true,
            },
            true,
            0,
        ),
        candidate_from_style(
            200,
            WindowStyleInfo {
                layer: 1,
                title: "Save As",
                class_name: "#32770",
                style: WIN_WS_CAPTION,
                ex_style: 0,
                bounds: rect(250.0, 200.0, 600.0, 420.0),
                focused: false,
                owner_disabled: true,
            },
            false,
            1,
        ),
        candidate_from_style(
            100,
            WindowStyleInfo {
                layer: 0,
                title: "Editor",
                class_name: "AppMain",
                style: WIN_WS_CAPTION,
                ex_style: 0,
                bounds: rect(0.0, 0.0, 1280.0, 800.0),
                focused: false,
                owner_disabled: false,
            },
            false,
            2,
        ),
    ];
    assert_eq!(select_default_window(&nested_modals, ObserveSurface::Window), Some(300));

    // 3. Tooltips, ComboLBox, tiny helpers, WS_EX_NOACTIVATE toasts, and narrow tool strips are filtered out.
    let noisy_candidates = vec![
        candidate_from_style(
            201,
            WindowStyleInfo {
                layer: 1,
                title: "",
                class_name: "tooltips_class32",
                style: WIN_WS_POPUP,
                ex_style: 0,
                bounds: rect(200.0, 200.0, 180.0, 30.0),
                focused: false,
                owner_disabled: false,
            },
            true,
            0,
        ),
        candidate_from_style(
            202,
            WindowStyleInfo {
                layer: 1,
                title: "",
                class_name: "ComboLBox",
                style: WIN_WS_POPUP,
                ex_style: 0,
                bounds: rect(200.0, 240.0, 200.0, 140.0),
                focused: false,
                owner_disabled: false,
            },
            true,
            1,
        ),
        candidate_from_style(
            203,
            WindowStyleInfo {
                layer: 1,
                title: "Tools",
                class_name: "FloatingBar",
                style: WIN_WS_POPUP,
                ex_style: WIN_WS_EX_TOOLWINDOW,
                bounds: rect(10.0, 10.0, 140.0, 90.0),
                focused: false,
                owner_disabled: false,
            },
            true,
            2,
        ),
        candidate_from_style(
            204,
            WindowStyleInfo {
                layer: 1,
                title: "Notification",
                class_name: "ToastClass",
                style: WIN_WS_POPUP,
                ex_style: WIN_WS_EX_NOACTIVATE,
                bounds: rect(900.0, 600.0, 320.0, 110.0),
                focused: false,
                owner_disabled: false,
            },
            true,
            3,
        ),
        candidate_from_style(
            205,
            WindowStyleInfo {
                layer: 1,
                title: "",
                class_name: "GhostHelper",
                style: WIN_WS_POPUP,
                ex_style: 0,
                bounds: rect(0.0, 0.0, 40.0, 40.0),
                focused: false,
                owner_disabled: false,
            },
            true,
            4,
        ),
        candidate_from_style(
            100,
            WindowStyleInfo {
                layer: 0,
                title: "Main App",
                class_name: "Chrome_WidgetWin_1",
                style: WIN_WS_CAPTION,
                ex_style: 0,
                bounds: rect(0.0, 0.0, 1280.0, 800.0),
                focused: true,
                owner_disabled: false,
            },
            true,
            5,
        ),
    ];
    assert_eq!(select_default_window(&noisy_candidates, ObserveSurface::Window), Some(100));

    // 4. Focused main window beats unfocused modeless floating dialog stacked behind it.
    let modeless_behind = vec![
        candidate_from_style(
            100,
            WindowStyleInfo {
                layer: 0,
                title: "Main App",
                class_name: "AppMain",
                style: WIN_WS_CAPTION,
                ex_style: 0,
                bounds: rect(0.0, 0.0, 1280.0, 800.0),
                focused: true,
                owner_disabled: false,
            },
            true,
            0,
        ),
        candidate_from_style(
            200,
            WindowStyleInfo {
                layer: 1,
                title: "Find & Replace",
                class_name: "#32770",
                style: WIN_WS_CAPTION,
                ex_style: 0,
                bounds: rect(200.0, 200.0, 360.0, 180.0),
                focused: false,
                owner_disabled: false,
            },
            true,
            1,
        ),
    ];
    assert_eq!(select_default_window(&modeless_behind, ObserveSurface::Window), Some(100));

    // 4b. Unfocused owned toolkit dialog stacked ABOVE an enabled parent (z_index 0 < 1) surfaces over parent.
    let unfocused_toolkit_modal = vec![
        candidate_from_style(
            210,
            WindowStyleInfo {
                layer: 1,
                title: "Confirm Action",
                class_name: "Chrome_WidgetWin_1",
                style: WIN_WS_POPUP,
                ex_style: 0,
                bounds: rect(300.0, 250.0, 400.0, 240.0),
                focused: false,
                owner_disabled: false,
            },
            true,
            0,
        ),
        candidate_from_style(
            100,
            WindowStyleInfo {
                layer: 0,
                title: "Main App",
                class_name: "Chrome_WidgetWin_1",
                style: WIN_WS_CAPTION,
                ex_style: 0,
                bounds: rect(0.0, 0.0, 1280.0, 800.0),
                focused: false,
                owner_disabled: false,
            },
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

// ============================================================================
// 4. UIA stale-element rebind & fail-closed security invariants
// ============================================================================

#[test]
fn stale_element_rebind_matches_role_name_bounds_and_fails_closed_on_security_or_ambiguity() {
    const BUTTON: i32 = 50000;
    const EDIT: i32 = 50004;

    assert_eq!(normalize_uia_name("  Save\t Changes\n "), "save changes");

    // 1. Rebinds cleanly after DOM re-render shifted position slightly (< 120px) and changed whitespace/case.
    let target = RebindTarget {
        control_type: BUTTON,
        name: "Submit Order".to_string(),
        automation_id: String::new(),
        bounds: Some(rect(400.0, 300.0, 120.0, 36.0)),
        is_password: false,
    };
    let candidates = vec![
        RebindCandidate {
            control_type: EDIT,
            name: "Submit Order".to_string(),
            automation_id: String::new(),
            bounds: Some(rect(400.0, 300.0, 120.0, 36.0)),
            is_password: false,
            is_offscreen: false,
            is_input_role: true,
            is_writable_value: true,
        },
        RebindCandidate {
            control_type: BUTTON,
            name: "  submit   order ".to_string(),
            automation_id: String::new(),
            bounds: Some(rect(410.0, 330.0, 120.0, 36.0)),
            is_password: false,
            is_offscreen: false,
            is_input_role: false,
            is_writable_value: false,
        },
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

    let sensitive_target = RebindTarget {
        control_type: EDIT,
        name: "Credit Card Number".to_string(),
        automation_id: String::new(),
        bounds: Some(rect(200.0, 200.0, 240.0, 30.0)),
        is_password: false,
    };
    let sensitive_cand = vec![RebindCandidate {
        control_type: EDIT,
        name: "Credit Card Number".to_string(),
        automation_id: String::new(),
        bounds: Some(rect(200.0, 200.0, 240.0, 30.0)),
        is_password: false,
        is_offscreen: false,
        is_input_role: true,
        is_writable_value: true,
    }];
    assert_eq!(select_rebind_candidate(&sensitive_target, &sensitive_cand), None);

    // 4. Duplicate "Delete" buttons: picks clearly closest tight match, fails closed when ambiguous.
    let del_target = RebindTarget {
        control_type: BUTTON,
        name: "Delete".to_string(),
        automation_id: String::new(),
        bounds: Some(rect(500.0, 100.0, 80.0, 30.0)),
        is_password: false,
    };
    let clear_winner = vec![
        RebindCandidate { bounds: Some(rect(500.0, 108.0, 80.0, 30.0)), name: "Delete".into(), ..candidates[1].clone() },
        RebindCandidate { bounds: Some(rect(500.0, 180.0, 80.0, 30.0)), name: "Delete".into(), ..candidates[1].clone() },
    ];
    assert_eq!(select_rebind_candidate(&del_target, &clear_winner), Some(0));

    let ambiguous = vec![
        RebindCandidate { bounds: Some(rect(500.0, 120.0, 80.0, 30.0)), name: "Delete".into(), ..candidates[1].clone() },
        RebindCandidate { bounds: Some(rect(500.0, 128.0, 80.0, 30.0)), name: "Delete".into(), ..candidates[1].clone() },
    ];
    assert_eq!(select_rebind_candidate(&del_target, &ambiguous), None);

    // 5. Conflicting AutomationId must never rebind.
    let auto_target = RebindTarget { automation_id: "btn-save".to_string(), ..target.clone() };
    let wrong_auto = vec![RebindCandidate { automation_id: "btn-cancel".to_string(), ..candidates[1].clone() }];
    assert_eq!(select_rebind_candidate(&auto_target, &wrong_auto), None);

    // 6. Unlabeled control requires tight geometric overlap (<= 12px and IoU >= 0.5) and never jumps to a named control.
    let unlabeled_target = RebindTarget {
        control_type: EDIT,
        name: String::new(),
        automation_id: String::new(),
        bounds: Some(rect(100.0, 100.0, 200.0, 32.0)),
        is_password: false,
    };
    let tight_unlabeled = vec![RebindCandidate {
        control_type: EDIT,
        name: String::new(),
        automation_id: String::new(),
        bounds: Some(rect(104.0, 102.0, 200.0, 32.0)),
        is_password: false,
        is_offscreen: false,
        is_input_role: true,
        is_writable_value: true,
    }];
    assert_eq!(select_rebind_candidate(&unlabeled_target, &tight_unlabeled), Some(0));

    let shifted_unlabeled = vec![RebindCandidate { bounds: Some(rect(130.0, 100.0, 200.0, 32.0)), ..tight_unlabeled[0].clone() }];
    assert_eq!(select_rebind_candidate(&unlabeled_target, &shifted_unlabeled), None);

    let named_hijack = vec![RebindCandidate { name: "Other Field".to_string(), ..tight_unlabeled[0].clone() }];
    assert_eq!(select_rebind_candidate(&unlabeled_target, &named_hijack), None);
}

// ============================================================================
// 5. Chromium warm-up, ComboBox matching, & ValuePattern background TypeText
// ============================================================================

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
    let exact = evaluate_value_pattern_readback(7, "hello", Some("hello"), None);
    assert_eq!(
        exact,
        ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
            element_id: 7,
            observed_value: "hello".to_string(),
            expected_value: Some("hello".to_string()),
        })
    );
    assert!(evaluate_value_pattern_readback(7, "line1\nline2", Some("line1\r\nline2"), None).is_confirmed());

    // Provider error HRESULT that still applied the value confirms instead of risking duplicate retries.
    let quirk_err = ActionEffect::unverifiable("UIA SetValue returned E_FAIL");
    assert!(evaluate_value_pattern_readback(7, "applied", Some("applied"), Some(quirk_err)).is_confirmed());

    // Unchanged or mismatched read-back returns suspected_noop (never false confirmed).
    assert!(matches!(
        evaluate_value_pattern_readback(7, "new text", Some("old text"), None),
        ActionEffect::SuspectedNoop { .. }
    ));
    assert!(matches!(
        evaluate_value_pattern_readback(7, "new text", Some(""), None),
        ActionEffect::SuspectedNoop { .. }
    ));

    // Unavailable read-back returns unverifiable; write error with mismatched read-back propagates error.
    assert!(matches!(evaluate_value_pattern_readback(7, "hello", None, None), ActionEffect::Unverifiable { .. }));
    let err_effect = ActionEffect::unverifiable("COM error");
    assert_eq!(evaluate_value_pattern_readback(7, "hello", Some("old"), Some(err_effect.clone())), err_effect);
}

#[test]
fn colliding_non_generic_executables_disambiguate_by_pid_and_title_while_single_stays_plain() {
    let windows = vec![
        win(1, 501, "Inbox — Mail", 0, true, rect(0.0, 0.0, 1000.0, 700.0)),
        win(2, 502, "Team Chat", 0, false, rect(100.0, 50.0, 1000.0, 700.0)),
        win(3, 600, "Notes.txt - Notepad", 0, false, rect(200.0, 100.0, 800.0, 600.0)),
    ];
    let apps = build_windows_apps(&windows, |pid| match pid {
        501 => Some((r"C:\Apps\custom-shell.exe".to_string(), 10)),
        502 => Some((r"C:\Apps\custom-shell.exe".to_string(), 20)),
        600 => Some((r"C:\Windows\notepad.exe".to_string(), 30)),
        _ => None,
    });
    assert_eq!(apps.len(), 3);
    assert!(apps.iter().any(|a| a.app_id == "custom-shell.exe#501" && a.name == "Inbox — Mail"));
    assert!(apps.iter().any(|a| a.app_id == "custom-shell.exe#502" && a.name == "Team Chat"));
    assert!(apps.iter().any(|a| a.app_id == "notepad.exe" && a.name == "notepad"));
    assert_eq!(resolve_windows_app_query(&apps, "Team Chat").map(|a| a.pid), Some(502));
    assert_eq!(resolve_windows_app_query(&apps, "custom-shell.exe"), None);
    assert_eq!(resolve_windows_app_query(&apps, "custom-shell.exe#501").map(|a| a.pid), Some(501));
}

#[test]
fn splice_char_range_handles_unicode_selection_and_rejects_out_of_bounds() {
    assert_eq!(splice_char_range("Alpha 🚀 beta gamma", 8, 12, "OMEGA").as_deref(), Some("Alpha 🚀 OMEGA gamma"));
    assert_eq!(splice_char_range("hello", 5, 5, "!").as_deref(), Some("hello!"));
    assert_eq!(splice_char_range("hello", 0, 5, "world").as_deref(), Some("world"));
    assert_eq!(splice_char_range("hello", 4, 2, "x"), None);
    assert_eq!(splice_char_range("hello", 0, 6, "x"), None);
}
