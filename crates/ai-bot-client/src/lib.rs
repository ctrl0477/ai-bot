//! Deep shared client module for `ai-bot` (reusable by GPUI desktop and future mobile shells).
//!
//! Combines the `DaemonTransport` seam (`WsHttpAdapter` + test `InMemoryAdapter`),
//! pure zero-I/O `SessionView::apply` replay fold, ergonomic `DaemonClient` / `LiveSession` /
//! `UiCardHandle` facade, and validated TOML Colourschemes (`one-dark`, `gruvbox`, `bamboo`).

pub mod facade;
pub mod state;
pub mod theme;
pub mod transport;

pub use facade::{ClientError, DaemonClient, LiveSession, UiCardHandle};
pub use state::{
    ActiveTurnView, ConnectionState, ContextualPanelView, PendingCardView, SessionTelemetry,
    SessionView,
};
pub use theme::{Appearance, BuiltinPreset, Colourscheme, Rgba, ThemeError};
pub use transport::{DaemonTransport, FrameStream, TransportError, WsHttpAdapter};
