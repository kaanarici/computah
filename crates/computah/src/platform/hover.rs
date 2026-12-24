//! Background hover has no generic native acknowledgement. Compare two independent
//! whole-window reads, never a projected or stale client snapshot.
use std::time::{Duration, Instant};

use crate::driver::{ActionContext, SurfaceDriver};
use crate::policy::{is_sensitive_field_label, plain_label};
use crate::protocol::{Rect, WHOLE_TREE_CHAR_BUDGET};
use crate::receipt::{ActionEffect, ReadbackEvidence, RefusalCode};
use crate::tree::{AxNode, AxTree, MAX_LABEL_CHARS};

pub(super) fn unavailable(reason: &str, help: Option<&str>) -> ActionEffect {
    let mut message = reason.to_owned();
    if let Some(text) =
        help.map(|s| plain_label(s, MAX_LABEL_CHARS)).filter(|s| !s.is_empty() && !is_sensitive_field_label(s))
    {
        message.push_str(&format!(". Accessibility help (text only): {text}"));
    }
    ActionEffect::refused(RefusalCode::BackgroundUnavailable, message)
}

fn visible(n: &AxNode, window: Rect) -> bool {
    !n.flags.secure && !n.flags.sensitive && n.bounds.is_some_and(|b| b.intersection(&window).is_some())
}

fn revealed(before: &AxTree, after: &AxTree, point: (f64, f64)) -> usize {
    if !before.traversal_complete
        || !after.traversal_complete
        || before.window_id != after.window_id
        || before.root_kind != after.root_kind
        || before.bounds != after.bounds
    {
        return 0;
    }
    let anchor = before
        .nodes
        .iter()
        .filter(|n| visible(n, before.bounds))
        .filter(|n| n.bounds.is_some_and(|b| b.contains(point.0, point.1)))
        .max_by_key(|n| n.depth);
    let Some(anchor) = anchor else { return 0 };
    if anchor.parent_id.is_none() || anchor.bounds == Some(before.bounds) {
        return 0;
    }
    if !after.nodes.iter().any(|n| n.role == anchor.role && n.label == anchor.label && n.bounds == anchor.bounds) {
        return 0;
    }
    // A hover menu can be a sibling of its trigger. Require a new visible
    // control touching the target or immediately beside it. Ignore ID churn,
    // changes to existing labels, animations and controls elsewhere.
    let Some(b) = anchor.bounds else { return 0 };
    let near = Rect { x: b.x - 32., y: b.y - 32., width: b.width + 64., height: b.height + 64. };
    // A scroll pane or document may occupy most of the window.
    let local = Rect { x: point.0 - 160., y: point.1 - 80., width: 320., height: 160. };
    after
        .nodes
        .iter()
        .filter(|n| {
            let role = n.role.to_ascii_lowercase();
            (role.contains("button")
                || (role.contains("menu") && !role.contains("menubar"))
                || role.contains("tool tip")
                || role.contains("tooltip")
                || role.ends_with("link"))
                && visible(n, after.bounds)
                && n.bounds.is_some_and(|r| near.intersects(&r) && local.intersects(&r))
                && !before
                    .nodes
                    .iter()
                    .any(|old| old.id == n.id || old.role == n.role && (old.label == n.label || old.bounds == n.bounds))
        })
        .count()
}

pub(super) fn verify(
    driver: &dyn SurfaceDriver,
    ctx: &ActionContext<'_>,
    point: (f64, f64),
    help: Option<&str>,
    dispatch: impl FnOnce() -> Result<(), ActionEffect>,
) -> ActionEffect {
    let slot = format!("hover-{}", ctx.action_id);
    let read = || {
        ctx.fence.check()?;
        let tree = driver.observe_surface_tree(
            ctx.lease.app.pid,
            Some(ctx.snapshot.window_id),
            true,
            ctx.snapshot.surface,
            true,
            WHOLE_TREE_CHAR_BUDGET,
            &slot,
        );
        driver.release_snapshot(&slot);
        let tree = tree.map_err(|err| {
            ActionEffect::refused(err.refusal.unwrap_or(RefusalCode::BackgroundUnavailable), err.message)
        })?;
        if tree.window_id != ctx.snapshot.window_id || tree.bounds != ctx.snapshot.window_bounds {
            return Err(ActionEffect::refused(RefusalCode::WindowMoved, "hover window changed during readback"));
        }
        ctx.fence.check()?;
        Ok(tree)
    };
    let before = match read() {
        Ok(tree) if tree.traversal_complete => tree,
        Ok(_) => {
            return unavailable("Cannot verify hover against an incomplete accessibility tree", help);
        }
        Err(e) => return e,
    };
    if let Err(e) = dispatch() {
        return e;
    }
    let start = Instant::now();
    for delay in [60, 220, 650] {
        std::thread::sleep(Duration::from_millis(delay).saturating_sub(start.elapsed()));
        let after = match read() {
            Ok(tree) => tree,
            Err(e) => return e,
        };
        let added_nodes = revealed(&before, &after, point);
        if added_nodes > 0 {
            return ActionEffect::confirmed_one(ReadbackEvidence::TreeMutated {
                added_nodes,
                changed_nodes: 0,
                removed_nodes: 0,
            });
        }
        if start.elapsed() >= Duration::from_millis(650) {
            break;
        }
    }
    unavailable(
        "Background hover attempted but no new accessible control appeared at the target. Read again or use foreground() for real pointer tracking",
        help,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::RootKind;

    fn node(id: u32, role: &str, label: &str, x: f64) -> AxNode {
        AxNode {
            id,
            parent_id: Some(1),
            depth: 1,
            role: role.into(),
            label: label.into(),
            value: None,
            value_total_chars: None,
            shortcut: None,
            flags: Default::default(),
            bounds: Some(Rect { x, y: 20., width: 90., height: 24. }),
            secondary_actions: vec![],
            children: vec![],
        }
    }

    #[test]
    fn only_fresh_local_controls_prove_hover() {
        let bounds = Rect { x: 0., y: 0., width: 900., height: 500. };
        let mut root = node(1, "window", "App", 0.);
        root.bounds = Some(bounds);
        root.depth = 0;
        root.parent_id = None;
        let before = AxTree {
            root_kind: RootKind::Window,
            window_id: 7,
            title: "App".into(),
            bounds,
            nodes: vec![root, node(2, "button", "File", 5.)],
            focused_id: None,
            traversal_complete: true,
            incomplete_reason: None,
        };
        let added = |tree: &AxTree| revealed(&before, tree, (20., 30.));
        let mut after = before.clone();
        assert_eq!(added(&after), 0);
        after.nodes.push(node(3, "button", "New", 700.));
        assert_eq!(added(&after), 0);
        assert_eq!(revealed(&before, &after, (200., 200.)), 0, "empty space cannot anchor the whole window");
        for role in ["AXButton", "menu item", "tooltip", "AXLink"] {
            after.nodes[2] = node(3, role, "New", 100.);
            assert_eq!(added(&after), 1);
        }
        after.nodes[2].flags.secure = true;
        assert_eq!(added(&after), 0);
        after.nodes[2] = node(3, "button", "File", 5.);
        assert_eq!(added(&after), 0);
        after.nodes[2] = node(3, "button", "New", 100.);
        after.traversal_complete = false;
        assert_eq!(added(&after), 0);
        after.traversal_complete = true;
        after.window_id += 1;
        assert_eq!(added(&after), 0);
    }
}
