//! `computah`: the native computer use driver for macOS, Windows, and Linux.
//!
//! Provides a closed Observe -> Diff -> Act -> Receipt protocol with compile-time enforced
//! evidence-backed receipts, monotonic lease fencing, write-ahead `non_replayable` markers,
//! id-keyed AX tree diffing & query projection, and native macOS 15+, Windows 11, and Linux
//! (`zbus` D-Bus AT-SPI2 / Xvfb / Wayland) surface drivers.

pub mod diff;
pub mod driver;
pub mod engine;
pub mod lease;
pub mod platform;
pub mod policy;
pub mod protocol;
pub mod receipt;
pub mod server;
pub mod tree;

pub use driver::{ActionContext, DriverError, RevocationFence, SurfaceDriver};
pub use engine::ComputerEngine;
pub use lease::{AtomicFileJournal, LeaseManager, MemoryJournal, NonReplayableJournal, NonReplayableMarker};
pub use platform::{StartupEnv, create_native_driver};
pub use protocol::{
    ActRequest, ActionKind, ActionTarget, AppInfo, AsyncEvent, CapturedImage, CommandEnvelope, CreateDisplayRequest,
    CreateDisplayResponse, DEFAULT_FOREGROUND_DURATION_MS, DEFAULT_IDLE_EXIT_SECS, DeliveryMode, DisplayInfo,
    ElementSummary, ElementTarget, EndForegroundRequest, ForegroundRequest, HEARTBEAT_TIMEOUT_SECS, HealthReport,
    KeepaliveRequest, MAX_FOREGROUND_DURATION_MS, MAX_NDJSON_LINE_BYTES, MouseButton, OBSERVE_JPEG_QUALITY,
    ObserveRequest, ObserveResponse, ObserveSurface, PREVIEW_JPEG_QUALITY, PROTOCOL_VERSION, PermissionStatus,
    PlatformCapabilities, PreviewRequest, Rect, RemoveDisplayRequest, RemoveDisplayResponse, RootKind, ScrollDirection,
    SelfTestReport, ServerMessage, ShutdownResponse, StartRequest, StatusResponse, StopRequest, TextSelectionMode,
    TreeOutputMode, UpdatePermissionsRequest, UpdatePermissionsResponse, WindowInfo, WindowOperation, WindowsRequest,
};
pub use receipt::{ActionEffect, ActionReceipt, NonEmptyEvidence, ReadbackEvidence, ReceiptError, RefusalCode};
pub use server::NdjsonServer;
#[cfg(unix)]
pub use server::proxy_stdio_to_unix_socket;
pub use tree::{AxFlags, AxNode, AxTree, QueryProjection, RenderedTree};
