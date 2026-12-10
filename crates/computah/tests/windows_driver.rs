use std::cell::Cell;
use std::collections::HashSet;

use computah::platform::planner::{
    WgcCaptureDecision, WindowsDispatchPlan, WindowsTargetMeta, plan_windows_action, plan_windows_capture,
};
use computah::{
    ActionEffect, ActionKind, ActionTarget, DeliveryMode, MAX_NDJSON_LINE_BYTES, MouseButton, ReadbackEvidence, Rect,
    RefusalCode, RevocationFence,
};
use computah::policy;
mod receipt {
    pub use computah::{ActionEffect, ReadbackEvidence, RefusalCode};
}

#[path = "../src/platform/windows/contract.rs"]
mod contract;

use contract::{
    BinaryState, CLIPBOARD_TOTAL_BUDGET_BYTES, CURSOR_TOLERANCE_PX, ClipboardFormatKind, CycleGuard,
    HARD_MAX_PERSISTENT_IDS_PER_WINDOW, MAX_PERSISTENT_IDS_PER_WINDOW, MIN_WINDOWS_BUILD, MIN_WINDOWS_OS_VERSION,
    WindowElementIdTable, absolute_axis, chord_to_vk, classify_clipboard_format, cursor_within_tolerance,
    is_disconnected_hresult, is_supported_windows_build, refused_windows_chord, set_binary_state,
};
use computah::platform::png::{PNG_BUDGET, encode_rgb, fit_bgra, rgb_from_bgra};

fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(u32::MAX, |crc, &byte| {
        (0..8).fold(crc ^ u32::from(byte), |x, _| (x >> 1) ^ if x & 1 == 1 { 0xedb8_8320 } else { 0 })
    })
}

fn u32_be(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn validate_png(png: &[u8], width: u32, height: u32) -> Vec<u8> {
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    let mut remaining = &png[8..];
    let mut kinds = Vec::new();
    let mut compressed = Vec::new();
    while !remaining.is_empty() {
        let len = u32_be(&remaining[..4]) as usize;
        let (chunk, tail) = remaining.split_at(len + 12);
        let (kind, data, checksum) = (&chunk[4..8], &chunk[8..8 + len], u32_be(&chunk[8 + len..]));
        kinds.push(kind);
        assert_eq!(checksum, crc32(&chunk[4..8 + len]), "{kind:?} CRC-32");
        match kind {
            b"IHDR" => {
                assert_eq!(len, 13);
                assert_eq!(u32_be(&data[..4]), width);
                assert_eq!(u32_be(&data[4..8]), height);
                assert_eq!(&data[8..], &[8, 2, 0, 0, 0]);
            }
            b"IDAT" => compressed.extend_from_slice(data),
            b"IEND" => {
                assert_eq!(checksum, 0xae42_6082);
                assert_eq!(len, 0);
            }
            _ => unreachable!("unexpected PNG chunk"),
        }
        remaining = tail;
    }
    assert_eq!(kinds, vec![b"IHDR", b"IDAT", b"IEND"]);

    assert_eq!(&compressed[..2], &[0x78, 0x01]);
    assert_eq!(u16::from_be_bytes([compressed[0], compressed[1]]) % 31, 0);
    let (blocks, checksum) = compressed[2..].split_at(compressed.len() - 6);
    let raw = inflate_fixed_block(blocks);
    let modulus = 65521;
    let a = (1 + raw.iter().map(|&v| u64::from(v)).sum::<u64>()) % modulus;
    let b = (raw.len() as u64
        + raw.iter().enumerate().map(|(i, &v)| (raw.len() - i) as u64 * u64::from(v)).sum::<u64>())
        % modulus;
    assert_eq!(u64::from(u32_be(checksum)), b * 65536 + a);

    let row_size = width as usize * 3;
    assert_eq!(raw.len(), (row_size + 1) * height as usize);
    let mut pixels = vec![0u8; row_size * height as usize];
    for (y, row) in raw.chunks_exact(row_size + 1).enumerate() {
        for (x, &residual) in row[1..].iter().enumerate() {
            let at = y * row_size + x;
            let left = if x < 3 { 0 } else { pixels[at - 3] };
            let above = if y == 0 { 0 } else { pixels[at - row_size] };
            let diagonal = if y == 0 || x < 3 { 0 } else { pixels[at - row_size - 3] };
            let predict = match row[0] {
                1 => left,
                4 => {
                    let guess = i16::from(left) + i16::from(above) - i16::from(diagonal);
                    let [a, b, c] = [left, above, diagonal].map(|v| guess.abs_diff(i16::from(v)));
                    if a.min(b).min(c) == a {
                        left
                    } else if b <= c {
                        above
                    } else {
                        diagonal
                    }
                }
                value => panic!("unexpected PNG filter {value}"),
            };
            pixels[at] = residual.wrapping_add(predict);
        }
    }
    pixels
}

fn inflate_fixed_block(data: &[u8]) -> Vec<u8> {
    struct Reader<'a> {
        bytes: &'a [u8],
        offset: usize,
    }
    impl Reader<'_> {
        fn le(&mut self, n: usize) -> usize {
            (0..n).fold(0, |value, i| {
                let bit = (self.bytes[self.offset / 8] >> (self.offset % 8)) & 1;
                self.offset += 1;
                value | (usize::from(bit) << i)
            })
        }

        fn be(&mut self, n: usize) -> usize {
            (0..n).fold(0, |value, _| value * 2 + self.le(1))
        }

        fn symbol(&mut self) -> usize {
            let mut code = self.be(7);
            if code <= 23 {
                return code + 256;
            }
            code = code * 2 + self.le(1);
            match code {
                48..=191 => code - 48,
                192..=199 => code - 192 + 280,
                _ => (code * 2 + self.le(1)) - 400 + 144,
            }
        }
    }

    let mut reader = Reader { bytes: data, offset: 0 };
    assert_eq!(reader.le(3), 0b011, "expected final fixed-Huffman DEFLATE block");
    let mut bytes = Vec::new();
    loop {
        match reader.symbol() {
            byte @ 0..=255 => bytes.push(byte as u8),
            256 => break,
            symbol @ 257..=285 => {
                let code = symbol - 257;
                let len = match code {
                    0..=7 => 3 + code,
                    28 => 258,
                    _ => {
                        let n = code / 4 - 1;
                        3 + ((4 + code % 4) << n) + reader.le(n)
                    }
                };
                let code = reader.be(5);
                assert!(code < 30);
                let distance = if code < 4 {
                    1 + code
                } else {
                    let n = code / 2 - 1;
                    1 + ((2 + code % 2) << n) + reader.le(n)
                };
                for _ in 0..len {
                    bytes.push(bytes[bytes.len() - distance]);
                }
            }
            symbol => panic!("invalid DEFLATE symbol {symbol}"),
        }
    }
    assert_eq!(reader.offset.div_ceil(8), data.len());
    bytes
}

#[test]
fn png_round_trips_rgb_across_deflate_windows() {
    let (width, height) = (257, 129);
    let data = (0..width * height * 3).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    let Some(encoded) = encode_rgb(width, height, &data, PNG_BUDGET) else { panic!("PNG encode failed") };
    assert_eq!(validate_png(&encoded, width, height), data);
    assert!(encode_rgb(0, 1, &[], PNG_BUDGET).is_none());
    assert!(encode_rgb(1, 1, &[0; 2], PNG_BUDGET).is_none());
}

#[test]
fn desktop_png_round_trips_below_wire_budget_at_1440_by_810() {
    let (width, height) = (1440u32, 810u32);
    let rgb = (0..height)
        .flat_map(|y| {
            (0..width).flat_map(move |x| {
                let row = y.saturating_sub(62u32) / 26;
                let glyph = ((x + row * 23) / 7).wrapping_mul(0x9e37_79b1);
                match (x, y) {
                    (_, 0..=31) => [32, 38, 52],
                    (_, 32..=60) => [220, 225, 231],
                    (0..=260, _) if y % 31 < 2 => [208, 215, 222],
                    (0..=260, _) => [231, 236, 243],
                    (_, 720..=809) => [47, 53, 66],
                    (278..=780, _) if y % 26 < 9 && x % 7 < 5 && (glyph >> (y % 26)) & 1 != 0 => [40, 55, 70],
                    (840..=1399, 95..=659) if y % 48 < 2 || x % 86 == 0 => [207, 222, 237],
                    (840..=1399, 95..=659) => [125 + (x / 12) as u8, 165 + (y / 11) as u8, 244],
                    _ => [250, 250, 252],
                }
            })
        })
        .collect::<Vec<_>>();
    let Some(encoded) = encode_rgb(width, height, &rgb, PNG_BUDGET) else { panic!("desktop PNG encode failed") };
    let wire_bytes = "data:image/png;base64,".len() + encoded.len().div_ceil(3) * 4;
    assert!(wire_bytes < MAX_NDJSON_LINE_BYTES / 2, "data URL is {wire_bytes} bytes");
    assert_eq!(validate_png(&encoded, width, height), rgb);
}

#[test]
fn noisy_desktop_downscales_instead_of_overflowing_capture_budget() {
    let size = (1440, 810);
    let mut state = 0x1337_2244u32;
    let bgra = (0..size.0 * size.1)
        .flat_map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state.to_le_bytes()
        })
        .collect::<Vec<_>>();
    let Some((png, w, h)) = fit_bgra(&bgra, size, size, PNG_BUDGET) else { panic!("could not fit capture") };
    assert!(w < size.0 && h < size.1);
    assert!(png.len() <= PNG_BUDGET);
    assert_eq!(Some(validate_png(&png, w, h)), rgb_from_bgra(&bgra, size, (w, h)));
}

#[test]
fn bgra_area_resize_blends_nonintegral_edges_and_ignores_gdi_alpha() {
    let bgra = [0, 20, 255, 0, 150, 50, 0, 17, 0, 200, 90, 55];
    assert_eq!(rgb_from_bgra(&bgra, (3, 1), (3, 1)).as_deref(), Some(&[255, 20, 0, 0, 50, 150, 90, 200, 0][..]));
    let Some(rgb) = rgb_from_bgra(&bgra, (3, 1), (2, 1)) else { panic!("BGRA conversion failed") };
    assert_eq!(rgb, [170, 30, 50, 60, 150, 50]);
    let square = [0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 0, 255, 255, 255, 0];
    assert_eq!(rgb_from_bgra(&square, (2, 2), (1, 1)).as_deref(), Some(&[128, 128, 128][..]));
    let Some(encoded) = encode_rgb(2, 1, &rgb, PNG_BUDGET) else { panic!("PNG encode failed") };
    assert_eq!(validate_png(&encoded, 2, 1), rgb);
    assert!(rgb_from_bgra(&bgra, (3, 1), (6, 1)).is_none());
    assert!(rgb_from_bgra(&bgra, (3, 2), (1, 1)).is_none());
}

#[test]
fn windows_refuses_shell_chords_globally_and_clipboard_chords_in_background() {
    for mode in [DeliveryMode::Foreground, DeliveryMode::Background] {
        for shortcut in [
            "Alt+Tab",
            "Option + Esc",
            "Control+Escape",
            "Shift+Ctrl+Esc",
            "Alt+Space",
            "Ctrl+Alt+Delete",
            "Alt+Ctrl+Del",
            "Cmd+L",
            "Win+R",
            "Command+X",
            "Super+i",
            "Win+D",
            "Win+M",
            "Win+E",
            "Win+V",
        ] {
            assert!(refused_windows_chord(shortcut, mode).is_some(), "{shortcut}");
        }
        assert!(refused_windows_chord("ctrl+s", mode).is_none());
    }
    for shortcut in ["ctrl+c", "ctrl+x", "ctrl+v", "Shift + Ctrl + V", "ctrl+insert", "shift+insert", "shift+del"] {
        assert!(refused_windows_chord(shortcut, DeliveryMode::Background).is_some(), "{shortcut}");
        assert!(refused_windows_chord(shortcut, DeliveryMode::Foreground).is_none(), "{shortcut}");
    }
}

#[test]
fn absolute_mouse_coordinates_land_on_exact_pixels_with_negative_monitor_origins() {
    // Test negative multi-monitor origins, standard, fractional-DPI (125%/150%/175%/200%)
    // physical spans, degenerate 1px span, and full 16-bit span.
    for (origin, span) in
        [(-2560, 4480), (-1800, 3240), (-3840, 7680), (0, 1920), (0, 1536), (0, 2880), (15, 1), (0, 65536)]
    {
        assert_eq!(absolute_axis(origin, origin, span), Some(0), "left/top edge ({origin}, {span})");
        for offset in 0..span {
            let Some(normalized) = absolute_axis(origin + offset, origin, span) else {
                panic!("pixel out of range: origin={origin} offset={offset} span={span}")
            };
            assert!((0..=65_535).contains(&normalized));
            // Verify Windows' actual 65,536-bin kernel/WPF inverse `(normalized * span) >> 16 == offset`.
            let kernel_pixel = (i64::from(normalized) * i64::from(span)) >> 16;
            assert_eq!(kernel_pixel, i64::from(offset), "kernel round-trip ({origin}, {offset}, {span})");
        }
        assert_eq!(absolute_axis(origin - 1, origin, span), None);
        assert_eq!(absolute_axis(origin + span, origin, span), None);
    }
    assert_eq!(absolute_axis(0, 0, 0), None);
    assert_eq!(absolute_axis(0, 0, -100), None);
    assert_eq!(absolute_axis(0, 0, 65_537), None);
}

#[test]
fn cursor_tolerance_allows_one_physical_pixel_quantization() {
    assert_eq!(CURSOR_TOLERANCE_PX, 1);
    for dx in -1..=1 {
        for dy in -1..=1 {
            assert!(cursor_within_tolerance((100 + dx, -200 + dy), (100, -200)));
        }
    }
    assert!(!cursor_within_tolerance((102, -200), (100, -200)));
    assert!(!cursor_within_tolerance((98, -200), (100, -200)));
    assert!(!cursor_within_tolerance((100, -202), (100, -200)));
    assert!(!cursor_within_tolerance((100, -198), (100, -200)));
    // Extreme coordinates must never panic on subtraction overflow.
    assert!(!cursor_within_tolerance((i32::MIN, 0), (i32::MAX, 0)));
    assert!(cursor_within_tolerance((i32::MIN, i32::MAX), (i32::MIN + 1, i32::MAX - 1)));
}

#[test]
fn clipboard_format_classification_preserves_hglobal_and_fails_closed_on_gdi_handles() {
    assert_eq!(CLIPBOARD_TOTAL_BUDGET_BYTES, 16 * 1024 * 1024);
    // Standard HGLOBAL formats (text, images/DIB, file drops, locale, TIFF, display text)
    for fmt in [1, 4, 5, 6, 7, 8, 10, 11, 12, 13, 15, 16, 17, 0x0081] {
        assert_eq!(classify_clipboard_format(fmt), ClipboardFormatKind::HGlobal, "standard format {fmt:#x}");
    }
    // Registered formats (HTML Format, RTF, UniformResourceLocatorW, Chromium/Office/Explorer)
    for fmt in [0xC000, 0xC009, 0xC123, 0xD400, 0xFFFF] {
        assert_eq!(classify_clipboard_format(fmt), ClipboardFormatKind::HGlobal, "registered format {fmt:#x}");
    }
    // Non-HGLOBAL GDI/object/owner/private handles must fail closed.
    for fmt in [
        0,      // invalid
        2,      // CF_BITMAP
        3,      // CF_METAFILEPICT
        9,      // CF_PALETTE
        14,     // CF_ENHMETAFILE
        0x0080, // CF_OWNERDISPLAY
        0x0082, // CF_DSPBITMAP
        0x0083, // CF_DSPMETAFILEPICT
        0x008E, // CF_DSPENHMETAFILE
        0x0200, // CF_PRIVATEFIRST
        0x02FF, // CF_PRIVATELAST
        0x0300, // CF_GDIOBJFIRST
        0x03FF, // CF_GDIOBJLAST
        0xBFFF, // just below registered range
        0x10000,
    ] {
        assert_eq!(classify_clipboard_format(fmt), ClipboardFormatKind::Unsupported, "unsupported format {fmt:#x}");
    }
}

#[test]
fn window_element_id_table_preserves_ids_and_lru_prunes_while_protecting_retained_snapshots() {
    assert_eq!(MAX_PERSISTENT_IDS_PER_WINDOW, 1_500);
    assert_eq!(HARD_MAX_PERSISTENT_IDS_PER_WINDOW, 3_000);

    let mut table = WindowElementIdTable::default();
    assert!(table.is_empty());
    let mut walk1 = HashSet::new();
    let id_a = table.id_for(Some(&[42, 1]), &mut walk1);
    let id_b = table.id_for(Some(&[42, 2]), &mut walk1);
    let id_anon = table.id_for(None, &mut walk1);
    assert_ne!(id_a, id_b);
    assert_ne!(id_b, id_anon);
    assert!(!table.is_empty());
    assert_eq!(table.len(), 2);

    // Consecutive walk reuses persistent IDs for unchanged runtime IDs.
    let mut walk2 = HashSet::new();
    assert_eq!(table.id_for(Some(&[42, 1]), &mut walk2), id_a);
    assert_eq!(table.id_for(Some(&[42, 2]), &mut walk2), id_b);

    // Populate beyond the 3,000 hard cap (incomplete walk so only LRU cap applies).
    let mut all_ids = Vec::new();
    let mut walk3 = HashSet::new();
    for i in 0..3_200i32 {
        let id = table.id_for(Some(&[99, i]), &mut walk3);
        all_ids.push(id);
    }
    assert!(table.len() > HARD_MAX_PERSISTENT_IDS_PER_WINDOW);

    // Protect the oldest entry (`all_ids[0]`) as retained in a snapshot, and mark only the newest as live.
    let Some(&newest_id) = all_ids.last() else { panic!("expected populated IDs") };
    let mut retained = HashSet::new();
    retained.insert(all_ids[0]);
    retained.insert(id_a);
    let mut live = HashSet::new();
    live.insert(newest_id);

    table.prune_after_walk(&live, &retained, false);
    assert_eq!(table.len(), HARD_MAX_PERSISTENT_IDS_PER_WINDOW);

    // Protected retained IDs and most-recent live ID survived LRU eviction, while unretained old IDs were evicted.
    let mut verify_walk = HashSet::new();
    assert_eq!(table.id_for(Some(&[42, 1]), &mut verify_walk), id_a);
    assert_eq!(table.id_for(Some(&[99, 0]), &mut verify_walk), all_ids[0]);
    assert_eq!(table.id_for(Some(&[99, 3199]), &mut verify_walk), newest_id);
    // `[42, 2]` (`id_b`) was older and unprotected, so it was evicted and gets a fresh ID.
    assert_ne!(table.id_for(Some(&[42, 2]), &mut verify_walk), id_b);

    // Complete window walk prunes down to only live + retained IDs when above 1,500.
    table.prune_after_walk(&live, &retained, true);
    assert_eq!(table.len(), 3);
}

#[test]
fn cycle_guard_stops_revisited_runtime_ids_and_allows_missing_ids() {
    let mut guard = CycleGuard::default();
    assert!(guard.enter(Some(&[42, 100, 1])));
    assert!(guard.enter(Some(&[42, 100, 2])));
    assert!(!guard.enter(Some(&[42, 100, 1])), "revisited runtime_id must be rejected as cycle");
    // Missing or empty runtime IDs do not spuriously collide.
    assert!(guard.enter(None));
    assert!(guard.enter(None));
    assert!(guard.enter(Some(&[])));
    assert!(guard.enter(Some(&[])));
}

#[test]
fn windows_build_support_accepts_win10_1903_through_win11_24h2_and_rejects_older() {
    assert_eq!(MIN_WINDOWS_BUILD, 18_362);
    assert_eq!(MIN_WINDOWS_OS_VERSION, "10.0.18362");
    assert!(!is_supported_windows_build(6, 9_600)); // Windows 8.1
    assert!(!is_supported_windows_build(10, 17_763)); // Windows 10 1809
    assert!(!is_supported_windows_build(10, 18_361)); // one below 1903
    assert!(is_supported_windows_build(10, 18_362)); // Windows 10 1903
    assert!(is_supported_windows_build(10, 19_045)); // Windows 10 22H2
    assert!(is_supported_windows_build(10, 22_000)); // Windows 11 21H2
    assert!(is_supported_windows_build(10, 26_100)); // Windows 11 24H2
    assert!(is_supported_windows_build(11, 1)); // future major version
}

#[test]
fn disconnected_com_hresult_detection_catches_rpc_failures_only() {
    assert!(is_disconnected_hresult(0x8001_0108_u32 as i32)); // RPC_E_DISCONNECTED
    assert!(is_disconnected_hresult(0x8001_0007_u32 as i32)); // RPC_E_SERVER_DIED
    assert!(is_disconnected_hresult(0x8001_0012_u32 as i32)); // RPC_E_SERVER_DIED_DNE
    assert!(is_disconnected_hresult(0x8004_01FD_u32 as i32)); // CO_E_OBJNOTCONNECTED
    assert!(is_disconnected_hresult(0x8007_06BA_u32 as i32)); // RPC_S_SERVER_UNAVAILABLE
    assert!(!is_disconnected_hresult(0)); // S_OK
    assert!(!is_disconnected_hresult(0x8007_0005_u32 as i32)); // E_ACCESSDENIED
    assert!(!is_disconnected_hresult(0x8004_0201_u32 as i32)); // UIA_E_ELEMENTNOTAVAILABLE
}

#[test]
fn normalized_chords_map_to_native_virtual_keys() {
    assert_eq!(chord_to_vk("Super + Shift + Option + Control + Enter"), Ok(vec![0x11, 0x12, 0x10, 0x5b, 0x0d]));
    for key in b'a'..=b'z' {
        assert_eq!(chord_to_vk(&char::from(key).to_string()), Ok(vec![u16::from(key.to_ascii_uppercase())]));
    }
    for key in b'0'..=b'9' {
        assert_eq!(chord_to_vk(&char::from(key).to_string()), Ok(vec![u16::from(key)]));
    }
    for i in 1..=12 {
        assert_eq!(chord_to_vk(&format!("f{i}")), Ok(vec![0x6f + i]));
    }
    for (key, expected) in [
        ("tab", 0x09),
        ("esc", 0x1b),
        ("space", 0x20),
        ("backspace", 0x08),
        ("insert", 0x2d),
        ("del", 0x2e),
        ("home", 0x24),
        ("end", 0x23),
        ("page_up", 0x21),
        ("page_down", 0x22),
        ("arrowleft", 0x25),
        ("arrowup", 0x26),
        ("arrowright", 0x27),
        ("arrowdown", 0x28),
    ] {
        assert_eq!(chord_to_vk(key), Ok(vec![expected]));
    }
    for key in ["", "ctrl++x", "ctrl+f13", "power", "unknown+x"] {
        assert!(chord_to_vk(key).is_err(), "{key}");
    }
}

#[test]
fn window_capture_plan_rejects_minimized_or_moved_and_preserves_aspect() {
    let before = Rect { x: -1920.0, y: 20.0, width: 1920.0, height: 1080.0 };
    assert_eq!(
        plan_windows_capture(before, before, false, false, 1920, 1080, 1440),
        Ok(WgcCaptureDecision::PrintWindowFallback { target_w: 1440, target_h: 810 })
    );
    assert_eq!(
        plan_windows_capture(before, before, true, false, 1920, 1080, 1440),
        Err(RefusalCode::BackgroundUnavailable)
    );
    let shifted = Rect { x: before.x + 20.0, ..before };
    assert_eq!(plan_windows_capture(before, shifted, false, false, 1920, 1080, 1440), Err(RefusalCode::WindowMoved));
}

#[test]
fn background_click_plan_prefers_semantics_and_only_routes_legacy_uncovered_points() {
    let mut target = WindowsTargetMeta {
        pid: 1,
        hwnd: 2,
        window_bounds: Rect { x: -300.0, y: -100.0, width: 150.0, height: 120.0 },
        is_minimized: false,
        is_occluded: false,
        is_uwp_or_winui3: false,
        is_password: false,
        element_id: Some(7),
        supports_invoke: true,
        supports_value: false,
        supports_toggle: false,
        supports_scroll: false,
    };
    let point = Some((-250.0, -55.0));
    let click = ActionKind::Click {
        target: ActionTarget::Point { x: 50.0, y: 45.0 },
        button: MouseButton::Left,
        click_count: 1,
        modifiers: Vec::new(),
    };
    let plan = |target: &WindowsTargetMeta| plan_windows_action(target, DeliveryMode::Background, &click, point);
    assert!(matches!(plan(&target), WindowsDispatchPlan::BackgroundUiaInvoke { element_id: 7, .. }));
    target.supports_toggle = true;
    assert!(matches!(plan(&target), WindowsDispatchPlan::BackgroundUiaToggle { element_id: 7, .. }));
    target.supports_toggle = false;
    target.supports_invoke = false;
    assert!(matches!(
        plan(&target),
        WindowsDispatchPlan::BackgroundWin32PostMessage { client_x: 50, client_y: 45, .. }
    ));
    target.is_occluded = true;
    assert!(matches!(plan(&target), WindowsDispatchPlan::Refuse { code: RefusalCode::BackgroundUnavailable, .. }));
    target.is_occluded = false;
    target.is_uwp_or_winui3 = true;
    assert!(matches!(plan(&target), WindowsDispatchPlan::Refuse { code: RefusalCode::BackgroundUnavailable, .. }));
}

#[test]
fn stateful_uia_only_confirms_binary_readback_and_does_not_mutate_noops_or_mixed_state() {
    for state in [BinaryState::Checked, BinaryState::Expanded] {
        let dispatched = Cell::new(0);
        let step = || {
            dispatched.set(dispatched.get() + 1);
            Ok(Some(true))
        };
        assert!(set_binary_state(8, state, Some(true), true, step).is_confirmed());
        assert_eq!(
            set_binary_state(8, state, None, true, step).refusal_code(),
            Some(RefusalCode::BackgroundUnavailable)
        );
        assert_eq!(dispatched.get(), 0);
        let effect = set_binary_state(8, state, Some(false), true, step);
        let ActionEffect::Confirmed { evidence } = effect else { panic!("missing state evidence") };
        let expected = match state {
            BinaryState::Checked => ReadbackEvidence::CheckedFlipped { element_id: 8, before: false, after: true },
            BinaryState::Expanded => ReadbackEvidence::ValueReadback {
                element_id: 8,
                observed_value: "expanded".to_string(),
                expected_value: Some("expanded".to_string()),
            },
        };
        assert_eq!(evidence.as_slice(), &[expected]);
        assert_eq!(dispatched.get(), 1);
        assert!(matches!(
            set_binary_state(8, state, Some(true), false, || Ok(Some(true))),
            ActionEffect::SuspectedNoop { .. }
        ));
        assert!(matches!(
            set_binary_state(8, state, Some(true), false, || Ok(None)),
            ActionEffect::Unverifiable { .. }
        ));
        let fence = RevocationFence::new();
        fence.revoke();
        assert_eq!(
            set_binary_state(8, state, Some(true), false, || {
                fence.check()?;
                step()
            })
            .refusal_code(),
            Some(RefusalCode::LeaseRevoked)
        );
        assert_eq!(dispatched.get(), 1);
    }
}
