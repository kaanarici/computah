//! Agent-facing representations only. Native backups never cross this boundary.
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ClipboardFormat {
    Text,
    Markdown,
    Html,
    Png,
    Jpeg,
    Tiff,
    FileUrl,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClipboardItem {
    pub format: ClipboardFormat,
    pub data: String,
}

/// Keep existing plain-string paste requests wire-compatible. Older helpers reject
/// structured payloads instead of accidentally typing image data as text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PastePayload {
    Plain(String),
    Typed(ClipboardItem),
}

impl From<&str> for PastePayload {
    fn from(s: &str) -> Self {
        Self::Plain(s.to_owned())
    }
}

impl PastePayload {
    pub(crate) fn parts(&self) -> (ClipboardFormat, &str) {
        match self {
            Self::Plain(text) => (ClipboardFormat::Text, text),
            Self::Typed(item) => (item.format, &item.data),
        }
    }
}

impl ClipboardFormat {
    pub(crate) fn binary(self) -> bool {
        matches!(self, Self::Png | Self::Jpeg | Self::Tiff)
    }

    pub(crate) fn bytes(self, data: &str) -> Option<Vec<u8>> {
        if self.binary() {
            let bytes = STANDARD.decode(data).ok()?;
            let valid = match self {
                Self::Png => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
                Self::Jpeg => bytes.starts_with(&[255, 216, 255]),
                Self::Tiff => bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*"),
                _ => false,
            };
            return valid.then_some(bytes);
        }
        if data.contains('\0')
            || (self == Self::FileUrl && (!data.starts_with("file:///") || data.contains(['\r', '\n'])))
        {
            return None;
        }
        Some(data.as_bytes().to_vec())
    }
}

impl ClipboardItem {
    pub(crate) fn from_bytes(format: ClipboardFormat, bytes: Vec<u8>) -> Option<Self> {
        let data = if format.binary() { STANDARD.encode(bytes) } else { String::from_utf8(bytes).ok()? };
        Some(Self { format, data })
    }
}

// Scrub before even a direct NDJSON caller sees text. The MCP boundary also
// applies CardScrubber and its screenshot pause. Consider whole digit groups.
pub(crate) fn scrub_cards(text: &str) -> String {
    let mut out = String::new();
    let mut copied = 0;
    for (start, ch) in text.char_indices() {
        if start < copied || !ch.is_ascii_digit() || (start > 0 && text.as_bytes()[start - 1].is_ascii_digit()) {
            continue;
        }
        let mut digits = [0u8; 19];
        let mut n = 0;
        let mut end = None;
        for (offset, c) in text[start..].char_indices() {
            if !c.is_ascii_digit() {
                if c.is_whitespace() || matches!(c, '.' | '-') {
                    continue;
                }
                break;
            }
            if n == digits.len() {
                break;
            }
            digits[n] = c as u8 - b'0';
            n += 1;
            let next = start + offset + 1;
            if n >= 12
                && !text.as_bytes().get(next).is_some_and(u8::is_ascii_digit)
                && digits[..n].iter().any(|d| *d != 0)
            {
                let sum: u16 = digits[..n]
                    .iter()
                    .rev()
                    .enumerate()
                    .map(|(i, &d)| {
                        u16::from(if i % 2 == 0 {
                            d
                        } else if d > 4 {
                            d * 2 - 9
                        } else {
                            d * 2
                        })
                    })
                    .sum();
                if sum.is_multiple_of(10) {
                    end = Some(next);
                }
            }
        }
        if let Some(end) = end {
            out.push_str(&text[copied..start]);
            out.push_str("[redacted card]");
            copied = end;
        }
    }
    out.push_str(&text[copied..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_luhn_groups_and_preserves_other_text() {
        assert_eq!(scrub_cards("é 4111 1111 1111 1111 and 4111111111111112"), "é [redacted card] and 4111111111111112");
        assert_eq!(scrub_cards("<b>5555-5555-5555-4444</b>"), "<b>[redacted card]</b>");
    }

    #[test]
    fn paste_wire_preserves_plain_strings_and_binary_representations() -> Result<(), String> {
        let plain: PastePayload = serde_json::from_str(r#""hello""#).map_err(|e| e.to_string())?;
        assert_eq!(plain.parts(), (ClipboardFormat::Text, "hello"));
        for (format, bytes) in [
            (ClipboardFormat::Png, b"\x89PNG\r\n\x1a\n\0".as_slice()),
            (ClipboardFormat::Jpeg, &[255, 216, 255, 224, 0, 1]),
            (ClipboardFormat::Tiff, b"II*\0\x08\0\0\0"),
        ] {
            let item = ClipboardItem::from_bytes(format, bytes.to_vec()).ok_or("encode")?;
            let wire = serde_json::to_value(item).map_err(|e| e.to_string())?;
            let typed: PastePayload = serde_json::from_value(wire).map_err(|e| e.to_string())?;
            assert_eq!(typed.parts().0, format);
            assert_eq!(format.bytes(typed.parts().1).as_deref(), Some(bytes));
        }
        Ok(())
    }

    #[test]
    fn typed_input_is_bounded_to_known_representations() {
        assert!(ClipboardFormat::Png.bytes("bm90YW5pbWFnZQ==").is_none());
        assert!(ClipboardFormat::FileUrl.bytes("https://example.com").is_none());
        assert!(ClipboardFormat::Text.bytes("a\0b").is_none());
        for format in
            [ClipboardFormat::Html, ClipboardFormat::Markdown, ClipboardFormat::Text, ClipboardFormat::FileUrl]
        {
            let data = "file:///tmp/sample.txt";
            assert_eq!(format.bytes(data).as_deref(), Some(data.as_bytes()));
        }
    }
}

#[cfg(any(target_os = "linux", test))]
pub(crate) const X11_FORMATS: &[(&str, ClipboardFormat)] = &[
    ("UTF8_STRING", ClipboardFormat::Text),
    ("text/plain;charset=utf-8", ClipboardFormat::Text),
    ("text/plain", ClipboardFormat::Text),
    ("text/markdown", ClipboardFormat::Markdown),
    ("text/html", ClipboardFormat::Html),
    ("image/png", ClipboardFormat::Png),
    ("image/jpeg", ClipboardFormat::Jpeg),
    ("image/tiff", ClipboardFormat::Tiff),
    ("text/uri-list", ClipboardFormat::FileUrl),
];

#[cfg(any(target_os = "linux", test))]
pub(crate) fn x11_payload(payload: &PastePayload) -> Option<(Vec<&'static str>, Vec<u8>)> {
    let (format, data) = payload.parts();
    let mut bytes = format.bytes(data)?;
    if format == ClipboardFormat::FileUrl {
        bytes.extend_from_slice(b"\r\n");
    }
    let names = X11_FORMATS
        .iter()
        .filter_map(|&(name, ty)| {
            (format == ty || (format == ClipboardFormat::Markdown && ty == ClipboardFormat::Text)).then_some(name)
        })
        .collect();
    Some((names, bytes))
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn windows_payload(payload: &PastePayload) -> Option<Vec<u8>> {
    let (format, data) = payload.parts();
    match format {
        ClipboardFormat::Text | ClipboardFormat::Markdown | ClipboardFormat::FileUrl => {
            let normalized = data.replace("\r\n", "\n").replace('\r', "\n").replace('\n', "\r\n");
            Some(normalized.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect())
        }
        ClipboardFormat::Html => {
            // CF_HTML uses absolute UTF-8 byte offsets, including the header.
            let header = |a, b, c, d| {
                format!(
                    "Version:1.0\r\nStartHTML:{a:010}\r\nEndHTML:{b:010}\r\nStartFragment:{c:010}\r\nEndFragment:{d:010}\r\n"
                )
            };
            let prefix = "<html><body><!--StartFragment-->";
            let suffix = "<!--EndFragment--></body></html>";
            let start = header(0, 0, 0, 0).len();
            let fragment = start + prefix.len();
            let end = fragment + data.len();
            Some(format!("{}{prefix}{data}{suffix}\0", header(start, end + suffix.len(), fragment, end)).into_bytes())
        }
        _ => format.bytes(data),
    }
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn windows_item(format: ClipboardFormat, bytes: &[u8]) -> Option<ClipboardItem> {
    if format.binary() {
        return ClipboardItem::from_bytes(format, bytes.to_vec());
    }
    let data = if format == ClipboardFormat::Html {
        let html = std::str::from_utf8(bytes.split(|&b| b == 0).next()?).ok()?;
        let offset = |key| html.lines().find_map(|line| line.strip_prefix(key))?.trim().parse::<usize>().ok();
        html.get(offset("StartFragment:")?..offset("EndFragment:")?)?.to_owned()
    } else {
        let words: Vec<_> =
            bytes.as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes).take_while(|&w| w != 0).collect();
        if words.len() * 2 + 2 > bytes.len() {
            return None;
        }
        String::from_utf16(&words).ok()?
    };
    Some(ClipboardItem { format, data })
}

#[cfg(test)]
mod platform_tests {
    use super::*;

    #[test]
    fn windows_html_offsets_and_unicode_data_use_native_units() -> Result<(), &'static str> {
        for (format, text) in [
            (ClipboardFormat::Html, "<b>é😀</b>"),
            (ClipboardFormat::Text, "café😀"),
            (ClipboardFormat::FileUrl, "file:///C:/Documents/report.pdf"),
        ] {
            let item = ClipboardItem { format, data: text.into() };
            let bytes = windows_payload(&PastePayload::Typed(item.clone())).ok_or("encode")?;
            if format == ClipboardFormat::Html {
                let header = std::str::from_utf8(&bytes).map_err(|_| "utf8")?;
                assert!(header.contains("StartHTML:0000000105\r\n"));
                assert!(header.contains("StartFragment:0000000137\r\nEndFragment:0000000150"));
            } else {
                assert!(bytes.ends_with(&[0, 0]));
            }
            assert_eq!(windows_item(format, &bytes), Some(item));
        }
        assert!(windows_item(ClipboardFormat::Text, b"ab").is_none());
        assert!(windows_item(ClipboardFormat::Html, b"StartFragment:1\r\nEndFragment:9000").is_none());
        Ok(())
    }

    #[test]
    fn x11_publishes_only_compatible_selection_targets() -> Result<(), &'static str> {
        let encode = |format, data: &str| {
            x11_payload(&PastePayload::Typed(ClipboardItem { format, data: data.into() })).ok_or("encode")
        };
        let (names, bytes) = encode(ClipboardFormat::FileUrl, "file:///tmp/foo")?;
        assert_eq!(names, ["text/uri-list"]);
        assert_eq!(bytes, b"file:///tmp/foo\r\n");
        let (names, bytes) = encode(ClipboardFormat::Markdown, "**bold**")?;
        assert!(names.contains(&"text/markdown") && names.contains(&"UTF8_STRING"));
        assert_eq!(bytes, b"**bold**");
        let (names, bytes) = encode(ClipboardFormat::Png, "iVBORw0KGgo=")?;
        assert_eq!(names, ["image/png"]);
        assert_eq!(bytes, b"\x89PNG\r\n\x1a\n");
        Ok(())
    }
}
