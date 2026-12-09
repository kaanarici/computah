//! Falsifying tests and quantitative byte-reduction / latency benchmarks for the
//! id-keyed AX tree renderer, budget enforcement, query projection, and diff engine.

use std::time::Instant;

use computah::diff::{DIFF_CONTEXT_CHARS, NO_CHANGES_NOTICE, diff_trees, format_id_ranges};
use computah::tree::{
    EMPTY_TREE_NOTICE, MAX_QUERY_DESCENDANTS, TREE_INCOMPLETE_NOTICE, project_query, render_tree,
};
use computah::{AxFlags, AxNode, AxTree, Rect, RootKind, TreeOutputMode};

fn build_synthetic_tree(list_items: u32, mutate_idx: Option<(u32, &str)>) -> AxTree {
    let bounds = Rect { x: 0.0, y: 0.0, width: 1280.0, height: 800.0 };
    let mut nodes = Vec::with_capacity((list_items as usize) + 8);
    let mut item_children = Vec::with_capacity(list_items as usize);
    for i in 0..list_items {
        item_children.push(10 + i);
    }

    nodes.push(AxNode {
        id: 1,
        parent_id: None,
        depth: 0,
        role: "AXWindow".to_string(),
        label: "Workspace Inbox".to_string(),
        value: None,
        value_total_chars: None,
        bounds: Some(bounds),
        flags: AxFlags { enabled: true, ..AxFlags::default() },
        shortcut: None,
        secondary_actions: Vec::new(),
        children: vec![2, 3],
    });
    nodes.push(AxNode {
        id: 2,
        parent_id: Some(1),
        depth: 1,
        role: "AXToolbar".to_string(),
        label: "Main Toolbar".to_string(),
        value: None,
        value_total_chars: None,
        bounds: None,
        flags: AxFlags { enabled: true, ..AxFlags::default() },
        shortcut: None,
        secondary_actions: Vec::new(),
        children: vec![4, 5],
    });
    nodes.push(AxNode {
        id: 4,
        parent_id: Some(2),
        depth: 2,
        role: "AXButton".to_string(),
        label: "Compose".to_string(),
        value: None,
        value_total_chars: None,
        bounds: None,
        flags: AxFlags { enabled: true, ..AxFlags::default() },
        shortcut: Some("Super_L+n".to_string()),
        secondary_actions: vec!["AXShowMenu".to_string()],
        children: Vec::new(),
    });
    nodes.push(AxNode {
        id: 5,
        parent_id: Some(2),
        depth: 2,
        role: "AXSecureTextField".to_string(),
        label: "Vault PIN".to_string(),
        value: Some("999999".to_string()),
        value_total_chars: Some(6),
        bounds: None,
        flags: AxFlags { enabled: true, secure: true, ..AxFlags::default() },
        shortcut: None,
        secondary_actions: Vec::new(),
        children: Vec::new(),
    });
    nodes.push(AxNode {
        id: 3,
        parent_id: Some(1),
        depth: 1,
        role: "AXScrollArea".to_string(),
        label: "Message List".to_string(),
        value: None,
        value_total_chars: None,
        bounds: None,
        flags: AxFlags { enabled: true, scrollable: true, ..AxFlags::default() },
        shortcut: None,
        secondary_actions: Vec::new(),
        children: item_children,
    });

    for i in 0..list_items {
        let id = 10 + i;
        let label = match mutate_idx {
            Some((target_id, replacement)) if target_id == id => replacement.to_string(),
            _ => format!("Thread #{i:04}: Quarterly engineering review & status update"),
        };
        nodes.push(AxNode {
            id,
            parent_id: Some(3),
            depth: 2,
            role: "AXRow".to_string(),
            label,
            value: Some(format!("status=open priority={}", i % 4)),
            value_total_chars: None,
            bounds: None,
            flags: AxFlags { enabled: true, selected: i == 0, ..AxFlags::default() },
            shortcut: None,
            secondary_actions: Vec::new(),
            children: Vec::new(),
        });
    }

    AxTree {
        root_kind: RootKind::Window,
        window_id: 9001,
        title: "Workspace Inbox".to_string(),
        bounds,
        nodes,
        focused_id: Some(4),
        traversal_complete: true,
        incomplete_reason: None,
    }
}

#[test]
fn renderer_redacts_passwords_enforces_char_cap_and_marks_incomplete() {
    let empty = AxTree {
        root_kind: RootKind::Window,
        window_id: 1,
        title: String::new(),
        bounds: Rect::default(),
        nodes: Vec::new(),
        focused_id: None,
        traversal_complete: true,
        incomplete_reason: None,
    };
    assert_eq!(render_tree(&empty, 32_768).markdown, EMPTY_TREE_NOTICE);

    let big = build_synthetic_tree(600, None);
    let rendered = render_tree(&big, 4096);
    assert!(rendered.truncated);
    assert!(!rendered.traversal_complete);
    assert!(rendered.markdown.len() <= 4096);
    assert!(rendered.markdown.contains(TREE_INCOMPLETE_NOTICE));
    // Password field value MUST be redacted and never leak plaintext.
    assert!(rendered.markdown.contains("[5] securetextfield \"Vault PIN\" = \"[redacted]\""));
    assert!(!rendered.markdown.contains("999999"));
}

#[test]
fn query_projection_keeps_ancestors_and_caps_descendants_at_eight() {
    let tree = build_synthetic_tree(25, None);
    // Query matches `[3] scrollarea "Message List"`, which has 25 child rows.
    let proj = project_query(&tree, "Message List", 32_768);
    assert_eq!(proj.matched_nodes, 1);
    // Expected shown: root [1] (ancestor) + matched [3] + exactly MAX_QUERY_DESCENDANTS (8) rows = 10 nodes!
    assert_eq!(proj.shown_nodes, 2 + MAX_QUERY_DESCENDANTS);
    assert!(proj.markdown.contains("[1] window \"Workspace Inbox\""));
    assert!(proj.markdown.contains("[3] scrollarea \"Message List\""));
    assert!(proj.markdown.contains("[17] row"));
    assert!(!proj.markdown.contains("[18] row"));

    // Multi-word fallback matching any word >= 3 chars when exact phrase is absent.
    let fallback = project_query(&tree, "xx nonmatching Compose", 32_768);
    assert_eq!(fallback.matched_nodes, 1);
    assert!(fallback.markdown.contains("[4] button \"Compose\""));
    assert!(fallback.markdown.contains("[2] toolbar \"Main Toolbar\""));
    assert!(fallback.markdown.contains("[1] window \"Workspace Inbox\""));

    // macOS `AX`-prefixed role queries (e.g. `AXButton`, `AXRow`) match normalized rendered lines.
    let ax_role = project_query(&tree, "AXButton", 32_768);
    assert_eq!(ax_role.matched_nodes, 1);
    assert!(ax_role.markdown.contains("[4] button \"Compose\""));
}

#[test]
fn diff_handles_changed_spans_collapsed_removals_reorders_and_fallback() {
    assert_eq!(format_id_ranges(&[3, 4, 5, 6, 7, 12, 15, 16]), "3-7, 12, 15-16");

    // 1. Long changed line -> ±60 char excerpt around the changed middle.
    let prefix = "A".repeat(120);
    let suffix = "Z".repeat(120);
    let mut t1 = build_synthetic_tree(8, None);
    let mut t2 = build_synthetic_tree(8, None);
    t1.nodes[5].value = Some(format!("{prefix}OLD_TOKEN{suffix}"));
    t2.nodes[5].value = Some(format!("{prefix}NEW_TOKEN{suffix}"));
    let r1 = render_tree(&t1, 32_768);
    let r2 = render_tree(&t2, 32_768);
    let diff = diff_trees(&r1, &r2);
    assert_eq!(diff.mode, TreeOutputMode::Diff);
    assert!(diff.text.contains("NEW_TOKEN"));
    assert!(diff.text.contains("unchanged chars]"));
    assert!(diff.text.len() < r2.markdown.len());
    const { assert!(DIFF_CONTEXT_CHARS == 60) };

    // 2. Identical trees -> Unchanged.
    let same = diff_trees(&r1, &r1);
    assert_eq!(same.mode, TreeOutputMode::Unchanged);
    assert_eq!(same.text, NO_CHANGES_NOTICE);

    // 3. Removed IDs collapse + Added lines + Reordered children.
    let mut t3 = build_synthetic_tree(10, None);
    // Remove rows 12..=16 (5 consecutive IDs) and row 19, reorder remaining [10, 11, 17, 18] -> [18, 17, 11, 10], add [99].
    t3.nodes.retain(|n| !(12..=16).contains(&n.id) && n.id != 19);
    if let Some(list) = t3.nodes.iter_mut().find(|n| n.id == 3) {
        list.children = vec![18, 17, 11, 10, 99];
    }
    t3.nodes.push(AxNode {
        id: 99,
        parent_id: Some(3),
        depth: 2,
        role: "AXRow".to_string(),
        label: "Brand New Notification".to_string(),
        value: None,
        value_total_chars: None,
        bounds: None,
        flags: AxFlags { enabled: true, ..AxFlags::default() },
        shortcut: None,
        secondary_actions: Vec::new(),
        children: Vec::new(),
    });
    let r_base = render_tree(&build_synthetic_tree(10, None), 32_768);
    let r_mod = render_tree(&t3, 32_768);
    let d3 = diff_trees(&r_base, &r_mod);
    assert_eq!(d3.mode, TreeOutputMode::Diff);
    assert!(d3.text.contains("Removed IDs: 12-16, 19"));
    assert!(d3.text.contains("+     [99] row \"Brand New Notification\""));
    assert!(d3.text.contains("Reordered: [3] now holds, in this order: [18], [17], [11], [10], [99]"));

    // 4. Tiny tree where every line changed -> automatic FullFallback when diff >= full.
    let small1 = build_synthetic_tree(1, Some((10, "Alpha")));
    let small2 = build_synthetic_tree(1, Some((10, "Beta")));
    let mut small2_all_changed = small2;
    for n in &mut small2_all_changed.nodes {
        n.label.push_str(" changed");
    }
    let d_fb = diff_trees(&render_tree(&small1, 32_768), &render_tree(&small2_all_changed, 32_768));
    assert_eq!(d_fb.mode, TreeOutputMode::FullFallback);
}

#[test]
fn benchmark_ax_tree_diff_byte_reduction_and_throughput() {
    // 500-node realistic desktop tree (~45 KiB raw, rendered under 64 KiB whole budget).
    let base = build_synthetic_tree(500, None);
    let mutated = build_synthetic_tree(500, Some((250, "Thread #0240: URGENT Deploy approved")));

    let t_render = Instant::now();
    let r_base = render_tree(&base, 65_536);
    let r_mut = render_tree(&mutated, 65_536);
    let render_us = t_render.elapsed().as_micros();

    let iters = 200u32;
    let t_diff = Instant::now();
    let mut last_diff = diff_trees(&r_base, &r_mut);
    for _ in 1..iters {
        last_diff = diff_trees(&r_base, &r_mut);
    }
    let avg_diff_us = t_diff.elapsed().as_micros() / u128::from(iters);

    assert_eq!(last_diff.mode, TreeOutputMode::Diff);
    assert_eq!(last_diff.stats.changed_lines, 1);
    let reduction = last_diff.stats.byte_reduction_pct();
    assert!(reduction >= 98.0, "expected >=98% byte reduction on 1-node update in 500-node tree, got {reduction:.2}%");
    // Even under unoptimized debug build, 500-node diff must finish well under 15 ms!
    assert!(avg_diff_us < 15_000, "expected <15ms per 500-node diff, got {avg_diff_us}us");

    eprintln!(
        "[bench:ax-diff] nodes={} full_bytes={} diff_bytes={} reduction={:.2}% render_2x_us={} avg_diff_us={}",
        r_mut.shown_nodes, last_diff.stats.full_bytes, last_diff.stats.output_bytes, reduction, render_us, avg_diff_us
    );
}
