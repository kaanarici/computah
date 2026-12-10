//! Linux driver tests (portable cross-OS contract tests + Linux-native unit & live Xvfb tests).
//!
//! Portable contract tests (macOS / Windows / Linux): Linux backend classification (Wayland, X11,
//! Xvfb, Weston, Unavailable), action/capture planners (`ROLE_PASSWORD_TEXT`, `SurfaceIdentityUnproven`,
//! Wayland portal refusals), blocked Linux security apps, and PNG encoder round-trip through an
//! independent test-side inflater.
//!
//! Linux-native pure units: `ZPixmap` mask decoding, area downscaling, X11 keysym mapping & shifted
//! chord modifier resolution, AT-SPI2 state bits & cycle detection, persistent `WindowElementIdTable`
//! LRU pruning, clipboard target fail-closed filtering, `.desktop` launch sanitization, Wayland-only
//! driver non-hanging readiness, and AT-SPI2 <-> X11 window identity matching.
//!
//! Live end-to-end (`#[ignore]`): needs `DISPLAY` on an `Xvfb +extension Composite +extension XTEST`
//! server, a session D-Bus with AT-SPI2, and `python3-gi` GTK 3. Run with
//! `cargo test --test linux_driver -- --ignored --nocapture`.

use computah::platform::png::{PNG_BUDGET, adler32, crc32, encode_rgb};

use computah::platform::planner::{
    LinuxCaptureMethod, LinuxDispatchPlan, LinuxDisplayBackend, LinuxEnvSnapshot, LinuxSurfaceIdentity,
    VirtualCompositor, classify_linux_backend, plan_linux_action, plan_linux_capture,
};
use computah::policy::{blocked_app_reason, is_password_node, is_sensitive_input_field};
use computah::{ActionKind, ActionTarget, DeliveryMode, ElementTarget, MouseButton, RefusalCode};

type TestResult = Result<(), String>;

// -------------------------------------------------------------------------------------------------
// Independent PNG decoder (fixed-Huffman + stored DEFLATE blocks) used to verify encoder output.
// -------------------------------------------------------------------------------------------------

const LEN_BASE: [u32; 29] =
    [3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258];
const LEN_EXTRA: [u32; 29] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
const DIST_BASE: [u32; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145,
    8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u32; 30] =
    [0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13];

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    bit: u32,
}

impl BitReader<'_> {
    fn bit(&mut self) -> Result<u32, String> {
        let byte = *self.data.get(self.pos).ok_or("truncated DEFLATE stream")?;
        let b = u32::from(byte >> self.bit) & 1;
        self.bit += 1;
        if self.bit == 8 {
            self.bit = 0;
            self.pos += 1;
        }
        Ok(b)
    }

    /// `n` bits, least-significant first (DEFLATE header and extra bits).
    fn bits(&mut self, n: u32) -> Result<u32, String> {
        (0..n).try_fold(0, |acc, i| Ok(acc | (self.bit()? << i)))
    }

    /// `n` Huffman code bits, most-significant first.
    fn code(&mut self, n: u32) -> Result<u32, String> {
        (0..n).try_fold(0, |acc, _| Ok((acc << 1) | self.bit()?))
    }

    fn fixed_litlen(&mut self) -> Result<u32, String> {
        let mut code = self.code(7)?;
        if code <= 0x17 {
            return Ok(code + 256);
        }
        code = (code << 1) | self.bit()?;
        if (0x30..=0xBF).contains(&code) {
            return Ok(code - 0x30);
        }
        if (0xC0..=0xC7).contains(&code) {
            return Ok(code - 0xC0 + 280);
        }
        code = (code << 1) | self.bit()?;
        if (0x190..=0x1FF).contains(&code) {
            return Ok(code - 0x190 + 144);
        }
        Err(format!("invalid fixed-Huffman code {code:#x}"))
    }
}

fn inflate(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut r = BitReader { data, pos: 0, bit: 0 };
    let mut out: Vec<u8> = Vec::new();
    loop {
        let last = r.bits(1)?;
        match r.bits(2)? {
            0 => {
                if r.bit != 0 {
                    r.bit = 0;
                    r.pos += 1;
                }
                let hdr = data.get(r.pos..r.pos + 4).ok_or("truncated stored block")?;
                let len = usize::from(u16::from_le_bytes([hdr[0], hdr[1]]));
                if u16::from_le_bytes([hdr[2], hdr[3]]) != !(len as u16) {
                    return Err("stored block LEN/NLEN mismatch".to_string());
                }
                out.extend_from_slice(data.get(r.pos + 4..r.pos + 4 + len).ok_or("truncated stored data")?);
                r.pos += 4 + len;
            }
            1 => loop {
                let sym = r.fixed_litlen()?;
                match sym {
                    0..=255 => out.push(sym as u8),
                    256 => break,
                    257..=285 => {
                        let li = (sym - 257) as usize;
                        let len = LEN_BASE[li] + r.bits(LEN_EXTRA[li])?;
                        let di = r.code(5)? as usize;
                        let dist = (*DIST_BASE.get(di).ok_or("bad distance code")? + r.bits(DIST_EXTRA[di])?) as usize;
                        if dist == 0 || dist > out.len() {
                            return Err(format!("distance {dist} reaches before the stream start"));
                        }
                        for _ in 0..len {
                            out.push(out[out.len() - dist]);
                        }
                    }
                    _ => return Err(format!("invalid literal/length symbol {sym}")),
                }
            },
            kind => return Err(format!("unexpected DEFLATE block type {kind}")),
        }
        if last == 1 {
            return Ok(out);
        }
    }
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = i16::from(a) + i16::from(b) - i16::from(c);
    let (pa, pb, pc) = ((p - i16::from(a)).abs(), (p - i16::from(b)).abs(), (p - i16::from(c)).abs());
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

fn be32(bytes: Option<&[u8]>) -> Result<u32, String> {
    let arr: [u8; 4] = bytes.ok_or("truncated PNG")?.try_into().map_err(|_| "short PNG field")?;
    Ok(u32::from_be_bytes(arr))
}

/// Decode an 8-bit RGB PNG, verifying the signature, every chunk CRC, the zlib header, and Adler-32.
fn decode_png(png: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    if png.get(..8) != Some(b"\x89PNG\r\n\x1a\n".as_slice()) {
        return Err("missing PNG signature".to_string());
    }
    let (mut pos, mut dims, mut idat) = (8, None, Vec::new());
    while pos < png.len() {
        let len = be32(png.get(pos..pos + 4))? as usize;
        let body = png.get(pos + 4..pos + 8 + len).ok_or("truncated chunk body")?;
        if crc32(body) != be32(png.get(pos + 8 + len..pos + 12 + len))? {
            return Err(format!("chunk CRC mismatch at offset {pos}"));
        }
        let (kind, data) = body.split_at(4);
        match kind {
            b"IHDR" => {
                if data.get(8..13) != Some([8, 2, 0, 0, 0].as_slice()) {
                    return Err("IHDR is not 8-bit truecolor non-interlaced".to_string());
                }
                dims = Some((be32(data.get(0..4))?, be32(data.get(4..8))?));
            }
            b"IDAT" => idat.extend_from_slice(data),
            b"IEND" => break,
            _ => {}
        }
        pos += 12 + len;
    }
    let (w, h) = dims.ok_or("missing IHDR")?;
    if idat.len() < 6 || (u16::from(idat[0]) << 8 | u16::from(idat[1])) % 31 != 0 || idat[0] & 0x0f != 8 {
        return Err("invalid zlib header".to_string());
    }
    let raw = inflate(&idat[2..idat.len() - 4])?;
    if adler32(&raw) != be32(idat.get(idat.len() - 4..))? {
        return Err("Adler-32 mismatch".to_string());
    }
    let stride = w as usize * 3;
    if raw.len() != (stride + 1) * h as usize {
        return Err(format!("inflated {} bytes, expected {}", raw.len(), (stride + 1) * h as usize));
    }
    let mut out = vec![0u8; stride * h as usize];
    for y in 0..h as usize {
        let filter = raw[y * (stride + 1)];
        for i in 0..stride {
            let x = raw[y * (stride + 1) + 1 + i];
            let a = if i >= 3 { out[y * stride + i - 3] } else { 0 };
            let b = if y > 0 { out[(y - 1) * stride + i] } else { 0 };
            let c = if i >= 3 && y > 0 { out[(y - 1) * stride + i - 3] } else { 0 };
            out[y * stride + i] = match filter {
                0 => x,
                1 => x.wrapping_add(a),
                2 => x.wrapping_add(b),
                3 => x.wrapping_add(((u16::from(a) + u16::from(b)) / 2) as u8),
                4 => x.wrapping_add(paeth(a, b, c)),
                f => return Err(format!("invalid filter type {f}")),
            };
        }
    }
    Ok((w, h, out))
}

#[cfg(target_os = "linux")]
fn decode_data_url(url: &str) -> Result<(u32, u32, Vec<u8>, usize), String> {
    use base64::Engine as _;
    let b64 = url.strip_prefix("data:image/png;base64,").ok_or("data URL is not image/png")?;
    let png = base64::engine::general_purpose::STANDARD.decode(b64).map_err(|e| e.to_string())?;
    let (w, h, rgb) = decode_png(&png)?;
    Ok((w, h, rgb, png.len()))
}

// -------------------------------------------------------------------------------------------------
// Portable cross-OS Linux contract tests (run on macOS, Windows, and Linux)
// -------------------------------------------------------------------------------------------------

#[test]
fn portable_linux_backend_classification_wayland_x11_xvfb_and_unavailable() {
    let wayland = classify_linux_backend(&LinuxEnvSnapshot {
        wayland_display: Some("wayland-0".into()),
        xdg_session_type: Some("wayland".into()),
        xdg_current_desktop: Some("GNOME".into()),
        has_remote_desktop_portal: true,
        has_screencast_portal: true,
        ..LinuxEnvSnapshot::default()
    });
    assert_eq!(
        wayland,
        LinuxDisplayBackend::Wayland {
            wayland_display: "wayland-0".into(),
            desktop: "GNOME".into(),
            has_libei: false,
            has_remote_desktop_portal: true,
            has_screencast_portal: true,
        }
    );

    let xvfb = classify_linux_backend(&LinuxEnvSnapshot {
        display: Some(":99".into()),
        is_xvfb: true,
        has_xcomposite: true,
        ..LinuxEnvSnapshot::default()
    });
    assert_eq!(
        xvfb,
        LinuxDisplayBackend::HeadlessVirtual {
            compositor: VirtualCompositor::Xvfb,
            display: ":99".into(),
            owned_virtual: false,
        }
    );

    let x11 = classify_linux_backend(&LinuxEnvSnapshot {
        display: Some(":0".into()),
        xdg_session_type: Some("x11".into()),
        has_xcomposite: true,
        ..LinuxEnvSnapshot::default()
    });
    assert_eq!(x11, LinuxDisplayBackend::X11 { display: ":0".into(), has_xcomposite: true });
    assert_eq!(classify_linux_backend(&LinuxEnvSnapshot::default()), LinuxDisplayBackend::Unavailable);
}

#[test]
fn portable_linux_security_invariants_password_unproven_and_blocked_apps() {
    let x11 = LinuxDisplayBackend::X11 { display: ":0".into(), has_xcomposite: true };
    let verified = LinuxSurfaceIdentity::Verified {
        pid: 4242,
        window_id: 0x20001,
        atspi_bus_name: Some(":1.42".into()),
        atspi_object_path: Some("/org/a11y/atspi/accessible/1".into()),
    };
    let unproven = LinuxSurfaceIdentity::Unproven { reason: "no X11 XID".into() };
    let click = ActionKind::Click {
        target: ActionTarget::Element(ElementTarget { element_id: 1, element_token: "tok-1".into() }),
        button: MouseButton::Left,
        click_count: 1,
        modifiers: vec![],
    };

    // ROLE_PASSWORD_TEXT must ALWAYS be refused regardless of mode or backend.
    assert!(matches!(
        plan_linux_action(&x11, &verified, DeliveryMode::Foreground, &click, true, true, true),
        LinuxDispatchPlan::Refuse { code: RefusalCode::PasswordField, .. }
    ));

    // Unproven surface must NEVER allow blind pointer input or desktop crop capture.
    assert!(matches!(
        plan_linux_action(&x11, &unproven, DeliveryMode::Foreground, &click, false, false, false),
        LinuxDispatchPlan::Refuse { code: RefusalCode::SurfaceIdentityUnproven, .. }
    ));
    assert_eq!(plan_linux_capture(&x11, &unproven, false), Err(RefusalCode::SurfaceIdentityUnproven));

    // Overlapped X11 without XComposite refuses rather than cropping another app's pixels.
    let x11_no_comp = LinuxDisplayBackend::X11 { display: ":0".into(), has_xcomposite: false };
    assert_eq!(plan_linux_capture(&x11_no_comp, &verified, true), Err(RefusalCode::SurfaceIdentityUnproven));

    // Wayland without ScreenCast portal refuses capture; with ScreenCast portal routes to portal.
    let wl_no_portal = LinuxDisplayBackend::Wayland {
        wayland_display: "wayland-0".into(),
        desktop: "GNOME".into(),
        has_libei: false,
        has_remote_desktop_portal: false,
        has_screencast_portal: false,
    };
    assert_eq!(plan_linux_capture(&wl_no_portal, &verified, false), Err(RefusalCode::SurfaceIdentityUnproven));
    let wl_portal = LinuxDisplayBackend::Wayland {
        wayland_display: "wayland-0".into(),
        desktop: "GNOME".into(),
        has_libei: false,
        has_remote_desktop_portal: true,
        has_screencast_portal: true,
    };
    assert_eq!(
        plan_linux_capture(&wl_portal, &verified, false),
        Ok(LinuxCaptureMethod::WaylandScreenCastPortal { window_id: 0x20001 })
    );

    // Blocked Linux apps & password/sensitive field guards stay enforced.
    for blocked in [
        "keepassxc",
        "org.keepassxc.keepassxc",
        "polkit-gnome-authentication-agent-1",
        "polkit-kde-authentication-agent-1",
        "gnome-keyring",
        "seahorse",
        "kwalletmanager5",
        "computah",
    ] {
        assert!(blocked_app_reason(blocked).is_some(), "{blocked} must remain blocked");
    }
    assert!(is_password_node("password text", false));
    assert!(is_sensitive_input_field("entry", "Verification Code", true));
    assert!(is_sensitive_input_field("text", "Card CVV", false));
}

// -------------------------------------------------------------------------------------------------
// Pure unit tests
// -------------------------------------------------------------------------------------------------

#[test]
fn checksums_match_reference_vectors() {
    assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    assert_eq!(crc32(b""), 0);
    assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
    assert_eq!(adler32(b""), 1);
}

#[test]
fn png_encoder_round_trips_through_independent_decoder() -> TestResult {
    for (w, h) in [(1u32, 1u32), (3, 2), (64, 48), (257, 13)] {
        let mut rgb = Vec::new();
        for y in 0..h {
            for x in 0..w {
                // Gradients, flat runs, and noise exercise every filter type and LZ77 matches.
                let noise = (x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(40_503)) as u8;
                rgb.extend([(x * 255 / w) as u8, if x < w / 2 { 200 } else { (y * 7) as u8 }, noise]);
            }
        }
        let png = encode_rgb(w, h, &rgb, PNG_BUDGET).ok_or("encode_rgb returned None")?;
        let (dw, dh, decoded) = decode_png(&png)?;
        assert_eq!((dw, dh), (w, h));
        assert_eq!(decoded, rgb, "pixel mismatch for {w}x{h}");
    }
    let flat = vec![7u8; 300 * 200 * 3];
    let png = encode_rgb(300, 200, &flat, PNG_BUDGET).ok_or("encode flat")?;
    assert!(png.len() < 2_000, "flat 300x200 should compress well, got {} bytes", png.len());
    assert!(encode_rgb(0, 5, &[], PNG_BUDGET).is_none());
    assert!(encode_rgb(2, 2, &[0; 11], PNG_BUDGET).is_none());
    Ok(())
}

#[cfg(target_os = "linux")]
mod linux_native {
    use std::collections::{HashMap, HashSet};
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    use computah::platform::linux::{
        LinuxDriver, ObserveWindowCandidate, allow_headless_virtual_background_input, pick_observe_window_index,
    };
    use computah::platform::linux::atspi::{
        AtSpiAppCandidate, HARD_MAX_PERSISTENT_IDS_PER_WINDOW, ROLE_PASSWORD_TEXT, StateSet, WindowElementIdStore,
        WindowElementIdTable, atspi_role_name, is_atspi_cache_disabled_env, is_checkable_role, merge_atspi_apps_by_pid,
        probe_dbus_address_bounded, select_table_probe_coords, should_enable_screen_reader_for_session, state,
        surface_roles, traverse_graph_cycle_safe, tree_needs_web_settle, viewport_sample_points,
    };
    use computah::platform::linux::capture::{PixelFormat, decode_zpixmap_rgb, downscale_rgb, encode_capture};
    use computah::platform::linux::identity::{
        DesktopEntryContext, ScreenLockInputs, disambiguate_linux_apps, evaluate_screen_locked,
        is_disallowed_launcher_binary, is_generic_runtime, is_safe_linux_app_id, local_display_number,
        match_x11_window, parse_desktop_entry, parse_desktop_entry_with_path, parse_desktop_exec,
        parse_desktop_exec_with_context, resolve_and_verify_executable_in_dirs,
    };
    use computah::platform::linux::input::{
        RebindCandidate, char_keysym, chord_keysyms, editable_state_allows_write, effective_shift_for_caps_lock,
        is_restorable_clipboard_targets, key_keysym, pick_best_rebind_candidate, resolve_chord_modifiers,
        resolve_keysym_in_levels, roles_compatible_for_rebind,
    };
    use computah::platform::linux::virtual_display::clamp_virtual_display_size;
    use computah::platform::linux::window::frame_request;
    use computah::platform::planner::LinuxEnvSnapshot;
    use computah::policy::is_password_node;
    use computah::{
        ActRequest, ActionEffect, ActionKind, ActionTarget, AppInfo, AxFlags, AxNode, ComputerEngine, DeliveryMode,
        ElementSummary, ElementTarget, EndForegroundRequest, ForegroundRequest, MouseButton, ObserveRequest,
        ObserveResponse, ObserveSurface, ReadbackEvidence, Rect, RefusalCode, ScrollDirection, StartRequest,
        StartupEnv, SurfaceDriver, WindowOperation, create_native_driver,
    };

    use super::{TestResult, decode_data_url};

    #[test]
    fn caps_lock_inverts_shift_only_for_ascii_letters() {
        assert!(!effective_shift_for_caps_lock(false, 'a', false));
        assert!(effective_shift_for_caps_lock(false, 'a', true));
        assert!(!effective_shift_for_caps_lock(true, 'A', true));
        assert!(!effective_shift_for_caps_lock(false, '5', true));
        assert!(effective_shift_for_caps_lock(true, '!', true));
        assert!(!effective_shift_for_caps_lock(false, 'ü', true));
    }

    #[test]
    fn zpixmap_decoding_honours_masks_and_byte_order() {
        let lsb = PixelFormat {
            bits_per_pixel: 32,
            bytes_per_line: 8,
            msb_first: false,
            red_mask: 0x00ff_0000,
            green_mask: 0x0000_ff00,
            blue_mask: 0x0000_00ff,
        };
        let data = [0x33, 0x22, 0x11, 0x00, 0xff, 0x00, 0x80, 0xaa];
        assert_eq!(decode_zpixmap_rgb(&data, 2, 1, &lsb), Some(vec![0x11, 0x22, 0x33, 0x80, 0x00, 0xff]));
        let msb = PixelFormat { msb_first: true, bytes_per_line: 4, ..lsb };
        assert_eq!(decode_zpixmap_rgb(&[0x00, 0x11, 0x22, 0x33], 1, 1, &msb), Some(vec![0x11, 0x22, 0x33]));
        let rgb565 = PixelFormat {
            bits_per_pixel: 16,
            bytes_per_line: 6,
            msb_first: false,
            red_mask: 0xf800,
            green_mask: 0x07e0,
            blue_mask: 0x001f,
        };
        let px = [0x00, 0xf8, 0xe0, 0x07, 0x1f, 0x00];
        assert_eq!(decode_zpixmap_rgb(&px, 3, 1, &rgb565), Some(vec![255, 0, 0, 0, 255, 0, 0, 0, 255]));
        let padded = PixelFormat { bytes_per_line: 12, ..lsb };
        let rows = [1, 2, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 5, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(decode_zpixmap_rgb(&rows, 1, 2, &padded), Some(vec![3, 2, 1, 6, 5, 4]));
        assert_eq!(decode_zpixmap_rgb(&rows[..20], 1, 2, &padded), None);
        assert_eq!(decode_zpixmap_rgb(&data, 2, 1, &PixelFormat { bits_per_pixel: 8, ..lsb }), None);
        assert_eq!(decode_zpixmap_rgb(&data, 2, 1, &PixelFormat { red_mask: 0, ..lsb }), None);
    }

    #[test]
    fn area_downscale_averages_and_rejects_bad_buffers() -> TestResult {
        // 4x2 -> 2x1: each output pixel averages one 2x2 block.
        let px = [
            [0, 0, 0],
            [100, 100, 100],
            [200, 0, 0],
            [200, 0, 0],
            [0, 0, 0],
            [100, 100, 100],
            [0, 0, 255],
            [0, 0, 255],
        ];
        let src: Vec<u8> = px.concat();
        assert_eq!(downscale_rgb(&src, 4, 2, 2, 1), Some(vec![50, 50, 50, 100, 0, 128]));
        assert_eq!(downscale_rgb(&src, 4, 2, 4, 2).as_deref(), Some(src.as_slice()));
        assert_eq!(downscale_rgb(&src, 4, 3, 2, 1), None);
        assert_eq!(downscale_rgb(&src, 4, 2, 0, 1), None);

        let rgb = vec![9u8; 1000 * 500 * 3];
        let bounds = Rect { x: 10.0, y: 20.0, width: 1000.0, height: 500.0 };
        let img = encode_capture(&rgb, 1000, 500, bounds, 77, 400, "xcomposite").map_err(|e| e.message)?;
        assert_eq!((img.width, img.height), (400, 200));
        assert!((img.scale_x - 2.5).abs() < 1e-9 && (img.scale_y - 2.5).abs() < 1e-9);
        assert_eq!(
            (img.window_id, img.captured_bounds, img.capture_backend.as_deref()),
            (77, bounds, Some("xcomposite"))
        );
        let (w, h, decoded, _) = decode_data_url(&img.data_url)?;
        assert_eq!((w, h), (400, 200));
        assert!(decoded.iter().all(|v| *v == 9));
        Ok(())
    }

    #[test]
    fn key_chords_and_characters_map_to_x11_keysyms() -> TestResult {
        assert_eq!(chord_keysyms("ctrl+shift+t")?, (vec![0xffe3, 0xffe1], 0x74));
        assert_eq!(chord_keysyms("Super_L+A")?, (vec![0xffeb], 0x61));
        assert_eq!(chord_keysyms("alt+F12")?, (vec![0xffe9], 0xffc9));
        assert_eq!(chord_keysyms("Page_Down")?, (vec![], 0xff56));
        assert_eq!(chord_keysyms("enter")?, (vec![], 0xff0d));
        assert!(chord_keysyms("hyper+x").is_err() && chord_keysyms("power").is_err());
        assert_eq!((key_keysym("f1"), key_keysym("f13"), key_keysym("backspace")), (Some(0xffbe), None, Some(0xff08)));
        assert_eq!((char_keysym('a'), char_keysym('Z'), char_keysym('é')), (0x61, 0x5a, 0xe9));
        assert_eq!((char_keysym('€'), char_keysym('\n'), char_keysym('\t')), (0x0100_20ac, 0xff0d, 0xff09));
        Ok(())
    }

    #[test]
    fn atspi_state_bits_follow_atspi_constants() {
        let words = |bits: &[u32]| {
            let mut w = [0u32; 2];
            for b in bits {
                w[(*b / 32) as usize] |= 1 << (b % 32);
            }
            StateSet::from_words(&w)
        };
        // Ordinals of `AtspiStateType` in at-spi2-core's atspi-constants.h.
        assert_eq!((state::CHECKED, state::ENABLED, state::EXPANDABLE, state::EXPANDED), (4, 8, 9, 10));
        assert_eq!((state::FOCUSED, state::SENSITIVE, state::SHOWING), (12, 24, 25));
        assert_eq!((state::INDETERMINATE, state::CHECKABLE), (32, 41));
        assert_eq!(words(&[state::CHECKABLE, state::CHECKED, state::ENABLED]).checked("push button"), Some(true));
        assert_eq!(words(&[state::ENABLED]).checked("check box"), Some(false));
        assert_eq!(words(&[state::ENABLED]).checked("push button"), None);
        assert_eq!(
            words(&[state::CHECKABLE, state::INDETERMINATE]).checked("check box"),
            None,
            "mixed is never binary"
        );
        assert_eq!(words(&[state::EXPANDABLE]).expanded(), Some(false));
        assert_eq!(words(&[state::EXPANDABLE, state::EXPANDED]).expanded(), Some(true));
        assert_eq!(words(&[state::EXPANDED]).expanded(), None);
        assert!(!StateSet::from_words(&[]).has(state::ENABLED));
        assert!(
            is_checkable_role("Check Box") && is_checkable_role("radio menu item") && !is_checkable_role("push button")
        );
        assert_eq!(surface_roles(ObserveSurface::Menubar).0, ["menu bar"]);
        assert_eq!(surface_roles(ObserveSurface::Focused).1, [state::FOCUSED]);
    }

    #[test]
    fn atspi_windows_bind_only_to_a_unique_x11_client() {
        let r = |x: f64, y: f64, w: f64, h: f64| Rect { x, y, width: w, height: h };
        let a = (0x40_0001, "Editor".to_string(), r(20.0, 20.0, 600.0, 400.0));
        let b = (0x40_0002, "Editor".to_string(), r(700.0, 20.0, 300.0, 300.0));
        let c = (0x40_0003, "Prefs".to_string(), r(20.0, 20.0, 600.0, 400.0));
        // Title + geometry beats title-only and geometry-only candidates.
        assert_eq!(
            match_x11_window(&[a.clone(), b.clone(), c.clone()], "Editor", r(21.0, 19.0, 600.0, 402.0)),
            Some(a.0)
        );
        // Same title, no geometry evidence: two candidates tie -> unproven.
        assert_eq!(match_x11_window(&[a.clone(), b.clone()], "Editor", Rect::default()), None);
        // A unique title alone, or unique geometry alone, is enough.
        assert_eq!(match_x11_window(&[a.clone(), c.clone()], "Prefs", Rect::default()), Some(c.0));
        assert_eq!(match_x11_window(&[b.clone(), c.clone()], "", r(700.0, 20.0, 300.0, 300.0)), Some(b.0));
        // No evidence never guesses, even with a single candidate.
        assert_eq!(match_x11_window(std::slice::from_ref(&b), "Other", r(0.0, 0.0, 50.0, 50.0)), None);
        assert_eq!(match_x11_window(&[], "Editor", r(20.0, 20.0, 600.0, 400.0)), None);
    }

    #[test]
    fn display_names_and_frame_requests_are_validated() {
        assert_eq!(local_display_number(":99"), Some(99));
        assert_eq!(local_display_number(":0.1"), Some(0));
        assert_eq!(local_display_number("unix:7"), Some(7));
        assert_eq!(local_display_number("remote:0"), None);
        assert_eq!(local_display_number("wayland-0"), None);
        assert_eq!(frame_request(Rect { x: 10.4, y: -5.6, width: 640.0, height: 480.2 }), Some((10, -6, 640, 480)));
        assert_eq!(frame_request(Rect { x: 0.0, y: 0.0, width: 0.0, height: 10.0 }), None);
        assert_eq!(frame_request(Rect { x: f64::NAN, y: 0.0, width: 10.0, height: 10.0 }), None);
        assert_eq!(frame_request(Rect { x: 0.0, y: 0.0, width: 1e9, height: 10.0 }), None);
    }

    // -------------------------------------------------------------------------------------------------
    // Live Xvfb + GTK 3 + AT-SPI2 end-to-end
    // -------------------------------------------------------------------------------------------------

    const GTK_APP: &str = r#"
import sys, gi
gi.require_version('Gtk', '3.0')
from gi.repository import Gtk, Gdk, GLib
out = lambda *a: print(*a, flush=True)
def solid(r, g, b):
    da = Gtk.DrawingArea()
    da.connect('draw', lambda w, cr: (cr.set_source_rgb(r, g, b), cr.paint(), False)[2])
    return da
if sys.argv[1] == 'occluder':
    x, y, w, h = map(int, sys.argv[2:6])
    win = Gtk.Window(title='Occluder')
    win.set_default_size(w, h); win.add(solid(0, 0, 1)); win.move(x, y); win.show_all()
else:
    win = Gtk.Window(title='Computah Linux E2E')
    win.set_default_size(600, 420); win.move(20, 20)
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=4); box.set_margin_top(40)
    btn = Gtk.Button(label='Press Me'); btn.connect('clicked', lambda b: out('CLICKED'))
    chk = Gtk.CheckButton(label='Enable Feature'); chk.connect('toggled', lambda c: out('TOGGLED', c.get_active()))
    exp = Gtk.Expander(label='More Details'); exp.add(Gtk.Label(label='Hidden body'))
    exp.connect('notify::expanded', lambda e, p: out('EXPANDED', e.get_expanded()))
    entry = Gtk.Entry(); entry.get_accessible().set_name('Name')
    entry.connect('changed', lambda e: out('TEXT', e.get_text()))
    da = solid(1, 0, 0); da.set_size_request(600, 220)
    da.add_events(Gdk.EventMask.BUTTON_PRESS_MASK | Gdk.EventMask.BUTTON_RELEASE_MASK | Gdk.EventMask.SCROLL_MASK | Gdk.EventMask.BUTTON1_MOTION_MASK)
    moved = []
    da.connect('button-press-event', lambda w, e: (moved.clear(), out('BUTTON', e.button, 'ctrl=%s' % bool(e.state & Gdk.ModifierType.CONTROL_MASK))))
    da.connect('button-release-event', lambda w, e: out('RELEASE', e.button))
    da.connect('motion-notify-event', lambda w, e: (moved.append(1), out('MOTION')) if not moved else None)
    da.connect('scroll-event', lambda w, e: out('SCROLL', e.direction.value_nick))
    win.connect('key-press-event', lambda w, e: out('KEY', Gdk.keyval_name(e.keyval), 'ctrl=%s' % bool(e.state & Gdk.ModifierType.CONTROL_MASK)) or False)
    for child in (btn, chk, exp, entry, da): box.pack_start(child, False, False, 0)
    win.add(box); win.show_all()
GLib.timeout_add(500, lambda: (out('READY', win.get_window().get_xid()), False)[1])
Gtk.main()
"#;

    struct GtkChild {
        proc: std::process::Child,
        lines: mpsc::Receiver<String>,
        tag: &'static str,
    }

    impl GtkChild {
        fn spawn(tag: &'static str, args: &[&str]) -> Result<Self, String> {
            let mut proc = Command::new("python3")
                .arg("-c")
                .arg(GTK_APP)
                .args(args)
                .env("PYTHONIOENCODING", "utf-8")
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .map_err(|e| format!("spawn python3: {e}"))?;
            let stdout = proc.stdout.take().ok_or("child has no stdout")?;
            let (tx, lines) = mpsc::channel();
            thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            });
            Ok(Self { proc, lines, tag })
        }

        fn pid(&self) -> u32 {
            self.proc.id()
        }

        fn wait_for(&self, what: &str, pred: impl Fn(&str) -> bool) -> Result<String, String> {
            let deadline = Instant::now() + Duration::from_secs(10);
            while let Some(left) = deadline.checked_duration_since(Instant::now()) {
                let Ok(line) = self.lines.recv_timeout(left) else { break };
                println!("    [{}] {line}", self.tag);
                if pred(&line) {
                    return Ok(line);
                }
            }
            Err(format!("timed out waiting for {} output: {what}", self.tag))
        }

        fn quiet_for(&self, period: Duration) -> Vec<String> {
            thread::sleep(period);
            self.lines.try_iter().inspect(|l| println!("    [{}] {l}", self.tag)).collect()
        }

        fn ready_xid(&self) -> Result<u64, String> {
            let line = self.wait_for("READY", |l| l.starts_with("READY "))?;
            line.split_whitespace().nth(1).and_then(|x| x.parse().ok()).ok_or_else(|| format!("bad READY line {line}"))
        }
    }

    impl Drop for GtkChild {
        fn drop(&mut self) {
            self.proc.kill().ok();
            self.proc.wait().ok();
        }
    }

    struct Session {
        engine: ComputerEngine,
        lease_id: String,
    }

    impl Session {
        fn observe(&self, screenshot: bool) -> Result<ObserveResponse, String> {
            self.engine
                .observe(&ObserveRequest {
                    lease_id: self.lease_id.clone(),
                    include_screenshot: screenshot,
                    disable_diffing: true,
                    ..ObserveRequest::default()
                })
                .map_err(|e| format!("observe failed: {e:?}"))
        }

        fn act(&self, mode: DeliveryMode, kind: ActionKind) -> Result<ActionEffect, String> {
            let snap = self.observe(false)?;
            Ok(self.act_on(&snap, mode, kind))
        }

        fn act_on(&self, snap: &ObserveResponse, mode: DeliveryMode, kind: ActionKind) -> ActionEffect {
            let label: String = format!("{kind:?}").chars().take(110).collect();
            let receipt = self.engine.act(&ActRequest {
                lease_id: self.lease_id.clone(),
                snapshot_id: snap.snapshot_id.clone(),
                generation: None,
                permission_fingerprint: None,
                delivery_mode: Some(mode),
                tool_call_id: None,
                kind,
            });
            println!("  act {label} -> {:?}", receipt.effect);
            receipt.effect
        }
    }

    fn element<'a>(obs: &'a ObserveResponse, role: &str, label: &str) -> Result<&'a ElementSummary, String> {
        obs.elements
            .iter()
            .find(|e| (role.is_empty() || e.role == role) && (label.is_empty() || e.label == label))
            .ok_or_else(|| format!("no element role={role:?} label={label:?} in:\n{}", obs.tree_markdown))
    }

    fn target(el: &ElementSummary) -> ElementTarget {
        ElementTarget { element_id: el.element_id, element_token: el.element_token.clone() }
    }

    /// Screenshot-space target for a root-space point under `obs`'s window bounds and scale.
    fn shot_point(obs: &ObserveResponse, (x, y): (f64, f64)) -> ActionTarget {
        ActionTarget::Point { x: (x - obs.bounds.x) / obs.scale_x, y: (y - obs.bounds.y) / obs.scale_y }
    }

    fn click(target: ActionTarget, button: MouseButton, modifiers: Vec<String>) -> ActionKind {
        ActionKind::Click { target, button, click_count: 1, modifiers }
    }

    fn count(rgb: &[u8], pred: impl Fn(u8, u8, u8) -> bool) -> usize {
        rgb.as_chunks::<3>().0.iter().filter(|p| pred(p[0], p[1], p[2])).count()
    }

    fn is_red(r: u8, g: u8, b: u8) -> bool {
        r > 200 && g < 40 && b < 40
    }

    fn is_blue(r: u8, g: u8, b: u8) -> bool {
        b > 200 && r < 40 && g < 40
    }

    fn confirmed_state(effect: &ActionEffect, want: &str) -> bool {
        matches!(effect, ActionEffect::Confirmed { evidence }
        if evidence.iter().any(|e| matches!(e, ReadbackEvidence::WindowStateChanged { state, .. } if state.starts_with(want))))
    }

    fn window_op(s: &Session, operation: WindowOperation) -> Result<ActionEffect, String> {
        s.act(DeliveryMode::Background, ActionKind::WindowOp { operation })
    }

    #[test]
    #[ignore = "needs DISPLAY on Xvfb (+Composite +XTEST), a session D-Bus with AT-SPI2, and python3-gi GTK 3"]
    fn live_xvfb_gtk_capture_input_and_window_ops() -> TestResult {
        let app = GtkChild::spawn("app", &["app"])?;
        let app_xid = app.ready_xid()?;
        let pid = app.pid();

        // Another process's window over the drawing area BEFORE our first capture: the first composite
        // redirect must not leak its pixels into the target's image.
        let occluder = GtkChild::spawn("occluder", &["occluder", "340", "330", "260", "120"])?;
        let occluder_xid = occluder.ready_xid()?;

        let driver: Arc<dyn SurfaceDriver> = create_native_driver(&StartupEnv::capture());
        let caps = driver.capabilities();
        println!("capabilities: {caps:?}");
        assert!(
            caps.os_version.contains("HeadlessVirtual"),
            "Xvfb must be verified via SO_PEERCRED: {}",
            caps.os_version
        );
        assert!(caps.occlusion_proof_capture, "XComposite must be detected");
        assert!(
            !caps.background_input_routing,
            "external/shared Xvfb must NOT advertise background XTest routing"
        );
        assert!(caps.background_semantic_ax, "AT-SPI2 bus must be discovered");

        // 1. Window enumeration binds the AT-SPI2 window to the real X11 XID.
        let deadline = Instant::now() + Duration::from_secs(10);
        let window = loop {
            let windows = driver.list_windows(Some(pid)).map_err(|e| e.message)?;
            if let Some(w) = windows.iter().find(|w| w.title == "Computah Linux E2E") {
                break w.clone();
            }
            if Instant::now() > deadline {
                return Err(format!("window never listed: {windows:?}"));
            }
            thread::sleep(Duration::from_millis(200));
        };
        println!("listed window: {window:?} (app XID {app_xid:#x})");
        assert_eq!(window.window_id, app_xid, "window_id must be the app's real X11 XID");
        assert!(window.on_screen && window.selectable);

        // 2. Occlusion-proof XComposite capture.
        let img = driver.capture_window(pid, window.window_id, 1440).map_err(|e| format!("capture: {e:?}"))?;
        let (w, h, rgb, png_bytes) = decode_data_url(&img.data_url)?;
        let (red, blue) = (count(&rgb, is_red), count(&rgb, is_blue));
        println!(
            "capture #1: backend={:?} {w}x{h} png_bytes={png_bytes} scale=({}, {}) bounds={:?} red_px={red} blue_px={blue}",
            img.capture_backend, img.scale_x, img.scale_y, img.captured_bounds
        );
        assert_eq!(img.capture_backend.as_deref(), Some("xcomposite"));
        assert_eq!((w, h), (img.width, img.height));
        assert_eq!(img.captured_bounds, window.bounds);
        assert!(red > 600 * 200 * 9 / 10, "drawing area must be in the window's own pixels (red={red})");
        assert_eq!(blue, 0, "occluder pixels leaked into the target window capture");

        let occ_img = driver.capture_window(occluder.pid(), occluder_xid, 1440).map_err(|e| format!("{e:?}"))?;
        let (ow, oh, orgb, obytes) = decode_data_url(&occ_img.data_url)?;
        println!("occluder capture: {ow}x{oh} png_bytes={obytes} blue_px={}", count(&orgb, is_blue));
        assert!(count(&orgb, is_blue) > (ow * oh) as usize * 9 / 10);
        let small = driver.capture_window(pid, window.window_id, 320).map_err(|e| format!("{e:?}"))?;
        let (sw, sh, srgb, sbytes) = decode_data_url(&small.data_url)?;
        println!(
            "capture #2 (max_side 320): {sw}x{sh} png_bytes={sbytes} scale=({:.3}, {:.3})",
            small.scale_x, small.scale_y
        );
        assert!(sw.max(sh) == 320 && count(&srgb, is_blue) == 0);

        // 3. Engine lease + AT-SPI2 observe.
        let engine = ComputerEngine::with_memory_journal(Arc::clone(&driver));
        let start = engine
            .start(&StartRequest {
                session_id: "linux-e2e".to_string(),
                app_id: None,
                pid: Some(pid),
                window_id: Some(window.window_id),
                permission_fingerprint: "fp".to_string(),
                delivery_mode: DeliveryMode::Background,
                reset_user_stop: false,
                launch_if_closed: false,
            })
            .map_err(|e| format!("start: {e:?}"))?;
        let s = Session { engine, lease_id: start.lease_id };
        let deadline = Instant::now() + Duration::from_secs(10);
        let obs = loop {
            let obs = s.observe(true)?;
            if obs.elements.iter().any(|e| e.label == "Press Me") {
                break obs;
            }
            if Instant::now() > deadline {
                return Err(format!("AT-SPI2 tree never exposed the button:\n{}", obs.tree_markdown));
            }
            thread::sleep(Duration::from_millis(250));
        };
        let shot = obs.screenshot.as_ref().map(|i| (i.width, i.height));
        println!(
            "observe: window={:#x} nodes={} screenshot={shot:?}\n{}",
            obs.window_id, obs.total_nodes, obs.tree_markdown
        );
        assert_eq!(obs.window_id, app_xid);

        // 4. Semantic background click (AT-SPI2 DoAction).
        let button = element(&obs, "push button", "Press Me")?.clone();
        s.act_on(
            &obs,
            DeliveryMode::Background,
            click(ActionTarget::Element(target(&button)), MouseButton::Left, vec![]),
        );
        app.wait_for("semantic click", |l| l == "CLICKED")?;

        // 5. Stateful set_checked / set_expanded with live read-back and idempotent confirm.
        let checkbox = element(&obs, "check box", "Enable Feature")?.clone();
        let eff =
            s.act(DeliveryMode::Background, ActionKind::SetChecked { target: target(&checkbox), checked: true })?;
        assert!(
            matches!(&eff, ActionEffect::Confirmed { evidence }
            if matches!(evidence.first(), Some(ReadbackEvidence::CheckedFlipped { before: false, after: true, .. }))),
            "{eff:?}"
        );
        app.wait_for("toggle", |l| l == "TOGGLED True")?;
        let obs = s.observe(false)?;
        let checkbox = element(&obs, "check box", "Enable Feature")?.clone();
        let eff = s.act_on(
            &obs,
            DeliveryMode::Background,
            ActionKind::SetChecked { target: target(&checkbox), checked: true },
        );
        assert!(matches!(eff, ActionEffect::Confirmed { .. }), "already-checked must confirm without acting");
        assert!(!app.quiet_for(Duration::from_millis(400)).iter().any(|l| l.starts_with("TOGGLED")));

        let expander = element(&obs, "toggle button", "More Details")?.clone();
        let eff = s.act_on(
            &obs,
            DeliveryMode::Background,
            ActionKind::SetExpanded { target: target(&expander), expanded: true },
        );
        assert!(eff.is_confirmed(), "set_expanded must confirm via the live EXPANDED state: {eff:?}");
        app.wait_for("expand", |l| l == "EXPANDED True")?;

        // 6. External/shared Xvfb refuses background XTest pointer input honestly (`BackgroundUnavailable`),
        //    while foreground mode allows verified XTest click, modifier click, scroll, and drag.
        let obs = s.observe(true)?;
        let button = element(&obs, "push button", "Press Me")?.clone();
        let bc = button.bounds.ok_or("button has no bounds")?.center();
        let bg_xtest = s.act_on(&obs, DeliveryMode::Background, click(shot_point(&obs, bc), MouseButton::Left, vec![]));
        assert_eq!(
            bg_xtest.refusal_code(),
            Some(RefusalCode::BackgroundUnavailable),
            "external Xvfb must refuse background XTest pointer input: {bg_xtest:?}"
        );

        let fg_ptr = s
            .engine
            .foreground(&ForegroundRequest {
                lease_id: s.lease_id.clone(),
                reason: "pointer-ops".into(),
                max_duration_ms: None,
            })
            .map_err(|e| format!("foreground: {e:?}"))?;
        let eff = s.act_on(&obs, DeliveryMode::Foreground, click(shot_point(&obs, bc), MouseButton::Left, vec![]));
        assert!(matches!(eff, ActionEffect::Unverifiable { .. }), "{eff:?}");
        app.wait_for("XTest click", |l| l == "CLICKED")?;

        let area = element(&obs, "drawing area", "")?.bounds.ok_or("drawing area has no bounds")?;
        let left = (area.x + 60.0, area.y + area.height / 2.0);
        let eff =
            s.act(DeliveryMode::Foreground, click(shot_point(&obs, left), MouseButton::Right, vec!["ctrl".into()]))?;
        assert!(eff.refusal_code().is_none(), "{eff:?}");
        app.wait_for("ctrl+right click", |l| l == "BUTTON 3 ctrl=True")?;
        app.wait_for("release", |l| l == "RELEASE 3")?;

        let scroll =
            ActionKind::Scroll { target: shot_point(&obs, left), direction: ScrollDirection::Down, amount: 2.0 };
        let eff = s.act(DeliveryMode::Foreground, scroll)?;
        assert!(eff.refusal_code().is_none(), "{eff:?}");
        app.wait_for("scroll", |l| l == "SCROLL down")?;

        let to = (area.x + 200.0, area.y + area.height - 30.0);
        let eff = s.act(
            DeliveryMode::Foreground,
            ActionKind::Drag { from: shot_point(&obs, left), to: shot_point(&obs, to) },
        )?;
        assert!(eff.refusal_code().is_none(), "{eff:?}");
        app.wait_for("drag press", |l| l == "BUTTON 1 ctrl=False")?;
        app.wait_for("drag motion", |l| l == "MOTION")?;
        app.wait_for("drag release", |l| l == "RELEASE 1")?;

        // 7. A point covered by another process's window is refused, never clicked through.
        //    (`foreground()` above raised `app`, so map a fresh foreign occluder on top at (340, 330).)
        drop(occluder);
        let occluder = GtkChild::spawn("occluder2", &["occluder", "340", "330", "260", "120"])?;
        let _occluder2_xid = occluder.ready_xid()?;
        let covered = (400.0, 380.0);
        let eff = s.act(DeliveryMode::Foreground, click(shot_point(&obs, covered), MouseButton::Left, vec![]))?;
        assert_eq!(eff.refusal_code(), Some(RefusalCode::CoveredTarget), "{eff:?}");
        s.engine
            .end_foreground(&EndForegroundRequest {
                lease_id: s.lease_id.clone(),
                foreground_id: Some(fg_ptr.foreground_id),
                reason: None,
            })
            .map_err(|e| format!("end_foreground: {e:?}"))?;

        // 8. Paste never touches the clipboard in background mode.
        let entry = element(&obs, "", "Name")?.clone();
        let eff =
            s.act(DeliveryMode::Background, ActionKind::Paste { text: "x".into(), target: Some(target(&entry)) })?;
        assert_eq!(eff.refusal_code(), Some(RefusalCode::BackgroundUnavailable));

        // 9. Foreground XTest typing (ASCII + Unicode keymap remap) with AT-SPI2 read-back, then a chord.
        let fg = s
            .engine
            .foreground(&ForegroundRequest {
                lease_id: s.lease_id.clone(),
                reason: "type".into(),
                max_duration_ms: None,
            })
            .map_err(|e| format!("foreground: {e:?}"))?;
        let text = "Hi Computah é€";
        let eff =
            s.act(
                DeliveryMode::Foreground,
                ActionKind::TypeText {
                    text: text.into(),
                    target: Some(target(&entry)),
                    newline_mode: computah::NewlineMode::Enter,
                },
            )?;
        assert!(
            matches!(&eff, ActionEffect::Confirmed { evidence }
            if matches!(evidence.first(), Some(ReadbackEvidence::ValueReadback { observed_value, .. }) if observed_value.contains(text))),
            "typed text must be read back: {eff:?}"
        );
        app.wait_for("typed text", |l| l == format!("TEXT {text}"))?;
        let chord = ActionKind::PressKey { chord: "ctrl+a".into(), target: Some(target(&entry)) };
        let eff = s.act(DeliveryMode::Foreground, chord)?;
        assert!(eff.refusal_code().is_none(), "{eff:?}");
        app.wait_for("ctrl+a", |l| l == "KEY a ctrl=True")?;
        let end =
            EndForegroundRequest { lease_id: s.lease_id.clone(), foreground_id: Some(fg.foreground_id), reason: None };
        s.engine.end_foreground(&end).map_err(|e| format!("end_foreground: {e:?}"))?;

        // 10. EWMH/ICCCM window operations with live read-back.
        let frame = Rect { x: 40.0, y: 50.0, width: 640.0, height: 520.0 };
        let eff = window_op(&s, WindowOperation::SetFrame { bounds: frame })?;
        assert!(confirmed_state(&eff, "frame 40,50 640x520"), "{eff:?}");
        assert_eq!(driver.window_bounds(pid, app_xid).map_err(|e| e.message)?, Some(frame));

        let eff = window_op(&s, WindowOperation::Hide)?;
        assert!(confirmed_state(&eff, "hidden"), "{eff:?}");
        let hidden = driver.capture_window(pid, app_xid, 1440);
        println!("capture while hidden -> {:?}", hidden.as_ref().err());
        assert_eq!(hidden.err().and_then(|e| e.refusal), Some(RefusalCode::BackgroundUnavailable));
        let eff = window_op(&s, WindowOperation::Show)?;
        assert!(confirmed_state(&eff, "shown"), "{eff:?}");
        let fg_raise = s
            .engine
            .foreground(&ForegroundRequest {
                lease_id: s.lease_id.clone(),
                reason: "raise-and-click".into(),
                max_duration_ms: None,
            })
            .map_err(|e| format!("foreground: {e:?}"))?;
        let eff = s.act(DeliveryMode::Foreground, ActionKind::WindowOp { operation: WindowOperation::Raise })?;
        assert!(confirmed_state(&eff, "raised"), "{eff:?}");

        // Raised above the occluder: the previously covered point is reachable, and a capture after the
        // remap (fresh backing pixmap) still contains no foreign pixels.
        let obs = s.observe(true)?;
        let eff = s.act_on(&obs, DeliveryMode::Foreground, click(shot_point(&obs, covered), MouseButton::Left, vec![]));
        assert!(eff.refusal_code().is_none(), "{eff:?}");
        s.engine
            .end_foreground(&EndForegroundRequest {
                lease_id: s.lease_id.clone(),
                foreground_id: Some(fg_raise.foreground_id),
                reason: None,
            })
            .map_err(|e| format!("end_foreground: {e:?}"))?;
        let img = obs.screenshot.ok_or("observe returned no screenshot")?;
        let (w, h, rgb, bytes) = decode_data_url(&img.data_url)?;
        let (red, blue) = (count(&rgb, is_red), count(&rgb, is_blue));
        println!("capture after SetFrame/Hide/Show/Raise: {w}x{h} png_bytes={bytes} red_px={red} blue_px={blue}");
        assert_eq!((img.captured_bounds, blue), (frame, 0));

        let eff = window_op(&s, WindowOperation::Minimize)?;
        println!("minimize without a window manager -> {eff:?}");
        assert!(confirmed_state(&eff, "minimized") || matches!(eff, ActionEffect::SuspectedNoop { .. }));
        drop(occluder);
        Ok(())
    }

    // -------------------------------------------------------------------------------------------------
    // Round-2 Linux reliability hardening unit tests (no Xvfb/D-Bus required)
    // -------------------------------------------------------------------------------------------------

    #[test]
    fn window_element_id_table_persists_ids_falls_back_and_lru_prunes_protecting_retained() {
        let mut table = WindowElementIdTable::default();
        let mut walk1 = HashSet::new();
        let id_btn = table.id_for(":1.42", "/org/a11y/atspi/accessible/10", None, "push button", 0, &mut walk1);
        let id_txt = table.id_for(":1.42", "/org/a11y/atspi/accessible/11", Some(id_btn), "entry", 1, &mut walk1);
        // Structural fallback when object path is null/empty.
        let id_fb = table.id_for("", "/org/a11y/atspi/null", Some(id_btn), "label", 2, &mut walk1);
        assert_ne!(id_btn, id_txt);
        assert_ne!(id_txt, id_fb);

        // Second walk returns exact same IDs for unchanged elements.
        let mut walk2 = HashSet::new();
        assert_eq!(table.id_for(":1.42", "/org/a11y/atspi/accessible/10", None, "push button", 0, &mut walk2), id_btn);
        assert_eq!(
            table.id_for(":1.42", "/org/a11y/atspi/accessible/11", Some(id_btn), "entry", 1, &mut walk2),
            id_txt
        );
        assert_eq!(table.id_for("", "/org/a11y/atspi/null", Some(id_btn), "label", 2, &mut walk2), id_fb);

        // Duplicate key in the same walk never hands out the same ID twice.
        let dup = table.id_for(":1.42", "/org/a11y/atspi/accessible/10", None, "push button", 0, &mut walk2);
        assert_ne!(dup, id_btn);

        // Fill past HARD_MAX_PERSISTENT_IDS_PER_WINDOW (3,000) and verify LRU eviction protects
        // both `live_ids` and `retained_ids`.
        let mut live_ids = HashSet::new();
        live_ids.insert(id_btn);
        let mut retained_ids = HashSet::new();
        retained_ids.insert(id_txt);

        for i in 0..(HARD_MAX_PERSISTENT_IDS_PER_WINDOW + 400) {
            let mut walk_n = HashSet::new();
            let path = format!("/org/a11y/atspi/accessible/ephemeral/{i}");
            let _ = table.id_for(":1.42", &path, None, "label", i, &mut walk_n);
        }
        assert!(table.len() > HARD_MAX_PERSISTENT_IDS_PER_WINDOW);
        // Incomplete walk: triggers LRU eviction down to 3,000 while keeping protected IDs.
        table.prune_after_walk(&live_ids, &retained_ids, false);
        assert_eq!(table.len(), HARD_MAX_PERSISTENT_IDS_PER_WINDOW);

        let mut check_walk = HashSet::new();
        assert_eq!(
            table.id_for(":1.42", "/org/a11y/atspi/accessible/10", None, "push button", 0, &mut check_walk),
            id_btn,
            "live ID must survive LRU pruning"
        );
        assert_eq!(
            table.id_for(":1.42", "/org/a11y/atspi/accessible/11", Some(id_btn), "entry", 1, &mut check_walk),
            id_txt,
            "retained snapshot ID must survive LRU pruning"
        );

        // Complete window walk prunes unreferenced entries down to live + retained.
        table.prune_after_walk(&live_ids, &retained_ids, true);
        assert_eq!(table.len(), 2);
    }

    #[test]
    fn atspi_cycle_detection_terminates_on_cyclic_graphs() {
        let root = (":1.9".to_string(), "/root".to_string());
        let a = (":1.9".to_string(), "/a".to_string());
        let b = (":1.9".to_string(), "/b".to_string());

        // Graph with direct self-loop (/a -> /a), 2-cycle (/a <-> /b), and cycle back to /root.
        let visited = traverse_graph_cycle_safe(&root, 100, 48, |node| match node.1.as_str() {
            "/root" => vec![a.clone(), b.clone()],
            "/a" => vec![a.clone(), b.clone(), root.clone()],
            "/b" => vec![a.clone(), root.clone()],
            _ => Vec::new(),
        });
        assert_eq!(visited, vec![root, a, b]);
    }

    #[test]
    fn atspi_role_ids_preserve_password_and_core_interactive_roles() {
        assert_eq!(atspi_role_name(40), Some("password text"));
        assert!(is_password_node(atspi_role_name(40).unwrap_or(""), false));
        assert_eq!(atspi_role_name(43), Some("push button"));
        assert_eq!(atspi_role_name(7), Some("check box"));
        assert_eq!(atspi_role_name(62), Some("toggle button"));
        assert_eq!(atspi_role_name(79), Some("entry"));
        assert_eq!(atspi_role_name(61), Some("text"));
        assert_eq!(atspi_role_name(99_999), None);
    }

    #[test]
    fn shifted_chord_modifiers_add_shift_without_duplicating_and_refuse_missing_shift() -> TestResult {
        // Non-US layout where a chord key needs Shift: Shift keycode (50) is added automatically.
        assert_eq!(resolve_chord_modifiers(&[37], 50, true)?, vec![37, 50]);
        // Already holding Shift: does not duplicate keycode 50.
        assert_eq!(resolve_chord_modifiers(&[37, 50], 50, true)?, vec![37, 50]);
        // Unshifted key: preserves exact modifier set without Shift.
        assert_eq!(resolve_chord_modifiers(&[37], 50, false)?, vec![37]);
        // Key requires Shift but keyboard has no Shift keycode -> explicit error.
        assert!(resolve_chord_modifiers(&[37], 0, true).is_err());
        Ok(())
    }

    #[test]
    fn clipboard_target_filter_allows_plain_text_and_fails_closed_on_binary_or_rich_formats() {
        assert!(is_restorable_clipboard_targets(&["TARGETS", "TIMESTAMP", "UTF8_STRING", "STRING", "text/plain"]));
        assert!(is_restorable_clipboard_targets(&["UTF8_STRING", "text/plain;charset=utf-8"]));
        assert!(!is_restorable_clipboard_targets(&[]), "empty targets must fail closed");
        assert!(!is_restorable_clipboard_targets(&["TARGETS", "TIMESTAMP"]), "meta-only without text fails closed");
        assert!(
            !is_restorable_clipboard_targets(&["TARGETS", "UTF8_STRING", "image/png"]),
            "image clipboard must fail closed to avoid destroying user image"
        );
        assert!(
            !is_restorable_clipboard_targets(&["TARGETS", "UTF8_STRING", "text/uri-list"]),
            "file copy clipboard must fail closed"
        );
        assert!(
            !is_restorable_clipboard_targets(&["TARGETS", "UTF8_STRING", "text/html"]),
            "rich HTML clipboard must fail closed"
        );
    }

    #[test]
    fn desktop_launch_validation_blocks_shells_traversal_and_password_managers() {
        assert!(is_safe_linux_app_id("org.gnome.Calculator"));
        assert!(!is_safe_linux_app_id("../bin/sh"));
        assert!(!is_safe_linux_app_id("--flag"));
        assert!(!is_safe_linux_app_id("app;id"));

        assert_eq!(
            parse_desktop_exec("/usr/bin/xterm -title test %u"),
            Some(("/usr/bin/xterm".into(), vec!["-title".into(), "test".into()]))
        );
        assert_eq!(parse_desktop_exec("/bin/sh -c 'id'"), None);
        assert_eq!(parse_desktop_exec("sudo /usr/bin/xterm"), None);
        assert_eq!(parse_desktop_exec("/usr/bin/keepassxc"), None);
        assert_eq!(parse_desktop_entry("[Desktop Entry]\nType=Link\nExec=/usr/bin/xterm\n"), None);

        // Direct driver defense-in-depth: blocked app refused even if called directly.
        let env = StartupEnv::default();
        let driver = LinuxDriver::new(&env);
        let stop = AtomicBool::new(false);
        let err =
            driver.launch_app_background("org.keepassxc.keepassxc", Instant::now() + Duration::from_secs(1), &stop);
        assert_eq!(err.err().and_then(|e| e.refusal), Some(RefusalCode::BlockedApp));

        let bad = driver.launch_app_background("bad;cmd", Instant::now() + Duration::from_secs(1), &stop);
        assert_eq!(bad.err().and_then(|e| e.refusal), Some(RefusalCode::InvalidAction));
    }

    #[test]
    fn wayland_only_linux_driver_does_not_hang_or_crash_and_reports_honest_refusals() {
        let env = StartupEnv {
            linux: LinuxEnvSnapshot {
                display: None,
                wayland_display: Some("wayland-0".into()),
                xdg_session_type: Some("wayland".into()),
                xdg_current_desktop: Some("GNOME".into()),
                ..LinuxEnvSnapshot::default()
            },
            ..StartupEnv::default()
        };
        let started = Instant::now();
        let driver = LinuxDriver::new(&env);
        let caps = driver.capabilities();
        let _perms = driver.permissions();
        let _sec = driver.session_security();
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "Wayland driver init + portal/lock probes must stay strictly bounded, took {:?}",
            started.elapsed()
        );
        assert!(caps.os_version.contains("Wayland"), "expected Wayland os_version, got {}", caps.os_version);
        assert!(!caps.foreground_input_lock, "Wayland without libei must not claim X11 foreground lock");
        let fg = driver.enter_foreground("fg-wayland", "test");
        assert_eq!(fg.err().and_then(|e| e.refusal), Some(RefusalCode::SurfaceIdentityUnproven));
    }

    // -------------------------------------------------------------------------------------------------
    // Round-2B Linux falsification fix unit tests
    // -------------------------------------------------------------------------------------------------

    #[test]
    fn atspi_no_cache_matches_upstream_libatspi_semantics() {
        // Upstream libatspi (`atspi-misc.c`): absent or exact `"0"` enables cache; ANY other value
        // (including empty string `""` and `"false"`) disables cache.
        assert!(!is_atspi_cache_disabled_env(None));
        assert!(!is_atspi_cache_disabled_env(Some(b"0")));
        assert!(is_atspi_cache_disabled_env(Some(b"")));
        assert!(is_atspi_cache_disabled_env(Some(b"false")));
        assert!(is_atspi_cache_disabled_env(Some(b"1")));
        assert!(is_atspi_cache_disabled_env(Some(b"anything")));
        assert_eq!(ROLE_PASSWORD_TEXT, 40);
        assert_eq!(atspi_role_name(ROLE_PASSWORD_TEXT), Some("password text"));
    }

    #[test]
    fn screen_lock_evaluation_fails_closed_on_unverified_logind_and_timeouts() {
        // Unverified `LockedHint=false` without an authoritative screensaver on a real desktop
        // (e.g. swaylock) MUST fail closed (locked == true).
        assert!(evaluate_screen_locked(ScreenLockInputs {
            verified_xvfb: false,
            session_probed_completely: true,
            any_locker_locked: false,
            any_locker_unlocked: false,
            any_owned_locker_failed: false,
            logind_locked_hint: Some(false),
            timed_out: false,
        }));

        // `LockedHint=true` is an immediate veto even if a screensaver reported unlocked or on Xvfb.
        assert!(evaluate_screen_locked(ScreenLockInputs {
            verified_xvfb: false,
            session_probed_completely: true,
            any_locker_locked: false,
            any_locker_unlocked: true,
            any_owned_locker_failed: false,
            logind_locked_hint: Some(true),
            timed_out: false,
        }));
        assert!(evaluate_screen_locked(ScreenLockInputs {
            verified_xvfb: true,
            session_probed_completely: true,
            any_locker_locked: false,
            any_locker_unlocked: false,
            any_owned_locker_failed: false,
            logind_locked_hint: Some(true),
            timed_out: false,
        }));

        // An earlier `GetActive=false` MUST NOT survive a later timeout or owned-locker failure.
        assert!(evaluate_screen_locked(ScreenLockInputs {
            verified_xvfb: false,
            session_probed_completely: false,
            any_locker_locked: false,
            any_locker_unlocked: true,
            any_owned_locker_failed: true,
            logind_locked_hint: Some(false),
            timed_out: false,
        }));
        assert!(evaluate_screen_locked(ScreenLockInputs {
            verified_xvfb: false,
            session_probed_completely: true,
            any_locker_locked: false,
            any_locker_unlocked: true,
            any_owned_locker_failed: false,
            logind_locked_hint: None,
            timed_out: true,
        }));

        // Authoritative unlock: screensaver explicitly answered `false`, all others clean, no veto.
        assert!(!evaluate_screen_locked(ScreenLockInputs {
            verified_xvfb: false,
            session_probed_completely: true,
            any_locker_locked: false,
            any_locker_unlocked: true,
            any_owned_locker_failed: false,
            logind_locked_hint: Some(false),
            timed_out: false,
        }));
        assert!(!evaluate_screen_locked(ScreenLockInputs {
            verified_xvfb: false,
            session_probed_completely: true,
            any_locker_locked: false,
            any_locker_unlocked: true,
            any_owned_locker_failed: false,
            logind_locked_hint: None,
            timed_out: false,
        }));

        // Verified headless Xvfb exemption holds ONLY when `verified_xvfb == true` and no locker vetoed.
        assert!(!evaluate_screen_locked(ScreenLockInputs {
            verified_xvfb: true,
            session_probed_completely: true,
            any_locker_locked: false,
            any_locker_unlocked: false,
            any_owned_locker_failed: false,
            logind_locked_hint: None,
            timed_out: false,
        }));
    }

    #[test]
    fn desktop_exec_parser_spec_compliance_and_canonical_symlink_enforcement() -> TestResult {
        // Quoted empty arguments `""` are preserved; `%%` unescapes to `%`; valid standalone codes strip.
        assert_eq!(
            parse_desktop_exec("/usr/bin/app --empty \"\" --pct %%100 %f %F %u %U %d %D %n %N %v %m"),
            Some(("/usr/bin/app".into(), vec!["--empty".into(), String::new(), "--pct".into(), "%100".into()]))
        );

        // `%c` (Name), `%k` (desktop path), and `%i` (`--icon` + Icon) expand per spec.
        let ctx = DesktopEntryContext {
            name: Some("My App"),
            icon: Some("my-app-icon"),
            desktop_path: Some("/usr/share/applications/my-app.desktop"),
        };
        assert_eq!(
            parse_desktop_exec_with_context("/usr/bin/app %i --name %c --from=%k --keep \"\" %%", &ctx),
            Some((
                "/usr/bin/app".into(),
                vec![
                    "--icon".into(),
                    "my-app-icon".into(),
                    "--name".into(),
                    "My App".into(),
                    "--from=/usr/share/applications/my-app.desktop".into(),
                    "--keep".into(),
                    String::new(),
                    "%".into(),
                ]
            ))
        );

        // `parse_desktop_entry_with_path` wires Name, Icon, and desktop file path automatically.
        let entry =
            "[Desktop Entry]\nType=Application\nName=Editor\nIcon=text-editor\nExec=/usr/bin/editor %i %c %k %U\n";
        assert_eq!(
            parse_desktop_entry_with_path(entry, Some(std::path::Path::new("/usr/share/applications/editor.desktop"))),
            Some((
                "/usr/bin/editor".into(),
                vec![
                    "--icon".into(),
                    "text-editor".into(),
                    "Editor".into(),
                    "/usr/share/applications/editor.desktop".into(),
                ]
            ))
        );

        // Unknown `%z` field codes and bare trailing `%` MUST be rejected.
        assert_eq!(parse_desktop_exec("/usr/bin/app %z"), None);
        assert_eq!(parse_desktop_exec("/usr/bin/app --fmt=%z"), None);
        assert_eq!(parse_desktop_exec("/usr/bin/app %"), None);
        assert_eq!(parse_desktop_exec("/usr/bin/app --icon=%i"), None);

        // Generic wrappers MUST be refused.
        for wrapper in
            ["env", "sh", "bash", "dash", "zsh", "python", "python3", "python3.12", "perl", "xdg-open", "gio"]
        {
            assert!(is_disallowed_launcher_binary(wrapper), "{wrapper} must be disallowed");
            assert_eq!(parse_desktop_exec(&format!("/usr/bin/{wrapper} arg")), None);
        }

        // Canonical symlink target enforcement: symlink with benign name pointing to a blocked binary
        // (`keepassxc`) or disallowed wrapper (`python3`) MUST be refused before spawning!
        use std::os::unix::fs::{PermissionsExt, symlink};
        let unique = format!("computah-exec-test-{}-{}", std::process::id(), Instant::now().elapsed().as_nanos());
        let tmp = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
        let make_exec = |name: &str| -> Result<std::path::PathBuf, String> {
            let p = tmp.join(name);
            std::fs::write(&p, b"#!/bin/sh\n").map_err(|e| e.to_string())?;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
            Ok(p)
        };
        let keepass = make_exec("keepassxc")?;
        let py = make_exec("python3.12")?;
        let good = make_exec("computah-safe-tool")?;

        let link_kp = tmp.join("innocent-notes");
        symlink(&keepass, &link_kp).map_err(|e| e.to_string())?;
        let link_py = tmp.join("innocent-launcher");
        symlink(&py, &link_py).map_err(|e| e.to_string())?;

        let trusted = [tmp.as_path()];
        let err_kp = resolve_and_verify_executable_in_dirs("innocent-notes", &trusted);
        assert_eq!(err_kp.err().and_then(|e| e.refusal), Some(RefusalCode::BlockedApp));

        let err_py = resolve_and_verify_executable_in_dirs("innocent-launcher", &trusted);
        assert_eq!(err_py.err().and_then(|e| e.refusal), Some(RefusalCode::BlockedApp));

        // Relative path refused; bare name outside trusted dirs refused; benign binary resolves canonically.
        assert_eq!(
            resolve_and_verify_executable_in_dirs("./computah-safe-tool", &trusted).err().and_then(|e| e.refusal),
            Some(RefusalCode::InvalidAction)
        );
        assert!(resolve_and_verify_executable_in_dirs("computah-safe-tool", &[]).is_err());
        let ok = resolve_and_verify_executable_in_dirs("computah-safe-tool", &trusted).map_err(|e| e.message)?;
        assert_eq!(ok, std::fs::canonicalize(&good).map_err(|e| e.to_string())?);

        drop(std::fs::remove_dir_all(&tmp));
        Ok(())
    }

    #[test]
    fn window_element_id_store_epoch_prevents_stale_walk_resurrection_after_unlease() {
        let mut store = WindowElementIdStore::default();
        let pid = 4242;
        let wid = 0x1001;

        // Observe #1 starts at epoch 0 and takes table.
        let epoch1 = store.epoch_for(pid);
        let mut table1 = store.take_if_epoch(pid, wid, epoch1);
        let mut used = HashSet::new();
        let id1 = table1.id_for(":1.42", "/org/a11y/atspi/accessible/1", None, "push button", 0, &mut used);
        assert_eq!(id1, 1);

        // Concurrent `stop` / `on_app_unleased(pid)` bumps the PID epoch before observe #1 publishes.
        let epoch2 = store.unlease(pid);
        assert_ne!(epoch1, epoch2);

        // Stale observe #1 tries to publish with epoch1 -> rejected, table NOT resurrected!
        assert!(!store.publish_if_epoch(pid, wid, epoch1, table1));
        assert!(!store.contains(pid, wid));

        // Fresh observe #2 starts at epoch2 and publishes cleanly.
        let mut table2 = store.take_if_epoch(pid, wid, epoch2);
        let mut used2 = HashSet::new();
        let _ = table2.id_for(":1.42", "/org/a11y/atspi/accessible/2", None, "entry", 0, &mut used2);
        assert!(store.publish_if_epoch(pid, wid, epoch2, table2));
        assert!(store.contains(pid, wid));

        // Another unlease clears the table cleanly.
        let _ = store.unlease(pid);
        assert!(!store.contains(pid, wid));
    }

    #[test]
    fn xkb_group_level_resolution_respects_active_group_and_shift() {
        // Keycode with group 0 = ('a', 'A'), group 1 = ('q', 'Q') (e.g. AZERTY in group 1).
        let syms = [u64::from(b'a'), u64::from(b'A'), u64::from(b'q'), u64::from(b'Q')];
        assert_eq!(resolve_keysym_in_levels(u64::from(b'a'), 0, &syms), Some(false));
        assert_eq!(resolve_keysym_in_levels(u64::from(b'A'), 0, &syms), Some(true));
        assert_eq!(resolve_keysym_in_levels(u64::from(b'q'), 0, &syms), None);
        assert_eq!(resolve_keysym_in_levels(u64::from(b'q'), 1, &syms), Some(false));
        assert_eq!(resolve_keysym_in_levels(u64::from(b'Q'), 1, &syms), Some(true));
        assert_eq!(resolve_keysym_in_levels(u64::from(b'a'), 1, &syms), None);
        // Empty group 1 falls back to group 0 (implicit X11 rule).
        let g0_only = [u64::from(b'z'), 0, 0, 0];
        assert_eq!(resolve_keysym_in_levels(u64::from(b'Z'), 1, &g0_only), Some(true));
    }

    #[test]
    fn dbus_connect_deadline_bounds_stalled_unix_socket() -> TestResult {
        use std::os::unix::net::UnixListener;
        let sock_path = std::env::temp_dir().join(format!("computah-stalled-dbus-{}.sock", std::process::id()));
        drop(std::fs::remove_file(&sock_path));
        let listener = UnixListener::bind(&sock_path).map_err(|e| e.to_string())?;
        // Accept one connection and hold it open silently (simulating a wedged dbus-daemon).
        let _acceptor = thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                thread::sleep(Duration::from_secs(2));
                drop(stream);
            }
        });
        let addr = format!("unix:path={}", sock_path.display());
        let started = Instant::now();
        let res = probe_dbus_address_bounded(&addr, Duration::from_millis(120));
        let elapsed = started.elapsed();
        drop(std::fs::remove_file(&sock_path));
        assert!(res.is_err(), "stalled D-Bus socket must fail with timeout");
        assert!(
            elapsed < Duration::from_millis(400),
            "bounded D-Bus connect must not stall past deadline, took {elapsed:?}"
        );
        Ok(())
    }

    #[test]
    #[ignore = "needs Xvfb (+Composite +XTEST), session D-Bus with AT-SPI2, and python3-gi GTK 3"]
    fn live_xvfb_sigkill_recovery_and_non_grabbing_escape() -> TestResult {
        struct XvfbGuard(Option<std::process::Child>);
        impl Drop for XvfbGuard {
            fn drop(&mut self) {
                if let Some(mut c) = self.0.take() {
                    drop(c.kill());
                    drop(c.wait());
                }
            }
        }
        let disp_num = 87u32;
        let display = format!(":{disp_num}");
        let sock = format!("/tmp/.X11-unix/X{disp_num}");
        let start_xvfb = || -> Result<std::process::Child, String> {
            let child = Command::new("Xvfb")
                .args([&display, "-screen", "0", "1280x800x24", "+extension", "Composite", "+extension", "XTEST"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("spawn Xvfb: {e}"))?;
            let wait_until = Instant::now() + Duration::from_secs(5);
            while !std::path::Path::new(&sock).exists() {
                if Instant::now() >= wait_until {
                    return Err(format!("Xvfb socket {sock} never appeared"));
                }
                thread::sleep(Duration::from_millis(30));
            }
            thread::sleep(Duration::from_millis(100));
            Ok(child)
        };

        let mut xvfb = XvfbGuard(Some(start_xvfb()?));
        let base_env = StartupEnv::capture();
        let env = StartupEnv {
            linux: LinuxEnvSnapshot {
                display: Some(display.clone()),
                at_spi_bus_address: base_env.linux.at_spi_bus_address,
                ..LinuxEnvSnapshot::default()
            },
            ..StartupEnv::default()
        };
        let driver: Arc<dyn SurfaceDriver> = create_native_driver(&env);
        let caps = driver.capabilities();
        assert!(caps.os_version.contains("HeadlessVirtual"), "expected verified Xvfb: {caps:?}");
        assert!(!caps.background_input_routing && caps.occlusion_proof_capture);
        assert!(!driver.session_security().0, "live verified Xvfb should be unlocked");

        // Spawn GTK3 app on our private `:87` Xvfb to verify non-grabbing Escape!
        let mut child = Command::new("python3")
            .arg("-c")
            .arg(GTK_APP)
            .arg("app")
            .env("DISPLAY", &display)
            .env("PYTHONIOENCODING", "utf-8")
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| format!("spawn gtk app on {display}: {e}"))?;
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let app = GtkChild { proc: child, lines, tag: "esc-app" };
        let app_xid = app.ready_xid()?;
        let pid = app.pid();

        let wait_win = Instant::now() + Duration::from_secs(8);
        while driver.list_windows(Some(pid)).map_err(|e| e.message)?.iter().all(|w| w.window_id != app_xid) {
            if Instant::now() >= wait_win {
                return Err("window never appeared on :87".to_string());
            }
            thread::sleep(Duration::from_millis(150));
        }

        let engine = ComputerEngine::with_memory_journal(Arc::clone(&driver));
        let start = engine
            .start(&StartRequest {
                session_id: "linux-esc-sigkill".to_string(),
                app_id: None,
                pid: Some(pid),
                window_id: Some(app_xid),
                permission_fingerprint: "fp".to_string(),
                delivery_mode: DeliveryMode::Foreground,
                reset_user_stop: false,
                launch_if_closed: false,
            })
            .map_err(|e| format!("start: {e:?}"))?;
        let s = Session { engine, lease_id: start.lease_id };
        let fg = s
            .engine
            .foreground(&ForegroundRequest {
                lease_id: s.lease_id.clone(),
                reason: "escape-proof".into(),
                max_duration_ms: None,
            })
            .map_err(|e| format!("foreground: {e:?}"))?;

        // 1. Synthetic PressKey("escape"): MUST reach the GTK app (not swallowed by XGrabKey)
        //    AND MUST NOT self-abort the foreground reservation!
        let eff = s.act(DeliveryMode::Foreground, ActionKind::PressKey { chord: "escape".into(), target: None })?;
        assert!(eff.refusal_code().is_none(), "synthetic Escape should succeed: {eff:?}");
        app.wait_for("synthetic Escape reaching GTK app", |l| l == "KEY Escape ctrl=False")?;
        thread::sleep(Duration::from_millis(120));
        assert!(
            driver.take_escape_triggered().is_none(),
            "synthetic PressKey('escape') must NOT self-abort foreground!"
        );
        // Verify foreground is still alive by sending another key ('a').
        let eff2 = s.act(DeliveryMode::Foreground, ActionKind::PressKey { chord: "a".into(), target: None })?;
        assert!(eff2.refusal_code().is_none(), "foreground must still be active after synthetic Escape: {eff2:?}");
        app.wait_for("subsequent 'a' key", |l| l == "KEY a ctrl=False")?;

        // Capture a valid snapshot before the external Escape so `act_on` exercises the engine's
        // foreground/lease revocation path directly without failing early in `observe`.
        let snap_before_ext_esc = s.observe(false)?;

        // Wait past the short 250ms synthetic Escape suppression window, then inject an EXTERNAL
        // client Escape via XTest on a separate connection (simulating physical/other-client Escape).
        thread::sleep(Duration::from_millis(320));
        let ext_esc = r#"
import ctypes, os
x11 = ctypes.CDLL("libX11.so.6")
xtst = ctypes.CDLL("libXtst.so.6")
x11.XOpenDisplay.restype = ctypes.c_void_p
x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
x11.XKeysymToKeycode.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
x11.XKeysymToKeycode.restype = ctypes.c_uint8
xtst.XTestFakeKeyEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]
x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
dpy = x11.XOpenDisplay(os.environ["DISPLAY"].encode())
assert dpy
kc = x11.XKeysymToKeycode(dpy, 0xff1b)
assert kc
xtst.XTestFakeKeyEvent(dpy, kc, 1, 0)
xtst.XTestFakeKeyEvent(dpy, kc, 0, 0)
x11.XSync(dpy, 0)
x11.XCloseDisplay(dpy)
"#;
        let status = Command::new("python3")
            .arg("-c")
            .arg(ext_esc)
            .env("DISPLAY", &display)
            .status()
            .map_err(|e| format!("external escape script: {e}"))?;
        assert!(status.success(), "external XTest Escape script failed");

        // External Escape MUST reach the GTK app (non-grabbing!) AND trigger foreground abort!
        app.wait_for("external Escape reaching GTK app", |l| l == "KEY Escape ctrl=False")?;
        let abort_deadline = Instant::now() + Duration::from_secs(2);
        let mut aborted = false;
        while Instant::now() < abort_deadline {
            let eff = s.act_on(
                &snap_before_ext_esc,
                DeliveryMode::Foreground,
                ActionKind::PressKey { chord: "b".into(), target: None },
            );
            if matches!(
                eff.refusal_code(),
                Some(RefusalCode::UserActive | RefusalCode::LeaseRevoked | RefusalCode::ForegroundBusy)
            ) || driver.take_escape_triggered().as_deref() == Some(fg.foreground_id.as_str())
            {
                aborted = true;
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert!(aborted, "external Escape MUST abort the foreground reservation");
        drop(app);

        // 2. Live Xvfb SIGKILL disconnect & recovery proof (no crash, no hang, no XCloseDisplay hang).
        if let Some(mut proc) = xvfb.0.take() {
            drop(proc.kill());
            drop(proc.wait());
        }
        drop(std::fs::remove_file(&sock));
        thread::sleep(Duration::from_millis(100));

        // While Xvfb is dead: list_windows must fail cleanly without crashing/hanging, and
        // live Xvfb lock exemption MUST be dropped (fail closed).
        let dead_res = driver.list_windows(None);
        println!("after Xvfb SIGKILL list_windows -> {dead_res:?}");
        assert!(driver.session_security().0, "once Xvfb dies, headless lock exemption must drop (fail closed)");

        // Restart fresh Xvfb on `:87` and confirm clean reconnect + SO_PEERCRED re-verification!
        xvfb.0 = Some(start_xvfb()?);
        let recovered_caps = driver.capabilities();
        println!("after Xvfb restart capabilities -> {recovered_caps:?}");
        assert!(
            recovered_caps.os_version.contains("HeadlessVirtual"),
            "reconnect must re-verify Xvfb via SO_PEERCRED: {recovered_caps:?}"
        );
        assert!(!recovered_caps.background_input_routing && recovered_caps.occlusion_proof_capture);
        assert!(driver.list_windows(None).is_ok(), "list_windows must succeed after Xvfb restart");
        assert!(!driver.session_security().0, "restored verified Xvfb should be unlocked again");
        Ok(())
    }

    // -------------------------------------------------------------------------------------------------
    // Drawing-board Linux redesign unit tests (no Xvfb/D-Bus required)
    // -------------------------------------------------------------------------------------------------

    #[test]
    fn screen_reader_gate_blocks_non_headless_desktops_and_gnome() {
        // Real non-headless desktop sessions must NEVER flip ScreenReaderEnabled unless opted in.
        assert!(!should_enable_screen_reader_for_session(false, None, false));
        assert!(!should_enable_screen_reader_for_session(false, Some("XFCE"), false));
        assert!(!should_enable_screen_reader_for_session(false, Some("KDE"), false));
        assert!(!should_enable_screen_reader_for_session(false, Some("ubuntu:GNOME"), false));
        // Explicit opt-in always wins.
        assert!(should_enable_screen_reader_for_session(false, Some("ubuntu:GNOME"), true));
        // Headless virtual session avoids GNOME/Orca desktops, allows plain headless / XFCE / Openbox.
        assert!(!should_enable_screen_reader_for_session(true, Some("GNOME"), false));
        assert!(should_enable_screen_reader_for_session(true, Some("XFCE"), false));
        assert!(should_enable_screen_reader_for_session(true, None, false));
    }

    #[test]
    fn merge_atspi_apps_prefers_populated_object_per_pid() {
        // Qt/Chromium often register an empty placeholder application object before the populated one.
        let merged = merge_atspi_apps_by_pid(vec![
            AtSpiAppCandidate { pid: 42, name: Some("".into()), child_count: 0 },
            AtSpiAppCandidate { pid: 99, name: Some("Notes".into()), child_count: 1 },
            AtSpiAppCandidate { pid: 42, name: Some("QtDesigner".into()), child_count: 3 },
            AtSpiAppCandidate { pid: 42, name: Some("electron".into()), child_count: 0 },
        ]);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0], AtSpiAppCandidate { pid: 42, name: Some("QtDesigner".into()), child_count: 3 });
        assert_eq!(merged[1], AtSpiAppCandidate { pid: 99, name: Some("Notes".into()), child_count: 1 });
    }

    #[test]
    fn generic_runtime_apps_populate_name_from_primary_title_even_when_singleton() {
        assert!(is_generic_runtime("electron"));
        assert!(is_generic_runtime("python3"));
        assert!(is_generic_runtime("java"));
        assert!(!is_generic_runtime("firefox"));

        let mut apps = vec![
            AppInfo {
                app_id: "electron".into(),
                name: "electron".into(),
                pid: 101,
                bundle_path: Some("/usr/bin/electron".into()),
                code_identity: None,
                active: true,
                hidden: false,
            },
            AppInfo {
                app_id: "python3".into(),
                name: "python3".into(),
                pid: 201,
                bundle_path: Some("/usr/bin/python3".into()),
                code_identity: None,
                active: false,
                hidden: false,
            },
            AppInfo {
                app_id: "python3".into(),
                name: "python3".into(),
                pid: 202,
                bundle_path: Some("/usr/bin/python3".into()),
                code_identity: None,
                active: false,
                hidden: false,
            },
            AppInfo {
                app_id: "gedit".into(),
                name: "Text Editor".into(),
                pid: 301,
                bundle_path: Some("/usr/bin/gedit".into()),
                code_identity: None,
                active: false,
                hidden: false,
            },
        ];
        let titles = HashMap::from([
            (101u32, "Desktop Mail Client".to_string()),
            (201u32, "Invoice Viewer".to_string()),
            (202u32, "Chart Tool".to_string()),
            (301u32, "draft.txt - Text Editor".to_string()),
        ]);
        disambiguate_linux_apps(&mut apps, &titles);

        // Single generic runtime keeps clean app_id AND gets primary window title as name!
        assert_eq!(apps[0].app_id, "electron");
        assert_eq!(apps[0].name, "Desktop Mail Client");
        // Multiple generic runtimes get `#pid` disambiguation AND primary window titles!
        assert_eq!(apps[1].app_id, "python3#201");
        assert_eq!(apps[1].name, "Invoice Viewer");
        assert_eq!(apps[2].app_id, "python3#202");
        assert_eq!(apps[2].name, "Chart Tool");
        // Native non-generic singleton keeps its own app name untouched.
        assert_eq!(apps[3].app_id, "gedit");
        assert_eq!(apps[3].name, "Text Editor");
    }

    #[test]
    fn tree_needs_web_settle_detects_empty_document_web_and_root_only_web_frame() {
        let mk = |id: u32, role: &str, children: Vec<u32>| AxNode {
            id,
            parent_id: None,
            depth: 0,
            flags: AxFlags::default(),
            role: role.into(),
            label: String::new(),
            value: None,
            value_total_chars: None,
            bounds: None,
            shortcut: None,
            secondary_actions: Vec::new(),
            children,
        };
        let empty_doc = vec![mk(1, "frame", vec![2]), mk(2, "document web", vec![])];
        assert!(tree_needs_web_settle(&empty_doc, false));
        let populated_doc = vec![mk(1, "frame", vec![2]), mk(2, "document web", vec![3]), mk(3, "push button", vec![])];
        assert!(!tree_needs_web_settle(&populated_doc, true));
        let root_only = vec![mk(1, "frame", vec![])];
        assert!(tree_needs_web_settle(&root_only, true));
        assert!(!tree_needs_web_settle(&root_only, false));
    }

    #[test]
    fn observe_window_picker_surfaces_unfocused_modal_and_transient_dialogs() {
        let parent = ObserveWindowCandidate {
            window_id: 0x100,
            compositor_window_id: Some(0x100),
            has_atspi: true,
            has_title: true,
            bounds: Rect { x: 0.0, y: 0.0, width: 1000.0, height: 700.0 },
            focused: true,
            minimized: false,
            viewable: true,
            transient_for: None,
            is_modal: false,
        };
        let unfocused_modal = ObserveWindowCandidate {
            window_id: 0x200,
            compositor_window_id: Some(0x200),
            has_atspi: true,
            has_title: true,
            bounds: Rect { x: 200.0, y: 200.0, width: 320.0, height: 180.0 },
            focused: false,
            minimized: false,
            viewable: true,
            transient_for: Some(0x100),
            is_modal: true,
        };
        let candidates = [parent, unfocused_modal];
        // Default observe (`None`) surfaces the smaller unfocused modal dialog over the parent.
        assert_eq!(pick_observe_window_index(&candidates, None, false), Some(1));
        // Lease-bound parent without explicit `window_id` ALSO surfaces its transient modal dialog.
        assert_eq!(pick_observe_window_index(&candidates, Some(0x100), false), Some(1));
        // Explicit `window_id` strictly honors the caller's chosen window.
        assert_eq!(pick_observe_window_index(&candidates, Some(0x100), true), Some(0));
    }

    #[test]
    fn editable_state_write_gate_and_stale_rebind_candidate_selection() {
        let mk_state = |bits: &[u32]| {
            let mut words = [0u32; 2];
            for &b in bits {
                words[(b / 32) as usize] |= 1 << (b % 32);
            }
            StateSet::from_words(&words)
        };
        assert_eq!((state::DEFUNCT, state::EDITABLE, state::READ_ONLY), (6, 7, 43));
        assert!(editable_state_allows_write(mk_state(&[state::ENABLED, state::EDITABLE])));
        assert!(!editable_state_allows_write(mk_state(&[state::ENABLED])));
        assert!(!editable_state_allows_write(mk_state(&[state::ENABLED, state::EDITABLE, state::READ_ONLY])));

        assert!(roles_compatible_for_rebind("push button", "PUSH BUTTON"));
        assert!(roles_compatible_for_rebind("entry", "text"));
        assert!(!roles_compatible_for_rebind("push button", "check box"));

        let exp = Rect { x: 100.0, y: 200.0, width: 80.0, height: 30.0 };
        let cands = vec![
            RebindCandidate {
                role: "push button".into(),
                label: "Save".into(),
                bounds: Some(Rect { x: 400.0, y: 200.0, width: 80.0, height: 30.0 }),
            },
            RebindCandidate {
                role: "push button".into(),
                label: "Save".into(),
                bounds: Some(Rect { x: 112.0, y: 205.0, width: 80.0, height: 30.0 }),
            },
        ];
        assert_eq!(pick_best_rebind_candidate("push button", "Save", Some(exp), &cands), Some(1));

        // Ambiguous ties at identical proximity must fail closed.
        let tied = vec![
            RebindCandidate { role: "push button".into(), label: "Save".into(), bounds: Some(exp) },
            RebindCandidate { role: "push button".into(), label: "Save".into(), bounds: Some(exp) },
        ];
        assert_eq!(pick_best_rebind_candidate("push button", "Save", Some(exp), &tied), None);
    }

    #[test]
    fn managed_table_probe_coords_and_viewport_sample_points_stay_bounded() {
        let coords = select_table_probe_coords(10_000, 1_000, &[500, 501], &[2], 64);
        assert!(coords.len() <= 64);
        assert_eq!(coords[0], (500, 2));
        assert_eq!(coords[1], (501, 2));
        assert!(coords.contains(&(0, 0)));

        let pts = viewport_sample_points(Rect { x: 100.0, y: 50.0, width: 400.0, height: 200.0 }, 8, 4);
        assert_eq!(pts.len(), 32);
        assert!(pts.iter().all(|&(x, y)| (100..=500).contains(&x) && (50..=250).contains(&y)));
        assert!(viewport_sample_points(Rect { x: 0.0, y: 0.0, width: 4.0, height: 4.0 }, 8, 4).is_empty());
    }

    #[test]
    fn virtual_display_size_clamping_and_owned_background_gate() {
        assert_eq!(clamp_virtual_display_size(200, 100), (640, 480));
        assert_eq!(clamp_virtual_display_size(9999, 9999), (3840, 2160));
        assert_eq!(clamp_virtual_display_size(1280, 720), (1280, 720));
        assert!(allow_headless_virtual_background_input(true));
        assert!(!allow_headless_virtual_background_input(false));
        let driver = LinuxDriver::new(&StartupEnv::default());
        assert!(!driver.is_owned_virtual_display());
    }

    #[test]
    #[ignore = "needs Xvfb installed on Linux"]
    fn live_linux_virtual_display_lifecycle_zero_zombies() -> TestResult {
        let driver = LinuxDriver::new(&StartupEnv::default());
        assert!(!driver.is_owned_virtual_display());

        let disp = driver.create_virtual_display(1280, 720, false, Some("Proof")).map_err(|e| e.message)?;
        assert_eq!((disp.bounds.width, disp.bounds.height), (1280.0, 720.0));
        let (x_display, dbus_addr) =
            driver.virtual_display_env(disp.display_id).ok_or("missing virtual display env")?;
        println!("created Linux virtual display id={} DISPLAY={x_display} DBUS={dbus_addr:?}", disp.display_id);
        assert!(driver.is_owned_virtual_display_name(&x_display));
        assert!(
            driver.list_displays().map_err(|e| e.message)?.iter().any(|d| d.display_id == disp.display_id),
            "list_displays must include active virtual display"
        );

        // A driver targeting the computah-owned display sees `is_owned_virtual_display() == true`.
        let owned_env = StartupEnv {
            linux: LinuxEnvSnapshot { display: Some(x_display.clone()), ..LinuxEnvSnapshot::default() },
            ..StartupEnv::default()
        };
        let owned_driver = LinuxDriver::new(&owned_env);
        assert!(owned_driver.is_owned_virtual_display(), "owned display must be recognized as owned");
        assert!(owned_driver.capabilities().background_input_routing);
        drop(owned_driver);

        // Teardown removes display cleanly and leaves zero zombie child processes.
        let removed = driver.remove_virtual_display(disp.display_id).map_err(|e| e.message)?;
        assert!(removed, "remove_virtual_display must return true");
        assert!(!driver.is_owned_virtual_display_name(&x_display));
        assert!(!driver.remove_virtual_display(disp.display_id).map_err(|e| e.message)?);

        // Verify zero zombie (`Z`) children of this test process.
        let my_pid = std::process::id();
        let zombies: Vec<String> = std::fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let stat = std::fs::read_to_string(e.path().join("stat")).ok()?;
                let rparen = stat.rfind(')')?;
                let fields: Vec<&str> = stat[rparen + 2..].split_whitespace().collect();
                let state_ch = *fields.first()?;
                let ppid: u32 = fields.get(1)?.parse().ok()?;
                (ppid == my_pid && state_ch == "Z").then_some(stat)
            })
            .collect();
        assert!(zombies.is_empty(), "found zombie child processes after remove_virtual_display: {zombies:?}");
        Ok(())
    }

    #[test]
    #[ignore = "needs DISPLAY on Xvfb (+Composite +XTEST), session D-Bus with AT-SPI2, and python3-gi GTK 3"]
    fn live_xvfb_readonly_editable_and_stale_rebind_and_virtual_table() -> TestResult {
        let script = r#"
import gi, sys
gi.require_version('Gtk', '3.0')
from gi.repository import Gtk, GLib
out = lambda *a: print(*a, flush=True)

win = Gtk.Window(title='Redesign Proof Fixture')
win.set_default_size(640, 520)
win.move(30, 30)
vbox = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6)

ro = Gtk.Entry()
ro.set_text('immutable-value')
ro.set_editable(False)
ro.get_accessible().set_name('ReadOnlyField')

rw = Gtk.Entry()
rw.set_text('before')
rw.get_accessible().set_name('EditableField')

btn_holder = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=4)
btn_clicks = [0]
def make_btn():
    b = Gtk.Button(label='Dynamic Action')
    b.connect('clicked', lambda _: (btn_clicks.__setitem__(0, btn_clicks[0] + 1), out('DYNAMIC_CLICKED', btn_clicks[0])))
    return b
cur_btn = [make_btn()]
btn_holder.pack_start(cur_btn[0], False, False, 0)

def replace_btn(_):
    btn_holder.remove(cur_btn[0])
    cur_btn[0].destroy()
    cur_btn[0] = make_btn()
    btn_holder.pack_start(cur_btn[0], False, False, 0)
    btn_holder.show_all()
    out('REPLACED')

swap_btn = Gtk.Button(label='Rebuild Dynamic Button')
swap_btn.connect('clicked', replace_btn)

store = Gtk.ListStore(str, str)
for i in range(150):
    store.append([f'Row-{i:03d}', f'Val-{i:03d}'])
tv = Gtk.TreeView(model=store)
for idx, title in enumerate(['Key', 'Value']):
    col = Gtk.TreeViewColumn(title, Gtk.CellRendererText(), text=idx)
    tv.append_column(col)
sw = Gtk.ScrolledWindow()
sw.set_size_request(600, 260)
sw.add(tv)

for w in (ro, rw, btn_holder, swap_btn, sw):
    vbox.pack_start(w, False, False, 0)
win.add(vbox)
win.show_all()
GLib.timeout_add(400, lambda: (out('READY', win.get_window().get_xid()), False)[1])
Gtk.main()
"#;
        let mut proc = Command::new("python3")
            .arg("-c")
            .arg(script)
            .env("PYTHONIOENCODING", "utf-8")
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| format!("spawn fixture: {e}"))?;
        let stdout = proc.stdout.take().ok_or("no stdout")?;
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let app = GtkChild { proc, lines, tag: "fixture" };
        let app_xid = app.ready_xid()?;
        let pid = app.pid();

        let driver: Arc<dyn SurfaceDriver> = create_native_driver(&StartupEnv::capture());
        let engine = ComputerEngine::with_memory_journal(Arc::clone(&driver));
        let deadline = Instant::now() + Duration::from_secs(8);
        while driver.list_windows(Some(pid)).map_err(|e| e.message)?.iter().all(|w| w.window_id != app_xid) {
            if Instant::now() >= deadline {
                return Err("fixture window never appeared".to_string());
            }
            thread::sleep(Duration::from_millis(100));
        }
        let start = engine
            .start(&StartRequest {
                session_id: "linux-redesign-proof".into(),
                app_id: None,
                pid: Some(pid),
                window_id: Some(app_xid),
                permission_fingerprint: "fp".into(),
                delivery_mode: DeliveryMode::Background,
                reset_user_stop: false,
                launch_if_closed: false,
            })
            .map_err(|e| format!("start: {e:?}"))?;
        let s = Session { engine, lease_id: start.lease_id };

        let obs = loop {
            let obs = s.observe(false)?;
            if obs.elements.iter().any(|e| e.label == "Dynamic Action") {
                break obs;
            }
            if Instant::now() >= deadline {
                return Err(format!("fixture tree incomplete:\n{}", obs.tree_markdown));
            }
            thread::sleep(Duration::from_millis(150));
        };

        // 1. Read-only EditableText must NEVER report Confirmed (and must not mutate).
        let ro_el = element(&obs, "", "ReadOnlyField")?.clone();
        let ro_eff = s.act_on(
            &obs,
            DeliveryMode::Background,
            ActionKind::SetValue { target: target(&ro_el), value: "hacked".into() },
        );
        assert!(!ro_eff.is_confirmed(), "read-only EditableText must NEVER confirm: {ro_eff:?}");

        // 2. Normal editable Entry confirms via read-back.
        let rw_el = element(&obs, "", "EditableField")?.clone();
        let rw_eff = s.act_on(
            &obs,
            DeliveryMode::Background,
            ActionKind::SetValue { target: target(&rw_el), value: "updated-ok".into() },
        );
        assert!(rw_eff.is_confirmed(), "editable Entry must confirm via read-back: {rw_eff:?}");

        // 3. Stale-element rebind: destroy + recreate Dynamic Action button, then click OLD snapshot ref!
        let dyn_el = element(&obs, "push button", "Dynamic Action")?.clone();
        let swap_el = element(&obs, "push button", "Rebuild Dynamic Button")?.clone();
        let swap_eff = s.act_on(
            &obs,
            DeliveryMode::Background,
            click(ActionTarget::Element(target(&swap_el)), MouseButton::Left, vec![]),
        );
        assert!(swap_eff.refusal_code().is_none(), "swap click failed: {swap_eff:?}");
        app.wait_for("button replaced", |l| l == "REPLACED")?;
        thread::sleep(Duration::from_millis(120));

        // Click using OLD `obs` snapshot where `dyn_el`'s AT-SPI object path is now dead/defunct!
        let rebind_eff = s.act_on(
            &obs,
            DeliveryMode::Background,
            click(ActionTarget::Element(target(&dyn_el)), MouseButton::Left, vec![]),
        );
        assert!(rebind_eff.refusal_code().is_none(), "stale-element rebind must recover: {rebind_eff:?}");
        app.wait_for("rebound dynamic button click", |l| l == "DYNAMIC_CLICKED 1")?;

        // 4. Large virtual table (150 rows = 300 cells > 64, MANAGES_DESCENDANTS) returns visible cells!
        let table_cells: Vec<&ElementSummary> = obs
            .elements
            .iter()
            .filter(|e| e.role == "table cell" || e.label.starts_with("Row-") || e.label.starts_with("Val-"))
            .collect();
        println!("virtual table cells surfaced: {}", table_cells.len());
        assert!(!table_cells.is_empty(), "MANAGES_DESCENDANTS table (>64 children) must surface visible cells");
        Ok(())
    }

    #[test]
    #[ignore = "needs DISPLAY on Xvfb with openbox, session D-Bus with AT-SPI2, and python3-gi GTK 3"]
    fn live_xvfb_unfocused_modal_dialog_surfacing_and_point_hits() -> TestResult {
        let script = r#"
import gi
gi.require_version('Gtk', '3.0')
from gi.repository import Gtk, GLib
out = lambda *a: print(*a, flush=True)

parent = Gtk.Window(title='Parent App Window')
parent.set_default_size(640, 480)
parent.move(40, 40)
parent.add(Gtk.Label(label='Parent Body'))
parent.show_all()

def open_modal():
    dlg = Gtk.Dialog(title='Confirm Action', transient_for=parent, modal=True)
    dlg.set_focus_on_map(False)
    dlg.set_accept_focus(False)
    dlg.set_default_size(300, 160)
    dlg.move(160, 160)
    box = dlg.get_content_area()
    btn = Gtk.Button(label='Approve Modal')
    btn.connect('clicked', lambda _: out('MODAL_CLICKED'))
    box.pack_start(btn, True, True, 8)
    dlg.show_all()
    GLib.timeout_add(300, lambda: (out('READY', parent.get_window().get_xid(), dlg.get_window().get_xid()), False)[1])
    return False

GLib.timeout_add(300, open_modal)
Gtk.main()
"#;
        let mut proc = Command::new("python3")
            .arg("-c")
            .arg(script)
            .env("PYTHONIOENCODING", "utf-8")
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| format!("spawn modal fixture: {e}"))?;
        let stdout = proc.stdout.take().ok_or("no stdout")?;
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let app = GtkChild { proc, lines, tag: "modal" };
        let ready = app.wait_for("READY", |l| l.starts_with("READY "))?;
        let parts: Vec<&str> = ready.split_whitespace().collect();
        let parent_xid: u64 = parts.get(1).and_then(|s| s.parse().ok()).ok_or("missing parent xid")?;
        let dialog_xid: u64 = parts.get(2).and_then(|s| s.parse().ok()).ok_or("missing dialog xid")?;
        let pid = app.pid();

        let driver: Arc<dyn SurfaceDriver> = create_native_driver(&StartupEnv::capture());
        let engine = ComputerEngine::with_memory_journal(Arc::clone(&driver));
        let deadline = Instant::now() + Duration::from_secs(8);
        while driver.list_windows(Some(pid)).map_err(|e| e.message)?.len() < 2 {
            if Instant::now() >= deadline {
                return Err("parent + modal dialog windows never appeared".to_string());
            }
            thread::sleep(Duration::from_millis(100));
        }

        // Start lease bound to parent window (no explicit window override on observe).
        let start = engine
            .start(&StartRequest {
                session_id: "linux-modal-proof".into(),
                app_id: None,
                pid: Some(pid),
                window_id: Some(parent_xid),
                permission_fingerprint: "fp".into(),
                delivery_mode: DeliveryMode::Foreground,
                reset_user_stop: false,
                launch_if_closed: false,
            })
            .map_err(|e| format!("start: {e:?}"))?;
        let s = Session { engine, lease_id: start.lease_id };

        // 1. Default `observe` (with `explicit_window = false`) MUST surface the unfocused modal dialog!
        let obs = loop {
            let obs = s.observe(true)?;
            if obs.elements.iter().any(|e| e.label == "Approve Modal") {
                break obs;
            }
            if Instant::now() >= deadline {
                return Err(format!("observe did not surface unfocused modal dialog:\n{}", obs.tree_markdown));
            }
            thread::sleep(Duration::from_millis(150));
        };
        assert_eq!(obs.window_id, dialog_xid, "observe must surface the modal dialog window");

        // 2. Also verify `point_hits` accepts clicking the modal dialog even from a parent-bound snapshot!
        let modal_btn = element(&obs, "push button", "Approve Modal")?.clone();
        let mc = modal_btn.bounds.ok_or("modal button missing bounds")?.center();
        let parent_obs = s
            .engine
            .observe(&ObserveRequest {
                lease_id: s.lease_id.clone(),
                window_id: Some(parent_xid),
                include_screenshot: true,
                disable_diffing: true,
                ..ObserveRequest::default()
            })
            .map_err(|e| format!("parent observe: {e:?}"))?;
        let fg = s
            .engine
            .foreground(&ForegroundRequest {
                lease_id: s.lease_id.clone(),
                reason: "modal-click".into(),
                max_duration_ms: None,
            })
            .map_err(|e| format!("foreground: {e:?}"))?;
        let eff = s.act_on(&parent_obs, DeliveryMode::Foreground, click(shot_point(&parent_obs, mc), MouseButton::Left, vec![]));
        assert_ne!(
            eff.refusal_code(),
            Some(RefusalCode::CoveredTarget),
            "clicking same-PID transient modal dialog must NOT be rejected as CoveredTarget: {eff:?}"
        );
        app.wait_for("modal button click", |l| l == "MODAL_CLICKED")?;
        s.engine
            .end_foreground(&EndForegroundRequest {
                lease_id: s.lease_id.clone(),
                foreground_id: Some(fg.foreground_id),
                reason: None,
            })
            .map_err(|e| format!("end_foreground: {e:?}"))?;
        Ok(())
    }

    #[test]
    #[ignore = "needs DISPLAY on Xvfb with xfwm4 --compositor=off, session D-Bus with AT-SPI2, and python3-gi GTK 3"]
    fn live_xvfb_tooltip_capture_under_uncomposited_xfwm4() -> TestResult {
        let script = r#"
import gi
gi.require_version('Gtk', '3.0')
from gi.repository import Gtk, Gdk, GLib
out = lambda *a: print(*a, flush=True)

win = Gtk.Window(title='Tooltip Uncomposited Proof')
win.set_default_size(520, 360)
win.move(40, 40)

css = Gtk.CssProvider()
css.load_from_data(b"""
window { background-color: #101010; }
tooltip, tooltip * { background-color: #00ff00; color: #00ff00; }
""")
Gtk.StyleContext.add_provider_for_screen(Gdk.Screen.get_default(), css, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION)

da = Gtk.DrawingArea()
da.set_size_request(520, 360)
da.connect('draw', lambda w, cr: (cr.set_source_rgb(0.06, 0.06, 0.06), cr.paint(), False)[2])
da.set_has_tooltip(True)

drawn = [False]
def on_query_tooltip(widget, x, y, keyboard_mode, tooltip):
    box = Gtk.DrawingArea()
    box.set_size_request(180, 60)
    def on_draw(w, cr):
        cr.set_source_rgb(0.0, 1.0, 0.0)
        cr.paint()
        if not drawn[0]:
            drawn[0] = True
            GLib.idle_add(lambda: (out('TOOLTIP_DRAWN'), False)[1])
        return False
    box.connect('draw', on_draw)
    box.show()
    tooltip.set_custom(box)
    return True

da.connect('query-tooltip', on_query_tooltip)
win.add(da)
win.show_all()
GLib.timeout_add(400, lambda: (out('READY', win.get_window().get_xid()), False)[1])
Gtk.main()
"#;
        let mut proc = Command::new("python3")
            .arg("-c")
            .arg(script)
            .env("PYTHONIOENCODING", "utf-8")
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| format!("spawn tooltip fixture: {e}"))?;
        let stdout = proc.stdout.take().ok_or("no stdout")?;
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let app = GtkChild { proc, lines, tag: "tooltip" };
        let app_xid = app.ready_xid()?;
        let pid = app.pid();

        let driver: Arc<dyn SurfaceDriver> = create_native_driver(&StartupEnv::capture());
        let engine = ComputerEngine::with_memory_journal(Arc::clone(&driver));
        let deadline = Instant::now() + Duration::from_secs(8);
        while driver.list_windows(Some(pid)).map_err(|e| e.message)?.iter().all(|w| w.window_id != app_xid) {
            if Instant::now() >= deadline {
                return Err("tooltip window never appeared".to_string());
            }
            thread::sleep(Duration::from_millis(100));
        }

        let start = engine
            .start(&StartRequest {
                session_id: "linux-tooltip-proof".into(),
                app_id: None,
                pid: Some(pid),
                window_id: Some(app_xid),
                permission_fingerprint: "fp".into(),
                delivery_mode: DeliveryMode::Foreground,
                reset_user_stop: false,
                launch_if_closed: false,
            })
            .map_err(|e| format!("start: {e:?}"))?;
        let s = Session { engine, lease_id: start.lease_id };
        let fg = s
            .engine
            .foreground(&ForegroundRequest {
                lease_id: s.lease_id.clone(),
                reason: "tooltip-hover".into(),
                max_duration_ms: None,
            })
            .map_err(|e| format!("foreground: {e:?}"))?;

        let obs = s.observe(true)?;
        let hover_pt = (obs.bounds.x + obs.bounds.width * 0.4, obs.bounds.y + obs.bounds.height * 0.4);
        let _hover = s.act_on(&obs, DeliveryMode::Foreground, ActionKind::Hover { target: shot_point(&obs, hover_pt) });
        app.wait_for("tooltip drawn", |l| l == "TOOLTIP_DRAWN")?;
        thread::sleep(Duration::from_millis(120));

        let img = driver.capture_window(pid, app_xid, 1440).map_err(|e| format!("capture: {e:?}"))?;
        let (w, h, rgb, _) = decode_data_url(&img.data_url)?;
        let green_px = count(&rgb, |r, g, b| g > 200 && r < 40 && b < 40);
        println!("tooltip capture under xfwm4 --compositor=off: {w}x{h} green_tooltip_px={green_px}");
        s.engine
            .end_foreground(&EndForegroundRequest {
                lease_id: s.lease_id.clone(),
                foreground_id: Some(fg.foreground_id),
                reason: None,
            })
            .map_err(|e| format!("end_foreground: {e:?}"))?;
        assert!(
            green_px >= 2_000,
            "captured window pixels must include the composited GTK3 tooltip under xfwm4 --compositor=off (green_px={green_px})"
        );
        Ok(())
    }

    #[test]
    #[ignore = "needs DISPLAY on Xvfb with openbox, session D-Bus with AT-SPI2, and google-chrome/chromium"]
    fn live_xvfb_chromium_lazy_atspi_wake_without_force_flag() -> TestResult {
        let chrome_bin = ["/usr/bin/google-chrome", "/usr/bin/chromium", "/usr/bin/chromium-browser"]
            .into_iter()
            .find(|p| std::path::Path::new(p).is_file())
            .ok_or("no google-chrome/chromium binary installed")?;
        let profile_dir = std::env::temp_dir().join(format!("computah-chrome-proof-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&profile_dir));
        std::fs::create_dir_all(&profile_dir).map_err(|e| format!("mkdir profile: {e}"))?;
        let html = "data:text/html,<!doctype html><html><head><title>Plain Browser Fixture</title></head><body><h1>Fixture Heading</h1><button id='b'>Run Demo</button><input aria-label='Demo Input' value='hello'/><a href='https://example.com'>More Info</a></body></html>";

        // Intentionally launched WITHOUT `--force-renderer-accessibility` and WITHOUT ACCESSIBILITY_ENABLED!
        let child = Command::new(chrome_bin)
            .args([
                "--no-sandbox",
                "--disable-gpu",
                "--disable-dev-shm-usage",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-default-apps",
                "--window-size=900,640",
                &format!("--user-data-dir={}", profile_dir.display()),
                html,
            ])
            .env_remove("ACCESSIBILITY_ENABLED")
            .env_remove("FORCE_RENDERER_ACCESSIBILITY")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("spawn {chrome_bin}: {e}"))?;

        struct ChromeGuard(std::process::Child, std::path::PathBuf);
        impl Drop for ChromeGuard {
            fn drop(&mut self) {
                drop(self.0.kill());
                drop(self.0.wait());
                drop(std::fs::remove_dir_all(&self.1));
            }
        }
        let pid = child.id();
        let _guard = ChromeGuard(child, profile_dir);

        let driver: Arc<dyn SurfaceDriver> = create_native_driver(&StartupEnv::capture());
        let deadline = Instant::now() + Duration::from_secs(15);
        let win = loop {
            let wins = driver.list_windows(Some(pid)).map_err(|e| e.message)?;
            if let Some(w) = wins.into_iter().find(|w| w.on_screen && w.bounds.width >= 200.0) {
                break w;
            }
            if Instant::now() >= deadline {
                return Err("Chromium window never appeared".to_string());
            }
            thread::sleep(Duration::from_millis(200));
        };
        println!("Chromium window ready: pid={pid} xid={:#x} title={:?}", win.window_id, win.title);

        let engine = ComputerEngine::with_memory_journal(Arc::clone(&driver));
        let start = engine
            .start(&StartRequest {
                session_id: "linux-chromium-wake-proof".into(),
                app_id: None,
                pid: Some(pid),
                window_id: Some(win.window_id),
                permission_fingerprint: "fp".into(),
                delivery_mode: DeliveryMode::Background,
                reset_user_stop: false,
                launch_if_closed: false,
            })
            .map_err(|e| format!("start: {e:?}"))?;
        let s = Session { engine, lease_id: start.lease_id };

        // Observe directly (relying on our driver's Accessible.GetAttributes wake + settle loop).
        let obs_deadline = Instant::now() + Duration::from_secs(12);
        let obs = loop {
            let obs = s.observe(false)?;
            let has_btn = obs.elements.iter().any(|e| e.label.contains("Run Demo"));
            let has_link = obs.elements.iter().any(|e| e.label.contains("More Info"));
            if has_btn && has_link {
                break obs;
            }
            if Instant::now() >= obs_deadline {
                return Err(format!(
                    "Chromium launched WITHOUT --force-renderer-accessibility never populated DOM nodes (nodes={}):\n{}",
                    obs.total_nodes, obs.tree_markdown
                ));
            }
            thread::sleep(Duration::from_millis(300));
        };
        println!(
            "Chromium lazy AT-SPI2 wake succeeded! total_nodes={} elements={}",
            obs.total_nodes,
            obs.elements.len()
        );
        assert!(obs.elements.iter().any(|e| e.label.contains("Run Demo")));
        assert!(obs.elements.iter().any(|e| e.label.contains("More Info")));
        assert!(obs.elements.iter().any(|e| e.label.contains("Demo Input")));
        Ok(())
    }
}
