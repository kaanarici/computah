//! Security and guardrail policy for native desktop control.
//!
//! Apps are matched by canonical bundle ID or executable identity rather than display name,
//! preventing look-alike window titles from inheriting permissions.

use crate::protocol::{AppInfo, DeliveryMode};

const BLOCKED_PREFIXES: &[(&str, &str)] = &[
    ("com.1password.", "password manager"),
    ("com.agilebits.", "password manager"),
    ("com.bitwarden.", "password manager"),
    ("com.lastpass.", "password manager"),
    ("com.dashlane.", "password manager"),
    ("com.apple.securityagent", "system security prompt"),
    ("com.apple.coreautha", "system authentication prompt"),
    ("com.apple.authorizationhost", "system authorization prompt"),
    ("com.apple.localauthenticationuiagent", "system authentication prompt"),
    ("com.apple.authenticationservices.", "system authentication prompt"),
    ("com.apple.passbookuiservice", "system payment authentication"),
    ("com.apple.tcc.", "system privacy permission prompt"),
    ("com.apple.security.", "system security service"),
    ("me.proton.pass.", "password manager"),
    ("com.nordpass.", "password manager"),
    ("com.mcguill.strongbox.", "password manager"),
    ("com.keepersecurity.", "password manager"),
    ("com.siber.roboform", "password manager"),
    ("com.hicknhacksoftware.macpass", "password manager"),
    ("in.sinew.enpass.", "password manager"),
    // GnuPG passphrase prompts: pinentry, pinentry-gnome3, pinentry-gtk-2, pinentry-qt, pinentry-mac, ...
    ("pinentry", "system passphrase prompt"),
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
    ("computah-driver", "Computah itself cannot be controlled by the agent"),
    // Cross-OS password managers & OS auth/security prompts (macOS / Windows / Linux)
    ("org.keepassxc.keepassxc", "password manager"),
    ("keepassxc", "password manager"),
    ("keepass", "password manager"),
    ("1password", "password manager"),
    ("1password-cli", "password manager"),
    ("bitwarden", "password manager"),
    ("lastpass", "password manager"),
    ("dashlane", "password manager"),
    ("keeper", "password manager"),
    ("keeperpasswordmanager", "password manager"),
    ("keeper-desktop", "password manager"),
    ("roboform", "password manager"),
    ("macpass", "password manager"),
    ("enpass", "password manager"),
    ("in.sinew.enpass-desktop", "password manager"),
    ("consent", "system UAC elevation prompt"),
    ("credentialuibroker", "system authentication prompt"),
    ("logonui", "system login window"),
    ("lockapp", "system lock screen"),
    ("polkit-gnome-authentication-agent-1", "system authentication prompt"),
    ("polkit-kde-authentication-agent-1", "system authentication prompt"),
    ("polkit-mate-authentication-agent-1", "system authentication prompt"),
    ("lxpolkit", "system authentication prompt"),
    ("xfce-polkit", "system authentication prompt"),
    ("hyprpolkitagent", "system authentication prompt"),
    ("gnome-keyring", "password manager"),
    ("seahorse", "password manager"),
    ("org.kde.kwalletmanager", "password manager"),
    ("kwalletmanager", "password manager"),
    ("kwalletmanager5", "password manager"),
    ("kwalletmanager6", "password manager"),
    // Passphrase prompts outside the app blocklist's password managers (GnuPG, GNOME keyring, ssh-add).
    ("org.gpgtools.pinentry-mac", "system passphrase prompt"),
    ("gcr-prompter", "system passphrase prompt"),
    ("gcr-ssh-askpass", "system passphrase prompt"),
    ("gcr4-ssh-askpass", "system passphrase prompt"),
    ("ssh-askpass", "system passphrase prompt"),
    ("ssh-askpass-fullscreen", "system passphrase prompt"),
    ("gnome-ssh-askpass", "system passphrase prompt"),
    ("x11-ssh-askpass", "system passphrase prompt"),
    ("ksshaskpass", "system passphrase prompt"),
    ("org.kde.ksshaskpass", "system passphrase prompt"),
    ("lxqt-openssh-askpass", "system passphrase prompt"),
];

/// System Settings panes only the user may change, by the bundle ID of the pane's process.
const BLOCKED_SETTINGS_PANES: &[(&str, &str)] = &[
    ("com.apple.settings.privacysecurity.extension", "Privacy & Security"),
    ("com.apple.home.privacysettingsextension", "Privacy & Security"),
    ("com.apple.securityimprovements-settings.extension", "Privacy & Security"),
    ("com.apple.profiles-settings.extension", "device management profiles"),
    ("com.apple.touch-id-settings.extension", "Touch ID and the login password"),
    ("com.apple.passwords-settings.extension", "passwords"),
    ("com.apple.walletsettingsextension", "payment cards"),
    ("com.apple.users-groups-settings.extension", "user accounts"),
    ("com.apple.systempreferences.appleidsettings", "the Apple Account"),
    ("com.apple.family-settings.extension", "family accounts"),
    ("com.apple.internet-accounts-settings.extension", "internet accounts"),
];

/// What a System Settings pane controls, when agents may not change it.
#[must_use]
pub fn blocked_settings_pane(bundle_id: &str) -> Option<&'static str> {
    BLOCKED_SETTINGS_PANES.iter().find(|(id, _)| bundle_id.eq_ignore_ascii_case(id)).map(|(_, what)| *what)
}

const SENSITIVE_FIELD_PATTERNS: &[&str] = &[
    "password",
    "passwort",
    "mot de passe",
    "contraseña",
    "contrasena",
    "senha",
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
    "recovery phrase",
    "seed phrase",
    "mnemonic",
    "private key",
];

/// Operating system selector for per-OS key-chord policy checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformOs {
    MacOs,
    Windows,
    Linux,
}

impl PlatformOs {
    #[must_use]
    pub const fn current() -> Self {
        #[cfg(target_os = "macos")]
        {
            Self::MacOs
        }
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(target_os = "linux")]
        {
            Self::Linux
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
        {
            Self::Linux
        }
    }
}

const BLOCKED_CHORDS_MACOS: &[&str] = &[
    "ctrl+cmd+q",
    "shift+cmd+q",
    "alt+shift+cmd+q",
    "alt+cmd+escape",
    "cmd+tab",
    "cmd+space",
    "ctrl+cmd+power",
    "ctrl+alt+delete",
    // Finder Empty Trash / Delete Immediately chords stay globally refused.
    "shift+cmd+backspace",
    "shift+cmd+delete",
    "alt+shift+cmd+backspace",
    "alt+shift+cmd+delete",
    "alt+cmd+backspace",
    "alt+cmd+delete",
];

const BLOCKED_CHORDS_WINDOWS: &[&str] = &[
    // `cmd` is the canonical modifier name for the Windows (`win` / `super` / `meta`) key.
    "cmd+l",
    "cmd+r",
    "cmd+d",
    "cmd+x",
    "cmd+tab",
    "cmd+space",
    "alt+tab",
    "alt+shift+tab",
    "alt+escape",
    "ctrl+shift+escape",
    "ctrl+escape",
    "ctrl+alt+delete",
    "ctrl+cmd+q",
    "shift+cmd+q",
    "alt+shift+cmd+q",
    "ctrl+cmd+power",
];

const BLOCKED_CHORDS_LINUX: &[&str] = &[
    // `cmd` is the canonical modifier name for `Super` / `Meta`.
    "cmd+l",
    "cmd+d",
    "cmd+tab",
    "cmd+space",
    "alt+tab",
    "alt+shift+tab",
    "alt+f2",
    "ctrl+alt+t",
    "ctrl+alt+delete",
    "ctrl+alt+backspace",
    "ctrl+alt+l",
    "ctrl+cmd+q",
    "shift+cmd+q",
    "alt+shift+cmd+q",
    "ctrl+cmd+power",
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
        if base.starts_with(prefix) {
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

fn fold_confusable_char(ch: char) -> char {
    match ch {
        // Common Cyrillic/Greek look-alikes for ASCII Latin letters.
        'а' | 'А' | 'α' | 'Α' => 'a',
        'в' | 'В' | 'β' | 'Β' => 'b',
        'с' | 'С' => 'c',
        'е' | 'Е' | 'ε' | 'Ε' => 'e',
        'н' | 'Н' | 'η' | 'Η' => 'h',
        'і' | 'І' | 'ι' | 'Ι' => 'i',
        'ј' | 'Ј' => 'j',
        'к' | 'К' | 'κ' | 'Κ' => 'k',
        'м' | 'М' | 'μ' | 'Μ' => 'm',
        'о' | 'О' | 'ο' | 'Ο' => 'o',
        'р' | 'Р' | 'ρ' | 'Ρ' => 'p',
        'ѕ' | 'Ѕ' => 's',
        'т' | 'Т' | 'τ' | 'Τ' => 't',
        'у' | 'У' | 'υ' | 'Υ' => 'y',
        'х' | 'Х' | 'χ' | 'Χ' => 'x',
        other => other,
    }
}

/// Returns true if a label looks like a payment, OTP, or secret credential field.
/// Matches explicit secret-PIN phrases (e.g. "PIN code", "Enter PIN", "Card PIN", "4-digit PIN")
/// without over-blocking benign UI labels such as "Pin", "Map Pin", "Pin message", or "Pin to top".
#[must_use]
pub fn is_sensitive_field_label(label: &str) -> bool {
    let normalized: String = label
        .chars()
        .filter(|&ch| !is_stripped_char(ch))
        .map(fold_confusable_char)
        .flat_map(char::to_lowercase)
        .collect();
    SENSITIVE_FIELD_PATTERNS.iter().any(|p| normalized.contains(p))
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

const BLOCKED_MENU_PREFIXES: &[&str] = &["force quit ", "log out ", "restart ", "shut down "];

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
    let normalized = clean.trim_end_matches(['…', '.']).trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return None;
    }
    // Only the menu bar has an Apple menu. Elsewhere "Apple" is an ordinary choice, such as a brand or a fruit.
    if is_apple_menu_label(label) && !role.to_ascii_lowercase().contains("bar") {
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
        "return" | "enter" | "kp_enter" | "kpenter" | "numpadenter" => ("return", false),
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

/// Returns true if `raw` is a platform clipboard chord (`cmd+c/x/v` on macOS; `ctrl+c/x/v`
/// on Windows and Linux so background shortcuts never disturb the user's clipboard).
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
        if (is_macos && has_cmd) || (!is_macos && has_ctrl) {
            return true;
        }
    }
    false
}

/// Returns the refusal reason if a key chord is disallowed globally or invalid on the given OS.
#[must_use]
pub fn refused_key_chord_for_platform(raw: &str, os: PlatformOs) -> Option<String> {
    let normalized = match normalize_key_chord(raw) {
        Ok(v) => v,
        Err(err) => return Some(err),
    };
    let blocked = match os {
        PlatformOs::MacOs => BLOCKED_CHORDS_MACOS,
        PlatformOs::Windows => BLOCKED_CHORDS_WINDOWS,
        PlatformOs::Linux => BLOCKED_CHORDS_LINUX,
    };
    if blocked.contains(&normalized.as_str()) {
        return Some(format!("system key chord \"{raw}\" ({normalized}) is refused during automated control"));
    }
    None
}

/// Mode- and OS-aware key chord refusal.
#[must_use]
pub fn refused_key_chord_in_mode_for_platform(raw: &str, mode: DeliveryMode, os: PlatformOs) -> Option<String> {
    if let Some(reason) = refused_key_chord_for_platform(raw, os) {
        return Some(reason);
    }
    if mode == DeliveryMode::Background && is_clipboard_key_chord_for_platform(raw, os == PlatformOs::MacOs) {
        return Some(format!(
            "clipboard key chord \"{raw}\" is refused in background mode to preserve the user's clipboard; acquire foreground lock first"
        ));
    }
    None
}

/// Mode-aware key chord refusal on the current OS: blocks destructive OS/session chords globally and
/// refuses platform clipboard chords in `DeliveryMode::Background`.
#[must_use]
pub fn refused_key_chord_in_mode(raw: &str, mode: DeliveryMode) -> Option<String> {
    refused_key_chord_in_mode_for_platform(raw, mode, PlatformOs::current())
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
