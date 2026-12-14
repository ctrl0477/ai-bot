//! Native Rust + GPUI desktop shell for `ai-bot` (ADR-0001 / ADR-0004).
//!
//! Connects to either a remote `ai-bot-daemon` (`AI_BOT_URL` + `AI_BOT_TOKEN`) or auto-spawns
//! a local `ai-bot-daemon` over loopback WS, sharing 100% identical `WsHttpAdapter` codepaths.
//! Rendering crosses the narrow `UiRenderer` seam (`GpuiRenderer` + `HeadlessSnapshotAdapter`),
//! resolving every visual colour strictly through semantic `ThemeToken` TOML Colourschemes.

pub mod daemon_launcher;
pub mod gpui_view;
pub mod markdown;
pub mod renderer;
pub mod text_input;

pub use daemon_launcher::{DaemonConnection, LaunchConfig, LaunchError};
pub use gpui_view::{DesktopAppView, GpuiRenderer, UiActionCommand};
pub use markdown::{InlineSpan, MarkdownBlock, parse_markdown};
pub use renderer::{
    ActiveStreamView, ArtifactLoadState, CardFormState, DisclosureState, GpuiTheme,
    HeadlessSnapshotAdapter, MemoryInspectorView, RenderedSnapshot, StreamEntry, ToolPillStatus,
    UiRenderer, WorkspaceFrame, format_telemetry_summary, format_token_count,
};
