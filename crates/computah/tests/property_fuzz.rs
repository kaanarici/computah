//! Deterministic property-based & randomized fuzz tests for pure security and core invariants.
//!
//! Covers thousands of adversarial inputs without external dependencies so every CI run on
//! macOS, Windows, and Linux exercises edge cases across range collapsing, AX diffing,
//! key-chord normalization & bypass resistance, and BiDi/invisible-char stripping.

use std::collections::BTreeSet;

use computah::policy::{
    PlatformOs, blocked_app_reason, is_clipboard_key_chord_for_platform, normalize_key_chord, plain_label,
    refused_key_chord_for_platform, refused_key_chord_in_mode_for_platform,
};
use computah::{AxFlags, AxNode, AxTree, project_query, render_tree};
use computah::{DeliveryMode, Rect, RootKind, TreeOutputMode};
use computah::{diff_trees, format_changed_line, format_id_ranges};

/// Fast deterministic SplitMix64 PRNG so every fuzz failure is 100% reproducible.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn usize(&mut self, bound: usize) -> usize {
        if bound == 0 { 0 } else { (self.next_u64() as usize) % bound }
    }

    fn bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }
}

fn parse_ranges(rendered: &str) -> Vec<(u32, u32)> {
    if rendered.is_empty() {
        return Vec::new();
    }
    rendered
        .split(", ")
        .map(|part| {
            if let Some((a, b)) = part.split_once('-') {
                let (Ok(start), Ok(end)) = (a.parse::<u32>(), b.parse::<u32>()) else {
                    panic!("invalid range part: {part:?}");
                };
                (start, end)
            } else {
                let Ok(v) = part.parse::<u32>() else {
                    panic!("invalid single id: {part:?}");
                };
                (v, v)
            }
        })
        .collect()
}

#[test]
fn fuzz_format_id_ranges_roundtrip_and_maximality() {
    let mut rng = Rng(0xC0DE_5AFE_0001);
    for trial in 0..3_000 {
        let len = rng.usize(40);
        let mut ids = Vec::with_capacity(len);
        // Mix small clustered IDs, medium gaps, duplicates, and u32::MAX boundary values.
        let mode = trial % 4;
        for _ in 0..len {
            let v = match mode {
                0 => (rng.next_u64() % 25) as u32,
                1 => u32::MAX - (rng.next_u64() % 12) as u32,
                2 => {
                    if rng.bool() {
                        0
                    } else {
                        u32::MAX
                    }
                }
                _ => (rng.next_u64() % 500) as u32,
            };
            ids.push(v);
        }
        ids.sort_unstable();

        let rendered = format_id_ranges(&ids);
        let ranges = parse_ranges(&rendered);

        // 1. Every range is well-formed (start <= end) and adjacent ranges have strict gap >= 2.
        for (idx, &(start, end)) in ranges.iter().enumerate() {
            assert!(start <= end, "malformed range {start}-{end} for {ids:?}");
            if let Some(&(next_start, _)) = ranges.get(idx + 1) {
                assert!(
                    u64::from(end) + 1 < u64::from(next_start),
                    "ranges not maximal/ascending: ({start},{end}) followed by {next_start} for {ids:?}"
                );
            }
        }

        // 2. Expanded set of IDs equals exact deduplicated input set.
        let expected: BTreeSet<u32> = ids.iter().copied().collect();
        let mut expanded = BTreeSet::new();
        for (start, end) in ranges {
            for v in start..=end {
                expanded.insert(v);
            }
        }
        assert_eq!(expanded, expected, "range expansion mismatch for rendered={rendered:?}");
    }
}

#[test]
fn fuzz_key_chord_normalization_idempotence_and_bypass_resistance() {
    let mut rng = Rng(0xC0DE_5AFE_0002);
    let mod_aliases = [
        ("ctrl", &["ctrl", "Control", "CONTROL_L", "control_r", "  Ctrl  "][..]),
        ("alt", &["alt", "Option", "ALT_L", "alt_r", " option "][..]),
        ("shift", &["shift", "SHIFT_L", "Shift_R", "  shift  "][..]),
        ("cmd", &["cmd", "Command", "META", "super", "Super_L", "Super_R", "Win"][..]),
    ];

    // 1. Blocked chords must NEVER be bypassed by modifier reordering, aliasing, casing, or whitespace.
    let blocked_specs: &[(PlatformOs, &[usize], &[&str])] = &[
        (PlatformOs::MacOs, &[3], &["tab", "Tab", "space", " "]),
        (PlatformOs::MacOs, &[0, 3], &["q", "Q", "power"]),
        (PlatformOs::MacOs, &[0, 1], &["delete", "Del", "DELETE"]),
        (PlatformOs::MacOs, &[2, 3], &["backspace", "delete", "Del"]),
        (PlatformOs::Windows, &[3], &["l", "L", "r", "d", "x"]),
        (PlatformOs::Windows, &[1], &["tab", "Tab"]),
        (PlatformOs::Windows, &[0, 2], &["escape", "Esc"]),
        (PlatformOs::Windows, &[0, 1], &["delete", "Del"]),
        (PlatformOs::Linux, &[3], &["l", "L"]),
        (PlatformOs::Linux, &[1], &["tab", "Tab"]),
        (PlatformOs::Linux, &[0, 1], &["delete", "backspace", "l"]),
    ];
    for _ in 0..2_000 {
        let (platform, mod_idxs, keys) = blocked_specs[rng.usize(blocked_specs.len())];
        let mut chosen: Vec<&str> = mod_idxs
            .iter()
            .map(|&mi| {
                let pool = mod_aliases[mi].1;
                pool[rng.usize(pool.len())]
            })
            .collect();
        // Occasionally duplicate a modifier alias and shuffle order.
        if rng.bool() && !chosen.is_empty() {
            chosen.push(chosen[0]);
        }
        for i in (1..chosen.len()).rev() {
            let j = rng.usize(i + 1);
            chosen.swap(i, j);
        }
        let key = keys[rng.usize(keys.len())];
        if key == " " {
            continue;
        }
        let raw = format!("{}+{key}", chosen.join("+"));
        assert!(
            refused_key_chord_for_platform(&raw, platform).is_some(),
            "bypassed global blocked chord with alias permutation on {platform:?}: {raw:?}"
        );
        assert!(
            refused_key_chord_in_mode_for_platform(&raw, DeliveryMode::Foreground, platform).is_some(),
            "bypassed foreground blocked chord on {platform:?}: {raw:?}"
        );
        assert!(
            refused_key_chord_in_mode_for_platform(&raw, DeliveryMode::Background, platform).is_some(),
            "bypassed background blocked chord on {platform:?}: {raw:?}"
        );
    }

    // 2. Clipboard chords must NEVER be bypassed by aliases on macOS (cmd) or Windows/Linux (cmd+ctrl).
    for _ in 0..1_500 {
        let key = ["c", "C", "x", "X", "v", "V"][rng.usize(6)];
        let cmd_alias = mod_aliases[3].1[rng.usize(mod_aliases[3].1.len())];
        let ctrl_alias = mod_aliases[0].1[rng.usize(mod_aliases[0].1.len())];
        let extra = if rng.bool() {
            format!("{}+", mod_aliases[2].1[rng.usize(mod_aliases[2].1.len())])
        } else {
            String::new()
        };
        let cmd_chord = format!("{extra}{cmd_alias}+{key}");
        assert!(is_clipboard_key_chord_for_platform(&cmd_chord, true), "macOS missed {cmd_chord:?}");
        assert!(
            !is_clipboard_key_chord_for_platform(&cmd_chord, false),
            "win/linux should not treat {cmd_chord:?} as clipboard"
        );

        let ctrl_chord = format!("{extra}{ctrl_alias}+{key}");
        assert!(is_clipboard_key_chord_for_platform(&ctrl_chord, false), "win/linux missed {ctrl_chord:?}");

        // Idempotence of normalize_key_chord
        let Ok(norm1) = normalize_key_chord(&cmd_chord) else {
            panic!("expected valid chord: {cmd_chord:?}");
        };
        let Ok(norm2) = normalize_key_chord(&norm1) else {
            panic!("expected idempotent chord: {norm1:?}");
        };
        assert_eq!(norm1, norm2);
    }
}

#[test]
fn fuzz_plain_label_strips_bidi_and_invisible_spoofing() {
    let mut rng = Rng(0xC0DE_5AFE_0003);
    let poisons = [
        '\u{0000}',
        '\u{0007}',
        '\u{001B}',
        '\u{007F}',
        '\u{0085}',
        '\u{00AD}',
        '\u{034F}',
        '\u{061C}',
        '\u{200B}',
        '\u{200C}',
        '\u{200D}',
        '\u{200E}',
        '\u{200F}',
        '\u{202A}',
        '\u{202E}',
        '\u{2060}',
        '\u{FEFF}',
        '\u{E0001}',
        '\u{E0041}',
        '\u{E007F}',
    ];
    let normal = ['a', 'Z', '0', ' ', '\t', '\n', 'é', '🚀', '中', '-', '_'];

    for _ in 0..2_000 {
        let len = rng.usize(120);
        let mut s = String::new();
        for _ in 0..len {
            if rng.bool() {
                s.push(poisons[rng.usize(poisons.len())]);
            } else {
                s.push(normal[rng.usize(normal.len())]);
            }
        }
        let max_chars = rng.usize(40);
        let clean = plain_label(&s, max_chars);
        assert!(clean.chars().count() <= max_chars, "exceeded max_chars={max_chars}: {clean:?}");
        assert_eq!(clean, clean.trim(), "leading/trailing whitespace leaked: {clean:?}");
        assert!(!clean.contains("  "), "uncollapsed double space leaked: {clean:?}");
        for ch in clean.chars() {
            assert!(!poisons.contains(&ch), "stripped spoof char U+{:04X} leaked into {clean:?}", ch as u32);
        }
    }
}

#[test]
fn fuzz_blocked_apps_exe_and_case_bypass_resistance() {
    let mut rng = Rng(0xC0DE_5AFE_0004);
    let sensitive = [
        "1password",
        "bitwarden",
        "keepassxc",
        "keychainaccess",
        "com.apple.keychainaccess",
        "securityagent",
        "consent",
        "credentialuibroker",
        "logonui",
        "lockapp",
        "gnome-keyring",
        "computah",
    ];
    for _ in 0..1_000 {
        let base = sensitive[rng.usize(sensitive.len())];
        let mut mutated: String =
            base.chars().map(|c| if rng.bool() { c.to_ascii_uppercase() } else { c.to_ascii_lowercase() }).collect();
        if rng.bool() {
            mutated.push_str(if rng.bool() { ".exe" } else { ".EXE" });
        }
        if rng.bool() {
            let pid = 1 + rng.usize(65_000);
            mutated.push_str(&format!("#{pid}"));
        }
        if rng.bool() {
            mutated = format!("  {mutated}  ");
        }
        assert!(blocked_app_reason(&mutated).is_some(), "blocked app bypassed with mutation {mutated:?}");
    }
}

#[test]
fn fuzz_diff_trees_size_and_unicode_invariants() {
    let mut rng = Rng(0xC0DE_5AFE_0005);
    let chunks = ["alpha ", "beta ", "🚀 ", "café ", "日本語 ", "12345 ", "unchanged_block_text_"];

    let make_tree = |rng: &mut Rng, count: usize| -> AxTree {
        let mut nodes = Vec::with_capacity(count);
        for i in 0..count {
            let id = (i + 1) as u32;
            let mut label = String::new();
            let parts = 1 + rng.usize(18);
            for _ in 0..parts {
                label.push_str(chunks[rng.usize(chunks.len())]);
            }
            nodes.push(AxNode {
                id,
                parent_id: None,
                depth: 0,
                role: "button".to_string(),
                label,
                value: None,
                value_total_chars: None,
                bounds: Some(Rect { x: 10.0, y: (i * 20) as f64, width: 100.0, height: 18.0 }),
                flags: AxFlags { enabled: true, ..Default::default() },
                shortcut: None,
                secondary_actions: Vec::new(),
                children: Vec::new(),
            });
        }
        AxTree {
            root_kind: RootKind::Window,
            window_id: 1,
            title: "Fuzz".to_string(),
            bounds: Rect { x: 0.0, y: 0.0, width: 800.0, height: 600.0 },
            nodes,
            focused_id: Some(1),
            traversal_complete: true,
            incomplete_reason: None,
        }
    };

    for _ in 0..250 {
        let n1 = 1 + rng.usize(12);
        let n2 = 1 + rng.usize(12);
        let t1 = render_tree(&make_tree(&mut rng, n1), 32_768);
        let t2 = render_tree(&make_tree(&mut rng, n2), 32_768);

        // Self-diff must always be Unchanged.
        let same = diff_trees(&t1, &t1);
        assert_eq!(same.mode, TreeOutputMode::Unchanged);

        // Diff between arbitrary trees must NEVER emit Diff mode >= full_bytes.
        let out = diff_trees(&t1, &t2);
        match out.mode {
            TreeOutputMode::Diff => assert!(out.text.len() < t2.markdown.len(), "Diff was not shorter than full"),
            TreeOutputMode::FullFallback => assert_eq!(out.text, t2.markdown),
            TreeOutputMode::Unchanged => {}
            TreeOutputMode::Full | TreeOutputMode::QueryProjection => {
                panic!("diff_trees should not emit {:?}", out.mode)
            }
        }

        // format_changed_line must never exceed `~ ` + full line length and must preserve `[id] ` prefix.
        if let (Some(l1), Some(l2)) = (t1.lines.first(), t2.lines.first()) {
            let formatted = format_changed_line(&l1.text, &l2.text);
            assert!(formatted.starts_with("~ [1] "), "lost [1] header in {formatted:?}");
            assert!(formatted.len() <= l2.text.len() + 2, "excerpt grew longer than full line");
        }
    }
}

#[test]
fn fuzz_project_query_preserves_matching_refs_and_respects_budget() {
    let mut rng = Rng(0xC0DE_5AFE_0006);
    let words = ["Controls", "Reconciliation", "Save", "Cancel", "Design", "Amount", "Item", "Footer"];
    let roles = ["AXButton", "AXRadioButton", "AXTextField", "AXStaticText"];
    for _ in 0..300 {
        let count = 2 + rng.usize(40);
        let mut nodes = Vec::with_capacity(count);
        for i in 0..count {
            let id = (i + 1) as u32;
            let parent_id = if i == 0 { None } else { Some(1 + (rng.usize(i)) as u32) };
            let depth = if parent_id.is_none() { 0 } else { 1 + rng.usize(4) };
            let secure = rng.usize(12) == 0;
            let label = format!("{} {}", words[rng.usize(words.len())], i);
            let value = if secure {
                Some(format!("unique-secret-node-{id}"))
            } else if rng.bool() {
                Some(format!("val-{}", words[rng.usize(words.len())]))
            } else {
                None
            };
            nodes.push(AxNode {
                id,
                parent_id,
                depth,
                role: roles[rng.usize(roles.len())].to_string(),
                label,
                value,
                value_total_chars: None,
                bounds: Some(Rect { x: 0.0, y: (i * 20) as f64, width: 120.0, height: 20.0 }),
                flags: AxFlags { enabled: true, secure, ..Default::default() },
                shortcut: None,
                secondary_actions: Vec::new(),
                children: Vec::new(),
            });
        }
        let tree = AxTree {
            root_kind: RootKind::Window,
            window_id: 9,
            title: "QueryFuzz".to_string(),
            bounds: Rect { x: 0.0, y: 0.0, width: 900.0, height: 600.0 },
            nodes,
            focused_id: Some(1),
            traversal_complete: true,
            incomplete_reason: None,
        };
        let query = words[rng.usize(words.len())];
        let max_chars = 800 + rng.usize(4000);
        let proj = project_query(&tree, query, max_chars);
        // 1. Non-truncated projection must include every node whose label or non-secure value matches `query`.
        if !proj.truncated {
            for n in &tree.nodes {
                let in_label = n.label.to_ascii_lowercase().contains(&query.to_ascii_lowercase());
                let in_val = !n.flags.secure
                    && n.value.as_deref().is_some_and(|v| v.to_ascii_lowercase().contains(&query.to_ascii_lowercase()));
                if in_label || in_val {
                    let needle = format!("[{}]", n.id);
                    assert!(proj.markdown.contains(&needle), "query={query:?} missed {needle} in:\n{}", proj.markdown);
                }
            }
        }
        // 2. Secure values must never appear in projected markdown.
        for n in &tree.nodes {
            if n.flags.secure && let Some(v) = &n.value {
                assert!(!proj.markdown.contains(v.as_str()), "secure value {v:?} leaked in query projection");
            }
        }
        assert!(proj.shown_nodes <= tree.nodes.len());
        // 3. Rendered query projection stays bounded relative to `max_chars` (header/notice overhead allowed).
        assert!(
            proj.markdown.chars().count() <= max_chars + 512,
            "query projection exceeded max_chars={max_chars}: len={}",
            proj.markdown.chars().count()
        );
    }
}
