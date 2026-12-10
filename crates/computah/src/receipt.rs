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

    #[must_use]
    pub fn into_vec(self) -> Vec<ReadbackEvidence> {
        self.0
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
    NonReplayableWriteFailed,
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
    Unverifiable { reason: String },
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
        Self::Unverifiable { reason: reason.into() }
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
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fresh_observe: Option<Box<ObserveResponse>>,
}
