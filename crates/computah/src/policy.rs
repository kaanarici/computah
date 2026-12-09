//! Clean-room security and guardrail policy for native desktop control.
//!
//! Apps are matched by canonical bundle ID or executable identity rather than display name,
//! preventing look-alike window titles from inheriting permissions.

use serde::{Deserialize, Serialize};

use crate::protocol::{AppInfo, DeliveryMode};

/// Sensitivity classification for a candidate action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyTier {
    /// Allowed inside an authorized app lease.
    Free,
    /// Sensitive or potentially irreversible mutation requiring explicit owner confirmation.
    Ask,
    /// Must remain strictly under human control (passwords, payments, blocked system UI).
    PersonOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyVerdict {
    pub tier: PolicyTier,
    pub reason: String,
}

const BLOCKED_PREFIXES: &[(&str, &str)] = &[
    ("app.lumen.", "Lumen itself cannot be controlled by the agent"),
    ("dev.lumen.", "Lumen itself cannot be controlled by the agent"),
    ("com.1password.", "password manager"),
    ("com.agilebits.", "password manager"),
    ("com.bitwarden.", "password manager"),
    ("com.lastpass.", "password manager"),
    ("com.dashlane.", "password manager"),
    ("com.apple.systempreferences", "system settings and security"),
    ("com.apple.systemsettings", "system settings and security"),
    ("com.apple.securityagent", "system security prompt"),
    ("com.apple.coreautha", "system authentication prompt"),
    ("com.apple.authorizationhost", "system authorization prompt"),
    ("com.apple.localauthenticationuiagent", "system authentication prompt"),
    ("com.apple.authenticationservices.", "system authentication prompt"),
    ("com.apple.passbookuiservice", "system payment authentication"),
    ("com.apple.tcc.", "system privacy permission prompt"),
    ("com.apple.security.", "system security service"),
    ("com.apple.settings", "system settings and security"),
    ("com.apple.diskutility", "system disk administration"),
    ("me.proton.pass.", "password manager"),
    ("com.nordpass.", "password manager"),
    ("com.mcguill.strongbox.", "password manager"),
];

const BLOCKED_EXACT: &[(&str, &str)] = &[
    ("com.apple.keychainaccess", "password manager"),
    ("com.apple.passwords", "password manager"),
    ("com.apple.loginwindow", "system login window"),
    ("com.apple.screensaver.engine", "system lock screen"),
    // Non-.app macOS security & system binaries (signing IDs and bare process names)
    ("securityagent", "system security prompt"),
    ("coreautha", "system authentication prompt"),
    ("authorizationhost", "system authorization prompt"),
    ("localauthenticationuiagent", "system authentication prompt"),
    ("authtrampoline", "system security prompt"),
    ("screensaverengine", "system lock screen"),
    ("loginwindow", "system login window"),
    ("keychainaccess", "password manager"),
    ("passwords", "password manager"),
    ("computah", "Computah itself cannot be controlled by the agent"),
    ("lumen", "Lumen itself cannot be controlled by the agent"),
    ("lumen-computer", "Lumen itself cannot be controlled by the agent"),
    // Cross-OS password managers & OS auth/security prompts (macOS / Windows / Linux)
    ("org.keepassxc.keepassxc", "password manager"),
    ("keepassxc", "password manager"),
    ("keepass", "password manager"),
    ("1password", "password manager"),
    ("1password-cli", "password manager"),
    ("bitwarden", "password manager"),
    ("lastpass", "password manager"),
    ("dashlane", "password manager"),
    ("in.sinew.enpass-desktop", "password manager"),
    ("consent", "system UAC elevation prompt"),
    ("credentialuibroker", "system authentication prompt"),
    ("logonui", "system login window"),
    ("lockapp", "system lock screen"),
    ("systemsettings", "system settings and security"),
    ("polkit-gnome-authentication-agent-1", "system authentication prompt"),
    ("polkit-kde-authentication-agent-1", "system authentication prompt"),
    ("gnome-keyring", "password manager"),
    ("seahorse", "password manager"),
    ("kwalletmanager5", "password manager"),
];

const SENSITIVE_APPS: &[&str] = &[
    "com.apple.mail",
    "com.apple.mobilesms",
    "com.apple.ichat",
    "com.tinyspeck.slackmacgap",
    "com.microsoft.outlook",
    "com.microsoft.teams",
    "com.microsoft.teams2",
    "ru.keepcoder.telegram",
    "net.whatsapp.whatsapp",
    "com.hnc.discord",
    "com.apple.appstore",
    "com.apple.ibooksx",
    "com.apple.music",
    "com.apple.facetime",
    "us.zoom.xos",
    "slack",
    "discord",
    "thunderbird",
];

const IRREVERSIBLE_WORDS: &[&str] = &[
    "send",
    "reply",
    "forward",
    "post",
    "publish",
    "share",
    "delete",
    "erase",
    "trash",
    "buy",
    "purchase",
    "pay",
    "checkout",
    "subscribe",
    "transfer",
    "sign out",
    "log out",
    "uninstall",
];

const SENSITIVE_FIELD_PATTERNS: &[&str] = &[
    "password",
    "passcode",
    "pin code",
    "pin number",
    "enter pin",
    "your pin",
    "security pin",
    "card pin",
    "atm pin",
    "debit pin",
    "bank pin",
    "account pin",
    "unlock pin",
    "login pin",
    "device pin",
    "sim pin",
    "digit pin",
    "verification pin",
    "personal identification number",
    "cvv",
    "cvc",
    "card number",
    "credit card",
    "one-time",
    "one time",
    "otp",
    "verification code",
    "security code",
    "secret key",
    "api key",
    "recovery key",
];

const BLOCKED_CHORDS: &[&str] = &[
    "cmd+q",
    "ctrl+cmd+q",
    "shift+cmd+q",
    "alt+shift+cmd+q",
    "alt+cmd+escape",
    "cmd+tab",
    "cmd+space",
    "ctrl+cmd+power",
    "alt+f4",
    "ctrl+alt+delete",
    // Finder Empty Trash / Delete Immediately chords stay globally refused.
    "shift+cmd+backspace",
    "shift+cmd+delete",
    "alt+shift+cmd+backspace",
    "alt+shift+cmd+delete",
    "alt+cmd+backspace",
    "alt+cmd+delete",
];

const MODIFIER_ORDER: &[&str] = &["ctrl", "alt", "shift", "cmd"];

/// Returns the block reason if an application bundle/signing/process ID may never be automated.
#[must_use]
pub fn blocked_app_reason(app_id: &str) -> Option<&'static str> {
    let lower = app_id.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    let base = lower
        .rsplit_once('#')
        .filter(|(_, tail)| !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()))
        .map_or(lower.as_str(), |(head, _)| head);
    let stem = base.strip_suffix(".exe").unwrap_or(base);
    for (exact, reason) in BLOCKED_EXACT {
        if base == *exact || stem == *exact {
            return Some(reason);
        }
    }
    for (prefix, reason) in BLOCKED_PREFIXES {
        if base.starts_with(prefix) || stem.starts_with(prefix) {
            return Some(reason);
        }
    }
    None
}

/// Returns the block reason checking `app_id`, code signing identifier, and non-bundle executable name.
#[must_use]
pub fn blocked_app_info_reason(app: &AppInfo) -> Option<&'static str> {
    if let Some(reason) = blocked_app_reason(&app.app_id) {
        return Some(reason);
    }
    if let Some(code_id) = &app.code_identity {
        // Code identity format is `team:signing_id:cdhash`.
        let mut parts = code_id.splitn(3, ':');
        let _team = parts.next();
        if let Some(signing_id) = parts.next()
            && let Some(reason) = blocked_app_reason(signing_id)
        {
            return Some(reason);
        }
    }
    if let Some(path) = &app.bundle_path
        && !path.ends_with(".app")
        && let Some(file_name) = std::path::Path::new(path).file_name().and_then(|n| n.to_str())
        && let Some(reason) = blocked_app_reason(file_name)
    {
        return Some(reason);
    }
    None
}

/// Returns true if the application belongs to the sensitive-app tier.
#[must_use]
pub fn is_sensitive_app(app_id: &str) -> bool {
    let lower = app_id.trim().to_ascii_lowercase();
    SENSITIVE_APPS.contains(&lower.as_str())
}

/// Returns true if a node is a password or secure input field.
#[must_use]
pub fn is_password_node(role: &str, secure_flag: bool) -> bool {
    if secure_flag {
        return true;
    }
    let lower = role.to_ascii_lowercase();
    lower.contains("secure") || lower.contains("password")
}

/// Returns true if a role represents an editable text/value input control across macOS, Windows, and Linux.
#[must_use]
pub fn is_text_input_role(role: &str) -> bool {
    let lower = role.trim().to_ascii_lowercase();
    if lower.is_empty() || lower.contains("static") {
        return false;
    }
    lower.contains("text")
        || lower.contains("field")
        || lower.contains("edit")
        || lower.contains("input")
        || lower.contains("search")
        || lower.contains("combo")
        || lower.contains("entry")
        || lower.contains("spin")
}

/// Returns true if a control is a sensitive (payment/OTP/secret) input field.
/// Label-based sensitivity applies only to text-input or writable controls so ordinary buttons
/// like "Forgot password?" or "Pin" remain usable while password/card/OTP inputs stay blocked.
#[must_use]
pub fn is_sensitive_input_field(role: &str, label: &str, settable: bool) -> bool {
    (settable || is_text_input_role(role)) && is_sensitive_field_label(label)
}

/// Returns true if a label looks like a payment, OTP, or secret credential field.
/// Matches explicit secret-PIN phrases (e.g. "PIN code", "Enter PIN", "Card PIN", "4-digit PIN")
/// without over-blocking benign UI labels such as "Pin", "Map Pin", "Pin message", or "Pin to top".
#[must_use]
pub fn is_sensitive_field_label(label: &str) -> bool {
    let lower = label.to_ascii_lowercase();
    if SENSITIVE_FIELD_PATTERNS.iter().any(|p| lower.contains(p)) {
        return true;
    }
    // Whole-word check for unambiguous payment/OTP acronyms.
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| tok == "cvv" || tok == "cvc" || tok == "otp")
}

/// Returns true when `role` names a desktop menu bar item or menu item across macOS/Linux/Windows.
#[must_use]
pub fn is_menu_role(role: &str) -> bool {
    let norm: String = role.trim().to_ascii_lowercase().chars().filter(char::is_ascii_alphanumeric).collect();
    matches!(norm.as_str(), "axmenuitem" | "menuitem" | "axmenubaritem" | "menubaritem")
}

/// Returns true when `label` names the macOS Apple system menu bar item.
#[must_use]
pub fn is_apple_menu_label(label: &str) -> bool {
    let clean = plain_label(label, 64);
    let trimmed = clean.trim();
    trimmed.eq_ignore_ascii_case("apple") || trimmed == "\u{F8FF}"
}

const BLOCKED_MENU_EXACT: &[&str] = &[
    "apple",
    "\u{f8ff}",
    "quit",
    "force quit",
    "log out",
    "lock screen",
    "sleep",
    "restart",
    "shut down",
    "shutdown",
    "empty trash",
    "empty bin",
    "delete immediately",
];

const BLOCKED_MENU_PREFIXES: &[&str] = &["quit ", "force quit ", "log out ", "restart ", "shut down "];

const BLOCKED_BG_MENU_EXACT: &[&str] = &[
    "copy",
    "cut",
    "paste",
    "paste and match style",
    "paste and retain style",
    "paste without formatting",
    "paste special",
];

const BLOCKED_BG_MENU_PREFIXES: &[&str] = &["copy ", "cut ", "paste "];

/// Refuse menu items whose shortcut triggers a blocked key chord or whose label invokes
/// app-termination, permanent-trash, or system-power/lock actions (globally), or clipboard
/// actions when running in `DeliveryMode::Background`.
#[must_use]
pub fn blocked_menu_item_reason_in_mode(
    role: &str,
    label: &str,
    shortcut: Option<&str>,
    mode: DeliveryMode,
) -> Option<&'static str> {
    if !is_menu_role(role) {
        return None;
    }
    if let Some(sc) = shortcut.map(str::trim).filter(|s| !s.is_empty()) {
        let key = sc.rsplit('+').next().unwrap_or(sc);
        let opaque = key.chars().any(|c| c.is_control() || ('\u{E000}'..='\u{F8FF}').contains(&c));
        if opaque || (normalize_key_chord(sc).is_ok() && refused_key_chord_in_mode(sc, mode).is_some()) {
            return Some("menu item triggers a blocked system, app-control, or background clipboard shortcut");
        }
    }
    let clean = plain_label(label, 256);
    let normalized = clean
        .trim()
        .trim_end_matches(['…', '.'])
        .trim()
        .to_ascii_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if normalized.is_empty() {
        return None;
    }
    if BLOCKED_MENU_EXACT.contains(&normalized.as_str())
        || BLOCKED_MENU_PREFIXES.iter().any(|prefix| normalized.starts_with(prefix))
    {
        return Some("menu item invokes a blocked system, app-control, or permanent-trash command");
    }
    if mode == DeliveryMode::Background
        && (BLOCKED_BG_MENU_EXACT.contains(&normalized.as_str())
            || BLOCKED_BG_MENU_PREFIXES.iter().any(|prefix| normalized.starts_with(prefix)))
    {
        return Some("clipboard menu item is refused in background mode to preserve the user's clipboard");
    }
    None
}

/// Global menu-item refusal check (foreground-equivalent floor used when rendering summaries).
#[must_use]
pub fn blocked_menu_item_reason(role: &str, label: &str, shortcut: Option<&str>) -> Option<&'static str> {
    blocked_menu_item_reason_in_mode(role, label, shortcut, DeliveryMode::Foreground)
}

/// Classify a node interaction for policy enforcement.
#[must_use]
pub fn classify_action(
    app_id: &str,
    app_name: &str,
    role: &str,
    label: &str,
    secure_flag: bool,
    is_scroll: bool,
) -> PolicyVerdict {
    if is_password_node(role, secure_flag) {
        return PolicyVerdict { tier: PolicyTier::PersonOnly, reason: "password or secure input field".to_string() };
    }
    if is_sensitive_field_label(label) {
        return PolicyVerdict {
            tier: PolicyTier::PersonOnly,
            reason: "payment, secret, or one-time verification field".to_string(),
        };
    }
    if is_sensitive_app(app_id) && !is_scroll {
        return PolicyVerdict {
            tier: PolicyTier::Ask,
            reason: format!("acts in {app_name}, which can reach external people or accounts"),
        };
    }
    if !is_scroll && has_irreversible_verb(label) {
        return PolicyVerdict {
            tier: PolicyTier::Ask,
            reason: format!("action \"{}\" may be irreversible", plain_label(label, 48)),
        };
    }
    PolicyVerdict { tier: PolicyTier::Free, reason: String::new() }
}

fn has_irreversible_verb(label: &str) -> bool {
    let lower = label.to_ascii_lowercase();
    for phrase in IRREVERSIBLE_WORDS {
        if phrase.contains(' ') {
            if lower.contains(phrase) {
                return true;
            }
        } else if lower.split(|c: char| !c.is_ascii_alphanumeric()).any(|word| word == *phrase) {
            return true;
        }
    }
    false
}

/// Normalize a key chord string (supporting X11 keysyms like `Super_L+a`, W3C `Arrow*` names,
/// shifted ASCII punctuation like `*`/`+`/`?`, and mac/win aliases).
pub fn normalize_key_chord(raw: &str) -> Result<String, String> {
    if raw == " " {
        return Ok("space".to_string());
    }
    let compact: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.is_empty() {
        return Err("key chord cannot be empty".to_string());
    }
    let (mod_parts, key_raw): (Vec<&str>, &str) = if compact == "+" {
        (Vec::new(), "+")
    } else if let Some(prefix) = compact.strip_suffix("++") {
        (prefix.split('+').filter(|s| !s.is_empty()).collect(), "+")
    } else {
        let mut parts: Vec<&str> = compact.split('+').collect();
        let Some(last) = parts.pop() else {
            return Err("key chord cannot be empty".to_string());
        };
        (parts, last)
    };
    if mod_parts.len() + 1 > 5 {
        return Err("key chord exceeds maximum of 5 keys".to_string());
    }
    let mut mods: Vec<&'static str> = Vec::new();
    for m in mod_parts {
        let canonical = match m.to_ascii_lowercase().as_str() {
            "ctrl" | "control" | "control_l" | "control_r" => "ctrl",
            "alt" | "option" | "alt_l" | "alt_r" => "alt",
            "shift" | "shift_l" | "shift_r" => "shift",
            "cmd" | "command" | "meta" | "super" | "super_l" | "super_r" | "win" => "cmd",
            other => return Err(format!("unknown modifier \"{other}\" in key chord")),
        };
        if !mods.contains(&canonical) {
            mods.push(canonical);
        }
    }

    let (key, needs_shift) =
        normalize_key_name(&key_raw.to_ascii_lowercase()).ok_or_else(|| format!("\"{raw}\" is not a supported key"))?;
    if needs_shift && !mods.contains(&"shift") {
        mods.push("shift");
    }
    mods.sort_by_key(|m| MODIFIER_ORDER.iter().position(|ord| ord == m).unwrap_or(MODIFIER_ORDER.len()));

    if mods.is_empty() { Ok(key) } else { Ok(format!("{}+{}", mods.join("+"), key)) }
}

fn normalize_key_name(key: &str) -> Option<(String, bool)> {
    if key.len() == 1 {
        let b = key.as_bytes()[0];
        if b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'=' | b'[' | b']' | b'\\' | b';' | b'\'' | b',' | b'.' | b'/' | b'`')
        {
            return Some((key.to_string(), false));
        }
        let shifted = match b {
            b'!' => "1",
            b'@' => "2",
            b'#' => "3",
            b'$' => "4",
            b'%' => "5",
            b'^' => "6",
            b'&' => "7",
            b'*' => "8",
            b'(' => "9",
            b')' => "0",
            b'_' => "-",
            b'+' => "=",
            b'{' => "[",
            b'}' => "]",
            b'|' => "\\",
            b':' => ";",
            b'"' => "'",
            b'<' => ",",
            b'>' => ".",
            b'?' => "/",
            b'~' => "`",
            _ => return None,
        };
        return Some((shifted.to_string(), true));
    }
    let (mapped, needs_shift) = match key {
        "return" | "enter" | "kp_enter" => ("return", false),
        "tab" => ("tab", false),
        "escape" | "esc" => ("escape", false),
        "space" => ("space", false),
        "backspace" => ("backspace", false),
        "delete" | "del" => ("delete", false),
        "up" | "arrowup" => ("up", false),
        "down" | "arrowdown" => ("down", false),
        "left" | "arrowleft" => ("left", false),
        "right" | "arrowright" => ("right", false),
        "home" => ("home", false),
        "end" => ("end", false),
        "pageup" | "page_up" => ("pageup", false),
        "pagedown" | "page_down" => ("pagedown", false),
        "power" => ("power", false),
        "comma" => (",", false),
        "period" | "kp_decimal" => (".", false),
        "slash" | "kp_divide" => ("/", false),
        "backslash" => ("\\", false),
        "minus" | "kp_subtract" => ("-", false),
        "equal" | "equals" => ("=", false),
        "plus" | "add" | "kp_add" => ("=", true),
        "asterisk" | "star" | "kp_multiply" => ("8", true),
        "semicolon" => (";", false),
        "quote" => ("'", false),
        "grave" | "backquote" => ("`", false),
        "bracketleft" => ("[", false),
        "bracketright" => ("]", false),
        "f1" | "f2" | "f3" | "f4" | "f5" | "f6" | "f7" | "f8" | "f9" | "f10" | "f11" | "f12" => (key, false),
        _ => return None,
    };
    Some((mapped.to_string(), needs_shift))
}

/// Returns true if `raw` is a platform clipboard chord (`cmd+c/x/v` on all OSes, plus `ctrl+c/x/v`
/// on Windows and Linux so background shortcuts never disturb the user's clipboard).
#[must_use]
pub fn is_clipboard_key_chord(raw: &str) -> bool {
    is_clipboard_key_chord_for_platform(raw, cfg!(target_os = "macos"))
}

/// Platform-parameterized clipboard chord check (allows cross-OS unit testing on any host).
#[must_use]
pub fn is_clipboard_key_chord_for_platform(raw: &str, is_macos: bool) -> bool {
    let Ok(normalized) = normalize_key_chord(raw) else {
        return false;
    };
    if let Some((mods, key)) = normalized.rsplit_once('+')
        && matches!(key, "c" | "x" | "v")
    {
        let has_cmd = mods.split('+').any(|m| m == "cmd");
        let has_ctrl = mods.split('+').any(|m| m == "ctrl");
        if has_cmd || (!is_macos && has_ctrl) {
            return true;
        }
    }
    false
}

/// Returns the refusal reason if a key chord is disallowed globally or invalid.
#[must_use]
pub fn refused_key_chord(raw: &str) -> Option<String> {
    let normalized = match normalize_key_chord(raw) {
        Ok(v) => v,
        Err(err) => return Some(err),
    };
    if BLOCKED_CHORDS.contains(&normalized.as_str()) {
        return Some(format!("system key chord \"{raw}\" ({normalized}) is refused during automated control"));
    }
    None
}

/// Mode-aware key chord refusal: blocks destructive OS/session chords globally and refuses
/// clipboard chords (`cmd+c/x/v`) in `DeliveryMode::Background` so the user's clipboard stays untouched.
#[must_use]
pub fn refused_key_chord_in_mode(raw: &str, mode: DeliveryMode) -> Option<String> {
    if let Some(reason) = refused_key_chord(raw) {
        return Some(reason);
    }
    if mode == DeliveryMode::Background && is_clipboard_key_chord(raw) {
        return Some(format!(
            "clipboard key chord \"{raw}\" is refused in background mode to preserve the user's clipboard; acquire foreground lock first"
        ));
    }
    None
}

/// Strip BiDi overrides, zero-width spoofing marks, and control characters from UI labels.
#[must_use]
pub fn plain_label(text: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(text.len().min(max_chars.saturating_mul(4)));
    let mut prev_ws = true;
    for ch in text.chars() {
        if is_stripped_char(ch) {
            continue;
        }
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    let trimmed = out.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    if max_chars == 0 {
        return String::new();
    }
    let mut clipped: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    clipped.push('…');
    clipped
}

fn is_stripped_char(ch: char) -> bool {
    let code = ch as u32;
    // ASCII/C1 control chars (except normal space/tab/newline collapsed above)
    if (code <= 0x1F && !matches!(ch, '\t' | '\n' | '\r')) || (0x7F..=0x9F).contains(&code) {
        return true;
    }
    // Soft hyphen, combining grapheme joiner, Arabic letter mark, zero-width & BiDi controls,
    // Hangul fillers, variation selectors, BOM, and Unicode Tags block.
    matches!(
        code,
        0x00AD
            | 0x034F
            | 0x061C
            | 0x115F..=0x1160
            | 0x17B4..=0x17B5
            | 0x180B..=0x180F
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x206F
            | 0x3164
            | 0xFE00..=0xFE0F
            | 0xFEFF
            | 0xFFA0
            | 0xE0000..=0xE007F
    )
}

#[cfg(test)]
mod key_chord_tests {
    use super::normalize_key_chord;

    #[test]
    fn normalizes_w3c_arrows_and_shifted_punctuation() {
        assert_eq!(normalize_key_chord("ArrowDown").as_deref(), Ok("down"));
        assert_eq!(normalize_key_chord("shift+ArrowRight").as_deref(), Ok("shift+right"));
        assert_eq!(normalize_key_chord("*").as_deref(), Ok("shift+8"));
        assert_eq!(normalize_key_chord("asterisk").as_deref(), Ok("shift+8"));
        assert_eq!(normalize_key_chord("+").as_deref(), Ok("shift+="));
        assert_eq!(normalize_key_chord("cmd++").as_deref(), Ok("shift+cmd+="));
        assert_eq!(normalize_key_chord("?").as_deref(), Ok("shift+/"));
        assert_eq!(normalize_key_chord(" ").as_deref(), Ok("space"));
        assert_eq!(normalize_key_chord("Enter").as_deref(), Ok("return"));
    }

    #[test]
    fn clipboard_chords_respect_platform_modifier() {
        assert!(super::is_clipboard_key_chord_for_platform("cmd+v", true));
        assert!(!super::is_clipboard_key_chord_for_platform("ctrl+c", true));
        assert!(super::is_clipboard_key_chord_for_platform("ctrl+c", false));
        assert!(super::is_clipboard_key_chord_for_platform("ctrl+v", false));
        assert!(super::is_clipboard_key_chord_for_platform("shift+ctrl+v", false));
        assert!(super::is_clipboard_key_chord_for_platform("ctrl+x", false));
        assert!(!super::is_clipboard_key_chord_for_platform("ctrl+a", false));
    }
}
