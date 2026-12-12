use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::policy::{blocked_menu_item_reason, is_password_node, is_sensitive_input_field, plain_label};
use crate::protocol::{DEFAULT_TREE_CHAR_BUDGET, ElementSummary, Rect, RootKind, WHOLE_TREE_CHAR_BUDGET};

pub const MAX_QUERY_DESCENDANTS: usize = 8;
pub const MAX_LABEL_CHARS: usize = 240;
pub const MAX_VALUE_CHARS: usize = 2_000;
pub const MAX_ROLE_CHARS: usize = 48;
pub const MAX_ACTION_NAME_CHARS: usize = 48;
pub const MAX_SECONDARY_ACTIONS: usize = 12;
pub const TREE_INCOMPLETE_NOTICE: &str = "[Tree incomplete — use screenshot or query]";
pub const EMPTY_TREE_NOTICE: &str = "[This window exposes no accessibility tree — use screenshot and coordinates]";
/// Why a Chromium/Electron window has no tree: it started before desktop accessibility was on. An observe with a
/// screenshot returns it as the empty tree's text; a tree-only read fails with it.
pub const NEEDS_RESTART_NOTICE: &str = "[This app started while desktop accessibility was off, so it has no \
     accessibility tree. computah has turned accessibility on; restart the app (quit it, then open it again) to read \
     it. Screenshots work now; to click by coordinates before then, call foreground() first]";

/// Compact boolean/tri-state accessibility flags rendered inside `(flags)`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AxFlags {
    pub enabled: bool,
    pub focused: bool,
    pub selected: bool,
    pub settable: bool,
    pub checked: Option<bool>,
    pub secure: bool,
    #[serde(default)]
    pub sensitive: bool,
    pub scrollable: bool,
    pub expanded: Option<bool>,
    pub busy: bool,
}

/// Single accessibility node normalized across macOS AX, Windows UIA, and Linux AT-SPI2.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AxNode {
    pub id: u32,
    pub parent_id: Option<u32>,
    pub depth: usize,
    pub role: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value_total_chars: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounds: Option<Rect>,
    pub flags: AxFlags,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shortcut: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secondary_actions: Vec<String>,
    #[serde(default)]
    pub children: Vec<u32>,
}

/// Captured accessibility tree snapshot for a window or open menu.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AxTree {
    pub root_kind: RootKind,
    pub window_id: u64,
    pub title: String,
    pub bounds: Rect,
    pub nodes: Vec<AxNode>,
    pub focused_id: Option<u32>,
    pub traversal_complete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub incomplete_reason: Option<String>,
}

/// Single rendered line indexed by element ID for fast id-keyed diffing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedLine {
    pub id: u32,
    pub parent_id: Option<u32>,
    pub depth: usize,
    pub text: String,
    pub children: Vec<u32>,
}

/// Rendered tree along with structured line index and budget metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedTree {
    pub markdown: String,
    pub lines: Vec<RenderedLine>,
    pub line_by_id: HashMap<u32, usize>,
    pub root_children: Vec<u32>,
    pub focused_id: Option<u32>,
    pub total_nodes: usize,
    pub shown_nodes: usize,
    pub truncated: bool,
    pub traversal_complete: bool,
}

/// Query projection result keeping matching nodes, all ancestors, and <= 8 descendants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryProjection {
    pub markdown: String,
    pub matched_nodes: usize,
    pub shown_nodes: usize,
    pub total_nodes: usize,
    pub truncated: bool,
}

/// Deterministic element token pinned to `(window_id, node_id, role, label)`.
#[must_use]
pub fn make_element_token(window_id: u64, node_id: u32, role: &str, label: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in window_id
        .to_le_bytes()
        .into_iter()
        .chain(node_id.to_le_bytes())
        .chain(role.as_bytes().iter().copied())
        .chain([0xff])
        .chain(label.as_bytes().iter().copied())
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("el-{node_id}-{hash:012x}")
}

fn node_flag_tokens(node: &AxNode, secure: bool) -> Vec<String> {
    let mut flags = Vec::new();
    if !node.flags.enabled {
        flags.push("disabled".to_string());
    }
    if node.flags.focused {
        flags.push("focused".to_string());
    }
    if node.flags.selected {
        flags.push("selected".to_string());
    }
    if node.flags.settable {
        flags.push("settable".to_string());
    }
    if let Some(checked) = node.flags.checked {
        flags.push(if checked { "checked" } else { "unchecked" }.to_string());
    }
    if secure {
        flags.push("secure".to_string());
    }
    if node.flags.scrollable {
        flags.push("scrollable".to_string());
    }
    if let Some(expanded) = node.flags.expanded {
        flags.push(if expanded { "expanded" } else { "collapsed" }.to_string());
    }
    if node.flags.busy {
        flags.push("busy".to_string());
    }
    flags
}

fn advertised_secondary_actions(raw: &[String]) -> Vec<String> {
    raw.iter()
        .take(MAX_SECONDARY_ACTIONS)
        .filter(|act| !act.is_empty() && plain_label(act, MAX_ACTION_NAME_CHARS) == **act)
        .cloned()
        .collect()
}

fn node_verbs(node: &AxNode, blocked_by_policy: bool, secondary_actions: &[String]) -> Vec<String> {
    if blocked_by_policy || !node.flags.enabled {
        return Vec::new();
    }
    let role = normalize_role_token(&node.role);
    let mut verbs: Vec<&'static str> = Vec::new();
    let push = |list: &mut Vec<&'static str>, v: &'static str| {
        if !list.contains(&v) {
            list.push(v);
        }
    };

    let has_bounds = node.bounds.is_some();
    let is_text = matches!(
        role.as_str(),
        "textfield"
            | "text_field"
            | "textarea"
            | "text_area"
            | "searchfield"
            | "search_field"
            | "combobox"
            | "combo_box"
            | "entry"
            | "edit"
            | "document_text"
            | "datefield"
            | "date_field"
    ) || (node.flags.settable
        && matches!(
            role.as_str(),
            "control" | "text" | "spin_button" | "document" | "paragraph" | "heading" | "section" | "table_cell" | "cell"
        ));
    let is_checkable = node.flags.checked.is_some()
        || matches!(
            role.as_str(),
            "checkbox" | "check_box" | "switch" | "togglebutton" | "toggle_button" | "radiobutton" | "radio_button"
        );
    let is_selectable = matches!(
        role.as_str(),
        "popupbutton"
            | "pop_up_button"
            | "combobox"
            | "combo_box"
            | "menubutton"
            | "menu_button"
            | "radiobutton"
            | "radio_button"
            | "tabgroup"
            | "tab_group"
            | "page_tab"
            | "tab"
            | "listitem"
            | "list_item"
            | "option"
    );
    let is_clickable = is_text
        || is_checkable
        || is_selectable
        || matches!(
            role.as_str(),
            "button"
                | "push_button"
                | "link"
                | "menuitem"
                | "menu_item"
                | "menubaritem"
                | "menu_bar_item"
                | "cell"
                | "row"
                | "table_cell"
                | "table_row"
                | "disclosuretriangle"
                | "disclosure_triangle"
                | "slider"
                | "stepper"
                | "incrementor"
                | "image"
                | "statictext"
                | "static_text"
                | "group"
        );

    if is_clickable || has_bounds {
        push(&mut verbs, "click");
    }
    if is_text {
        push(&mut verbs, "type");
        push(&mut verbs, "press");
    } else if matches!(
        role.as_str(),
        "table" | "outline" | "list" | "row" | "cell" | "window" | "sheet" | "dialog" | "tree" | "tree_table"
    ) || node.flags.focused
    {
        push(&mut verbs, "press");
    }
    if is_checkable {
        push(&mut verbs, "check");
    }
    if is_selectable {
        push(&mut verbs, "select");
    }
    if node.flags.expanded.is_some() {
        push(&mut verbs, "expand");
        push(&mut verbs, "collapse");
    }
    // Wheel input is aimed at a point, which may be on a child of the actual scroller.
    // Compact reads omit coordinates; the native driver resolves and fences the point at dispatch.
    if cfg!(target_os = "macos")
        || node.flags.scrollable
        || matches!(
            role.as_str(),
            "scrollarea"
                | "scroll_area"
                | "scrollbar"
                | "scroll_bar"
                | "scroll_pane"
                | "table"
                | "outline"
                | "list"
                | "webarea"
                | "web_area"
                | "document"
                | "textarea"
                | "text_area"
        )
    {
        push(&mut verbs, "scroll");
    }
    if has_bounds || cfg!(target_os = "macos") || is_clickable {
        push(&mut verbs, "hover");
        push(&mut verbs, "drag");
    }
    if !secondary_actions.is_empty() {
        push(&mut verbs, "secondary_action");
    }
    verbs.into_iter().map(ToString::to_string).collect()
}

/// Build pinned element summaries from an `AxTree` carrying canonical depth, value, flags, verbs, and secondary actions.
#[must_use]
pub fn summarize_elements(tree: &AxTree) -> Vec<ElementSummary> {
    let tables: HashMap<_, _> = tree.nodes.iter()
        .filter(|node| matches!(node.role.as_str(), "AXTable" | "AXGrid") && !node.label.is_empty())
        .map(|node| (node.id, &node.label)).collect();
    tree.nodes
        .iter()
        .map(|node| {
            let clean_role = plain_label(&node.role, MAX_ROLE_CHARS);
            let clean = plain_label(&node.label, MAX_LABEL_CHARS);
            let secure = is_password_node(&clean_role, node.flags.secure);
            let sensitive = node.flags.sensitive
                || is_sensitive_input_field(&clean_role, &node.label, node.flags.settable)
                || is_sensitive_input_field(&clean_role, &clean, node.flags.settable);
            let hide_value = secure || sensitive;
            let value = if hide_value {
                Some("[redacted]".to_string())
            } else {
                node.value.as_deref().map(|v| plain_label(v, MAX_VALUE_CHARS)).filter(|v| !v.is_empty())
            };
            let shortcut = node.shortcut.as_deref().map(|sc| plain_label(sc, 32)).filter(|sc| !sc.is_empty());
            let menu_blocked = blocked_menu_item_reason(&clean_role, &node.label, shortcut.as_deref()).is_some()
                || blocked_menu_item_reason(&clean_role, &clean, shortcut.as_deref()).is_some();
            let flags = node_flag_tokens(node, secure);
            let secondary_actions = if !node.flags.enabled || hide_value || menu_blocked {
                Vec::new()
            } else {
                advertised_secondary_actions(&node.secondary_actions)
            };
            let verbs = node_verbs(node, hide_value || menu_blocked, &secondary_actions);
            ElementSummary {
                element_id: node.id,
                element_token: match node.parent_id.and_then(|parent| tables.get(&parent)) {
                    Some(table) => make_element_token(tree.window_id, node.id, &clean_role, &format!("{table}\0{clean}")),
                    None => make_element_token(tree.window_id, node.id, &clean_role, &clean),
                },
                role: clean_role,
                label: clean,
                depth: node.depth,
                value,
                bounds: node.bounds,
                secure,
                sensitive,
                shortcut,
                flags,
                verbs,
                secondary_actions,
            }
        })
        .collect()
}

/// Format a single `AxNode` into compact markdown: `[N] role "label" (flags)`.
#[must_use]
pub fn format_node_line(node: &AxNode) -> String {
    let indent_spaces = node.depth.min(24).saturating_mul(2);
    let mut line = String::with_capacity(indent_spaces + 64);
    for _ in 0..indent_spaces {
        line.push(' ');
    }
    let clean_role = normalize_role_token(&node.role);
    let clean_label = plain_label(&node.label, MAX_LABEL_CHARS);
    line.push_str(&format!("[{}] {}", node.id, clean_role));
    if !clean_label.is_empty() {
        line.push_str(&format!(" \"{}\"", escape_quotes(&clean_label)));
    }

    let secure = is_password_node(&node.role, node.flags.secure);
    let hide_value = secure
        || node.flags.sensitive
        || is_sensitive_input_field(&node.role, &node.label, node.flags.settable)
        || is_sensitive_input_field(&node.role, &clean_label, node.flags.settable);
    if hide_value {
        line.push_str(" = \"[redacted]\"");
    } else if let Some(val) = &node.value {
        let clean_val = plain_label(val, MAX_VALUE_CHARS);
        if !clean_val.is_empty() && clean_val != clean_label {
            line.push_str(&format!(" = \"{}\"", escape_quotes(&clean_val)));
        }
        if let Some(total) = node.value_total_chars
            && total > val.chars().count()
        {
            line.push_str(&format!(" [value truncated: {total} chars; query to inspect more]"));
        }
    }

    let mut flag_parts: Vec<&'static str> = Vec::new();
    if !node.flags.enabled {
        flag_parts.push("disabled");
    }
    if node.flags.focused {
        flag_parts.push("focused");
    }
    if node.flags.selected {
        flag_parts.push("selected");
    }
    if node.flags.settable {
        flag_parts.push("settable");
    }
    if let Some(checked) = node.flags.checked {
        flag_parts.push(if checked { "checked" } else { "unchecked" });
    }
    if secure {
        flag_parts.push("secure");
    }
    if node.flags.scrollable {
        flag_parts.push("scrollable");
    }
    if let Some(expanded) = node.flags.expanded {
        flag_parts.push(if expanded { "expanded" } else { "collapsed" });
    }
    if node.flags.busy {
        flag_parts.push("busy");
    }
    if !flag_parts.is_empty() {
        line.push_str(&format!(" ({})", flag_parts.join(", ")));
    }

    let clean_shortcut = node.shortcut.as_deref().map(|sc| plain_label(sc, 32)).filter(|sc| !sc.is_empty());
    if let Some(clean_sc) = &clean_shortcut {
        line.push_str(&format!(" Shortcut {clean_sc}"));
    }
    let menu_blocked = blocked_menu_item_reason(&node.role, &node.label, clean_shortcut.as_deref()).is_some()
        || blocked_menu_item_reason(&node.role, &clean_label, clean_shortcut.as_deref()).is_some();
    if node.flags.enabled && !hide_value && !menu_blocked {
        let sanitized = advertised_secondary_actions(&node.secondary_actions);
        if !sanitized.is_empty() {
            line.push_str(&format!(" Secondary Actions: {}", sanitized.join(", ")));
        }
    }

    line
}

/// Clamp requested output budget to safe desktop bounds (1 KiB .. 64 KiB).
#[must_use]
pub fn resolve_char_budget(whole: bool, requested: Option<usize>) -> usize {
    let default_budget = if whole { WHOLE_TREE_CHAR_BUDGET } else { DEFAULT_TREE_CHAR_BUDGET };
    requested.unwrap_or(default_budget).clamp(1024, WHOLE_TREE_CHAR_BUDGET)
}

/// Render an `AxTree` to compact markdown under a hard byte/char budget.
#[must_use]
pub fn render_tree(tree: &AxTree, max_chars: usize) -> RenderedTree {
    let total_nodes = tree.nodes.len();
    if total_nodes == 0 {
        return RenderedTree {
            markdown: tree.incomplete_reason.clone().unwrap_or_else(|| EMPTY_TREE_NOTICE.to_string()),
            lines: Vec::new(),
            line_by_id: HashMap::new(),
            root_children: Vec::new(),
            focused_id: None,
            total_nodes: 0,
            shown_nodes: 0,
            truncated: false,
            traversal_complete: tree.traversal_complete,
        };
    }

    // Reserve headroom for footer notices (`\nFocused UI element: [u32]` + `\n` + incomplete notice)
    // so final markdown NEVER exceeds `max_chars` even when the first node line is oversized.
    let footer_reserve = TREE_INCOMPLETE_NOTICE.len() + 48;
    let body_budget = max_chars.saturating_sub(footer_reserve);

    let mut markdown = String::with_capacity(body_budget.min(16_384));
    let mut lines = Vec::with_capacity(total_nodes);
    let mut line_by_id = HashMap::with_capacity(total_nodes);
    let mut root_children = Vec::new();
    let mut truncated = false;

    let per_node_cap = (body_budget / 2).max(512).min(body_budget);
    for node in &tree.nodes {
        let mut formatted = format_node_line(node);
        if formatted.len() > per_node_cap && per_node_cap > 0 {
            formatted = truncate_utf8_bytes(&formatted, per_node_cap).to_string();
        }
        let needed = formatted.len() + usize::from(!markdown.is_empty());
        if markdown.len() + needed > body_budget {
            if markdown.is_empty() && body_budget > 0 {
                formatted = truncate_utf8_bytes(&formatted, body_budget).to_string();
                markdown.push_str(&formatted);
                if node.parent_id.is_none() {
                    root_children.push(node.id);
                }
                let idx = lines.len();
                line_by_id.insert(node.id, idx);
                lines.push(RenderedLine {
                    id: node.id,
                    parent_id: node.parent_id,
                    depth: node.depth,
                    text: formatted,
                    children: node.children.clone(),
                });
            }
            truncated = true;
            break;
        }
        if !markdown.is_empty() {
            markdown.push('\n');
        }
        markdown.push_str(&formatted);
        if node.parent_id.is_none() {
            root_children.push(node.id);
        }
        let idx = lines.len();
        line_by_id.insert(node.id, idx);
        lines.push(RenderedLine {
            id: node.id,
            parent_id: node.parent_id,
            depth: node.depth,
            text: formatted,
            children: node.children.clone(),
        });
    }

    if let Some(focused_id) = tree.focused_id {
        markdown.push_str(&format!("\nFocused UI element: [{focused_id}]"));
    }

    if truncated || !tree.traversal_complete {
        markdown.push('\n');
        markdown.push_str(TREE_INCOMPLETE_NOTICE);
    }

    let shown_nodes = lines.len();
    RenderedTree {
        markdown,
        lines,
        line_by_id,
        root_children,
        focused_id: tree.focused_id,
        total_nodes,
        shown_nodes,
        truncated,
        traversal_complete: tree.traversal_complete && !truncated,
    }
}

/// Project an `AxTree` around `query`: keeps matching lines, all ancestors, and up to 8 descendants.
#[must_use]
pub fn project_query(tree: &AxTree, query: &str, max_chars: usize) -> QueryProjection {
    let total_nodes = tree.nodes.len();
    let trimmed = query.trim();
    if total_nodes == 0 || trimmed.is_empty() {
        let rendered = render_tree(tree, max_chars);
        return QueryProjection {
            markdown: rendered.markdown,
            matched_nodes: 0,
            shown_nodes: rendered.shown_nodes,
            total_nodes,
            truncated: rendered.truncated,
        };
    }

    let q_lower = trimmed.to_ascii_lowercase();
    let q_no_ax = q_lower
        .split_whitespace()
        .map(|tok| tok.strip_prefix("ax").filter(|rest| rest.len() >= 3).unwrap_or(tok))
        .collect::<Vec<_>>()
        .join(" ");
    let formatted_lines: Vec<String> = tree.nodes.iter().map(format_node_line).collect();
    let index_by_id: HashMap<u32, usize> = tree.nodes.iter().enumerate().map(|(idx, node)| (node.id, idx)).collect();

    // Pass 1: exact case-insensitive substring match (also tolerating macOS `AX` role prefixes
    // such as `AXTextField` against normalized `textfield` rendered lines).
    let mut matched: Vec<usize> = formatted_lines
        .iter()
        .enumerate()
        .filter_map(|(idx, line)| {
            let lower = line.to_ascii_lowercase();
            if lower.contains(&q_lower) || (q_no_ax != q_lower && lower.contains(&q_no_ax)) {
                Some(idx)
            } else {
                None
            }
        })
        .collect();

    // Pass 2: fallback to matching any query word of >= 3 characters.
    if matched.is_empty() {
        let words: Vec<String> = q_no_ax
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.chars().count() >= 3)
            .map(ToString::to_string)
            .collect();
        if !words.is_empty() {
            matched = formatted_lines
                .iter()
                .enumerate()
                .filter_map(|(idx, line)| {
                    let lower = line.to_ascii_lowercase();
                    if words.iter().any(|w| lower.contains(w)) { Some(idx) } else { None }
                })
                .collect();
        }
    }

    let matched_count = matched.len();
    if matched_count == 0 {
        return QueryProjection {
            markdown: format!("Query \"{trimmed}\": 0 matching node lines; 0 of {total_nodes} observed nodes shown"),
            matched_nodes: 0,
            shown_nodes: 0,
            total_nodes,
            truncated: false,
        };
    }

    let mut include_ids: HashSet<u32> = HashSet::new();
    for &idx in &matched {
        let node = &tree.nodes[idx];
        include_ids.insert(node.id);

        // Include all ancestors up to the root.
        let mut cursor = node.parent_id;
        let mut guard = 0usize;
        while let Some(pid) = cursor {
            guard += 1;
            if guard > 128 || !include_ids.insert(pid) {
                break;
            }
            cursor = index_by_id.get(&pid).and_then(|&p_idx| tree.nodes[p_idx].parent_id);
        }

        // Include up to MAX_QUERY_DESCENDANTS (8) descendants in BFS/preorder sequence.
        let mut desc_added = 0usize;
        let mut stack: Vec<u32> = node.children.iter().rev().copied().collect();
        while let Some(child_id) = stack.pop() {
            if desc_added >= MAX_QUERY_DESCENDANTS {
                break;
            }
            include_ids.insert(child_id);
            desc_added += 1;
            if let Some(&c_idx) = index_by_id.get(&child_id) {
                for &grandchild in tree.nodes[c_idx].children.iter().rev() {
                    stack.push(grandchild);
                }
            }
        }
    }

    let display_query = plain_label(trimmed, 80);
    let max_header = format!(
        "Query \"{display_query}\": {matched_count} matching node lines; {total_nodes} of {total_nodes} observed nodes shown"
    );
    let overhead = max_header.len() + TREE_INCOMPLETE_NOTICE.len() + 2;
    let body_budget = max_chars.saturating_sub(overhead);
    let per_node_cap = (body_budget / 2).max(512).min(body_budget);
    let mut body = String::new();
    let mut shown_nodes = 0usize;
    let mut truncated = false;
    for (idx, node) in tree.nodes.iter().enumerate() {
        if !include_ids.contains(&node.id) {
            continue;
        }
        let line = if formatted_lines[idx].len() > per_node_cap && per_node_cap > 0 {
            truncate_utf8_bytes(&formatted_lines[idx], per_node_cap)
        } else {
            formatted_lines[idx].as_str()
        };
        let needed = line.len() + usize::from(!body.is_empty());
        if body.len() + needed > body_budget {
            if body.is_empty() && body_budget > 0 {
                body.push_str(truncate_utf8_bytes(line, body_budget));
                shown_nodes += 1;
            }
            truncated = true;
            break;
        }
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(line);
        shown_nodes += 1;
    }

    let mut out = format!(
        "Query \"{display_query}\": {matched_count} matching node lines; {shown_nodes} of {total_nodes} observed nodes shown"
    );
    if !body.is_empty() {
        out.push('\n');
        out.push_str(&body);
    }
    if truncated || !tree.traversal_complete {
        out.push('\n');
        out.push_str(TREE_INCOMPLETE_NOTICE);
    }

    QueryProjection { markdown: out, matched_nodes: matched_count, shown_nodes, total_nodes, truncated }
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn normalize_role_token(role: &str) -> String {
    let clean = plain_label(role, MAX_ROLE_CHARS);
    let stripped = clean.strip_prefix("AX").or_else(|| clean.strip_prefix("ax")).unwrap_or(&clean).trim();
    if stripped.is_empty() {
        "unknown".to_string()
    } else {
        stripped
            .chars()
            .map(|c| if c.is_whitespace() { '_' } else { c.to_ascii_lowercase() })
            .take(MAX_ROLE_CHARS)
            .collect()
    }
}

fn escape_quotes(input: &str) -> String {
    input.replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editable_rich_text_paragraphs_and_cells_advertise_type_only_when_settable() {
        let make = |role: &str, settable: bool| AxNode {
            id: 1,
            parent_id: None,
            depth: 0,
            role: role.to_string(),
            label: String::new(),
            value: None,
            value_total_chars: None,
            bounds: None,
            flags: AxFlags { enabled: true, settable, ..AxFlags::default() },
            shortcut: None,
            secondary_actions: Vec::new(),
            children: Vec::new(),
        };
        assert!(node_verbs(&make("paragraph", true), false, &[]).iter().any(|v| v == "type"));
        assert!(!node_verbs(&make("paragraph", false), false, &[]).iter().any(|v| v == "type"));
        assert!(node_verbs(&make("table cell", true), false, &[]).iter().any(|v| v == "type"));
        assert!(!node_verbs(&make("table cell", false), false, &[]).iter().any(|v| v == "type"));
    }
}
