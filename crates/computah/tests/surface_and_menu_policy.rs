//! Regression proofs for Day-1 Track A P0/P1/P2 audit closures:
//! - Menu item policy (blocked chords, Apple menu, Copy/Cut/Paste, Quit/Hide/Trash/Lock Screen)
//! - Honest macOS/Linux verb derivation (without bounds) & exact secondary_action validation
//! - Unclipped sensitive-label redaction past display length
//! - Transient surfaces never overwriting `lease.window_id`
//! - `RootKind::Menu` screenshot pinning (`WindowMoved` on mismatched capture bounds)
//! - Default `SurfaceDriver::observe_surface_tree` fail-closed refusal on non-Window surfaces
//! - End-to-end `engine.act` Background `Paste` pre-journal refusal with empty journal + unchanged pasteboard

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[cfg(target_os = "macos")]
use computah::MemoryJournal;
use computah::policy::{blocked_menu_item_reason, blocked_menu_item_reason_in_mode};
use computah::{AxFlags, AxNode, format_node_line, summarize_elements};
use computah::{
    ActRequest, ActionContext, ActionEffect, ActionKind, ActionTarget, AppInfo, AxTree, CapturedImage, ComputerEngine,
    DeliveryMode, DriverError, ElementTarget, ForegroundRequest, MouseButton, ObserveRequest, ObserveSurface,
    PermissionStatus, PlatformCapabilities, Rect, RefusalCode, RootKind, StartRequest, SurfaceDriver, WindowInfo,
};

use common::HarnessDriver;

fn ax_node(id: u32, parent_id: Option<u32>, depth: usize, role: &str, label: &str) -> AxNode {
    AxNode {
        id,
        parent_id,
        depth,
        role: role.to_string(),
        label: label.to_string(),
        value: None,
        value_total_chars: None,
        bounds: None,
        flags: AxFlags { enabled: true, ..AxFlags::default() },
        shortcut: None,
        secondary_actions: Vec::new(),
        children: Vec::new(),
    }
}

#[cfg(target_os = "macos")]
#[test]
fn wheel_can_target_content_instead_of_only_the_scroll_container() {
    let text = ax_node(1, None, 0, "AXStaticText", "Document paragraph");
    let unsupported = AxNode {
        flags: AxFlags { enabled: false, ..AxFlags::default() },
        ..ax_node(2, None, 0, "AXStaticText", "Unavailable paragraph")
    };
    let protected = AxNode {
        flags: AxFlags { enabled: true, secure: true, ..AxFlags::default() },
        ..ax_node(3, None, 0, "AXSecureTextField", "Protected field")
    };
    let tree = AxTree {
        window_id: 17,
        root_kind: RootKind::Window,
        title: "Document".to_string(),
        bounds: Rect { x: 0.0, y: 0.0, width: 120.0, height: 120.0 },
        nodes: vec![text, unsupported, protected],
        focused_id: None,
        traversal_complete: true,
        incomplete_reason: None,
    };
    let nodes = summarize_elements(&tree);
    assert!(nodes[0].bounds.is_none());
    assert!(nodes[0].verbs.iter().any(|verb| verb == "scroll"));
    assert!(nodes[1].verbs.is_empty() && nodes[2].verbs.is_empty());
}

fn menu_item(id: u32, label: &str, shortcut: Option<&str>) -> AxNode {
    AxNode { shortcut: shortcut.map(str::to_string), ..ax_node(id, Some(1), 1, "AXMenuItem", label) }
}

struct MenuAndSurfaceDriver {
    inner: Arc<HarnessDriver>,
    mismatch_capture: Mutex<bool>,
    human_active: AtomicBool,
    observed_windows: Mutex<Vec<(ObserveSurface, Option<u64>, bool)>>,
    indicator_windows: Mutex<Vec<Option<u64>>>,
    paste_preflight_macos: bool,
}

impl MenuAndSurfaceDriver {
    fn new(paste_preflight_macos: bool) -> Arc<Self> {
        Arc::new(Self {
            inner: HarnessDriver::new(),
            mismatch_capture: Mutex::new(false),
            human_active: AtomicBool::new(false),
            observed_windows: Mutex::new(Vec::new()),
            indicator_windows: Mutex::new(Vec::new()),
            paste_preflight_macos,
        })
    }
}

impl SurfaceDriver for MenuAndSurfaceDriver {
    fn platform_name(&self) -> &'static str {
        "menu-surface-test"
    }
    fn minimum_os(&self) -> &'static str {
        "1"
    }
    fn supported_os(&self) -> bool {
        true
    }
    fn capabilities(&self) -> PlatformCapabilities {
        self.inner.capabilities()
    }
    fn permissions(&self) -> PermissionStatus {
        self.inner.permissions()
    }
    fn list_apps(&self) -> Result<Vec<AppInfo>, DriverError> {
        self.inner.list_apps()
    }
    fn list_windows(&self, p: Option<u32>) -> Result<Vec<WindowInfo>, DriverError> {
        self.inner.list_windows(p)
    }
    fn window_bounds(&self, p: u32, w: u64) -> Result<Option<Rect>, DriverError> {
        if w == 99 {
            return Ok(Some(Rect { x: 40.0, y: 40.0, width: 400.0, height: 240.0 }));
        }
        self.inner.window_bounds(p, w)
    }
    fn verify_app_identity(&self, a: &AppInfo) -> Result<(), RefusalCode> {
        self.inner.verify_app_identity(a)
    }
    fn human_interacted_since(&self, _: u32, _: u64, _: u64) -> bool {
        self.human_active.load(Ordering::SeqCst)
    }
    fn observe_tree(&self, p: u32, w: Option<u64>, wh: bool, m: usize, s: &str) -> Result<AxTree, DriverError> {
        self.inner.observe_tree(p, w, wh, m, s)
    }
    fn observe_surface_tree(
        &self,
        p: u32,
        w: Option<u64>,
        explicit_window: bool,
        surface: ObserveSurface,
        wh: bool,
        m: usize,
        s: &str,
    ) -> Result<AxTree, DriverError> {
        if let Ok(mut g) = self.observed_windows.lock() {
            g.push((surface, w, explicit_window));
        }
        match surface {
            ObserveSurface::Window => self.inner.observe_tree(p, w, wh, m, s),
            ObserveSurface::Sheet => Ok(AxTree {
                root_kind: RootKind::Window,
                window_id: 99,
                title: "Save Sheet".to_string(),
                bounds: Rect { x: 40.0, y: 40.0, width: 400.0, height: 240.0 },
                nodes: vec![ax_node(1, None, 0, "AXSheet", "Save Sheet")],
                focused_id: None,
                traversal_complete: true,
                incomplete_reason: None,
            }),
            ObserveSurface::Menubar => Ok(AxTree {
                root_kind: RootKind::Menu,
                window_id: 42,
                title: "Menu Bar".to_string(),
                bounds: Rect { x: 100.0, y: 100.0, width: 800.0, height: 600.0 },
                nodes: vec![
                    AxNode { children: vec![2, 3, 4, 5, 6, 7], ..ax_node(1, None, 0, "AXMenuBar", "Menu Bar") },
                    menu_item(
                        2,
                        "Lock Screen",
                        Some(if cfg!(target_os = "macos") { "Control_L+Super_L+Q" } else { "Ctrl+Alt+Delete" }),
                    ),
                    menu_item(3, "Copy", None),
                    menu_item(4, "Empty Trash", None),
                    menu_item(
                        5,
                        "Custom Action",
                        Some(if cfg!(target_os = "macos") { "Super_L+V" } else { "Ctrl+V" }),
                    ),
                    menu_item(6, "Lock Screen", None),
                    menu_item(7, "Save As…", Some("Shift_L+Super_L+S")),
                ],
                focused_id: None,
                traversal_complete: true,
                incomplete_reason: None,
            }),
            other => Err(DriverError::refused(RefusalCode::SurfaceIdentityUnproven, format!("unsupported {other:?}"))),
        }
    }
    fn capture_window(&self, p: u32, w: u64, s: u32) -> Result<CapturedImage, DriverError> {
        let mut img = self.inner.capture_window(p, w, s)?;
        if self.mismatch_capture.lock().is_ok_and(|g| *g) {
            img.captured_bounds.x += 50.0;
        }
        Ok(img)
    }
    fn preflight_action(&self, ctx: &ActionContext<'_>) -> Result<(), DriverError> {
        if self.paste_preflight_macos {
            #[cfg(target_os = "macos")]
            {
                let native = computah::create_native_driver(&computah::StartupEnv::capture());
                return native.preflight_action(ctx);
            }
        }
        let _ = ctx;
        Ok(())
    }
    fn perform_action(&self, ctx: &ActionContext<'_>) -> ActionEffect {
        self.inner.perform_action(ctx)
    }
    fn enter_foreground(&self, f: &str, r: &str) -> Result<(), DriverError> {
        self.inner.enter_foreground(f, r)
    }
    fn leave_foreground(&self, f: &str) {
        self.inner.leave_foreground(f);
    }
    fn on_lease_started(&self, _lease_id: &str, _generation: u64, _pid: u32, window_id: Option<u64>) {
        if let Ok(mut g) = self.indicator_windows.lock() {
            g.push(window_id);
        }
    }
}

#[test]
fn macos_roles_without_bounds_have_honest_verbs_and_unclipped_sensitive_redaction() {
    let long_sensitive = format!("{} one-time code", "a".repeat(140));
    let tree = AxTree {
        root_kind: RootKind::Window,
        window_id: 42,
        title: "Roles".to_string(),
        bounds: Rect { x: 0.0, y: 0.0, width: 800.0, height: 600.0 },
        nodes: vec![
            AxNode {
                value: Some("Read only label".to_string()),
                ..ax_node(1, None, 0, "AXStaticText", "Read only label")
            },
            ax_node(2, None, 0, "AXTable", "Messages"),
            ax_node(3, None, 0, "AXMenuItem", "Export PDF"),
            AxNode {
                value: Some("998877".to_string()),
                value_total_chars: Some(6),
                flags: AxFlags { enabled: true, settable: true, ..AxFlags::default() },
                ..ax_node(4, None, 0, "AXTextField", &long_sensitive)
            },
            AxNode {
                secondary_actions: vec!["AXShowMenu".to_string(), "AXBad\nName".to_string()],
                ..ax_node(5, None, 0, "AXButton", "Menu")
            },
            AxNode {
                flags: AxFlags { enabled: true, settable: true, ..AxFlags::default() },
                ..ax_node(6, None, 0, "control", "Win Edit")
            },
            AxNode {
                flags: AxFlags { enabled: false, ..AxFlags::default() },
                secondary_actions: vec!["AXShowMenu".to_string()],
                ..ax_node(7, None, 0, "AXButton", "Disabled Menu")
            },
        ],
        focused_id: None,
        traversal_complete: true,
        incomplete_reason: None,
    };

    let summaries = summarize_elements(&tree);
    assert!(!summaries[0].verbs.contains(&"type".to_string()), "AXStaticText must not advertise type");
    assert!(!summaries[0].verbs.contains(&"press".to_string()), "AXStaticText must not advertise press");
    assert!(!summaries[1].verbs.contains(&"select".to_string()), "AXTable must not match tab -> select");
    assert!(summaries[1].verbs.contains(&"scroll".to_string()));
    assert!(summaries[2].verbs.contains(&"click".to_string()), "AXMenuItem must advertise click without bounds");
    assert!(summaries[3].sensitive, "sensitive suffix past char 120 must still classify sensitive before clipping");
    assert_eq!(summaries[3].value.as_deref(), Some("[redacted]"));
    assert!(summaries[3].verbs.is_empty(), "sensitive fields must advertise zero verbs");
    assert!(!format_node_line(&tree.nodes[3]).contains("998877"));
    assert_eq!(summaries[4].secondary_actions, vec!["AXShowMenu".to_string()], "modified action names must be omitted");
    assert!(summaries[5].verbs.contains(&"type".to_string()), "settable Windows control must advertise type");
    assert!(summaries[6].secondary_actions.is_empty(), "disabled node must not advertise secondary actions");
    assert!(!format_node_line(&tree.nodes[6]).contains("Secondary Actions:"), "markdown must hide disabled actions");
}

#[test]
fn menu_items_enforce_blocked_policy_transient_surfaces_preserve_lease_window_and_menu_pins_capture()
-> Result<(), String> {
    assert!(blocked_menu_item_reason("AXMenuBarItem", "Apple", None).is_some());
    assert!(blocked_menu_item_reason("AXMenuItem", "Settings…", Some("Super_L+,")).is_none());
    assert!(blocked_menu_item_reason("AXMenuItem", "Opaque", Some("Super_L+\u{E000}")).is_some());
    assert!(blocked_menu_item_reason("AXMenuItem", "Force Quit", Some("Alt_L+Super_L+escape")).is_some());
    assert!(
        blocked_menu_item_reason_in_mode("AXMenuItem", "Paste and Match Style", None, DeliveryMode::Background)
            .is_some()
    );
    assert!(
        blocked_menu_item_reason_in_mode("AXMenuItem", "Paste and Match Style", None, DeliveryMode::Foreground)
            .is_none()
    );
    assert!(blocked_menu_item_reason("AXMenuItem", "Save As…", Some("Shift_L+Super_L+S")).is_none());

    let driver = MenuAndSurfaceDriver::new(false);
    let engine = ComputerEngine::with_memory_journal(Arc::clone(&driver) as Arc<dyn SurfaceDriver>);
    let started = engine
        .start(&StartRequest {
            session_id: "menu-policy".to_string(),
            app_id: Some("com.example.notes".to_string()),
            pid: None,
            window_id: Some(42),
            permission_fingerprint: "fp-v1".to_string(),
            delivery_mode: DeliveryMode::Background,
            reset_user_stop: false,
            launch_if_closed: false,
        })
        .map_err(|e| e.message)?;

    // 1. Default driver implementation refuses non-Window surfaces fail-closed.
    let raw_engine = ComputerEngine::with_memory_journal(HarnessDriver::new() as Arc<dyn SurfaceDriver>);
    let raw_started = raw_engine
        .start(&StartRequest {
            session_id: "default-surf".to_string(),
            app_id: Some("com.example.notes".to_string()),
            pid: None,
            window_id: Some(42),
            permission_fingerprint: "fp-v1".to_string(),
            delivery_mode: DeliveryMode::Background,
            reset_user_stop: false,
            launch_if_closed: false,
        })
        .map_err(|e| e.message)?;
    let unsupported = raw_engine.observe(&ObserveRequest {
        lease_id: raw_started.lease_id,
        generation: Some(raw_started.generation),
        permission_fingerprint: Some("fp-v1".to_string()),
        surface: ObserveSurface::Menubar,
        ..ObserveRequest::default()
    });
    assert_eq!(unsupported.err().and_then(|e| e.refusal), Some(RefusalCode::SurfaceIdentityUnproven));

    // 2. Menu screenshot succeeds when bounds match, and refuses as WindowMoved when capture drifts.
    let matched_menu = engine
        .observe(&ObserveRequest {
            lease_id: started.lease_id.clone(),
            generation: Some(started.generation),
            permission_fingerprint: Some("fp-v1".to_string()),
            surface: ObserveSurface::Menubar,
            include_screenshot: true,
            ..ObserveRequest::default()
        })
        .map_err(|e| e.message)?;
    assert!(matched_menu.screenshot.is_some(), "matching menu capture bounds must succeed");
    if let Ok(mut g) = driver.mismatch_capture.lock() {
        *g = true;
    }
    let moved = engine.observe(&ObserveRequest {
        lease_id: started.lease_id.clone(),
        generation: Some(started.generation),
        permission_fingerprint: Some("fp-v1".to_string()),
        surface: ObserveSurface::Menubar,
        include_screenshot: true,
        ..ObserveRequest::default()
    });
    assert_eq!(moved.err().and_then(|e| e.refusal), Some(RefusalCode::WindowMoved));
    if let Ok(mut g) = driver.mismatch_capture.lock() {
        *g = false;
    }

    // 3. Blocked menu items refuse Background act; global blocks expose zero verbs; Point refused on Menu snapshot.
    let bar = engine
        .observe(&ObserveRequest {
            lease_id: started.lease_id.clone(),
            generation: Some(started.generation),
            permission_fingerprint: Some("fp-v1".to_string()),
            surface: ObserveSurface::Menubar,
            ..ObserveRequest::default()
        })
        .map_err(|e| e.message)?;
    let point_on_menu = engine.act(&ActRequest {
        lease_id: started.lease_id.clone(),
        snapshot_id: bar.snapshot_id.clone(),
        generation: Some(started.generation),
        permission_fingerprint: Some("fp-v1".to_string()),
        delivery_mode: Some(DeliveryMode::Background),
        tool_call_id: None,
        kind: ActionKind::Click {
            target: ActionTarget::Point { x: 100.0, y: 100.0 },
            button: MouseButton::Left,
            click_count: 1,
            modifiers: Vec::new(),
        },
    });
    assert_eq!(point_on_menu.effect.refusal_code(), Some(RefusalCode::InvalidAction));

    for global_blocked_id in [2u32, 4, 6] {
        let el = bar.elements.iter().find(|e| e.element_id == global_blocked_id).ok_or("missing menu item")?;
        assert!(el.verbs.is_empty(), "globally blocked menu item {} must advertise zero verbs", el.label);
    }
    for bg_blocked_id in [2u32, 3, 4, 5, 6] {
        let el = bar.elements.iter().find(|e| e.element_id == bg_blocked_id).ok_or("missing menu item")?;
        let receipt = engine.act(&ActRequest {
            lease_id: started.lease_id.clone(),
            snapshot_id: bar.snapshot_id.clone(),
            generation: Some(started.generation),
            permission_fingerprint: Some("fp-v1".to_string()),
            delivery_mode: Some(DeliveryMode::Background),
            tool_call_id: None,
            kind: ActionKind::Click {
                target: ActionTarget::Element(ElementTarget {
                    element_id: el.element_id,
                    element_token: el.element_token.clone(),
                }),
                button: MouseButton::Left,
                click_count: 1,
                modifiers: Vec::new(),
            },
        });
        assert_eq!(
            receipt.effect.refusal_code(),
            Some(RefusalCode::BlockedKeyChord),
            "background menu item {} must be refused",
            el.label
        );
    }
    assert_eq!(driver.inner.dispatched(), 0, "blocked menu items must never dispatch");

    // In explicit Foreground mode, clipboard menu item (Copy) is allowed while Quit stays refused!
    let _fg = engine
        .foreground(&ForegroundRequest {
            lease_id: started.lease_id.clone(),
            reason: "clipboard test".to_string(),
            max_duration_ms: Some(5_000),
        })
        .map_err(|e| e.message)?;
    let quit_el = bar.elements.iter().find(|e| e.element_id == 2).ok_or("missing Quit")?;
    let fg_quit = engine.act(&ActRequest {
        lease_id: started.lease_id.clone(),
        snapshot_id: bar.snapshot_id.clone(),
        generation: Some(started.generation),
        permission_fingerprint: Some("fp-v1".to_string()),
        delivery_mode: Some(DeliveryMode::Foreground),
        tool_call_id: None,
        kind: ActionKind::Click {
            target: ActionTarget::Element(ElementTarget {
                element_id: quit_el.element_id,
                element_token: quit_el.element_token.clone(),
            }),
            button: MouseButton::Left,
            click_count: 1,
            modifiers: Vec::new(),
        },
    });
    assert_eq!(fg_quit.effect.refusal_code(), Some(RefusalCode::BlockedKeyChord));
    let copy_el = bar.elements.iter().find(|e| e.element_id == 3).ok_or("missing Copy")?;
    let fg_copy = engine.act(&ActRequest {
        lease_id: started.lease_id.clone(),
        snapshot_id: bar.snapshot_id.clone(),
        generation: Some(started.generation),
        permission_fingerprint: Some("fp-v1".to_string()),
        delivery_mode: Some(DeliveryMode::Foreground),
        tool_call_id: None,
        kind: ActionKind::Click {
            target: ActionTarget::Element(ElementTarget {
                element_id: copy_el.element_id,
                element_token: copy_el.element_token.clone(),
            }),
            button: MouseButton::Left,
            click_count: 1,
            modifiers: Vec::new(),
        },
    });
    assert!(fg_copy.effect.refusal_code().is_none(), "foreground Copy menu item must be allowed");

    // 4. Unadvertised secondary action is refused with InvalidAction.
    let benign = bar.elements.iter().find(|e| e.element_id == 7).ok_or("missing Save As")?;
    assert!(benign.verbs.contains(&"click".to_string()));
    let bad_sec = engine.act(&ActRequest {
        lease_id: started.lease_id.clone(),
        snapshot_id: bar.snapshot_id,
        generation: Some(started.generation),
        permission_fingerprint: Some("fp-v1".to_string()),
        delivery_mode: Some(DeliveryMode::Background),
        tool_call_id: None,
        kind: ActionKind::SecondaryAction {
            target: ElementTarget { element_id: benign.element_id, element_token: benign.element_token.clone() },
            action_name: "AXShowMenu".to_string(),
        },
    });
    assert_eq!(bad_sec.effect.refusal_code(), Some(RefusalCode::InvalidAction));

    // 5. Transient Sheet returning window_id 99 must NOT overwrite lease.window_id (42) or indicator,
    // even when UserActive fires on the transient Sheet snapshot!
    let sheet = engine
        .observe(&ObserveRequest {
            lease_id: started.lease_id.clone(),
            generation: Some(started.generation),
            permission_fingerprint: Some("fp-v1".to_string()),
            surface: ObserveSurface::Sheet,
            ..ObserveRequest::default()
        })
        .map_err(|e| e.message)?;
    assert_eq!(sheet.window_id, 99);
    driver.human_active.store(true, Ordering::SeqCst);
    let sheet_el = sheet.elements.first().ok_or("missing sheet element")?;
    let user_active = engine.act(&ActRequest {
        lease_id: started.lease_id.clone(),
        snapshot_id: sheet.snapshot_id,
        generation: Some(started.generation),
        permission_fingerprint: Some("fp-v1".to_string()),
        delivery_mode: Some(DeliveryMode::Background),
        tool_call_id: None,
        kind: ActionKind::Click {
            target: ActionTarget::Element(ElementTarget {
                element_id: sheet_el.element_id,
                element_token: sheet_el.element_token.clone(),
            }),
            button: MouseButton::Left,
            click_count: 1,
            modifiers: Vec::new(),
        },
    });
    driver.human_active.store(false, Ordering::SeqCst);
    assert_eq!(user_active.effect.refusal_code(), Some(RefusalCode::UserActive));
    assert!(user_active.fresh_observe.is_none(), "transient UserActive must not trigger Window rebind");

    let after_sheet = engine
        .observe(&ObserveRequest {
            lease_id: started.lease_id,
            generation: Some(started.generation),
            permission_fingerprint: Some("fp-v1".to_string()),
            surface: ObserveSurface::Window,
            ..ObserveRequest::default()
        })
        .map_err(|e| e.message)?;
    assert_eq!(after_sheet.window_id, 42, "transient sheet must never hijack lease.window_id");
    let recorded = driver.observed_windows.lock().map(|g| g.clone()).unwrap_or_default();
    assert_eq!(recorded.last().copied(), Some((ObserveSurface::Window, Some(42), false)));
    let indicators = driver.indicator_windows.lock().map(|g| g.clone()).unwrap_or_default();
    assert!(indicators.iter().all(|w| *w != Some(99)), "indicator must never rebind to transient sheet window 99");
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn background_paste_through_engine_act_refuses_before_journal_and_preserves_pasteboard() -> Result<(), String> {
    use computah::platform::macos::paste::pasteboard_change_count;

    let before = pasteboard_change_count().ok_or("macOS general pasteboard changeCount must be readable")?;
    let journal = Arc::new(MemoryJournal::default());
    let driver = MenuAndSurfaceDriver::new(true);
    let engine = ComputerEngine::new(Arc::clone(&driver) as Arc<dyn SurfaceDriver>, journal.clone());
    let started = engine
        .start(&StartRequest {
            session_id: "paste-journal".to_string(),
            app_id: Some("com.example.notes".to_string()),
            pid: None,
            window_id: Some(42),
            permission_fingerprint: "fp-v1".to_string(),
            delivery_mode: DeliveryMode::Background,
            reset_user_stop: false,
            launch_if_closed: false,
        })
        .map_err(|e| e.message)?;
    let obs = engine
        .observe(&ObserveRequest {
            lease_id: started.lease_id.clone(),
            generation: Some(started.generation),
            permission_fingerprint: Some("fp-v1".to_string()),
            ..ObserveRequest::default()
        })
        .map_err(|e| e.message)?;
    let target = obs.elements.iter().find(|e| e.element_id == 2).ok_or("missing text field")?;
    let receipt = engine.act(&ActRequest {
        lease_id: started.lease_id,
        snapshot_id: obs.snapshot_id,
        generation: Some(started.generation),
        permission_fingerprint: Some("fp-v1".to_string()),
        delivery_mode: Some(DeliveryMode::Background),
        tool_call_id: Some("bg-paste-1".to_string()),
        kind: ActionKind::Paste {
            text: "hello".to_string(),
            target: Some(ElementTarget { element_id: target.element_id, element_token: target.element_token.clone() }),
        },
    });
    assert_eq!(receipt.effect.refusal_code(), Some(RefusalCode::BackgroundUnavailable));
    assert!(receipt.non_replayable_id.is_none(), "preflight refusal must precede non-replayable marker");
    assert!(journal.snapshot().is_empty(), "journal must remain completely empty");
    assert_eq!(driver.inner.dispatched(), 0);
    assert_eq!(pasteboard_change_count(), Some(before), "NSPasteboard.changeCount must never bump");
    Ok(())
}

#[test]
fn empty_trash_chords_blocked_while_editing_chords_allowed() {
    use computah::policy::{PlatformOs, refused_key_chord_in_mode_for_platform};

    for blocked in [
        "shift+cmd+backspace",
        "shift+cmd+delete",
        "alt+shift+cmd+backspace",
        "alt+shift+cmd+delete",
        "alt+cmd+backspace",
        "alt+cmd+delete",
    ] {
        assert!(
            refused_key_chord_in_mode_for_platform(blocked, DeliveryMode::Background, PlatformOs::MacOs).is_some(),
            "{blocked} must be refused in Background"
        );
        assert!(
            refused_key_chord_in_mode_for_platform(blocked, DeliveryMode::Foreground, PlatformOs::MacOs).is_some(),
            "{blocked} must be refused in Foreground"
        );
    }
    for allowed in ["cmd+backspace", "cmd+delete", "cmd+l", "cmd+h"] {
        assert!(
            refused_key_chord_in_mode_for_platform(allowed, DeliveryMode::Background, PlatformOs::MacOs).is_none(),
            "{allowed} must stay allowed"
        );
    }
}

#[test]
fn expand_collapse_advertised_only_with_expanded_flag_and_validated() -> Result<(), String> {
    let expanded_flags = AxFlags { enabled: true, expanded: Some(false), ..AxFlags::default() };
    let no_expanded_flags = AxFlags { enabled: true, expanded: None, ..AxFlags::default() };
    let tree = AxTree {
        root_kind: RootKind::Window,
        window_id: 42,
        title: "Notes".to_string(),
        bounds: Rect { x: 0.0, y: 0.0, width: 640.0, height: 480.0 },
        focused_id: None,
        traversal_complete: true,
        incomplete_reason: None,
        nodes: vec![
            AxNode {
                id: 1,
                parent_id: None,
                depth: 0,
                role: "AXDisclosureTriangle".to_string(),
                label: "Folder".to_string(),
                value: None,
                value_total_chars: None,
                bounds: Some(Rect { x: 10.0, y: 10.0, width: 20.0, height: 20.0 }),
                flags: expanded_flags,
                children: Vec::new(),
                secondary_actions: Vec::new(),
                shortcut: None,
            },
            AxNode {
                id: 2,
                parent_id: None,
                depth: 0,
                role: "AXDisclosureTriangle".to_string(),
                label: "Opaque".to_string(),
                value: None,
                value_total_chars: None,
                bounds: Some(Rect { x: 10.0, y: 40.0, width: 20.0, height: 20.0 }),
                flags: no_expanded_flags,
                children: Vec::new(),
                secondary_actions: Vec::new(),
                shortcut: None,
            },
        ],
    };
    let elems = summarize_elements(&tree);
    assert!(elems[0].verbs.contains(&"expand".to_string()));
    assert!(elems[0].verbs.contains(&"collapse".to_string()));
    assert!(!elems[1].verbs.contains(&"expand".to_string()));
    assert!(!elems[1].verbs.contains(&"collapse".to_string()));

    // Verify engine rejects unadvertised SetExpanded / SetChecked with InvalidAction and 0 dispatches.
    let driver = MenuAndSurfaceDriver::new(false);
    let engine = ComputerEngine::with_memory_journal(Arc::clone(&driver) as Arc<dyn SurfaceDriver>);
    let started = engine
        .start(&StartRequest {
            session_id: "stateful-val".to_string(),
            app_id: Some("com.example.notes".to_string()),
            pid: None,
            window_id: Some(42),
            permission_fingerprint: "fp-v1".to_string(),
            delivery_mode: DeliveryMode::Background,
            reset_user_stop: false,
            launch_if_closed: false,
        })
        .map_err(|e| e.message)?;
    let obs = engine
        .observe(&ObserveRequest {
            lease_id: started.lease_id.clone(),
            generation: Some(started.generation),
            permission_fingerprint: Some("fp-v1".to_string()),
            ..ObserveRequest::default()
        })
        .map_err(|e| e.message)?;
    let text_el = obs.elements.iter().find(|e| e.element_id == 2).ok_or("missing text field")?;
    let bad_exp = engine.act(&ActRequest {
        lease_id: started.lease_id.clone(),
        snapshot_id: obs.snapshot_id.clone(),
        generation: Some(started.generation),
        permission_fingerprint: Some("fp-v1".to_string()),
        delivery_mode: Some(DeliveryMode::Background),
        tool_call_id: None,
        kind: ActionKind::SetExpanded {
            target: ElementTarget { element_id: text_el.element_id, element_token: text_el.element_token.clone() },
            expanded: true,
        },
    });
    assert_eq!(bad_exp.effect.refusal_code(), Some(RefusalCode::InvalidAction));
    let bad_chk = engine.act(&ActRequest {
        lease_id: started.lease_id,
        snapshot_id: obs.snapshot_id,
        generation: Some(started.generation),
        permission_fingerprint: Some("fp-v1".to_string()),
        delivery_mode: Some(DeliveryMode::Background),
        tool_call_id: None,
        kind: ActionKind::SetChecked {
            target: ElementTarget { element_id: text_el.element_id, element_token: text_el.element_token.clone() },
            checked: true,
        },
    });
    assert_eq!(bad_chk.effect.refusal_code(), Some(RefusalCode::InvalidAction));
    assert_eq!(driver.inner.dispatched(), 0, "unadvertised stateful verbs must never reach driver");
    Ok(())
}
