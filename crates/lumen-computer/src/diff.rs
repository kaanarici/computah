use std::collections::{HashMap, HashSet};

use crate::protocol::TreeOutputMode;
use crate::tree::{RenderedLine, RenderedTree};

/// Number of unchanged context characters kept on each side of a changed span.
pub const DIFF_CONTEXT_CHARS: usize = 60;
pub const NO_CHANGES_NOTICE: &str = "No changes in the accessibility tree.";

/// Quantitative metrics returned alongside every diff computation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffStats {
    pub full_bytes: usize,
    pub output_bytes: usize,
    pub changed_lines: usize,
    pub added_lines: usize,
    pub removed_ids: usize,
    pub reordered_ancestors: usize,
}

impl DiffStats {
    /// Percentage reduction vs full markdown (`0.0..=100.0`).
    #[must_use]
    pub fn byte_reduction_pct(&self) -> f64 {
        if self.full_bytes == 0 || self.output_bytes >= self.full_bytes {
            return 0.0;
        }
        let saved = self.full_bytes.saturating_sub(self.output_bytes) as f64;
        (saved / self.full_bytes as f64) * 100.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffOutput {
    pub mode: TreeOutputMode,
    pub text: String,
    pub stats: DiffStats,
}

/// Compute an id-keyed diff between `previous` and `current` rendered trees.
///
/// Format:
/// - `~ <line or ±60-char changed span excerpt>` for modified nodes
/// - `+ <line>` for added nodes
/// - `Removed IDs: 3-7, 12` for collapsed removed element ID ranges
/// - `Reordered: [ancestor] now holds, in this order: [5], [2], [9]` when retained children reorder
/// - Falls back automatically to the full tree if the diff is not strictly shorter.
#[must_use]
pub fn diff_trees(previous: &RenderedTree, current: &RenderedTree) -> DiffOutput {
    let full_bytes = current.markdown.len();

    let prev_map: HashMap<u32, &RenderedLine> = previous.lines.iter().map(|line| (line.id, line)).collect();
    let curr_ids: HashSet<u32> = current.lines.iter().map(|line| line.id).collect();

    let mut diff_lines: Vec<String> = Vec::new();
    let mut changed_lines = 0usize;
    let mut added_lines = 0usize;

    for curr_line in &current.lines {
        match prev_map.get(&curr_line.id) {
            Some(prev_line) => {
                if prev_line.text != curr_line.text {
                    changed_lines += 1;
                    diff_lines.push(format_changed_line(&prev_line.text, &curr_line.text));
                }
            }
            None => {
                added_lines += 1;
                diff_lines.push(format!("+ {}", curr_line.text));
            }
        }
    }

    // Removed IDs sorted & collapsed into compact ranges.
    let mut removed: Vec<u32> =
        previous.lines.iter().filter_map(|line| (!curr_ids.contains(&line.id)).then_some(line.id)).collect();
    removed.sort_unstable();
    let removed_count = removed.len();

    // Detect reordered sibling lists under root and under every retained ancestor.
    let mut reorder_notes: Vec<String> = Vec::new();
    if let Some(note) = check_reordered_children(None, &previous.root_children, &current.root_children, &curr_ids) {
        reorder_notes.push(note);
    }
    for curr_line in &current.lines {
        if let Some(prev_line) = prev_map.get(&curr_line.id)
            && let Some(note) =
                check_reordered_children(Some(curr_line.id), &prev_line.children, &curr_line.children, &curr_ids)
        {
            reorder_notes.push(note);
        }
    }
    let reordered_ancestors = reorder_notes.len();

    let focus_changed = previous.focused_id != current.focused_id;
    let truncation_changed =
        previous.truncated != current.truncated || previous.traversal_complete != current.traversal_complete;

    if changed_lines == 0
        && added_lines == 0
        && removed_count == 0
        && reordered_ancestors == 0
        && !focus_changed
        && !truncation_changed
    {
        return DiffOutput {
            mode: TreeOutputMode::Unchanged,
            text: NO_CHANGES_NOTICE.to_string(),
            stats: DiffStats {
                full_bytes,
                output_bytes: NO_CHANGES_NOTICE.len(),
                changed_lines: 0,
                added_lines: 0,
                removed_ids: 0,
                reordered_ancestors: 0,
            },
        };
    }

    let mut out = String::from("Accessibility changes (~ changed, + added):");
    for line in &diff_lines {
        out.push('\n');
        out.push_str(line);
    }
    if !removed.is_empty() {
        out.push_str("\nRemoved IDs: ");
        out.push_str(&format_id_ranges(&removed));
    }
    for note in &reorder_notes {
        out.push('\n');
        out.push_str(note);
    }
    if focus_changed {
        match current.focused_id {
            Some(fid) => out.push_str(&format!("\nFocused UI element: [{fid}]")),
            None => out.push_str("\nFocused UI element: none"),
        }
    }
    if !current.traversal_complete || current.truncated {
        out.push('\n');
        out.push_str(crate::tree::TREE_INCOMPLETE_NOTICE);
    }

    // Automatic full-tree fallback whenever the diff is not strictly shorter.
    if out.len() >= full_bytes {
        return DiffOutput {
            mode: TreeOutputMode::FullFallback,
            text: current.markdown.clone(),
            stats: DiffStats {
                full_bytes,
                output_bytes: full_bytes,
                changed_lines,
                added_lines,
                removed_ids: removed_count,
                reordered_ancestors,
            },
        };
    }

    let output_bytes = out.len();
    DiffOutput {
        mode: TreeOutputMode::Diff,
        text: out,
        stats: DiffStats {
            full_bytes,
            output_bytes,
            changed_lines,
            added_lines,
            removed_ids: removed_count,
            reordered_ancestors,
        },
    }
}

/// Format a changed line, collapsing long unchanged spans outside a `±60`-char context window.
#[must_use]
pub fn format_changed_line(old_line: &str, new_line: &str) -> String {
    let old_chars: Vec<char> = old_line.chars().collect();
    let new_chars: Vec<char> = new_line.chars().collect();

    // Common prefix length in chars.
    let mut prefix = 0usize;
    let min_len = old_chars.len().min(new_chars.len());
    while prefix < min_len && old_chars[prefix] == new_chars[prefix] {
        prefix += 1;
    }

    // Common suffix length in chars, not overlapping prefix.
    let mut suffix = 0usize;
    while suffix < (min_len - prefix)
        && old_chars[old_chars.len() - 1 - suffix] == new_chars[new_chars.len() - 1 - suffix]
    {
        suffix += 1;
    }

    // Keep the element header prefix (indentation + `[N] role `) intact when collapsing,
    // and only excerpt when unchanged text genuinely saves characters beyond `±60` context.
    let header_end = find_id_prefix_end(&new_chars).min(prefix);
    let collapsible_left = prefix.saturating_sub(header_end);
    let elide_left = collapsible_left > DIFF_CONTEXT_CHARS + 24;
    let elide_right = suffix > DIFF_CONTEXT_CHARS + 24;

    if !elide_left && !elide_right {
        return format!("~ {new_line}");
    }

    let mut excerpt = String::from("~ ");
    if elide_left {
        let keep_start = prefix - DIFF_CONTEXT_CHARS;
        let skipped = keep_start - header_end;
        excerpt.extend(&new_chars[..header_end]);
        excerpt.push_str(&format!("…[{skipped} unchanged chars]…"));
        excerpt.extend(&new_chars[keep_start..prefix]);
    } else {
        excerpt.extend(&new_chars[..prefix]);
    }

    let changed_end = new_chars.len() - suffix;
    excerpt.extend(&new_chars[prefix..changed_end]);

    if elide_right {
        let tail_keep_end = changed_end + DIFF_CONTEXT_CHARS;
        let skipped = new_chars.len() - tail_keep_end;
        excerpt.extend(&new_chars[changed_end..tail_keep_end]);
        excerpt.push_str(&format!("…[{skipped} unchanged chars]"));
    } else {
        excerpt.extend(&new_chars[changed_end..]);
    }

    // Safety fallback: never emit an excerpt longer than the full line.
    if excerpt.len() >= new_line.len() + 2 {
        return format!("~ {new_line}");
    }
    excerpt
}

/// Find end of leading whitespace + `[id] ` so excerpts always preserve element identity.
fn find_id_prefix_end(chars: &[char]) -> usize {
    let mut i = 0usize;
    while i < chars.len() && chars[i] == ' ' {
        i += 1;
    }
    if i < chars.len() && chars[i] == '[' {
        while i < chars.len() && chars[i] != ']' {
            i += 1;
        }
        if i < chars.len() {
            i += 1; // include ']'
        }
        if i < chars.len() && chars[i] == ' ' {
            i += 1;
        }
        return i;
    }
    0
}

/// Collapse sorted removed element IDs into ranges such as `3-7, 12, 15-16`.
#[must_use]
pub fn format_id_ranges(sorted_ids: &[u32]) -> String {
    if sorted_ids.is_empty() {
        return String::new();
    }
    let mut parts: Vec<String> = Vec::new();
    let mut start = sorted_ids[0];
    let mut end = sorted_ids[0];

    for &id in &sorted_ids[1..] {
        if id == end {
            continue;
        }
        if id == end.saturating_add(1) {
            end = id;
        } else {
            parts.push(render_range(start, end));
            start = id;
            end = id;
        }
    }
    parts.push(render_range(start, end));
    parts.join(", ")
}

fn render_range(start: u32, end: u32) -> String {
    if start == end { start.to_string() } else { format!("{start}-{end}") }
}

fn check_reordered_children(
    ancestor_id: Option<u32>,
    prev_children: &[u32],
    curr_children: &[u32],
    curr_ids: &HashSet<u32>,
) -> Option<String> {
    if prev_children.len() < 2 || curr_children.len() < 2 {
        return None;
    }
    let curr_set: HashSet<u32> = curr_children.iter().copied().collect();
    let prev_retained: Vec<u32> =
        prev_children.iter().copied().filter(|id| curr_set.contains(id) && curr_ids.contains(id)).collect();
    if prev_retained.len() < 2 {
        return None;
    }
    let prev_retained_set: HashSet<u32> = prev_retained.iter().copied().collect();
    let curr_retained: Vec<u32> = curr_children.iter().copied().filter(|id| prev_retained_set.contains(id)).collect();
    if prev_retained == curr_retained {
        return None;
    }
    let order_str: Vec<String> = curr_children.iter().map(|id| format!("[{id}]")).collect();
    let ancestor_label = match ancestor_id {
        Some(id) => format!("[{id}]"),
        None => "root".to_string(),
    };
    Some(format!("Reordered: {ancestor_label} now holds, in this order: {}", order_str.join(", ")))
}
