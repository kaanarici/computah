//! Multi-display mixed-scale (2x built-in + 1x negative-origin externals) regression tests.

mod common;

use std::sync::{Arc, Mutex};

use computah::{
    ActionContext, ActionEffect, ActionKind, ActionTarget, AppInfo, AxFlags, AxNode, AxTree, CapturedImage,
    ComputerEngine, DeliveryMode, DisplayInfo, DriverError, ElementTarget, MouseButton, ObserveRequest, ObserveSurface,
    PermissionStatus, PlatformCapabilities, ReadbackEvidence, Rect, RefusalCode, RootKind, StartRequest,
    SurfaceDriver, WindowInfo, WindowOperation, WindowsRequest,
};

use common::HarnessDriver;

type DispatchRecord = (String, Option<(f64, f64)>);

struct MultiDisplayDriver {
    inner: Arc<HarnessDriver>,
    displays: Vec<DisplayInfo>,
    field_value: Mutex<String>,
    dispatched: Mutex<Vec<DispatchRecord>>,
}

impl MultiDisplayDriver {
    fn new() -> Arc<Self> {
        let displays = vec![
            DisplayInfo {
                display_id: 1,
                bounds: Rect { x: 0.0, y: 0.0, width: 1800.0, height: 1169.0 },
                visible_bounds: Rect { x: 0.0, y: 39.0, width: 1800.0, height: 1130.0 },
                scale: 2.0,
                is_main: true,
            },
            DisplayInfo {
                display_id: 4,
                bounds: Rect { x: -1717.0, y: -1440.0, width: 2560.0, height: 1440.0 },
                visible_bounds: Rect { x: -1717.0, y: -1440.0, width: 2560.0, height: 1440.0 },
                scale: 1.0,
                is_main: false,
            },
            DisplayInfo {
                display_id: 5,
                bounds: Rect { x: 843.0, y: -1440.0, width: 2560.0, height: 1440.0 },
                visible_bounds: Rect { x: 843.0, y: -1440.0, width: 2560.0, height: 1440.0 },
                scale: 1.0,
                is_main: false,
            },
        ];
        let inner = HarnessDriver::new();
        if let Ok(mut b) = inner.window_bounds.lock() {
            *b = Rect { x: 100.0, y: 100.0, width: 800.0, height: 600.0 };
        }
        Arc::new(Self {
            inner,
            displays,
            field_value: Mutex::new(String::new()),
            dispatched: Mutex::new(Vec::new()),
        })
    }

    fn scale_for_bounds(&self, bounds: Rect) -> f64 {
        let (cx, cy) = bounds.center();
        self.displays
            .iter()
            .find(|d| {
                cx >= d.bounds.x
                    && cx < d.bounds.x + d.bounds.width
                    && cy >= d.bounds.y
                    && cy < d.bounds.y + d.bounds.height
            })
            .map_or(1.0, |d| d.scale)
    }

    fn current_bounds(&self) -> Rect {
        self.inner.window_bounds.lock().map(|g| *g).unwrap_or_default()
    }

    fn take_dispatched(&self) -> Vec<DispatchRecord> {
        self.dispatched.lock().map(|mut g| std::mem::take(&mut *g)).unwrap_or_default()
    }
}

impl SurfaceDriver for MultiDisplayDriver {
    fn platform_name(&self) -> &'static str {
        "macos-multi-display-test"
    }
    fn minimum_os(&self) -> &'static str {
        "14.0"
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
    fn list_displays(&self) -> Result<Vec<DisplayInfo>, DriverError> {
        Ok(self.displays.clone())
    }
    fn list_apps(&self) -> Result<Vec<AppInfo>, DriverError> {
        self.inner.list_apps()
    }
    fn list_windows(&self, pid: Option<u32>) -> Result<Vec<WindowInfo>, DriverError> {
        self.inner.list_windows(pid)
    }
    fn window_bounds(&self, pid: u32, window_id: u64) -> Result<Option<Rect>, DriverError> {
        self.inner.window_bounds(pid, window_id)
    }
    fn verify_app_identity(&self, app: &AppInfo) -> Result<(), RefusalCode> {
        self.inner.verify_app_identity(app)
    }
    fn human_interacted_since(&self, pid: u32, window_id: u64, since_epoch_ms: u64) -> bool {
        self.inner.human_interacted_since(pid, window_id, since_epoch_ms)
    }
    fn enter_foreground(&self, foreground_id: &str, reason: &str) -> Result<(), DriverError> {
        self.inner.enter_foreground(foreground_id, reason)
    }
    fn leave_foreground(&self, lease_id: &str) {
        self.inner.leave_foreground(lease_id);
    }
    fn observe_tree(
        &self,
        _pid: u32,
        _window_id: Option<u64>,
        _whole: bool,
        _max_chars: usize,
        _snapshot_slot: &str,
    ) -> Result<AxTree, DriverError> {
        let bounds = self.current_bounds();
        let val = self.field_value.lock().map(|g| g.clone()).unwrap_or_default();
        Ok(AxTree {
            window_id: 42,
            title: "Multi-Display Scratch".to_string(),
            bounds,
            root_kind: RootKind::Window,
            focused_id: Some(2),
            traversal_complete: true,
            incomplete_reason: None,
            nodes: vec![
                AxNode {
                    id: 1,
                    parent_id: None,
                    depth: 0,
                    role: "AXWindow".to_string(),
                    label: "Multi-Display Scratch".to_string(),
                    value: None,
                    value_total_chars: None,
                    shortcut: None,
                    bounds: Some(bounds),
                    flags: AxFlags { enabled: true, ..AxFlags::default() },
                    secondary_actions: vec![],
                    children: vec![2, 3],
                },
                AxNode {
                    id: 2,
                    parent_id: Some(1),
                    depth: 1,
                    role: "AXTextArea".to_string(),
                    label: "Editor".to_string(),
                    value: Some(val),
                    value_total_chars: None,
                    shortcut: None,
                    bounds: Some(Rect { x: bounds.x + 60.0, y: bounds.y + 80.0, width: 320.0, height: 180.0 }),
                    flags: AxFlags { enabled: true, focused: true, settable: true, ..AxFlags::default() },
                    secondary_actions: vec![],
                    children: vec![],
                },
                AxNode {
                    id: 3,
                    parent_id: Some(1),
                    depth: 1,
                    role: "AXButton".to_string(),
                    label: "Apply".to_string(),
                    value: None,
                    value_total_chars: None,
                    shortcut: None,
                    bounds: Some(Rect { x: bounds.x + 120.0, y: bounds.y + 300.0, width: 100.0, height: 32.0 }),
                    flags: AxFlags { enabled: true, ..AxFlags::default() },
                    secondary_actions: vec![],
                    children: vec![],
                },
            ],
        })
    }
    fn capture_window(&self, _pid: u32, window_id: u64, _max_side: u32) -> Result<CapturedImage, DriverError> {
        let bounds = self.current_bounds();
        let display_scale = self.scale_for_bounds(bounds);
        let width = (bounds.width * display_scale).round() as u32;
        let height = (bounds.height * display_scale).round() as u32;
        Ok(CapturedImage {
            window_id,
            width,
            height,
            scale_x: bounds.width / f64::from(width.max(1)),
            scale_y: bounds.height / f64::from(height.max(1)),
            captured_bounds: bounds,
            capture_backend: Some("test_multidisplay".to_string()),
            data_url: "data:image/jpeg;base64,/9j/".to_string(),
            frame_hash: None,
            unchanged: false,
        })
    }
    fn perform_action(&self, ctx: &ActionContext<'_>) -> ActionEffect {
        match ctx.kind {
            ActionKind::WindowOp { operation: WindowOperation::SetFrame { bounds } } => {
                if let Ok(mut b) = self.inner.window_bounds.lock() {
                    *b = *bounds;
                }
                if let Ok(mut log) = self.dispatched.lock() {
                    log.push(("set_frame".to_string(), Some((bounds.x, bounds.y))));
                }
                ActionEffect::confirmed_one(ReadbackEvidence::WindowStateChanged {
                    window_id: ctx.snapshot.window_id,
                    state: format!(
                        "frame_updated ({:.0}, {:.0}, {:.0}x{:.0})",
                        bounds.x, bounds.y, bounds.width, bounds.height
                    ),
                })
            }
            ActionKind::Click { .. } => {
                if let Ok(mut log) = self.dispatched.lock() {
                    log.push(("click".to_string(), ctx.resolved_point));
                }
                ActionEffect::confirmed_one(ReadbackEvidence::FocusChanged {
                    element_id: Some(3),
                    observed_role: Some("AXButton".to_string()),
                    observed_label: Some("Apply".to_string()),
                })
            }
            ActionKind::SetValue { target, value } => {
                if let Ok(mut v) = self.field_value.lock() {
                    *v = value.clone();
                }
                if let Ok(mut log) = self.dispatched.lock() {
                    log.push((format!("set_value:{value}"), ctx.resolved_point));
                }
                ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
                    element_id: target.element_id,
                    observed_value: value.clone(),
                    expected_value: Some(value.clone()),
                })
            }
            ActionKind::TypeText { text, .. } => {
                let after = if let Ok(mut v) = self.field_value.lock() {
                    v.push_str(text);
                    v.clone()
                } else {
                    text.clone()
                };
                if let Ok(mut log) = self.dispatched.lock() {
                    log.push((format!("type_text:{text}"), ctx.resolved_point));
                }
                ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
                    element_id: 2,
                    observed_value: after.clone(),
                    expected_value: Some(after),
                })
            }
            _ => self.inner.perform_action(ctx),
        }
    }
}

#[test]
fn move_window_across_mixed_scale_and_negative_coord_displays_then_read_click_and_type() -> Result<(), String> {
    let driver = MultiDisplayDriver::new();
    let engine = ComputerEngine::with_memory_journal(Arc::clone(&driver) as Arc<dyn SurfaceDriver>);

    let displays = engine.list_displays().map_err(|e| e.message)?;
    assert_eq!(displays.len(), 3);
    assert!((displays[0].scale - 2.0).abs() < 1e-6);
    assert!(displays[1].bounds.x < 0.0 && displays[1].bounds.y < 0.0);
    assert!(displays[2].bounds.x > 0.0 && displays[2].bounds.y < 0.0);

    let start = engine
        .start(&StartRequest {
            session_id: "multimon-1".to_string(),
            app_id: Some("com.example.notes".to_string()),
            pid: None,
            window_id: None,
            permission_fingerprint: "fp".to_string(),
            delivery_mode: DeliveryMode::Background,
            launch_if_closed: false,
            reset_user_stop: false,
        })
        .map_err(|e| e.message)?;
    let lease_id = start.lease_id;

    let observe = |include_screenshot: bool| {
        engine
            .observe(&ObserveRequest {
                lease_id: lease_id.clone(),
                generation: None,
                permission_fingerprint: Some("fp".to_string()),
                window_id: None,
                surface: ObserveSurface::Window,
                query: None,
                max_chars: None,
                whole: false,
                include_screenshot,
                disable_diffing: true,
                skip_diff_baseline: false,
                ..Default::default()
            })
            .map_err(|e| e.message)
    };

    // Stops across: Display 1 (2x built-in) -> Display 4 (1x negative x,y) -> Display 5 (1x negative y) -> Display 1 (2x resized)
    let stops = [
        ("display1-2x", Rect { x: 100.0, y: 100.0, width: 800.0, height: 600.0 }, 2.0, "hello-d1"),
        ("display4-1x-neg-xy", Rect { x: -1600.0, y: -1300.0, width: 800.0, height: 600.0 }, 1.0, "hello-d4"),
        ("display5-1x-neg-y", Rect { x: 1000.0, y: -1300.0, width: 800.0, height: 600.0 }, 1.0, "hello-d5"),
        ("display1-2x-resized", Rect { x: 120.0, y: 60.0, width: 1000.0, height: 700.0 }, 2.0, "hello-back-d1"),
    ];

    let mut snap = observe(true)?;
    for (label, target_bounds, expected_display_scale, text) in stops {
        // Move window onto this display via SetFrame.
        let move_receipt = engine.act(&computah::ActRequest {
            lease_id: lease_id.clone(),
            snapshot_id: snap.snapshot_id.clone(),
            generation: None,
            permission_fingerprint: Some("fp".to_string()),
            delivery_mode: None,
            tool_call_id: None,
            kind: ActionKind::WindowOp { operation: WindowOperation::SetFrame { bounds: target_bounds } },
        });
        assert_eq!(move_receipt.effect.refusal_code(), None, "{label}: set_frame refused: {:?}", move_receipt.effect);

        // If resized, stale pre-move screenshot coordinates must fail closed with WindowMoved until re-observed.
        if (target_bounds.width - snap.bounds.width).abs() > 1.0 {
            let stale_pt = engine.act(&computah::ActRequest {
                lease_id: lease_id.clone(),
                snapshot_id: snap.snapshot_id.clone(),
                generation: None,
                permission_fingerprint: Some("fp".to_string()),
                delivery_mode: None,
                tool_call_id: None,
                kind: ActionKind::Click {
                    target: ActionTarget::Point { x: 200.0, y: 200.0 },
                    button: MouseButton::Left,
                    click_count: 1,
                    modifiers: vec![],
                },
            });
            assert_eq!(
                stale_pt.effect.refusal_code(),
                Some(RefusalCode::WindowMoved),
                "{label}: resized point must refuse"
            );
        }

        // Verify list_windows reports exact landed bounds (including negative origins).
        let wins = engine
            .list_windows(&WindowsRequest { lease_id: Some(lease_id.clone()), app_id: None, pid: None })
            .map_err(|e| e.message)?;
        assert_eq!(wins.len(), 1);
        assert_eq!(wins[0].bounds, target_bounds, "{label}: list_windows bounds mismatch");

        // Fresh observe + screenshot on destination display must calibrate to its scale factor.
        snap = observe(true)?;
        assert_eq!(snap.bounds, target_bounds, "{label}: observe bounds mismatch");
        let expected_scale = 1.0 / expected_display_scale;
        assert!(
            (snap.scale_x - expected_scale).abs() < 1e-6,
            "{label}: scale_x={} want {expected_scale}",
            snap.scale_x
        );
        assert!(
            (snap.scale_y - expected_scale).abs() < 1e-6,
            "{label}: scale_y={} want {expected_scale}",
            snap.scale_y
        );
        assert_eq!(snap.image_width, Some((target_bounds.width * expected_display_scale).round() as u32));
        assert_eq!(snap.image_height, Some((target_bounds.height * expected_display_scale).round() as u32));

        let editor = snap.elements.iter().find(|e| e.element_id == 2).ok_or("missing editor")?;
        let apply = snap.elements.iter().find(|e| e.element_id == 3).ok_or("missing apply button")?;

        driver.take_dispatched();

        // 1. Click by AX element ref: must map to the button center on THIS display.
        let r_el_click = engine.act(&computah::ActRequest {
            lease_id: lease_id.clone(),
            snapshot_id: snap.snapshot_id.clone(),
            generation: None,
            permission_fingerprint: Some("fp".to_string()),
            delivery_mode: None,
            tool_call_id: None,
            kind: ActionKind::Click {
                target: ActionTarget::Element(ElementTarget {
                    element_id: apply.element_id,
                    element_token: apply.element_token.clone(),
                }),
                button: MouseButton::Left,
                click_count: 1,
                modifiers: vec![],
            },
        });
        assert_eq!(r_el_click.effect.refusal_code(), None, "{label}: element click failed");

        // 2. Click by screenshot pixel coordinates: (150pt, 120pt) in image pixels must map to (win.x + 150, win.y + 120).
        let px_x = 150.0 * expected_display_scale;
        let px_y = 120.0 * expected_display_scale;
        let r_pt_click = engine.act(&computah::ActRequest {
            lease_id: lease_id.clone(),
            snapshot_id: snap.snapshot_id.clone(),
            generation: None,
            permission_fingerprint: Some("fp".to_string()),
            delivery_mode: None,
            tool_call_id: None,
            kind: ActionKind::Click {
                target: ActionTarget::Point { x: px_x, y: px_y },
                button: MouseButton::Left,
                click_count: 1,
                modifiers: vec![],
            },
        });
        assert_eq!(r_pt_click.effect.refusal_code(), None, "{label}: pixel click failed");

        // 3. Background traffic-light guard must still block top-left chrome even at negative coordinates.
        let r_chrome = engine.act(&computah::ActRequest {
            lease_id: lease_id.clone(),
            snapshot_id: snap.snapshot_id.clone(),
            generation: None,
            permission_fingerprint: Some("fp".to_string()),
            delivery_mode: None,
            tool_call_id: None,
            kind: ActionKind::Click {
                target: ActionTarget::Point { x: 20.0 * expected_display_scale, y: 12.0 * expected_display_scale },
                button: MouseButton::Left,
                click_count: 1,
                modifiers: vec![],
            },
        });
        assert_eq!(
            r_chrome.effect.refusal_code(),
            Some(RefusalCode::TitleBarClick),
            "{label}: traffic lights must refuse"
        );

        // 4. Type into the editor (SetValue + TypeText suffix) and verify readback on the next observe.
        let r_set = engine.act(&computah::ActRequest {
            lease_id: lease_id.clone(),
            snapshot_id: snap.snapshot_id.clone(),
            generation: None,
            permission_fingerprint: Some("fp".to_string()),
            delivery_mode: None,
            tool_call_id: None,
            kind: ActionKind::SetValue {
                target: ElementTarget { element_id: editor.element_id, element_token: editor.element_token.clone() },
                value: text.to_string(),
            },
        });
        assert_eq!(r_set.effect.refusal_code(), None, "{label}: set_value failed");

        let r_type = engine.act(&computah::ActRequest {
            lease_id: lease_id.clone(),
            snapshot_id: snap.snapshot_id.clone(),
            generation: None,
            permission_fingerprint: Some("fp".to_string()),
            delivery_mode: None,
            tool_call_id: None,
            kind: ActionKind::TypeText {
                target: Some(ElementTarget {
                    element_id: editor.element_id,
                    element_token: editor.element_token.clone(),
                }),
                text: "!".to_string(),
                newline_mode: computah::NewlineMode::Enter,
            },
        });
        assert_eq!(r_type.effect.refusal_code(), None, "{label}: type_text failed");

        let log = driver.take_dispatched();
        assert_eq!(log.len(), 4, "{label}: expected 4 dispatched actions, got {log:?}");
        let expected_btn_center = (target_bounds.x + 170.0, target_bounds.y + 316.0);
        let expected_pt = (target_bounds.x + 150.0, target_bounds.y + 120.0);
        assert_eq!(log[0], ("click".to_string(), Some(expected_btn_center)), "{label}: AX click coords mismatch");
        assert_eq!(log[1], ("click".to_string(), Some(expected_pt)), "{label}: pixel click coords mismatch");

        let post = observe(false)?;
        assert!(
            post.tree_markdown.contains(&format!("{text}!")),
            "{label}: expected readback '{text}!' in tree:\n{}",
            post.tree_markdown
        );
        snap = post;
    }

    Ok(())
}
