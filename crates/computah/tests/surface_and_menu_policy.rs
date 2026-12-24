//! Regression proofs for Day-1 Track A P0/P1/P2 audit closures:
//! - Menu item policy (blocked chords, Apple menu, Copy/Cut/Paste, Quit/Hide/Trash/Lock Screen)
//! - Honest macOS/Linux verb derivation (without bounds) & exact secondary_action validation
//! - Unclipped sensitive-label redaction past display length
//! - Transient surfaces never overwriting `lease.window_id`
//! - `RootKind::Menu` screenshot pinning (`WindowMoved` on mismatched capture bounds)
//! - Default `SurfaceDriver::observe_surface_tree` fail-closed refusal on non-Window surfaces
//! - End-to-end `engine.act` Background `Paste` refusal before any marker + unchanged pasteboard

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use computah::policy::{blocked_menu_item_reason, blocked_menu_item_reason_in_mode};
use computah::{
    ActRequest, ActionContext, ActionKind, ActionReceipt, ActionTarget, AxFlags, AxNode, AxTree, CapturedImage,
    ComputerEngine, DeliveryMode, DriverError, ElementSummary, ElementTarget, ForegroundRequest, ObserveRequest,
    ObserveResponse, ObserveSurface, Rect, RefusalCode, RootKind, SurfaceDriver, format_node_line, summarize_elements,
};

use common::{
    HarnessDriver, act_req, ax_node, ax_tree, click, engine, observe_req, refusal, start_req, target,
};

/// (role, flags, has bounds, verbs it must advertise, verbs it must not; "*" = none at all)
type VerbRow = (&'static str, AxFlags, bool, &'static [&'static str], &'static [&'static str]);

fn menu_item(id: u32, label: &str, shortcut: Option<&str>) -> AxNode {
    AxNode { shortcut: shortcut.map(str::to_string), ..ax_node(id, Some(1), 1, "AXMenuItem", label) }
}

struct MenuAndSurfaceDriver {
    inner: Arc<HarnessDriver>,
    mismatch_capture: AtomicBool,
    human_active: AtomicBool,
    observed_windows: Mutex<Vec<(ObserveSurface, Option<u64>, bool)>>,
    indicator_windows: Mutex<Vec<Option<u64>>>,
    paste_preflight_macos: bool,
}

/// A leased engine that sends its generation and fingerprint with every request.
struct Session {
    driver: Arc<MenuAndSurfaceDriver>,
    engine: ComputerEngine,
    lease_id: String,
    generation: u64,
}

impl Session {
    fn start(paste_preflight_macos: bool) -> Result<Self, String> {
        let driver = Arc::new(MenuAndSurfaceDriver {
            inner: HarnessDriver::new(),
            mismatch_capture: AtomicBool::new(false),
            human_active: AtomicBool::new(false),
            observed_windows: Mutex::new(Vec::new()),
            indicator_windows: Mutex::new(Vec::new()),
            paste_preflight_macos,
        });
        let engine = ComputerEngine::new(Arc::clone(&driver) as Arc<dyn SurfaceDriver>);
        let request = start_req("menu", "com.example.notes", Some(42), "fp-v1");
        let started = engine.start(&request).map_err(|e| e.message)?;
        Ok(Self { driver, engine, lease_id: started.lease_id, generation: started.generation })
    }

    fn look(&self, surface: ObserveSurface, include_screenshot: bool) -> Result<ObserveResponse, DriverError> {
        self.engine.observe(&ObserveRequest {
            generation: Some(self.generation),
            permission_fingerprint: Some("fp-v1".to_string()),
            surface,
            include_screenshot,
            ..observe_req(&self.lease_id)
        })
    }

    fn act(&self, on: &ObserveResponse, mode: DeliveryMode, kind: ActionKind) -> ActionReceipt {
        self.engine.act(&ActRequest {
            generation: Some(self.generation),
            permission_fingerprint: Some("fp-v1".to_string()),
            delivery_mode: Some(mode),
            ..act_req(&self.lease_id, &on.snapshot_id, kind)
        })
    }
}

fn element(obs: &ObserveResponse, id: u32) -> Result<&ElementSummary, String> {
    obs.elements.iter().find(|e| e.element_id == id).ok_or_else(|| format!("missing element {id}"))
}

impl SurfaceDriver for MenuAndSurfaceDriver {
    crate::delegate!(
        inner: platform_name, minimum_os, leave_foreground, capabilities, permissions, list_apps, list_windows, verify_app_identity, observe_tree, perform_action, enter_foreground
    );
    fn window_bounds(&self, p: u32, w: u64) -> Result<Option<Rect>, DriverError> {
        if w == 99 {
            return Ok(Some(Rect { x: 40.0, y: 40.0, width: 400.0, height: 240.0 }));
        }
        self.inner.window_bounds(p, w)
    }
    fn human_interacted_since(&self, _: u32, _: u64, _: u64) -> bool {
        self.human_active.load(Ordering::SeqCst)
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
                window_id: 99,
                bounds: Rect { x: 40.0, y: 40.0, width: 400.0, height: 240.0 },
                ..ax_tree(vec![ax_node(1, None, 0, "AXSheet", "Save Sheet")])
            }),
            ObserveSurface::Menubar => Ok(AxTree {
                root_kind: RootKind::Menu,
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
                    menu_item(5, "Custom Action", Some(if cfg!(target_os = "macos") { "Super_L+V" } else { "Ctrl+V" })),
                    menu_item(6, "Lock Screen", None),
                    menu_item(7, "Save As…", Some("Shift_L+Super_L+S")),
                ],
                ..ax_tree(Vec::new())
            }),
            other => Err(DriverError::refused(RefusalCode::SurfaceIdentityUnproven, format!("unsupported {other:?}"))),
        }
    }
    fn capture_window(&self, p: u32, w: u64, s: u32) -> Result<CapturedImage, DriverError> {
        let mut img = self.inner.capture_window(p, w, s)?;
        if self.mismatch_capture.load(Ordering::SeqCst) {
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
    fn on_lease_started(&self, _lease_id: &str, _generation: u64, _pid: u32, window_id: Option<u64>) {
        if let Ok(mut g) = self.indicator_windows.lock() {
            g.push(window_id);
        }
    }
}

#[test]
fn element_verbs_table() {
    let long_sensitive = format!("{} one-time code", "a".repeat(140));
    let tree = AxTree {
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
        ..ax_tree(Vec::new())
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

    let on = || AxFlags { enabled: true, ..AxFlags::default() };
    let mut rows: Vec<VerbRow> = vec![
        ("AXDisclosureTriangle", AxFlags { expanded: Some(false), ..on() }, true, &["expand", "collapse"], &[]),
        ("AXDisclosureTriangle", on(), true, &[], &["expand", "collapse"]),
        ("AXWebArea", on(), true, &["scroll"], &[]),
        ("AXDocument", on(), true, &["scroll"], &[]),
        ("AXTextArea", on(), true, &["scroll"], &[]),
        ("document", AxFlags { settable: true, ..on() }, true, &["type", "press"], &[]),
        ("document", on(), true, &[], &["type"]),
        // Rich-text paragraphs and cells.
        ("paragraph", AxFlags { settable: true, ..on() }, false, &["type"], &[]),
        ("paragraph", on(), false, &[], &["type"]),
        ("table cell", AxFlags { settable: true, ..on() }, false, &["type"], &[]),
        ("table cell", on(), false, &[], &["type"]),
    ];
    if cfg!(target_os = "macos") {
        // The wheel can target content, not only the scroll container.
        rows.push(("AXStaticText", on(), false, &["scroll"], &[]));
        rows.push(("AXStaticText", AxFlags::default(), false, &[], &["*"]));
        rows.push(("AXSecureTextField", AxFlags { secure: true, ..on() }, false, &[], &["*"]));
    }
    let bounds = Rect { x: 0.0, y: 32.0, width: 800.0, height: 568.0 };
    let nodes = rows
        .iter()
        .zip(1..)
        .map(|((role, flags, has_bounds, _, _), id)| AxNode {
            flags: flags.clone(),
            bounds: has_bounds.then_some(bounds),
            ..ax_node(id, None, 0, role, "Row")
        })
        .collect();
    let summaries = summarize_elements(&AxTree { nodes, ..tree });
    for ((role, _, _, want, deny), s) in rows.iter().zip(&summaries) {
        for verb in *want {
            assert!(s.verbs.iter().any(|v| v == verb), "{role} must advertise {verb}: {:?}", s.verbs);
        }
        for verb in *deny {
            assert!(
                !s.verbs.iter().any(|v| v == verb || *verb == "*"),
                "{role} must not advertise {verb}: {:?}",
                s.verbs
            );
        }
    }
}

#[test]
fn invoke_menu_rejects_nonroot_stale_and_incomplete_paths_before_dispatch() -> Result<(), String> {
    let s = Session::start(false)?;
    let bar = s.look(ObserveSurface::Menubar, false).map_err(|e| e.message)?;
    let invoke = |target, path| s.act(&bar, DeliveryMode::Background, ActionKind::InvokeMenu { target, path });
    let root = target(&bar.elements[0]);
    let path = vec!["File".into(), "New".into()];
    for bad in [vec![], vec!["File".into()], vec!["File".into(), "   ".into()], vec!["Menu".into(); 17]] {
        assert_eq!(invoke(root.clone(), bad).effect.refusal_code(), Some(RefusalCode::InvalidAction));
    }
    assert_eq!(invoke(target(&bar.elements[1]), path.clone()).effect.refusal_code(), Some(RefusalCode::InvalidAction));
    let stale = ElementTarget { element_token: "expired".into(), ..root.clone() };
    assert_eq!(invoke(stale, path.clone()).effect.refusal_code(), Some(RefusalCode::StaleElement));
    assert!(invoke(root, path).non_replayable_id.is_some());
    Ok(())
}

#[test]
fn menu_items_enforce_blocked_policy_transient_surfaces_preserve_lease_window_and_menu_pins_capture()
-> Result<(), String> {
    assert!(blocked_menu_item_reason("AXMenuBarItem", "Apple", None).is_some());
    assert!(blocked_menu_item_reason("AXMenuBarItem", "\u{F8FF}", None).is_some());
    assert!(blocked_menu_item_reason("menu bar item", "Apple", None).is_some());
    assert!(blocked_menu_item_reason("AXMenuItem", "Apple", None).is_none());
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

    // 1. Default driver implementation refuses non-Window surfaces fail-closed.
    let raw_engine = engine(&HarnessDriver::new());
    let raw = raw_engine.start(&start_req("default-surf", "com.example.notes", Some(42), "fp-v1")).map_err(|e| e.message)?;
    let menubar = ObserveRequest { surface: ObserveSurface::Menubar, ..observe_req(&raw.lease_id) };
    assert_eq!(refusal(raw_engine.observe(&menubar)), Some(RefusalCode::SurfaceIdentityUnproven));

    // 2. Menu screenshot succeeds when bounds match, and refuses as WindowMoved when capture drifts.
    let s = Session::start(false)?;
    let matched_menu = s.look(ObserveSurface::Menubar, true).map_err(|e| e.message)?;
    assert!(matched_menu.screenshot.is_some(), "matching menu capture bounds must succeed");
    s.driver.mismatch_capture.store(true, Ordering::SeqCst);
    assert_eq!(refusal(s.look(ObserveSurface::Menubar, true)), Some(RefusalCode::WindowMoved));
    s.driver.mismatch_capture.store(false, Ordering::SeqCst);

    // 3. Blocked menu items refuse Background act; global blocks expose zero verbs; Point refused on Menu snapshot.
    let bar = s.look(ObserveSurface::Menubar, false).map_err(|e| e.message)?;
    let act = |mode, target| s.act(&bar, mode, click(target)).effect.refusal_code();
    let point_on_menu = act(DeliveryMode::Background, ActionTarget::Point { x: 100.0, y: 100.0 });
    assert_eq!(point_on_menu, Some(RefusalCode::InvalidAction));

    for global_blocked_id in [2u32, 4, 6] {
        let el = element(&bar, global_blocked_id)?;
        assert!(el.verbs.is_empty(), "globally blocked menu item {} must advertise zero verbs", el.label);
    }
    for bg_blocked_id in [2u32, 3, 4, 5, 6] {
        let el = element(&bar, bg_blocked_id)?;
        assert_eq!(
            act(DeliveryMode::Background, ActionTarget::Element(target(el))),
            Some(RefusalCode::BlockedKeyChord),
            "background menu item {} must be refused",
            el.label
        );
    }
    assert_eq!(s.driver.inner.dispatched(), 0, "blocked menu items must never dispatch");

    // In explicit Foreground mode, clipboard menu item (Copy) is allowed while Lock Screen stays refused!
    let fg = ForegroundRequest { lease_id: s.lease_id.clone(), reason: "clipboard test".into(), ..Default::default() };
    s.engine.foreground(&fg).map_err(|e| e.message)?;
    let in_front = |id| Ok::<_, String>(act(DeliveryMode::Foreground, ActionTarget::Element(target(element(&bar, id)?))));
    assert_eq!(in_front(2)?, Some(RefusalCode::BlockedKeyChord));
    assert_eq!(in_front(3)?, None, "foreground Copy menu item must be allowed");

    // 4. Unadvertised secondary action is refused with InvalidAction.
    let benign = element(&bar, 7)?;
    assert!(benign.verbs.contains(&"click".to_string()));
    let kind = ActionKind::SecondaryAction { target: target(benign), action_name: "AXShowMenu".to_string() };
    let bad_sec = s.act(&bar, DeliveryMode::Background, kind);
    assert_eq!(bad_sec.effect.refusal_code(), Some(RefusalCode::InvalidAction));

    // 5. Transient Sheet returning window_id 99 must NOT overwrite lease.window_id (42) or indicator,
    // even when UserActive fires on the transient Sheet snapshot!
    let sheet = s.look(ObserveSurface::Sheet, false).map_err(|e| e.message)?;
    assert_eq!(sheet.window_id, 99);
    s.driver.human_active.store(true, Ordering::SeqCst);
    let sheet_el = ActionTarget::Element(target(element(&sheet, 1)?));
    let user_active = s.act(&sheet, DeliveryMode::Background, click(sheet_el));
    s.driver.human_active.store(false, Ordering::SeqCst);
    assert_eq!(user_active.effect.refusal_code(), Some(RefusalCode::UserActive));
    assert!(user_active.fresh_observe.is_none(), "transient UserActive must not trigger Window rebind");

    let after_sheet = s.look(ObserveSurface::Window, false).map_err(|e| e.message)?;
    assert_eq!(after_sheet.window_id, 42, "transient sheet must never hijack lease.window_id");
    let recorded = s.driver.observed_windows.lock().map(|g| g.clone()).unwrap_or_default();
    assert_eq!(recorded.last().copied(), Some((ObserveSurface::Window, Some(42), false)));
    let indicators = s.driver.indicator_windows.lock().map(|g| g.clone()).unwrap_or_default();
    assert!(indicators.iter().all(|w| *w != Some(99)), "indicator must never rebind to transient sheet window 99");
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
fn background_paste_through_engine_act_refuses_before_marker_and_preserves_pasteboard() -> Result<(), String> {
    use computah::platform::macos::paste::pasteboard_change_count;

    let before = pasteboard_change_count().ok_or("macOS general pasteboard changeCount must be readable")?;
    let s = Session::start(true)?;
    let obs = s.look(ObserveSurface::Window, false).map_err(|e| e.message)?;
    // A target-less background paste also refuses in native preflight before touching NSPasteboard.
    for target in [Some(target(element(&obs, 2)?)), None] {
        let paste = ActionKind::Paste { text: "hello".into(), target };
        let receipt = s.act(&obs, DeliveryMode::Background, paste);
        assert_eq!(receipt.effect.refusal_code(), Some(RefusalCode::BackgroundUnavailable));
        assert!(receipt.non_replayable_id.is_none(), "preflight refusal must precede non-replayable marker");
        assert_eq!(s.driver.inner.dispatched(), 0);
        assert_eq!(pasteboard_change_count(), Some(before), "NSPasteboard.changeCount must never bump");
    }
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
fn unadvertised_expand_and_check_are_refused_before_dispatch() -> Result<(), String> {
    let s = Session::start(false)?;
    let obs = s.look(ObserveSurface::Window, false).map_err(|e| e.message)?;
    let target = target(element(&obs, 2)?);
    let expand = ActionKind::SetExpanded { target: target.clone(), expanded: true };
    for kind in [expand, ActionKind::SetChecked { target, checked: true }] {
        let receipt = s.act(&obs, DeliveryMode::Background, kind);
        assert_eq!(receipt.effect.refusal_code(), Some(RefusalCode::InvalidAction));
    }
    assert_eq!(s.driver.inner.dispatched(), 0, "unadvertised stateful verbs must never reach driver");
    Ok(())
}
