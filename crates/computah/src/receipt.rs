use std::fmt;
use std::num::NonZeroU32;
use std::ops::Deref;

use serde::{Deserialize, Deserializer, Serialize};

use crate::protocol::{DeliveryMode, ObserveResponse};

/// Error returned when attempting to construct an invalid action receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReceiptError {
    EmptyEvidence,
    ZeroDeliveredCount,
}

impl fmt::Display for ReceiptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyEvidence => f.write_str("confirmed action receipt requires at least one readback evidence item"),
            Self::ZeroDeliveredCount => f.write_str("partial action receipt requires delivered_count >= 1"),
        }
    }
}

impl std::error::Error for ReceiptError {}

/// Concrete post-action read-back evidence proving an effect actually occurred.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReadbackEvidence {
    ValueReadback {
        element_id: u32,
        observed_value: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        expected_value: Option<String>,
    },
    CheckedFlipped {
        element_id: u32,
        before: bool,
        after: bool,
    },
    FocusChanged {
        #[serde(skip_serializing_if = "Option::is_none")]
        element_id: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        observed_role: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        observed_label: Option<String>,
    },
    WindowOpened {
        window_id: u64,
        title: String,
    },
    WindowStateChanged {
        window_id: u64,
        state: String,
    },
    MenuOpened {
        item_count: usize,
    },
    TreeMutated {
        changed_nodes: usize,
        added_nodes: usize,
        removed_nodes: usize,
    },
    SelectionChanged {
        element_id: u32,
        selected_text: String,
    },
    ScrollChanged {
        element_id: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        before_scroll: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        after_scroll: Option<f64>,
    },
    UrlChanged {
        before: String,
        after: String,
    },
}

/// Non-empty read-back evidence vector enforced at both compile time and wire deserialization.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(transparent)]
pub struct NonEmptyEvidence(Vec<ReadbackEvidence>);

impl NonEmptyEvidence {
    /// Construct from a guaranteed first item plus any additional items.
    #[must_use]
    pub fn new(first: ReadbackEvidence, mut rest: Vec<ReadbackEvidence>) -> Self {
        let mut items = Vec::with_capacity(1 + rest.len());
        items.push(first);
        items.append(&mut rest);
        Self(items)
    }

    /// Construct from a single evidence item.
    #[must_use]
    pub fn single(item: ReadbackEvidence) -> Self {
        Self(vec![item])
    }

    /// Validate a vector is non-empty before accepting it as confirmed evidence.
    pub fn try_from_vec(items: Vec<ReadbackEvidence>) -> Result<Self, ReceiptError> {
        if items.is_empty() {
            return Err(ReceiptError::EmptyEvidence);
        }
        Ok(Self(items))
    }

    #[must_use]
    pub fn as_slice(&self) -> &[ReadbackEvidence] {
        &self.0
    }
}

impl Deref for NonEmptyEvidence {
    type Target = [ReadbackEvidence];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<'de> Deserialize<'de> for NonEmptyEvidence {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let items = Vec::<ReadbackEvidence>::deserialize(deserializer)?;
        Self::try_from_vec(items).map_err(serde::de::Error::custom)
    }
}

/// Structured refusal reasons returned when an action cannot be safely dispatched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalCode {
    StaleSnapshot,
    StaleElement,
    WindowMoved,
    UserActive,
    BackgroundUnavailable,
    SurfaceIdentityUnproven,
    BlockedApp,
    SecureInput,
    PasswordField,
    LeaseRevoked,
    ScreenLocked,
    BlockedKeyChord,
    SensitiveField,
    TitleBarClick,
    CoveredTarget,
    AppIdentityChanged,
    PermissionDenied,
    UnsupportedPlatform,
    ForegroundBusy,
    InvalidCoordinate,
    InvalidAction,
}

/// Compile-time enforced action effect contract.
///
/// - `Confirmed` cannot be constructed or deserialized with an empty evidence list.
/// - `Partial` cannot be constructed or deserialized with `delivered_count == 0`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "effect", rename_all = "snake_case")]
pub enum ActionEffect {
    Confirmed { evidence: NonEmptyEvidence },
    Partial { delivered_count: NonZeroU32, reason: String },
    Unverifiable {
        reason: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        delivery_uncertain: bool,
    },
    SuspectedNoop { reason: String },
    Refused { code: RefusalCode, reason: String },
}

impl ActionEffect {
    /// Build a `Confirmed` effect, failing if `evidence` is empty.
    pub fn confirmed(evidence: Vec<ReadbackEvidence>) -> Result<Self, ReceiptError> {
        Ok(Self::Confirmed { evidence: NonEmptyEvidence::try_from_vec(evidence)? })
    }

    /// Build a `Confirmed` effect directly from one guaranteed evidence item.
    #[must_use]
    pub fn confirmed_one(item: ReadbackEvidence) -> Self {
        Self::Confirmed { evidence: NonEmptyEvidence::single(item) }
    }

    /// Build a `Partial` effect, failing if `delivered_count == 0`.
    pub fn partial(delivered_count: u32, reason: impl Into<String>) -> Result<Self, ReceiptError> {
        let count = NonZeroU32::new(delivered_count).ok_or(ReceiptError::ZeroDeliveredCount)?;
        Ok(Self::Partial { delivered_count: count, reason: reason.into() })
    }

    #[must_use]
    pub fn unverifiable(reason: impl Into<String>) -> Self {
        Self::Unverifiable { reason: reason.into(), delivery_uncertain: false }
    }

    #[must_use]
    pub fn suspected_noop(reason: impl Into<String>) -> Self {
        Self::SuspectedNoop { reason: reason.into() }
    }

    #[must_use]
    pub fn refused(code: RefusalCode, reason: impl Into<String>) -> Self {
        Self::Refused { code, reason: reason.into() }
    }

    #[must_use]
    pub fn is_confirmed(&self) -> bool {
        matches!(self, Self::Confirmed { .. })
    }

    /// Add `note` to the reason of an effect that has one. False for `Confirmed`, which has none.
    pub fn append_reason(&mut self, note: &str) -> bool {
        match self {
            Self::Confirmed { .. } => false,
            Self::Partial { reason, .. }
            | Self::Unverifiable { reason, .. }
            | Self::SuspectedNoop { reason }
            | Self::Refused { reason, .. } => {
                reason.push_str(&format!(" ({note})"));
                true
            }
        }
    }

    #[must_use]
    pub fn refusal_code(&self) -> Option<RefusalCode> {
        match self {
            Self::Refused { code, .. } => Some(*code),
            _ => None,
        }
    }
}

/// Complete receipt returned by every `act` command.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionReceipt {
    pub snapshot_id: String,
    pub lease_id: String,
    pub generation: u64,
    pub delivery_mode: DeliveryMode,
    #[serde(flatten)]
    pub effect: ActionEffect,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub non_replayable_id: Option<String>,
    /// What else the action caused that the caller must know, such as the app moving the user's focus.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fresh_observe: Option<Box<ObserveResponse>>,
}

/// What a text write must leave in its field: exactly `Exact`, or `text` typed in among `kept` characters that were
/// there before (the old text minus any selection the typing replaced).
pub enum TextWant<'a> {
    Exact(&'a str),
    Inserted { kept: usize, text: &'a str },
}

impl TextWant<'_> {
    #[must_use]
    pub fn text(&self) -> &str {
        match self {
            Self::Exact(t) | Self::Inserted { text: t, .. } => t,
        }
    }

    #[must_use]
    pub fn holds(&self, observed: &str) -> bool {
        match self {
            Self::Exact(v) => observed == *v,
            Self::Inserted { kept, text } => observed.contains(text) && observed.chars().count() == kept + text.chars().count(),
        }
    }

    /// Without a caret offset, require a possible single edit. The shared suffix bounds the
    /// earliest insertion. If the first match after it changes the prefix, every later one does too.
    fn preserves_surroundings(&self, before: Option<&str>, observed: &str) -> bool {
        let Self::Inserted { kept, text } = self else { return true };
        let Some(old) = before else { return false };
        if old.chars().count() < *kept {
            return false;
        }
        let suffix = old.chars().rev().zip(observed.chars().rev()).take_while(|(a, b)| a == b).count();
        let first = observed.char_indices().nth(kept.saturating_sub(suffix)).map_or(observed.len(), |(i, _)| i);
        observed[first..].find(text).is_some_and(|i| old.starts_with(&observed[..first + i]))
    }

    /// How much of the text landed when the field holds it cut short (a maxlength) and nothing else differs.
    fn landed_prefix(&self, o: &str) -> Option<NonZeroU32> {
        let n = o.chars().count().checked_sub(if let Self::Inserted { kept, .. } = self { *kept } else { 0 })?;
        let prefix = self.text().chars().take(n).collect::<String>();
        let landed = if matches!(self, Self::Exact(_)) { o == prefix } else { o.contains(&prefix) };
        NonZeroU32::new(u32::try_from(n).ok()?).filter(|_| landed && n < self.text().chars().count())
    }

    /// Same text up to case, space, quote and dash style, or the same 7+ digits where a phone, card or date mask added
    /// separators to raw digits; never a changed number, a re-split digit run or a dropped quote.
    fn reformatted(&self, o: &str) -> bool {
        let style = |c: char| match c {
            '‐' | '‑' | '‒' | '–' | '—' | '―' | '−' => '-',
            '`' | '´' | '‘' | '’' | '‚' | '‛' | '′' => '\'',
            '“' | '”' | '„' | '«' | '»' | '″' => '"',
            c => c,
        };
        let fold = |s: &str| {
            let c: Vec<char> = s.chars().map(style).flat_map(char::to_lowercase).collect();
            let digit = |i: usize| c.get(i).is_some_and(char::is_ascii_digit);
            // Whitespace folds away except where it splits two digit runs.
            let keep = |i: usize| !c[i].is_whitespace() || (i > 0 && digit(i - 1) && (i + 1..c.len()).find(|&j| !c[j].is_whitespace()).is_some_and(digit));
            (0..c.len()).filter(|&i| keep(i)).map(|i| if c[i].is_whitespace() { ' ' } else { c[i] }).collect::<String>().replace("--", "-")
        };
        let mask = |s: &str| s.chars().all(|c| c.is_ascii_digit() || "()-/+ ".contains(c)) && !(s.starts_with('(') && s.ends_with(')'));
        let digits = |s: &str| s.char_indices().filter(|&(i, c)| c.is_ascii_digit() || (i == 0 && "+-".contains(c))).map(|(_, c)| c).collect::<String>();
        let runs = |s: &str| s.split(|c: char| !c.is_ascii_digit()).filter(|r| !r.is_empty()).map(str::to_owned).collect::<Vec<_>>();
        let split = |a: &str, b: &str| runs(a).len() == 1 || runs(b).len() == 1 || runs(a) == runs(b);
        let masked = |a: &str, b: &str| mask(a) && mask(b) && digits(a).len() >= 7 && digits(a) == digits(b) && split(a, b);
        match self {
            Self::Exact(v) => fold(o) == fold(v) || masked(&fold(o), &fold(v)),
            Self::Inserted { kept, text } => o.chars().count() >= *kept && !fold(text).is_empty() && fold(o).contains(&fold(text)),
        }
    }
}

/// Judge a set or type by reading the field back: confirmed only when it holds what was wanted. Unchanged or other text
/// pauses a plan (`suspected_noop`, or `partial` when cut short); a reformat (smart quotes, auto-capitalisation, an
/// input mask) or no read-back is `unverifiable`.
#[must_use]
pub fn text_readback(element_id: u32, want: &TextWant<'_>, before: Option<&str>, observed: Option<String>) -> ActionEffect {
    let clip = |s: &str| s.chars().take(80).collect::<String>();
    let Some(o) = observed else {
        return ActionEffect::Unverifiable {
            reason: "The field could not be read back after input".to_string(),
            delivery_uncertain: before.is_some(),
        };
    };
    if want.holds(&o) {
        if !want.preserves_surroundings(before, &o) {
            return ActionEffect::suspected_noop(
                "Cannot verify the text around the insertion. Read the field and select the intended range before retrying.",
            );
        }
        return ActionEffect::confirmed_one(ReadbackEvidence::ValueReadback {
            element_id,
            observed_value: o,
            expected_value: Some(want.text().to_string()),
        });
    }
    let old = if matches!(want, TextWant::Exact(_)) { "" } else { "its old text plus " };
    let holds = format!("the field holds {:?}, not {old}{:?}", clip(&o), clip(want.text()));
    match want.landed_prefix(&o) {
        _ if before == Some(o.as_str()) => ActionEffect::suspected_noop(format!("the field did not change; {holds}")),
        Some(delivered_count) => ActionEffect::Partial { delivered_count, reason: format!("only part of the text landed; {holds}") },
        None if want.reformatted(&o) => ActionEffect::Unverifiable {
            reason: format!("the app reformatted the text; {holds}. Inspect the field before continuing."),
            delivery_uncertain: true,
        },
        None => ActionEffect::suspected_noop(format!("the text did not land as typed; {holds}")),
    }
}

#[cfg(test)]
mod tests {
    use super::{ActionEffect, TextWant, text_readback};

    #[test]
    fn existing_unicode_cannot_mask_a_wrong_insertion() {
        let want = TextWant::Inserted { kept: 1, text: "📦" };
        let read = |after: &str| text_readback(1, &want, Some("📦"), Some(after.into()));
        assert!(read("📦📦").is_confirmed());
        assert!(matches!(read("📦X"), ActionEffect::SuspectedNoop { .. }
            | ActionEffect::Unverifiable { delivery_uncertain: true, .. }));
    }

    #[test]
    fn insertion_matches_overlapping_text_and_preserves_both_sides_of_selection() {
        let check = |old, kept, text, after: &str| {
            text_readback(1, &TextWant::Inserted { kept, text }, Some(old), Some(after.into())).is_confirmed()
        };
        assert!(check("aaa", 3, "aa", "aaaaa"));
        assert!(check("📦oldع", 2, "e\u{301}", "📦e\u{301}ع"));
        assert!(!check("📦oldع", 2, "e\u{301}", "📦e\u{301}ש"));
        assert!(!check("📦oldع", 2, "e\u{301}", "Xe\u{301}ع"));
    }

    #[test]
    fn losing_a_readable_field_pauses_input_but_unreadable_controls_stay_unverified() {
        let clear = |before| text_readback(1, &TextWant::Exact(""), before, None);
        assert!(matches!(clear(Some("7")), ActionEffect::Unverifiable { delivery_uncertain: true, .. }));
        assert!(matches!(clear(None), ActionEffect::Unverifiable { delivery_uncertain: false, .. }));
        assert!(text_readback(1, &TextWant::Exact(""), Some("7"), Some(String::new())).is_confirmed());
    }
}
