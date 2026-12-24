//! Falsifying tests for the id-keyed AX tree's query projection and diff engine.

mod common;

use computah::{AxFlags, AxNode, AxTree, TreeOutputMode, diff_trees, format_id_ranges, project_query, render_tree};
use computah::{MAX_QUERY_DESCENDANTS, NO_CHANGES_NOTICE};

use common::{ax_node, ax_tree};

fn build_synthetic_tree(list_items: u32, mutate_idx: Option<(u32, &str)>) -> AxTree {
    let list_flags = AxFlags { enabled: true, scrollable: true, ..AxFlags::default() };
    let mut nodes = vec![
        AxNode { children: vec![2, 3], ..ax_node(1, None, 0, "AXWindow", "Workspace Inbox") },
        AxNode { children: vec![4], ..ax_node(2, Some(1), 1, "AXToolbar", "Main Toolbar") },
        AxNode {
            shortcut: Some("Super_L+n".to_string()),
            secondary_actions: vec!["AXShowMenu".to_string()],
            ..ax_node(4, Some(2), 2, "AXButton", "Compose")
        },
        AxNode {
            flags: list_flags,
            children: (10..10 + list_items).collect(),
            ..ax_node(3, Some(1), 1, "AXScrollArea", "Message List")
        },
    ];
    nodes.extend((0..list_items).map(|i| {
        let id = 10 + i;
        let label = match mutate_idx {
            Some((target_id, replacement)) if target_id == id => replacement.to_string(),
            _ => format!("Thread #{i:04}: Quarterly engineering review & status update"),
        };
        AxNode {
            value: Some(format!("status=open priority={}", i % 4)),
            flags: AxFlags { enabled: true, selected: i == 0, ..AxFlags::default() },
            ..ax_node(id, Some(3), 2, "AXRow", &label)
        }
    }));
    AxTree { focused_id: Some(4), ..ax_tree(nodes) }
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
    t1.nodes[4].value = Some(format!("{prefix}OLD_TOKEN{suffix}"));
    t2.nodes[4].value = Some(format!("{prefix}NEW_TOKEN{suffix}"));
    let r1 = render_tree(&t1, 32_768);
    let r2 = render_tree(&t2, 32_768);
    let diff = diff_trees(&r1, &r2);
    assert_eq!(diff.mode, TreeOutputMode::Diff);
    assert!(diff.text.contains("NEW_TOKEN"));
    assert!(diff.text.contains("unchanged chars]"));
    assert!(diff.text.len() < r2.markdown.len());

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
    t3.nodes.push(ax_node(99, Some(3), 2, "AXRow", "Brand New Notification"));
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
