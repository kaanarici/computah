use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::receipt::RefusalCode;

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_OBSERVE_SCREENSHOT_SIDE: u32 = 1440;
pub const MAX_PREVIEW_SCREENSHOT_SIDE: u32 = 960;
pub const PREVIEW_JPEG_QUALITY: f64 = 0.65;
pub const OBSERVE_JPEG_QUALITY: f64 = 0.80;
pub const DEFAULT_TREE_CHAR_BUDGET: usize = 32_768;
pub const WHOLE_TREE_CHAR_BUDGET: usize = 65_536;
pub const MAX_READ_TEXT_CHARS: usize = 32_768;
pub const DEFAULT_IDLE_EXIT_SECS: u64 = 300;
pub const HEARTBEAT_TIMEOUT_SECS: u64 = 35;
pub const DEFAULT_FOREGROUND_DURATION_MS: u64 = 60_000;
pub const MAX_FOREGROUND_DURATION_MS: u64 = 300_000;
pub const MAX_NDJSON_LINE_BYTES: usize = 1_048_576;

/// Delivery mode for desktop actions. `Background` (zero focus steal) is always default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryMode {
    #[default]
    Background,
    Foreground,
}

/// Screen or window rectangle in logical display points.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    #[must_use]
    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x && x <= self.x + self.width && y >= self.y && y <= self.y + self.height
    }

    #[must_use]
    pub fn center(&self) -> (f64, f64) {
        (self.x + self.width * 0.5, self.y + self.height * 0.5)
    }

    /// `pt` only when it is finite and inside this rect: the single in-window check every
    /// pointer target (snapshot center, live AX fallback, mapped screenshot point) must pass.
    #[must_use]
    pub fn contained_point(&self, pt: (f64, f64)) -> Option<(f64, f64)> {
        (pt.0.is_finite() && pt.1.is_finite() && self.contains(pt.0, pt.1)).then_some(pt)
    }

    /// True if any edge shifted beyond `tolerance` logical points (fails closed on non-finite values).
    #[must_use]
    pub fn moved_beyond(&self, other: &Self, tolerance: f64) -> bool {
        if !self.x.is_finite()
            || !self.y.is_finite()
            || !self.width.is_finite()
            || !self.height.is_finite()
            || !other.x.is_finite()
            || !other.y.is_finite()
            || !other.width.is_finite()
            || !other.height.is_finite()
            || !tolerance.is_finite()
        {
            return true;
        }
        (self.x - other.x).abs() > tolerance
            || (self.y - other.y).abs() > tolerance
            || (self.width - other.width).abs() > tolerance
            || (self.height - other.height).abs() > tolerance
    }

    /// True if both rectangles have positive area and strictly overlap.
    #[must_use]
    pub fn intersects(&self, other: &Self) -> bool {
        self.intersection(other).is_some()
    }

    /// Return the overlapping sub-rectangle if both rectangles intersect with positive area.
    #[must_use]
    pub fn intersection(&self, other: &Self) -> Option<Self> {
        if self.width <= 0.0 || self.height <= 0.0 || other.width <= 0.0 || other.height <= 0.0 {
            return None;
        }
        let x1 = self.x.max(other.x);
        let y1 = self.y.max(other.y);
        let x2 = (self.x + self.width).min(other.x + other.width);
        let y2 = (self.y + self.height).min(other.y + other.height);
        if x2 > x1 && y2 > y1 { Some(Self { x: x1, y: y1, width: x2 - x1, height: y2 - y1 }) } else { None }
    }
}

/// Incoming NDJSON line on helper stdin (`{ request_id, method, params? }`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandEnvelope {
    pub request_id: String,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

/// Outgoing NDJSON message on helper stdout.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    Result {
        request_id: String,
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<ProtocolError>,
    },
    Event(AsyncEvent),
    ProtocolError {
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolError {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refusal: Option<RefusalCode>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum AsyncEvent {
    LeaseStopped { lease_id: String, reason: String },
    ForegroundEnded { lease_id: String, foreground_id: String, reason: String },
    WindowChanged {
        lease_id: String,
        #[serde(with = "window_id_wire")]
        window_id: u64,
        change: WindowChange,
    },
    ShutdownAck,
}

/// Invalidation hints only. A change never grants input authority or exposes pixels or titles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowChange {
    Modal,
    Closed,
    Unavailable,
    Focus,
    Bounds,
    Title,
    Frame,
}

#[derive(Deserialize)]
pub(crate) struct WatchRequest {
    pub lease_id: String,
    #[serde(with = "window_id_wire")]
    pub window_id: u64,
    pub generation: Option<u64>,
    pub permission_fingerprint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformCapabilities {
    pub platform: String,
    pub os_version: String,
    pub background_semantic_ax: bool,
    pub background_input_routing: bool,
    pub foreground_input_lock: bool,
    pub occlusion_proof_capture: bool,
    pub human_activity_yield: bool,
    pub binary_signature_pinning: bool,
    pub self_disclaim_available: bool,
    pub optional_spi_focus_preserve: bool,
    pub optional_spi_window_location: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionStatus {
    pub accessibility_trusted: bool,
    pub screen_recording_trusted: bool,
    pub input_monitoring_trusted: bool,
    pub screen_locked: bool,
    pub secure_input_active: bool,
    pub responsible_self: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfTestReport {
    pub ok: bool,
    pub platform: String,
    pub protocol_version: u32,
    pub capabilities: PlatformCapabilities,
    pub permissions: PermissionStatus,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusResponse {
    #[serde(default)]
    pub version: String,
    pub ok: bool,
    pub platform: String,
    pub protocol_version: u32,
    pub supported_os: bool,
    pub minimum_os: String,
    pub capabilities: PlatformCapabilities,
    pub permissions: PermissionStatus,
    pub active_leases: usize,
    pub foreground_lease: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthReport {
    pub ok: bool,
    pub protocol_version: u32,
    pub pid: u32,
    pub uptime_ms: u64,
    pub active_leases: usize,
    pub idle: bool,
    pub permissions: PermissionStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppInfo {
    pub app_id: String,
    pub name: String,
    pub pid: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code_identity: Option<String>,
    pub active: bool,
    pub hidden: bool,
}

/// Keep small IDs backward compatible and larger IDs exact across JSON/JavaScript clients.
mod window_id_wire {
    use serde::{Deserialize, Deserializer, Serializer};

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Id {
        Number(u64),
        Decimal(String),
    }

    impl Id {
        fn value<E: serde::de::Error>(self) -> Result<u64, E> {
            match self {
                Self::Number(id) => Ok(id),
                Self::Decimal(id) => id.parse().map_err(E::custom),
            }
        }
    }

    pub(super) fn serialize<S: Serializer>(id: &u64, serializer: S) -> Result<S::Ok, S::Error> {
        if *id < (1_u64 << 53) { serializer.serialize_u64(*id) } else { serializer.collect_str(id) }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
        Id::deserialize(deserializer)?.value()
    }

    pub(super) fn optional<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u64>, D::Error> {
        Option::<Id>::deserialize(deserializer)?.map(Id::value).transpose()
    }

    pub(super) fn serialize_optional<S: Serializer>(id: &Option<u64>, serializer: S) -> Result<S::Ok, S::Error> {
        match id {
            Some(id) => serialize(id, serializer),
            None => serializer.serialize_none(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub display_id: u32,
    pub bounds: Rect,
    pub visible_bounds: Rect,
    pub scale: f64,
    pub is_main: bool,
}

fn default_virtual_width() -> u32 {
    1920
}

fn default_virtual_height() -> u32 {
    1080
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateDisplayRequest {
    #[serde(default = "default_virtual_width")]
    pub width: u32,
    #[serde(default = "default_virtual_height")]
    pub height: u32,
    #[serde(default = "default_true")]
    pub hi_dpi: bool,
    #[serde(default)]
    pub name: Option<String>,
}

impl Default for CreateDisplayRequest {
    fn default() -> Self {
        Self {
            width: default_virtual_width(),
            height: default_virtual_height(),
            hi_dpi: default_true(),
            name: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreateDisplayResponse {
    pub display: DisplayInfo,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveDisplayRequest {
    pub display_id: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveDisplayResponse {
    pub removed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowInfo {
    #[serde(with = "window_id_wire")]
    pub window_id: u64,
    pub pid: u32,
    pub title: String,
    pub bounds: Rect,
    pub focused: bool,
    pub selectable: bool,
    pub minimized: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub off_space: bool,
    pub on_screen: bool,
    pub layer: i32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowsRequest {
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub app_id: Option<String>,
    #[serde(default)]
    pub lease_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShutdownResponse {
    pub ok: bool,
    pub shutdown: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdatePermissionsRequest {
    pub permission_fingerprint: String,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub reset_user_stop: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdatePermissionsResponse {
    pub revoked_leases: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartRequest {
    #[serde(default = "default_session_id")]
    pub session_id: String,
    #[serde(default, alias = "target_app")]
    pub app_id: Option<String>,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(
        default,
        serialize_with = "window_id_wire::serialize_optional",
        deserialize_with = "window_id_wire::optional"
    )]
    pub window_id: Option<u64>,
    #[serde(default = "default_permission_fingerprint")]
    pub permission_fingerprint: String,
    #[serde(default)]
    pub delivery_mode: DeliveryMode,
    #[serde(default)]
    pub reset_user_stop: bool,
    /// Launch a closed (non-blocked) app by bundle ID in the background, then lease it.
    #[serde(default)]
    pub launch_if_closed: bool,
    /// Optional document/file paths to open in the app without activating it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_paths: Vec<String>,
}

fn default_session_id() -> String {
    "default".to_string()
}

fn default_permission_fingerprint() -> String {
    "default".to_string()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StartResponse {
    pub lease_id: String,
    pub generation: u64,
    pub app: AppInfo,
    pub window_id: Option<u64>,
    pub delivery_mode: DeliveryMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopRequest {
    pub lease_id: String,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub user_initiated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopResponse {
    pub stopped: bool,
    pub lease_id: String,
    pub stop_generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeepaliveRequest {
    pub lease_id: String,
    #[serde(default)]
    pub generation: Option<u64>,
    #[serde(default)]
    pub permission_fingerprint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeepaliveResponse {
    pub alive: bool,
    pub lease_id: String,
    pub generation: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObserveSurface {
    #[default]
    Window,
    Focused,
    Menubar,
    Menu,
    Sheet,
    Popover,
    Alert,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ObserveRequest {
    pub lease_id: String,
    #[serde(default)]
    pub generation: Option<u64>,
    #[serde(default)]
    pub permission_fingerprint: Option<String>,
    #[serde(
        default,
        serialize_with = "window_id_wire::serialize_optional",
        deserialize_with = "window_id_wire::optional"
    )]
    pub window_id: Option<u64>,
    #[serde(default)]
    pub surface: ObserveSurface,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub whole: bool,
    #[serde(default)]
    pub disable_diffing: bool,
    #[serde(default)]
    pub skip_diff_baseline: bool,
    #[serde(default)]
    pub include_screenshot: bool,
    #[serde(default)]
    pub include_ocr: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot_region: Option<Rect>,
    #[serde(default)]
    pub max_chars: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RootKind {
    Window,
    Menu,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TreeOutputMode {
    Full,
    Diff,
    Unchanged,
    FullFallback,
    QueryProjection,
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElementSummary {
    pub element_id: u32,
    pub element_token: String,
    pub role: String,
    pub label: String,
    #[serde(default)]
    pub depth: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounds: Option<Rect>,
    pub secure: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub sensitive: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shortcut: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub flags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verbs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secondary_actions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OcrBox {
    pub text: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub cx: f64,
    pub cy: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CapturedImage {
    pub data_url: String,
    pub width: u32,
    pub height: u32,
    pub scale_x: f64,
    pub scale_y: f64,
    #[serde(with = "window_id_wire")]
    pub window_id: u64,
    pub captured_bounds: Rect,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_hash: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub unchanged: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObserveResponse {
    pub snapshot_id: String,
    pub lease_id: String,
    pub generation: u64,
    #[serde(with = "window_id_wire")]
    pub window_id: u64,
    pub title: String,
    pub bounds: Rect,
    pub scale_x: f64,
    pub scale_y: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_height: Option<u32>,
    pub root_kind: RootKind,
    pub output_mode: TreeOutputMode,
    pub tree_markdown: String,
    pub traversal_complete: bool,
    pub truncated: bool,
    pub total_nodes: usize,
    pub shown_nodes: usize,
    pub elements: Vec<ElementSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screenshot: Option<CapturedImage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ocr: Vec<OcrBox>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot_region: Option<Rect>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadTextRequest {
    pub lease_id: String,
    pub snapshot_id: String,
    #[serde(default)]
    pub generation: Option<u64>,
    #[serde(default)]
    pub permission_fingerprint: Option<String>,
    pub target: ElementTarget,
    #[serde(default)]
    pub from: Option<usize>,
    #[serde(default)]
    pub length: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadTextResponse {
    pub text: String,
    pub from: usize,
    pub length: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_chars: Option<usize>,
    pub truncated: bool,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewRequest {
    pub lease_id: String,
    #[serde(
        default,
        serialize_with = "window_id_wire::serialize_optional",
        deserialize_with = "window_id_wire::optional"
    )]
    pub window_id: Option<u64>,
    #[serde(default)]
    pub max_side: Option<u32>,
    #[serde(default)]
    pub if_changed_hash: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForegroundRequest {
    pub lease_id: String,
    #[serde(
        default,
        serialize_with = "window_id_wire::serialize_optional",
        deserialize_with = "window_id_wire::optional"
    )]
    pub window_id: Option<u64>,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub max_duration_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForegroundResponse {
    pub foreground_id: String,
    pub lease_id: String,
    pub active: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndForegroundRequest {
    #[serde(default)]
    pub lease_id: String,
    #[serde(default)]
    pub foreground_id: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndForegroundResponse {
    pub ended: bool,
    pub lease_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElementTarget {
    pub element_id: u32,
    pub element_token: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActionTarget {
    Element(ElementTarget),
    Point { x: f64, y: f64 },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    #[default]
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrollDirection {
    Up,
    Down,
    Left,
    Right,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum WindowOperation {
    Raise,
    Minimize,
    Restore,
    Hide,
    Show,
    SetFrame { bounds: Rect },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextSelectionMode {
    #[default]
    Select,
    Before,
    After,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NewlineMode {
    /// A line break inside a multi-line text field (Shift+Enter, which chat apps and text areas treat as a new line),
    /// Enter elsewhere. Platforms that cannot tell the field kind apart send Enter.
    #[default]
    Auto,
    Enter,
    ShiftEnter,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ActionKind {
    Click {
        target: ActionTarget,
        #[serde(default)]
        button: MouseButton,
        #[serde(default = "default_click_count")]
        click_count: u8,
        #[serde(default)]
        modifiers: Vec<String>,
    },
    Hover {
        target: ActionTarget,
    },
    SetValue {
        target: ElementTarget,
        value: String,
    },
    SelectOption {
        target: ElementTarget,
        value: String,
    },
    TypeText {
        text: String,
        #[serde(default)]
        target: Option<ElementTarget>,
        #[serde(default)]
        newline_mode: NewlineMode,
    },
    Paste {
        text: String,
        #[serde(default)]
        target: Option<ElementTarget>,
    },
    PressKey {
        chord: String,
        #[serde(default)]
        target: Option<ElementTarget>,
    },
    Scroll {
        target: ActionTarget,
        direction: ScrollDirection,
        #[serde(default = "default_scroll_amount")]
        amount: f64,
    },
    Drag {
        from: ActionTarget,
        to: ActionTarget,
    },
    SecondaryAction {
        target: ElementTarget,
        action_name: String,
    },
    SetChecked {
        target: ElementTarget,
        checked: bool,
    },
    SetExpanded {
        target: ElementTarget,
        expanded: bool,
    },
    SelectText {
        target: ElementTarget,
        text: String,
        #[serde(default)]
        prefix: Option<String>,
        #[serde(default)]
        suffix: Option<String>,
        #[serde(default)]
        mode: TextSelectionMode,
    },
    WindowOp {
        operation: WindowOperation,
    },
}

fn default_click_count() -> u8 {
    1
}

fn default_scroll_amount() -> f64 {
    3.0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActRequest {
    pub lease_id: String,
    pub snapshot_id: String,
    #[serde(default)]
    pub generation: Option<u64>,
    #[serde(default)]
    pub permission_fingerprint: Option<String>,
    #[serde(default)]
    pub delivery_mode: Option<DeliveryMode>,
    #[serde(default)]
    pub tool_call_id: Option<String>,
    pub kind: ActionKind,
}

/// Normalize invoke command names (supports both bare `observe` and dotted `computerUse.observe`).
#[must_use]
pub fn canonical_command_name(raw: &str) -> &str {
    let stripped = raw.strip_prefix("computerUse.").or_else(|| raw.strip_prefix("computer.")).unwrap_or(raw);
    match stripped {
        "endForeground" => "end_foreground",
        "updatePermissions" => "update_permissions",
        "readText" => "read_text",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::{ObserveRequest, WindowInfo};
    use serde_json::{from_value, json, to_value};

    #[test]
    fn window_ids_remain_exact_through_a_javascript_client() -> Result<(), serde_json::Error> {
        for (value, wire_id) in [(41, json!(41)), (u64::MAX, json!("18446744073709551615"))] {
            let window: WindowInfo = from_value(json!({
                "window_id": wire_id,
                "pid": 42,
                "title": "Document",
                "bounds": { "x": 0, "y": 0, "width": 10, "height": 10 },
                "focused": true,
                "selectable": true,
                "minimized": false,
                "on_screen": true,
                "layer": 0
            }))?;
            assert_eq!(window.window_id, value);
            let wire = to_value(window)?;
            assert_eq!(wire["window_id"], wire_id);
            let request: ObserveRequest = from_value(json!({
                "lease_id": "fixture",
                "window_id": wire["window_id"]
            }))?;
            assert_eq!(request.window_id, Some(value));
            assert_eq!(to_value(request)?["window_id"], wire_id);
        }
        Ok(())
    }
}
