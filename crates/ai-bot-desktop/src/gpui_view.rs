use std::collections::BTreeMap;
use std::sync::Arc;

use ai_bot_client::{
    BuiltinPreset, Colourscheme, ConnectionState, ContextualPanelView, DaemonClient, LiveSession,
    PendingCardView, SessionView,
};
use ai_bot_protocol::{
    ArtifactId, ButtonTone, CutoffReason, NativeDialogSpec, PanelId, Seq, SessionId, SessionMeta,
    StackDirection, TextRole, ThemeToken, ToolCallId, TurnOutcome, UiCardId, UiCardSpec, UiNode,
};
use gpui::{
    AnyElement, App, ClickEvent, Context, ElementId, Entity, FocusHandle, Focusable, FontStyle,
    FontWeight, HighlightStyle, ScrollHandle, SharedString, StrikethroughStyle, StyledText,
    Subscription, Task, Window, div, prelude::*, px, relative,
};
use tokio::runtime::Runtime;
use tracing::{error, warn};
use uuid::Uuid;

use crate::daemon_launcher::{DaemonConnection, LaunchConfig};
use crate::markdown::{InlineSpan, MarkdownBlock, parse_markdown};
use crate::renderer::{
    ActiveStreamView, ArtifactLoadState, CardFormState, DisclosureState, GpuiTheme,
    MemoryInspectorView, StreamEntry, ToolPillStatus, UiRenderer, WorkspaceFrame,
    format_telemetry_summary, format_token_count,
};
use crate::text_input::{TextInput, TextInputEvent};

/// Actions dispatched from the stateless `GpuiRenderer` back to `DesktopAppView`.
#[derive(Clone, Debug)]
pub enum UiActionCommand {
    SwitchSession(SessionId),
    ToggleNewSessionBar,
    CreateSession,
    SwitchPreset(BuiltinPreset),
    PlaceCutoff,
    CompactSession,
    ToggleCutoffSummary(Seq),
    ToggleMemoryDrawer,
    RefreshMemory,
    SelectMemoryTopic(String),
    ClearSelectedMemoryTopic,
    LoadOlderHistory,
    ToggleTool {
        call_id: ToolCallId,
        artifact_id: Option<ArtifactId>,
    },
    ToggleThinking(Seq),
    ToggleActiveThinking,
    ToggleCollapsible {
        key: String,
        default_open: bool,
    },
    AbortTurn,
    DismissPanel(PanelId),
    ResolveConfirm {
        card_id: UiCardId,
        accepted: bool,
    },
    ResolveSelect {
        card_id: UiCardId,
        option_id: String,
    },
    ResolveText {
        card_id: UiCardId,
        field_key: String,
    },
    ResolveDismiss(UiCardId),
    DispatchCardAction {
        card_id: UiCardId,
        action_id: String,
    },
    UpdateCardSelect {
        card_id: UiCardId,
        field_id: String,
        option_id: String,
    },
    ToggleCardField {
        card_id: UiCardId,
        field_id: String,
        current: bool,
    },
}

type ActionDispatcher = Arc<dyn Fn(UiActionCommand, &mut Window, &mut App) + Send + Sync>;

/// Native GPUI adapter at the `UiRenderer` seam (ADR-0001).
///
/// Renders any `WorkspaceFrame` strictly through semantic `ThemeToken` keys via `GpuiTheme`.
pub struct GpuiRenderer {
    dispatch: ActionDispatcher,
    scroll_handle: ScrollHandle,
    card_inputs: BTreeMap<String, Entity<TextInput>>,
    new_session_input: Option<Entity<TextInput>>,
    show_new_session_bar: bool,
    status_banner: Option<String>,
    loading_history: bool,
}

impl GpuiRenderer {
    pub fn new(
        dispatch: ActionDispatcher,
        scroll_handle: ScrollHandle,
        card_inputs: BTreeMap<String, Entity<TextInput>>,
        new_session_input: Option<Entity<TextInput>>,
        show_new_session_bar: bool,
        status_banner: Option<String>,
        loading_history: bool,
    ) -> Self {
        Self {
            dispatch,
            scroll_handle,
            card_inputs,
            new_session_input,
            show_new_session_bar,
            status_banner,
            loading_history,
        }
    }

    fn emit_click(
        &self,
        cmd: UiActionCommand,
    ) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
        let dispatch = self.dispatch.clone();
        move |_, window, cx| dispatch(cmd.clone(), window, cx)
    }

    fn render_header(&self, frame: &WorkspaceFrame, theme: &GpuiTheme) -> AnyElement {
        let mut sessions = frame.sessions.clone();
        sessions.sort_by_key(|s| (!s.id.is_home(), s.name.clone()));

        let mut session_pills = div().flex().flex_row().items_center().gap_1p5().min_w_0();
        for meta in sessions {
            let active = meta.id == frame.active_session_id;
            let bg_token = if active {
                ThemeToken::BgElevated
            } else {
                ThemeToken::BgSurface
            };
            let fg_token = if active {
                ThemeToken::FgPrimary
            } else {
                ThemeToken::FgSecondary
            };
            let border_token = if active {
                ThemeToken::BorderFocus
            } else {
                ThemeToken::BorderSubtle
            };
            let id_str = format!("session-tab-{}", meta.id.0);
            let target = meta.id.clone();

            session_pills = session_pills.child(
                div()
                    .id(ElementId::Name(SharedString::from(id_str)))
                    .px_2p5()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.color(border_token))
                    .bg(theme.color(bg_token))
                    .text_color(theme.color(fg_token))
                    .text_size(px(12.5))
                    .font_weight(if active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::NORMAL
                    })
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.color(ThemeToken::BgElevated)))
                    .on_click(self.emit_click(UiActionCommand::SwitchSession(target)))
                    .child(meta.name),
            );
        }

        // Minimal "+" button to create a new named Session
        session_pills = session_pills.child(
            div()
                .id("new-session-toggle")
                .px_2()
                .py_1()
                .rounded_md()
                .border_1()
                .border_color(theme.color(ThemeToken::BorderSubtle))
                .bg(theme.color(ThemeToken::BgSurface))
                .text_color(theme.color(ThemeToken::FgMuted))
                .text_size(px(12.5))
                .cursor_pointer()
                .hover(|s| {
                    s.bg(theme.color(ThemeToken::BgElevated))
                        .text_color(theme.color(ThemeToken::FgPrimary))
                })
                .on_click(self.emit_click(UiActionCommand::ToggleNewSessionBar))
                .child("+ New"),
        );

        let (conn_label, conn_token) = match &frame.connection {
            ConnectionState::Connected => ("Live", ThemeToken::StatusSuccess),
            ConnectionState::Connecting => ("Connecting", ThemeToken::StatusInfo),
            ConnectionState::Reconnecting { attempt } => {
                if *attempt > 3 {
                    ("Reconnecting…", ThemeToken::StatusError)
                } else {
                    ("Reconnecting", ThemeToken::StatusWarn)
                }
            }
            ConnectionState::Disconnected => ("Offline", ThemeToken::StatusError),
        };

        let mut theme_switcher = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .p_0p5()
            .rounded_md()
            .bg(theme.color(ThemeToken::BgCanvas))
            .border_1()
            .border_color(theme.color(ThemeToken::BorderSubtle));

        for &preset in BuiltinPreset::ALL {
            let active = preset == frame.preset;
            let label = match preset {
                BuiltinPreset::Bamboo => "Bamboo",
                BuiltinPreset::Gruvbox => "Gruvbox",
                BuiltinPreset::OneDark => "One Dark",
            };
            theme_switcher = theme_switcher.child(
                div()
                    .id(ElementId::Name(SharedString::from(format!(
                        "theme-{}",
                        preset.id()
                    ))))
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .bg(theme.color(if active {
                        ThemeToken::BgElevated
                    } else {
                        ThemeToken::BgCanvas
                    }))
                    .text_color(theme.color(if active {
                        ThemeToken::AccentPrimary
                    } else {
                        ThemeToken::FgMuted
                    }))
                    .text_size(px(11.5))
                    .font_weight(if active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::NORMAL
                    })
                    .cursor_pointer()
                    .hover(|s| s.text_color(theme.color(ThemeToken::FgPrimary)))
                    .on_click(self.emit_click(UiActionCommand::SwitchPreset(preset)))
                    .child(label),
            );
        }

        let telemetry_text = format_telemetry_summary(&frame.telemetry);
        let cache_good = frame.telemetry.cache_hit_percent.is_some_and(|p| p >= 60);
        let is_turn_active = frame.active_stream.is_some();

        let mut status_pill = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_1p5()
            .px_2()
            .py_1()
            .rounded_md()
            .bg(theme.color(ThemeToken::BgCanvas))
            .border_1()
            .border_color(theme.color(ThemeToken::BorderSubtle))
            .child(
                div()
                    .size(px(7.0))
                    .rounded_full()
                    .bg(theme.color(conn_token)),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme.color(ThemeToken::FgSecondary))
                    .child(format!("{conn_label} · Epoch {}", frame.active_epoch.0)),
            );

        if let Some(telemetry_label) = telemetry_text {
            let tele_color = if cache_good {
                ThemeToken::StatusSuccess
            } else {
                ThemeToken::FgMuted
            };
            status_pill = status_pill.child(
                div()
                    .text_size(px(11.0))
                    .text_color(theme.color(tele_color))
                    .child(format!("· {telemetry_label}")),
            );
        }

        let mut compact_btn = div()
            .id("compact-session-btn")
            .px_2p5()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(theme.color(ThemeToken::BorderSubtle))
            .bg(theme.color(ThemeToken::BgElevated))
            .text_color(theme.color(ThemeToken::FgPrimary))
            .text_size(px(12.0))
            .child("Compact");
        if is_turn_active {
            compact_btn = compact_btn.opacity(0.45);
        } else {
            compact_btn = compact_btn
                .cursor_pointer()
                .hover(|s| s.border_color(theme.color(ThemeToken::StatusInfo)))
                .on_click(self.emit_click(UiActionCommand::CompactSession));
        }

        let memory_btn = div()
            .id("toggle-memory-btn")
            .px_2p5()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(theme.color(if frame.memory.open {
                ThemeToken::AccentPrimary
            } else {
                ThemeToken::BorderSubtle
            }))
            .bg(theme.color(if frame.memory.open {
                ThemeToken::BgCanvas
            } else {
                ThemeToken::BgElevated
            }))
            .text_color(theme.color(if frame.memory.open {
                ThemeToken::AccentPrimary
            } else {
                ThemeToken::FgPrimary
            }))
            .text_size(px(12.0))
            .cursor_pointer()
            .hover(|s| s.border_color(theme.color(ThemeToken::AccentPrimary)))
            .on_click(self.emit_click(UiActionCommand::ToggleMemoryDrawer))
            .child("Memory");

        let right_controls = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .flex_shrink_0()
            .child(status_pill)
            .child(compact_btn)
            .child(
                div()
                    .id("place-cutoff-btn")
                    .px_2p5()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.color(ThemeToken::BorderSubtle))
                    .bg(theme.color(ThemeToken::BgElevated))
                    .text_color(theme.color(ThemeToken::FgPrimary))
                    .text_size(px(12.0))
                    .cursor_pointer()
                    .hover(|s| s.border_color(theme.color(ThemeToken::AccentPrimary)))
                    .on_click(self.emit_click(UiActionCommand::PlaceCutoff))
                    .child("New Cutoff"),
            )
            .child(memory_btn)
            .child(theme_switcher);

        let mut header_col = div()
            .flex()
            .flex_col()
            .w_full()
            .bg(theme.color(ThemeToken::BgSurface))
            .border_b_1()
            .border_color(theme.color(ThemeToken::BorderSubtle))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .px_5()
                    .py_2p5()
                    .child(session_pills)
                    .child(right_controls),
            );

        if self.show_new_session_bar
            && let Some(input) = &self.new_session_input
        {
            header_col = header_col.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .px_5()
                    .py_2()
                    .border_t_1()
                    .border_color(theme.color(ThemeToken::BorderSubtle))
                    .bg(theme.color(ThemeToken::BgCanvas))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme.color(ThemeToken::FgSecondary))
                            .child("New Session:"),
                    )
                    .child(div().w(px(280.0)).child(input.clone()))
                    .child(
                        div()
                            .id("create-session-confirm")
                            .px_3()
                            .py_1p5()
                            .rounded_md()
                            .bg(theme.color(ThemeToken::AccentPrimary))
                            .text_color(theme.color(ThemeToken::FgInverse))
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .cursor_pointer()
                            .on_click(self.emit_click(UiActionCommand::CreateSession))
                            .child("Create"),
                    )
                    .child(
                        div()
                            .id("create-session-cancel")
                            .px_2p5()
                            .py_1p5()
                            .rounded_md()
                            .bg(theme.color(ThemeToken::BgElevated))
                            .text_color(theme.color(ThemeToken::FgSecondary))
                            .text_size(px(12.5))
                            .cursor_pointer()
                            .on_click(self.emit_click(UiActionCommand::ToggleNewSessionBar))
                            .child("Cancel"),
                    ),
            );
        }

        if let Some(banner) = &self.status_banner {
            header_col = header_col.child(
                div()
                    .px_5()
                    .py_1p5()
                    .border_t_1()
                    .border_color(theme.color(ThemeToken::BorderSubtle))
                    .bg(theme.color_with_alpha(ThemeToken::StatusWarn, 0.12))
                    .text_color(theme.color(ThemeToken::StatusWarn))
                    .text_size(px(12.5))
                    .child(banner.clone()),
            );
        }

        header_col.into_any_element()
    }

    fn render_stream_body(&self, frame: &WorkspaceFrame, theme: &GpuiTheme) -> AnyElement {
        let mut column = div()
            .flex()
            .flex_col()
            .w_full()
            .max_w(px(820.0))
            .mx_auto()
            .px_6()
            .py_6()
            .gap_5();

        if frame.has_more_before {
            let label = if self.loading_history {
                "Loading earlier history…"
            } else {
                "Load earlier history"
            };
            column = column.child(
                div().flex().justify_center().child(
                    div()
                        .id("load-older-history")
                        .px_3()
                        .py_1()
                        .rounded_full()
                        .border_1()
                        .border_color(theme.color(ThemeToken::BorderSubtle))
                        .bg(theme.color(ThemeToken::BgSurface))
                        .text_color(theme.color(ThemeToken::FgSecondary))
                        .text_size(px(12.0))
                        .cursor_pointer()
                        .hover(|s| {
                            s.bg(theme.color(ThemeToken::BgElevated))
                                .text_color(theme.color(ThemeToken::FgPrimary))
                        })
                        .on_click(self.emit_click(UiActionCommand::LoadOlderHistory))
                        .child(label),
                ),
            );
        }

        if frame.entries.is_empty() && frame.active_stream.is_none() {
            column = column.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .py_16()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(20.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.color(ThemeToken::FgPrimary))
                            .child(frame.active_session_name.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(13.5))
                            .text_color(theme.color(ThemeToken::FgMuted))
                            .child("Quiet single-stream workspace. Send a message below to begin."),
                    ),
            );
        }

        for entry in &frame.entries {
            column = column.child(self.render_entry(entry, frame, theme));
        }

        if let Some(active) = &frame.active_stream {
            column = column.child(self.render_active_stream(active, theme));
        }

        let stream_pane = div()
            .id("session-stream-scroll")
            .flex_1()
            .min_h_0()
            .min_w_0()
            .overflow_y_scroll()
            .track_scroll(&self.scroll_handle)
            .child(column);

        if frame.contextual_panels.is_empty() && !frame.memory.open {
            return stream_pane.into_any_element();
        }

        let mut drawer = div()
            .id("contextual-panels-drawer")
            .w(px(340.0))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .bg(theme.color(ThemeToken::BgSurface))
            .border_l_1()
            .border_color(theme.color(ThemeToken::BorderSubtle))
            .overflow_y_scroll();

        if frame.memory.open {
            drawer = drawer.child(self.render_memory_inspector(&frame.memory, theme));
        }

        for panel in &frame.contextual_panels {
            drawer = drawer.child(self.render_contextual_panel(panel, frame, theme));
        }

        div()
            .flex()
            .flex_row()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(stream_pane)
            .child(drawer)
            .into_any_element()
    }

    fn render_entry(
        &self,
        entry: &StreamEntry,
        frame: &WorkspaceFrame,
        theme: &GpuiTheme,
    ) -> AnyElement {
        match entry {
            StreamEntry::UserMessage {
                actor_label,
                prompt,
                ..
            } => div()
                .flex()
                .flex_col()
                .gap_1()
                .px_4()
                .py_3()
                .rounded_lg()
                .bg(theme.color(ThemeToken::BgSurface))
                .border_1()
                .border_color(theme.color(ThemeToken::BorderSubtle))
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.color(ThemeToken::FgMuted))
                        .child(actor_label.clone()),
                )
                .child(
                    div()
                        .text_size(px(14.5))
                        .line_height(px(22.0))
                        .text_color(theme.color(ThemeToken::FgPrimary))
                        .whitespace_normal()
                        .child(prompt.clone()),
                )
                .into_any_element(),

            StreamEntry::AssistantMessage {
                seq,
                blocks,
                thinking,
                thinking_expanded,
                ..
            } => {
                let mut container = div().flex().flex_col().gap_3().px_1();

                if let Some(thought) = thinking {
                    container = container.child(self.render_thinking_pill(
                        ElementId::Name(SharedString::from(format!("thinking-{}", seq.0))),
                        thought,
                        *thinking_expanded,
                        UiActionCommand::ToggleThinking(*seq),
                        theme,
                    ));
                }

                for block in blocks {
                    container = container.child(render_markdown_block(block, theme));
                }

                container.into_any_element()
            }

            StreamEntry::ToolPill {
                tool_call_id,
                tool_name,
                args_summary,
                output_summary,
                live_output,
                status,
                expanded,
                details_ref,
                artifact_state,
                ..
            } => {
                let status_token = match status {
                    ToolPillStatus::Running => ThemeToken::StatusInfo,
                    ToolPillStatus::Succeeded => ThemeToken::StatusSuccess,
                    ToolPillStatus::Failed => ThemeToken::StatusError,
                };
                let chevron = if *expanded { "▾" } else { "▸" };
                let toggle_cmd = UiActionCommand::ToggleTool {
                    call_id: tool_call_id.clone(),
                    artifact_id: details_ref.clone(),
                };

                let mut card = div()
                    .flex()
                    .flex_col()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.color(ThemeToken::BorderSubtle))
                    .bg(theme.color(ThemeToken::BgSurface));

                let pill_header = div()
                    .id(ElementId::Name(SharedString::from(format!(
                        "tool-pill-{}",
                        tool_call_id.0
                    ))))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .px_3()
                    .py_1p5()
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.color(ThemeToken::BgElevated)))
                    .on_click(self.emit_click(toggle_cmd))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .min_w_0()
                            .child(
                                div()
                                    .size(px(7.0))
                                    .rounded_full()
                                    .flex_shrink_0()
                                    .bg(theme.color(status_token)),
                            )
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.color(ThemeToken::FgPrimary))
                                    .child(tool_name.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(theme.color(ThemeToken::FgMuted))
                                    .truncate()
                                    .child(args_summary.clone()),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme.color(ThemeToken::FgMuted))
                            .flex_shrink_0()
                            .child(chevron),
                    );

                card = card.child(pill_header);

                if *expanded {
                    let mut detail_box = div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .px_3()
                        .py_2p5()
                        .border_t_1()
                        .border_color(theme.color(ThemeToken::BorderSubtle))
                        .bg(theme.color(ThemeToken::BgCanvas));

                    if let Some(summary) = output_summary {
                        detail_box = detail_box.child(
                            div()
                                .text_size(px(12.5))
                                .text_color(theme.color(ThemeToken::FgSecondary))
                                .whitespace_normal()
                                .child(summary.clone()),
                        );
                    }
                    if let Some(live) = live_output {
                        detail_box = detail_box.child(render_code_pane(None, live, theme));
                    }
                    match artifact_state {
                        Some(ArtifactLoadState::Loading) => {
                            detail_box = detail_box.child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(theme.color(ThemeToken::FgMuted))
                                    .child("Fetching full artifact…"),
                            );
                        }
                        Some(ArtifactLoadState::Loaded { mime, content }) => {
                            detail_box = detail_box.child(render_code_pane(
                                Some(mime.as_str()),
                                content,
                                theme,
                            ));
                        }
                        Some(ArtifactLoadState::Failed(err)) => {
                            detail_box = detail_box.child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(theme.color(ThemeToken::StatusError))
                                    .child(format!("Artifact fetch failed: {err}")),
                            );
                        }
                        None => {}
                    }

                    card = card.child(detail_box);
                }

                card.into_any_element()
            }

            StreamEntry::EpochDivider {
                seq,
                new_epoch,
                label,
                reason,
                summary,
                tokens_before,
                tokens_after,
                summary_expanded,
                ..
            } => {
                let is_compaction = !matches!(reason, CutoffReason::Manual);
                let accent = if is_compaction {
                    ThemeToken::StatusInfo
                } else {
                    ThemeToken::AccentPrimary
                };
                let base_text = match label.as_deref() {
                    Some(l) if !l.trim().is_empty() => {
                        format!("Epoch {} · {}", new_epoch.0, l.trim())
                    }
                    _ if is_compaction => format!("Epoch {} · Compacted Context", new_epoch.0),
                    _ => format!("Epoch {} · Fresh Context Window", new_epoch.0),
                };
                let reduction = match (tokens_before, tokens_after) {
                    (Some(b), Some(a)) => format!(
                        " · {} → {} tok",
                        format_token_count(*b),
                        format_token_count(*a)
                    ),
                    (Some(b), None) => format!(" · {} tok", format_token_count(*b)),
                    _ => String::new(),
                };
                let toggle_hint = if summary.is_some() {
                    if *summary_expanded {
                        " · hide summary ▴"
                    } else {
                        " · summary ▾"
                    }
                } else {
                    ""
                };

                let mut pill = div()
                    .id(ElementId::Name(SharedString::from(format!(
                        "epoch-divider-{}",
                        seq.0
                    ))))
                    .px_3()
                    .py_1()
                    .rounded_full()
                    .border_1()
                    .border_color(theme.color(ThemeToken::BorderSubtle))
                    .bg(theme.color(ThemeToken::BgElevated))
                    .text_color(theme.color(accent))
                    .text_size(px(11.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(format!("{base_text}{reduction}{toggle_hint}"));

                if summary.is_some() {
                    pill = pill
                        .cursor_pointer()
                        .hover(|s| s.border_color(theme.color(accent)))
                        .on_click(self.emit_click(UiActionCommand::ToggleCutoffSummary(*seq)));
                }

                let mut container = div().flex().flex_col().gap_2().py_2().child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .flex_1()
                                .h(px(1.0))
                                .bg(theme.color(ThemeToken::BorderSubtle)),
                        )
                        .child(pill)
                        .child(
                            div()
                                .flex_1()
                                .h(px(1.0))
                                .bg(theme.color(ThemeToken::BorderSubtle)),
                        ),
                );

                if *summary_expanded && let Some(text) = summary {
                    let blocks = parse_markdown(text);
                    let mut summary_box = div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .px_4()
                        .py_3()
                        .rounded_lg()
                        .border_1()
                        .border_color(theme.color(ThemeToken::BorderSubtle))
                        .bg(theme.color(ThemeToken::BgSurface));
                    for block in &blocks {
                        summary_box = summary_box.child(render_markdown_block(block, theme));
                    }
                    container = container.child(summary_box);
                }

                container.into_any_element()
            }

            StreamEntry::InlineCard {
                card_id,
                spec,
                pending,
                resolved_summary,
                ..
            } => {
                if !*pending && let Some(summary) = resolved_summary {
                    return div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .py_1p5()
                        .rounded_md()
                        .border_1()
                        .border_color(theme.color(ThemeToken::BorderSubtle))
                        .bg(theme.color(ThemeToken::BgSurface))
                        .text_size(px(12.0))
                        .text_color(theme.color(ThemeToken::FgMuted))
                        .child(
                            div()
                                .text_color(theme.color(ThemeToken::StatusSuccess))
                                .child("✓"),
                        )
                        .child(summary.clone())
                        .into_any_element();
                }

                div()
                    .p_4()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme.color(ThemeToken::BorderSubtle))
                    .bg(theme.color(ThemeToken::BgSurface))
                    .child(self.render_card_spec(card_id, spec, *pending, frame, theme))
                    .into_any_element()
            }

            StreamEntry::TurnStatusNote { outcome, error, .. } => {
                let (label, token) = match outcome {
                    TurnOutcome::Aborted => ("Turn aborted", ThemeToken::StatusWarn),
                    TurnOutcome::Failed => ("Turn failed", ThemeToken::StatusError),
                    TurnOutcome::Completed => ("Turn note", ThemeToken::StatusInfo),
                };
                let full = match error {
                    Some(err) => format!("{label}: {err}"),
                    None => label.into(),
                };
                div()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.color(token))
                    .bg(theme.color_with_alpha(token, 0.1))
                    .text_color(theme.color(token))
                    .text_size(px(12.5))
                    .child(full)
                    .into_any_element()
            }
        }
    }

    fn render_active_stream(&self, active: &ActiveStreamView, theme: &GpuiTheme) -> AnyElement {
        let mut container = div().flex().flex_col().gap_3().px_1();

        if let Some(thought) = &active.thinking {
            container = container.child(self.render_thinking_pill(
                ElementId::Name(SharedString::from("active-thinking-pill")),
                thought,
                active.thinking_expanded,
                UiActionCommand::ToggleActiveThinking,
                theme,
            ));
        }

        if active.blocks.is_empty() {
            container = container.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .text_size(px(13.0))
                    .text_color(theme.color(ThemeToken::FgMuted))
                    .child(
                        div()
                            .size(px(7.0))
                            .rounded_full()
                            .bg(theme.color(ThemeToken::AccentPrimary)),
                    )
                    .child("Thinking…"),
            );
        } else {
            for block in &active.blocks {
                container = container.child(render_markdown_block(block, theme));
            }
        }

        container.into_any_element()
    }

    fn render_thinking_pill(
        &self,
        id: ElementId,
        thought: &str,
        expanded: bool,
        toggle_cmd: UiActionCommand,
        theme: &GpuiTheme,
    ) -> AnyElement {
        let chevron = if expanded { "▾" } else { "▸" };
        let label = format!("{chevron} Thinking · {} chars", thought.chars().count());

        let mut wrapper = div().flex().flex_col().gap_1p5();
        wrapper = wrapper.child(
            div()
                .id(id)
                .px_2p5()
                .py_1()
                .rounded_md()
                .bg(theme.color(ThemeToken::BgSurface))
                .border_1()
                .border_color(theme.color(ThemeToken::BorderSubtle))
                .text_size(px(12.0))
                .text_color(theme.color(ThemeToken::FgMuted))
                .cursor_pointer()
                .hover(|s| s.text_color(theme.color(ThemeToken::FgSecondary)))
                .on_click(self.emit_click(toggle_cmd))
                .child(label),
        );

        if expanded {
            wrapper = wrapper.child(
                div()
                    .pl_3()
                    .py_1()
                    .border_l_2()
                    .border_color(theme.color(ThemeToken::BorderSubtle))
                    .text_size(px(12.5))
                    .line_height(px(19.0))
                    .text_color(theme.color(ThemeToken::FgSecondary))
                    .whitespace_normal()
                    .child(thought.to_owned()),
            );
        }

        wrapper.into_any_element()
    }

    fn render_memory_inspector(
        &self,
        memory: &MemoryInspectorView,
        theme: &GpuiTheme,
    ) -> AnyElement {
        let mut card = div()
            .flex()
            .flex_col()
            .gap_3()
            .p_3p5()
            .rounded_lg()
            .border_1()
            .border_color(theme.color(ThemeToken::BorderSubtle))
            .bg(theme.color(ThemeToken::BgCanvas))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.color(ThemeToken::FgPrimary))
                            .child("Markdown Memory"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .id("memory-refresh-btn")
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .text_size(px(11.5))
                                    .text_color(theme.color(ThemeToken::FgSecondary))
                                    .cursor_pointer()
                                    .hover(|s| s.text_color(theme.color(ThemeToken::FgPrimary)))
                                    .on_click(self.emit_click(UiActionCommand::RefreshMemory))
                                    .child("Refresh"),
                            )
                            .child(
                                div()
                                    .id("memory-close-btn")
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .text_size(px(12.0))
                                    .text_color(theme.color(ThemeToken::FgMuted))
                                    .cursor_pointer()
                                    .hover(|s| s.text_color(theme.color(ThemeToken::FgPrimary)))
                                    .on_click(self.emit_click(UiActionCommand::ToggleMemoryDrawer))
                                    .child("✕"),
                            ),
                    ),
            );

        if memory.loading {
            card = card.child(
                div()
                    .text_size(px(12.0))
                    .text_color(theme.color(ThemeToken::FgMuted))
                    .child("Loading memory overview…"),
            );
            return card.into_any_element();
        }

        if let Some(err) = &memory.error {
            card = card.child(
                div()
                    .px_2p5()
                    .py_2()
                    .rounded_md()
                    .bg(theme.color_with_alpha(ThemeToken::StatusError, 0.12))
                    .text_size(px(12.0))
                    .text_color(theme.color(ThemeToken::StatusError))
                    .child(err.clone()),
            );
        }

        if let Some(overview) = &memory.overview {
            let line_ratio =
                overview.core_lines.saturating_mul(100) / overview.bounds.max_core_lines.max(1);
            let byte_ratio =
                overview.core_bytes.saturating_mul(100) / overview.bounds.max_core_bytes.max(1);
            let budget_token = if line_ratio >= 80 || byte_ratio >= 80 {
                ThemeToken::StatusWarn
            } else {
                ThemeToken::StatusSuccess
            };

            let core_body = if overview.core_content.trim().is_empty() {
                div()
                    .text_size(px(12.0))
                    .text_color(theme.color(ThemeToken::FgMuted))
                    .child("memory/core.md is empty.")
            } else {
                div()
                    .p_2p5()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.color(ThemeToken::BorderSubtle))
                    .bg(theme.color(ThemeToken::BgSurface))
                    .font_family("Menlo")
                    .text_size(px(11.5))
                    .line_height(px(17.0))
                    .text_color(theme.color(ThemeToken::FgSecondary))
                    .whitespace_normal()
                    .child(overview.core_content.trim().to_owned())
            };

            card = card.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.color(ThemeToken::FgSecondary))
                                    .child("memory/core.md"),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(theme.color(budget_token))
                                    .child(format!(
                                        "{}/{} lines · {}/{} B",
                                        overview.core_lines,
                                        overview.bounds.max_core_lines,
                                        overview.core_bytes,
                                        overview.bounds.max_core_bytes,
                                    )),
                            ),
                    )
                    .child(core_body),
            );

            let mut topics_section = div().flex().flex_col().gap_1p5().child(
                div()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.color(ThemeToken::FgSecondary))
                    .child(format!(
                        "Topics ({}/{})",
                        overview.topics.len(),
                        overview.bounds.max_topics
                    )),
            );

            if overview.topics.is_empty() {
                topics_section = topics_section.child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme.color(ThemeToken::FgMuted))
                        .child("No topic files yet."),
                );
            } else {
                for topic in &overview.topics {
                    let is_selected = memory
                        .selected_topic
                        .as_ref()
                        .is_some_and(|t| t.slug == topic.slug);
                    let slug = topic.slug.clone();
                    topics_section = topics_section.child(
                        div()
                            .id(ElementId::Name(SharedString::from(format!(
                                "memory-topic-{}",
                                topic.slug
                            ))))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .px_2p5()
                            .py_1p5()
                            .rounded_md()
                            .border_1()
                            .border_color(theme.color(if is_selected {
                                ThemeToken::AccentPrimary
                            } else {
                                ThemeToken::BorderSubtle
                            }))
                            .bg(theme.color(ThemeToken::BgSurface))
                            .cursor_pointer()
                            .hover(|s| s.border_color(theme.color(ThemeToken::AccentPrimary)))
                            .on_click(self.emit_click(UiActionCommand::SelectMemoryTopic(slug)))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(theme.color(ThemeToken::FgPrimary))
                                    .child(topic.slug.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(theme.color(ThemeToken::FgMuted))
                                    .child(format!("{} lines", topic.lines)),
                            ),
                    );
                }
            }

            if let Some(loading_slug) = &memory.loading_topic {
                topics_section = topics_section.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme.color(ThemeToken::FgMuted))
                        .child(format!("Loading {loading_slug}.md…")),
                );
            } else if let Some(selected) = &memory.selected_topic {
                topics_section = topics_section.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1p5()
                        .mt_1()
                        .p_2p5()
                        .rounded_md()
                        .border_1()
                        .border_color(theme.color(ThemeToken::BorderSubtle))
                        .bg(theme.color(ThemeToken::BgSurface))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.color(ThemeToken::AccentPrimary))
                                        .child(format!("topics/{}.md", selected.slug)),
                                )
                                .child(
                                    div()
                                        .id("memory-topic-clear")
                                        .text_size(px(11.0))
                                        .text_color(theme.color(ThemeToken::FgMuted))
                                        .cursor_pointer()
                                        .hover(|s| s.text_color(theme.color(ThemeToken::FgPrimary)))
                                        .on_click(
                                            self.emit_click(
                                                UiActionCommand::ClearSelectedMemoryTopic,
                                            ),
                                        )
                                        .child("Hide"),
                                ),
                        )
                        .child(
                            div()
                                .font_family("Menlo")
                                .text_size(px(11.5))
                                .line_height(px(17.0))
                                .text_color(theme.color(ThemeToken::FgSecondary))
                                .whitespace_normal()
                                .child(selected.content.trim().to_owned()),
                        ),
                );
            }

            card = card.child(topics_section);
        }

        card.into_any_element()
    }

    fn render_contextual_panel(
        &self,
        panel: &ContextualPanelView,
        frame: &WorkspaceFrame,
        theme: &GpuiTheme,
    ) -> AnyElement {
        let panel_id = panel.panel_id.clone();
        let interactive = frame.pending_card_ids.contains(&panel.card_id);

        div()
            .flex()
            .flex_col()
            .gap_3()
            .p_3p5()
            .rounded_lg()
            .border_1()
            .border_color(theme.color(ThemeToken::BorderSubtle))
            .bg(theme.color(ThemeToken::BgCanvas))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.color(ThemeToken::FgPrimary))
                            .child(panel.title.clone()),
                    )
                    .child(
                        div()
                            .id(ElementId::Name(SharedString::from(format!(
                                "dismiss-panel-{}",
                                panel.panel_id.0
                            ))))
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .text_size(px(12.0))
                            .text_color(theme.color(ThemeToken::FgMuted))
                            .cursor_pointer()
                            .hover(|s| {
                                s.bg(theme.color(ThemeToken::BgElevated))
                                    .text_color(theme.color(ThemeToken::FgPrimary))
                            })
                            .on_click(self.emit_click(UiActionCommand::DismissPanel(panel_id)))
                            .child("×"),
                    ),
            )
            .child(self.render_card_spec(&panel.card_id, &panel.spec, interactive, frame, theme))
            .into_any_element()
    }

    fn render_modal_overlay(
        &self,
        dialog: &PendingCardView,
        frame: &WorkspaceFrame,
        theme: &GpuiTheme,
    ) -> AnyElement {
        div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(theme.color_with_alpha(ThemeToken::BgCanvas, 0.72))
            .p_6()
            .child(
                div()
                    .w(px(520.0))
                    .max_w_full()
                    .p_5()
                    .rounded_xl()
                    .border_1()
                    .border_color(theme.color(ThemeToken::BorderFocus))
                    .bg(theme.color(ThemeToken::BgSurface))
                    .shadow_lg()
                    .child(self.render_card_spec(
                        &dialog.card_id,
                        &dialog.spec,
                        true,
                        frame,
                        theme,
                    )),
            )
            .into_any_element()
    }

    fn render_card_spec(
        &self,
        card_id: &UiCardId,
        spec: &UiCardSpec,
        interactive: bool,
        frame: &WorkspaceFrame,
        theme: &GpuiTheme,
    ) -> AnyElement {
        match spec {
            UiCardSpec::NativeDialog(dialog) => {
                self.render_native_dialog(card_id, dialog, interactive, theme)
            }
            UiCardSpec::Declarative { title, root, .. } => {
                let mut col = div().flex().flex_col().gap_3();
                if let Some(title) = title {
                    col = col.child(
                        div()
                            .text_size(px(14.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.color(ThemeToken::FgPrimary))
                            .child(title.clone()),
                    );
                }
                col = col.child(self.render_ui_node(card_id, root, "0", interactive, frame, theme));
                col.into_any_element()
            }
            UiCardSpec::DismissPanel { .. } => div().into_any_element(),
        }
    }

    fn render_native_dialog(
        &self,
        card_id: &UiCardId,
        dialog: &NativeDialogSpec,
        interactive: bool,
        theme: &GpuiTheme,
    ) -> AnyElement {
        match dialog {
            NativeDialogSpec::Confirm { title, message } => {
                let mut col = div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .text_size(px(14.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.color(ThemeToken::FgPrimary))
                            .child(title.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(13.5))
                            .text_color(theme.color(ThemeToken::FgSecondary))
                            .whitespace_normal()
                            .child(message.clone()),
                    );

                if interactive {
                    col = col.child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .gap_2()
                            .child(self.render_button_pill(
                                format!("confirm-no-{}", card_id.0),
                                "Decline",
                                ButtonTone::Secondary,
                                false,
                                UiActionCommand::ResolveConfirm {
                                    card_id: card_id.clone(),
                                    accepted: false,
                                },
                                theme,
                            ))
                            .child(self.render_button_pill(
                                format!("confirm-yes-{}", card_id.0),
                                "Confirm",
                                ButtonTone::Primary,
                                false,
                                UiActionCommand::ResolveConfirm {
                                    card_id: card_id.clone(),
                                    accepted: true,
                                },
                                theme,
                            )),
                    );
                }
                col.into_any_element()
            }

            NativeDialogSpec::Select { title, options } => {
                let mut col = div().flex().flex_col().gap_2p5().child(
                    div()
                        .text_size(px(14.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.color(ThemeToken::FgPrimary))
                        .child(title.clone()),
                );

                for opt in options {
                    let cid = card_id.clone();
                    let oid = opt.id.clone();
                    let mut row = div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "native-select-{}-{}",
                            card_id.0, opt.id
                        ))))
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .border_1()
                        .border_color(theme.color(ThemeToken::BorderSubtle))
                        .bg(theme.color(ThemeToken::BgElevated))
                        .child(
                            div()
                                .text_size(px(13.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.color(ThemeToken::FgPrimary))
                                .child(opt.label.clone()),
                        );
                    if let Some(desc) = &opt.description {
                        row = row.child(
                            div()
                                .text_size(px(12.0))
                                .text_color(theme.color(ThemeToken::FgMuted))
                                .child(desc.clone()),
                        );
                    }
                    if interactive {
                        row = row
                            .cursor_pointer()
                            .hover(|s| s.border_color(theme.color(ThemeToken::AccentPrimary)))
                            .on_click(self.emit_click(UiActionCommand::ResolveSelect {
                                card_id: cid,
                                option_id: oid,
                            }));
                    }
                    col = col.child(row);
                }
                if interactive {
                    col = col.child(div().flex().justify_end().child(self.render_button_pill(
                        format!("select-dismiss-{}", card_id.0),
                        "Cancel",
                        ButtonTone::Secondary,
                        false,
                        UiActionCommand::ResolveDismiss(card_id.clone()),
                        theme,
                    )));
                }
                col.into_any_element()
            }

            NativeDialogSpec::Input { title, .. } | NativeDialogSpec::Editor { title, .. } => {
                let field_key = if matches!(dialog, NativeDialogSpec::Input { .. }) {
                    "input"
                } else {
                    "editor"
                };
                let input_key = format!("{}:{field_key}", card_id.0);
                let mut col = div().flex().flex_col().gap_3().child(
                    div()
                        .text_size(px(14.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.color(ThemeToken::FgPrimary))
                        .child(title.clone()),
                );
                if let Some(input_entity) = self.card_inputs.get(&input_key) {
                    col = col.child(input_entity.clone());
                }
                if interactive {
                    col = col.child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .gap_2()
                            .child(self.render_button_pill(
                                format!("text-cancel-{}", card_id.0),
                                "Cancel",
                                ButtonTone::Secondary,
                                false,
                                UiActionCommand::ResolveDismiss(card_id.clone()),
                                theme,
                            ))
                            .child(self.render_button_pill(
                                format!("text-submit-{}", card_id.0),
                                "Submit",
                                ButtonTone::Primary,
                                false,
                                UiActionCommand::ResolveText {
                                    card_id: card_id.clone(),
                                    field_key: field_key.into(),
                                },
                                theme,
                            )),
                    );
                }
                col.into_any_element()
            }
        }
    }

    fn render_ui_node(
        &self,
        card_id: &UiCardId,
        node: &UiNode,
        path: &str,
        interactive: bool,
        frame: &WorkspaceFrame,
        theme: &GpuiTheme,
    ) -> AnyElement {
        match node {
            UiNode::Stack {
                direction,
                gap,
                children,
            } => {
                let mut el = div().flex().gap(px(f32::from(*gap)));
                el = match direction {
                    StackDirection::Row => el.flex_row().items_center().flex_wrap(),
                    StackDirection::Column => el.flex_col(),
                };
                for (idx, child) in children.iter().enumerate() {
                    el = el.child(self.render_ui_node(
                        card_id,
                        child,
                        &format!("{path}.{idx}"),
                        interactive,
                        frame,
                        theme,
                    ));
                }
                el.into_any_element()
            }

            UiNode::Text {
                content,
                role,
                color,
            } => {
                let token = color.unwrap_or(match role {
                    TextRole::Title | TextRole::Body => ThemeToken::FgPrimary,
                    TextRole::Muted => ThemeToken::FgMuted,
                    TextRole::Code => ThemeToken::AccentSecondary,
                });
                let mut el = div()
                    .text_color(theme.color(token))
                    .whitespace_normal()
                    .child(content.clone());
                el = match role {
                    TextRole::Title => el.text_size(px(15.0)).font_weight(FontWeight::SEMIBOLD),
                    TextRole::Body => el.text_size(px(13.5)).line_height(px(20.0)),
                    TextRole::Muted => el.text_size(px(12.0)),
                    TextRole::Code => el
                        .text_size(px(12.5))
                        .font_family("Menlo")
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .bg(theme.color(ThemeToken::BgElevated)),
                };
                el.into_any_element()
            }

            UiNode::Badge { label, tone } => div()
                .px_2()
                .py_0p5()
                .rounded_full()
                .bg(theme.color_with_alpha(*tone, 0.16))
                .border_1()
                .border_color(theme.color_with_alpha(*tone, 0.4))
                .text_color(theme.color(*tone))
                .text_size(px(11.5))
                .font_weight(FontWeight::SEMIBOLD)
                .child(label.clone())
                .into_any_element(),

            UiNode::Collapsible {
                summary,
                default_open,
                children,
            } => {
                let key = format!("{}:{path}", card_id.0);
                let open = frame.disclosure.is_collapsible_open(&key, *default_open);
                let chevron = if open { "▾" } else { "▸" };

                let mut box_el = div()
                    .flex()
                    .flex_col()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.color(ThemeToken::BorderSubtle))
                    .bg(theme.color(ThemeToken::BgCanvas));

                box_el = box_el.child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "sdui-collapsible-{key}"
                        ))))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .px_3()
                        .py_1p5()
                        .text_size(px(12.5))
                        .text_color(theme.color(ThemeToken::FgSecondary))
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.color(ThemeToken::BgElevated)))
                        .on_click(self.emit_click(UiActionCommand::ToggleCollapsible {
                            key,
                            default_open: *default_open,
                        }))
                        .child(summary.clone())
                        .child(chevron),
                );

                if open {
                    let mut body = div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .p_3()
                        .border_t_1()
                        .border_color(theme.color(ThemeToken::BorderSubtle));
                    for (idx, child) in children.iter().enumerate() {
                        body = body.child(self.render_ui_node(
                            card_id,
                            child,
                            &format!("{path}.{idx}"),
                            interactive,
                            frame,
                            theme,
                        ));
                    }
                    box_el = box_el.child(body);
                }

                box_el.into_any_element()
            }

            UiNode::KeyValue { rows } => {
                let mut col = div().flex().flex_col().gap_1p5();
                for row in rows {
                    let val_token = row.tone.unwrap_or(ThemeToken::FgPrimary);
                    col = col.child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_between()
                            .gap_4()
                            .text_size(px(12.5))
                            .child(
                                div()
                                    .text_color(theme.color(ThemeToken::FgMuted))
                                    .child(row.key.clone()),
                            )
                            .child(
                                div()
                                    .text_color(theme.color(val_token))
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(row.value.clone()),
                            ),
                    );
                }
                col.into_any_element()
            }

            UiNode::Table { headers, rows } => {
                let mut table = div()
                    .flex()
                    .flex_col()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.color(ThemeToken::BorderSubtle))
                    .overflow_hidden();

                if !headers.is_empty() {
                    let mut hdr = div()
                        .flex()
                        .flex_row()
                        .bg(theme.color(ThemeToken::BgElevated))
                        .border_b_1()
                        .border_color(theme.color(ThemeToken::BorderSubtle))
                        .px_2p5()
                        .py_1p5()
                        .gap_3();
                    for h in headers {
                        hdr = hdr.child(
                            div()
                                .flex_1()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.color(ThemeToken::FgSecondary))
                                .child(h.clone()),
                        );
                    }
                    table = table.child(hdr);
                }

                for r in rows {
                    let mut row_el = div()
                        .flex()
                        .flex_row()
                        .px_2p5()
                        .py_1p5()
                        .gap_3()
                        .border_b_1()
                        .border_color(theme.color(ThemeToken::BorderSubtle));
                    for cell in r {
                        row_el = row_el.child(
                            div()
                                .flex_1()
                                .text_size(px(12.5))
                                .text_color(theme.color(ThemeToken::FgPrimary))
                                .child(cell.clone()),
                        );
                    }
                    table = table.child(row_el);
                }
                table.into_any_element()
            }

            UiNode::Code { language, content } => {
                render_code_pane(language.as_deref(), content, theme)
            }

            UiNode::Diff { path, unified_diff } => {
                let mut diff_box = div()
                    .flex()
                    .flex_col()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.color(ThemeToken::BorderSubtle))
                    .bg(theme.color(ThemeToken::BgCanvas))
                    .overflow_hidden();

                if let Some(p) = path {
                    diff_box = diff_box.child(
                        div()
                            .px_3()
                            .py_1()
                            .bg(theme.color(ThemeToken::BgElevated))
                            .border_b_1()
                            .border_color(theme.color(ThemeToken::BorderSubtle))
                            .font_family("Menlo")
                            .text_size(px(11.5))
                            .text_color(theme.color(ThemeToken::FgSecondary))
                            .child(p.clone()),
                    );
                }

                for line in unified_diff.lines() {
                    let (bg, fg) = if line.starts_with('+') && !line.starts_with("+++") {
                        (Some(ThemeToken::DiffAddBg), ThemeToken::DiffAddFg)
                    } else if line.starts_with('-') && !line.starts_with("---") {
                        (Some(ThemeToken::DiffRemoveBg), ThemeToken::DiffRemoveFg)
                    } else if line.starts_with("@@") {
                        (None, ThemeToken::AccentSecondary)
                    } else {
                        (None, ThemeToken::FgSecondary)
                    };
                    let mut row = div()
                        .px_3()
                        .py_0p5()
                        .font_family("Menlo")
                        .text_size(px(12.0))
                        .text_color(theme.color(fg))
                        .child(line.to_owned());
                    if let Some(bg_token) = bg {
                        row = row.bg(theme.color(bg_token));
                    }
                    diff_box = diff_box.child(row);
                }
                diff_box.into_any_element()
            }

            UiNode::Progress { label, fraction } => {
                let pct = fraction.unwrap_or(0.35).clamp(0.0, 1.0);
                let mut col = div().flex().flex_col().gap_1();
                if let Some(lbl) = label {
                    col = col.child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme.color(ThemeToken::FgSecondary))
                            .child(lbl.clone()),
                    );
                }
                col = col.child(
                    div()
                        .w_full()
                        .h(px(6.0))
                        .rounded_full()
                        .bg(theme.color(ThemeToken::BgElevated))
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(relative(pct))
                                .rounded_full()
                                .bg(theme.color(ThemeToken::AccentPrimary)),
                        ),
                );
                col.into_any_element()
            }

            UiNode::Button {
                action_id,
                label,
                tone,
                disabled,
            } => self.render_button_pill(
                format!("sdui-btn-{}-{path}-{action_id}", card_id.0),
                label,
                *tone,
                *disabled || !interactive,
                UiActionCommand::DispatchCardAction {
                    card_id: card_id.clone(),
                    action_id: action_id.clone(),
                },
                theme,
            ),

            UiNode::TextInput {
                field_id, label, ..
            } => {
                let input_key = format!("{}:{field_id}", card_id.0);
                let mut col = div().flex().flex_col().gap_1();
                if let Some(lbl) = label {
                    col = col.child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme.color(ThemeToken::FgSecondary))
                            .child(lbl.clone()),
                    );
                }
                if let Some(input_entity) = self.card_inputs.get(&input_key) {
                    col = col.child(input_entity.clone());
                }
                col.into_any_element()
            }

            UiNode::Select {
                field_id,
                label,
                options,
                selected_id,
            } => {
                let current = frame
                    .card_forms
                    .get(card_id)
                    .and_then(|f| f.select_fields.get(field_id))
                    .cloned()
                    .or_else(|| selected_id.clone())
                    .unwrap_or_default();

                let mut col = div().flex().flex_col().gap_1p5();
                if let Some(lbl) = label {
                    col = col.child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme.color(ThemeToken::FgSecondary))
                            .child(lbl.clone()),
                    );
                }
                let mut row = div().flex().flex_row().flex_wrap().gap_1p5();
                for opt in options {
                    let selected = opt.id == current;
                    let mut pill = div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "sdui-sel-{}-{field_id}-{}",
                            card_id.0, opt.id
                        ))))
                        .px_2p5()
                        .py_1()
                        .rounded_md()
                        .border_1()
                        .border_color(theme.color(if selected {
                            ThemeToken::BorderFocus
                        } else {
                            ThemeToken::BorderSubtle
                        }))
                        .bg(theme.color(if selected {
                            ThemeToken::BgSelection
                        } else {
                            ThemeToken::BgElevated
                        }))
                        .text_size(px(12.0))
                        .text_color(theme.color(ThemeToken::FgPrimary))
                        .child(opt.label.clone());
                    if interactive {
                        pill = pill.cursor_pointer().on_click(self.emit_click(
                            UiActionCommand::UpdateCardSelect {
                                card_id: card_id.clone(),
                                field_id: field_id.clone(),
                                option_id: opt.id.clone(),
                            },
                        ));
                    }
                    row = row.child(pill);
                }
                col.child(row).into_any_element()
            }

            UiNode::Toggle {
                field_id,
                label,
                checked,
            } => {
                let current = frame
                    .card_forms
                    .get(card_id)
                    .and_then(|f| f.toggle_fields.get(field_id))
                    .copied()
                    .unwrap_or(*checked);

                let mut row = div()
                    .id(ElementId::Name(SharedString::from(format!(
                        "sdui-toggle-{}-{field_id}",
                        card_id.0
                    ))))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .w(px(30.0))
                            .h(px(17.0))
                            .rounded_full()
                            .p_0p5()
                            .flex()
                            .items_center()
                            .justify_end()
                            .when(!current, |d| d.justify_start())
                            .bg(theme.color(if current {
                                ThemeToken::AccentPrimary
                            } else {
                                ThemeToken::BgElevated
                            }))
                            .border_1()
                            .border_color(theme.color(ThemeToken::BorderSubtle))
                            .child(div().size(px(11.0)).rounded_full().bg(theme.color(
                                if current {
                                    ThemeToken::FgInverse
                                } else {
                                    ThemeToken::FgMuted
                                },
                            ))),
                    )
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(theme.color(ThemeToken::FgPrimary))
                            .child(label.clone()),
                    );
                if interactive {
                    row = row.cursor_pointer().on_click(self.emit_click(
                        UiActionCommand::ToggleCardField {
                            card_id: card_id.clone(),
                            field_id: field_id.clone(),
                            current,
                        },
                    ));
                }
                row.into_any_element()
            }
        }
    }

    fn render_button_pill(
        &self,
        id: String,
        label: &str,
        tone: ButtonTone,
        disabled: bool,
        cmd: UiActionCommand,
        theme: &GpuiTheme,
    ) -> AnyElement {
        let (bg, fg, border) = match tone {
            ButtonTone::Primary => (
                ThemeToken::AccentPrimary,
                ThemeToken::FgInverse,
                ThemeToken::AccentPrimary,
            ),
            ButtonTone::Secondary => (
                ThemeToken::BgElevated,
                ThemeToken::FgPrimary,
                ThemeToken::BorderSubtle,
            ),
            ButtonTone::Danger => (
                ThemeToken::StatusError,
                ThemeToken::FgInverse,
                ThemeToken::StatusError,
            ),
        };
        let mut el = div()
            .id(ElementId::Name(SharedString::from(id)))
            .px_3()
            .py_1p5()
            .rounded_md()
            .border_1()
            .border_color(theme.color(border))
            .bg(theme.color(bg))
            .text_color(theme.color(fg))
            .text_size(px(12.5))
            .font_weight(FontWeight::SEMIBOLD)
            .child(label.to_owned());

        if disabled {
            el = el.opacity(0.45);
        } else {
            el = el.cursor_pointer().on_click(self.emit_click(cmd));
        }
        el.into_any_element()
    }
}

impl UiRenderer for GpuiRenderer {
    type Output = AnyElement;

    fn render_frame(&self, frame: &WorkspaceFrame, scheme: &Colourscheme) -> AnyElement {
        let theme = GpuiTheme::new(scheme.clone());

        let mut root = div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .w_full()
            .bg(theme.color(ThemeToken::BgCanvas))
            .text_color(theme.color(ThemeToken::FgPrimary))
            .child(self.render_header(frame, &theme))
            .child(self.render_stream_body(frame, &theme));

        if let Some(modal) = frame.modal_dialogs.first() {
            root = root.child(self.render_modal_overlay(modal, frame, &theme));
        }

        root.into_any_element()
    }
}

fn render_markdown_block(block: &MarkdownBlock, theme: &GpuiTheme) -> AnyElement {
    match block {
        MarkdownBlock::Heading { level, spans } => {
            let size = match level {
                1 => px(20.0),
                2 => px(17.0),
                _ => px(15.0),
            };
            div()
                .text_size(size)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.color(ThemeToken::FgPrimary))
                .pt_1()
                .child(render_inline_spans(spans, theme))
                .into_any_element()
        }
        MarkdownBlock::Paragraph(spans) => div()
            .text_size(px(14.5))
            .line_height(px(23.0))
            .text_color(theme.color(ThemeToken::FgPrimary))
            .whitespace_normal()
            .child(render_inline_spans(spans, theme))
            .into_any_element(),

        MarkdownBlock::BulletList(items) => {
            let mut list = div().flex().flex_col().gap_1p5().pl_3();
            for item in items {
                list = list.child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_2()
                        .text_size(px(14.0))
                        .line_height(px(22.0))
                        .child(
                            div()
                                .text_color(theme.color(ThemeToken::FgMuted))
                                .child("•"),
                        )
                        .child(
                            div()
                                .flex_1()
                                .whitespace_normal()
                                .child(render_inline_spans(item, theme)),
                        ),
                );
            }
            list.into_any_element()
        }

        MarkdownBlock::OrderedList { start, items } => {
            let mut list = div().flex().flex_col().gap_1p5().pl_3();
            for (idx, item) in items.iter().enumerate() {
                let num = start + idx as u64;
                list = list.child(
                    div()
                        .flex()
                        .flex_row()
                        .gap_2()
                        .text_size(px(14.0))
                        .line_height(px(22.0))
                        .child(
                            div()
                                .text_color(theme.color(ThemeToken::FgMuted))
                                .child(format!("{num}.")),
                        )
                        .child(
                            div()
                                .flex_1()
                                .whitespace_normal()
                                .child(render_inline_spans(item, theme)),
                        ),
                );
            }
            list.into_any_element()
        }

        MarkdownBlock::BlockQuote(spans) => div()
            .pl_3p5()
            .py_1()
            .border_l_2()
            .border_color(theme.color(ThemeToken::AccentPrimary))
            .text_size(px(14.0))
            .line_height(px(22.0))
            .text_color(theme.color(ThemeToken::FgSecondary))
            .whitespace_normal()
            .child(render_inline_spans(spans, theme))
            .into_any_element(),

        MarkdownBlock::CodeBlock { language, content } => {
            render_code_pane(language.as_deref(), content, theme)
        }

        MarkdownBlock::Rule => div()
            .w_full()
            .h(px(1.0))
            .my_2()
            .bg(theme.color(ThemeToken::BorderSubtle))
            .into_any_element(),
    }
}

fn render_inline_spans(spans: &[InlineSpan], theme: &GpuiTheme) -> StyledText {
    let mut full = String::new();
    let mut highlights = Vec::new();

    for span in spans {
        let start = full.len();
        full.push_str(&span.text);
        let end = full.len();
        if start == end {
            continue;
        }
        if span.bold || span.italic || span.code || span.strikethrough {
            let mut style = HighlightStyle::default();
            if span.bold {
                style.font_weight = Some(FontWeight::SEMIBOLD);
            }
            if span.italic {
                style.font_style = Some(FontStyle::Italic);
            }
            if span.code {
                style.color = Some(theme.color(ThemeToken::AccentSecondary));
                style.background_color = Some(theme.color(ThemeToken::BgElevated));
            }
            if span.strikethrough {
                style.strikethrough = Some(StrikethroughStyle {
                    thickness: px(1.0),
                    color: Some(theme.color(ThemeToken::FgMuted)),
                });
            }
            highlights.push((start..end, style));
        }
    }

    if highlights.is_empty() {
        StyledText::new(full)
    } else {
        StyledText::new(full).with_highlights(highlights)
    }
}

fn render_code_pane(language: Option<&str>, content: &str, theme: &GpuiTheme) -> AnyElement {
    let mut box_el = div()
        .flex()
        .flex_col()
        .rounded_md()
        .border_1()
        .border_color(theme.color(ThemeToken::BorderSubtle))
        .bg(theme.color(ThemeToken::BgSurface))
        .overflow_hidden();

    if let Some(lang) = language {
        box_el = box_el.child(
            div()
                .px_3()
                .py_1()
                .border_b_1()
                .border_color(theme.color(ThemeToken::BorderSubtle))
                .bg(theme.color(ThemeToken::BgElevated))
                .text_size(px(11.0))
                .text_color(theme.color(ThemeToken::FgMuted))
                .child(lang.to_owned()),
        );
    }

    box_el
        .child(
            div()
                .px_3()
                .py_2p5()
                .font_family("Menlo")
                .text_size(px(12.5))
                .line_height(px(19.0))
                .text_color(theme.color(ThemeToken::FgPrimary))
                .child(content.to_owned()),
        )
        .into_any_element()
}

/// Root GPUI desktop shell entity bridging Tokio (`DaemonClient` / `LiveSession`) to GPUI.
pub struct DesktopAppView {
    tokio: Arc<Runtime>,
    _daemon_conn: Option<DaemonConnection>,
    client: Option<DaemonClient>,
    active_session: Option<LiveSession>,
    session_view: Arc<SessionView>,
    sessions: Vec<SessionMeta>,
    preset: BuiltinPreset,
    scheme: Colourscheme,
    disclosure: DisclosureState,
    artifacts: BTreeMap<ArtifactId, ArtifactLoadState>,
    memory: MemoryInspectorView,
    card_forms: BTreeMap<UiCardId, CardFormState>,
    card_inputs: BTreeMap<String, Entity<TextInput>>,
    composer: Entity<TextInput>,
    new_session_input: Entity<TextInput>,
    show_new_session_bar: bool,
    status_banner: Option<String>,
    loading_history: bool,
    scroll_handle: ScrollHandle,
    focus_handle: FocusHandle,
    _session_watch_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl DesktopAppView {
    pub fn new(
        tokio: Arc<Runtime>,
        initial_preset: BuiltinPreset,
        launch_config: LaunchConfig,
        cx: &mut Context<Self>,
    ) -> Self {
        let scheme = Colourscheme::builtin(initial_preset);
        let theme = GpuiTheme::new(scheme.clone());

        let composer = cx.new(|cx| TextInput::new("Message Home Stream…", theme.clone(), cx));
        let new_session_input = cx.new(|cx| TextInput::new("Session name…", theme, cx));

        let composer_sub = cx.subscribe(&composer, |this, _, event, cx| {
            if let TextInputEvent::Submit(text) = event {
                this.submit_prompt(text.clone(), cx);
            }
        });
        let new_session_sub = cx.subscribe(&new_session_input, |this, _, event, cx| {
            if let TextInputEvent::Submit(_) = event {
                this.create_new_session(cx);
            }
        });

        let mut view = Self {
            tokio,
            _daemon_conn: None,
            client: None,
            active_session: None,
            session_view: Arc::new(SessionView::new(SessionId::home())),
            sessions: Vec::new(),
            preset: initial_preset,
            scheme,
            disclosure: DisclosureState::default(),
            artifacts: BTreeMap::new(),
            memory: MemoryInspectorView::default(),
            card_forms: BTreeMap::new(),
            card_inputs: BTreeMap::new(),
            composer,
            new_session_input,
            show_new_session_bar: false,
            status_banner: Some("Connecting to ai-bot-daemon…".into()),
            loading_history: false,
            scroll_handle: ScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            _session_watch_task: None,
            _subscriptions: vec![composer_sub, new_session_sub],
        };

        view.bootstrap_daemon(launch_config, cx);
        view
    }

    pub fn composer_focus_handle(&self, cx: &App) -> FocusHandle {
        self.composer.focus_handle(cx)
    }

    fn bootstrap_daemon(&mut self, config: LaunchConfig, cx: &mut Context<Self>) {
        let rt = self.tokio.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let result = async {
                let conn = DaemonConnection::connect_or_spawn(config)
                    .await
                    .map_err(|e| e.to_string())?;
                let client_id = format!("desktop-{}", Uuid::new_v4());
                let client = conn.client(client_id);
                let sessions = client.list_sessions().await.map_err(|e| e.to_string())?;
                let home = client.open_home().await.map_err(|e| e.to_string())?;
                Ok::<_, String>((conn, client, sessions, home))
            }
            .await;
            let _ = tx.send(result);
        });

        cx.spawn(async move |this, cx| {
            if let Ok(result) = rx.await {
                let _ = this.update(cx, |this, cx| match result {
                    Ok((conn, client, sessions, home)) => {
                        this._daemon_conn = Some(conn);
                        this.client = Some(client);
                        this.sessions = sessions;
                        this.status_banner = None;
                        this.attach_live_session(home, cx);
                    }
                    Err(err) => {
                        error!(%err, "failed to connect to ai-bot-daemon");
                        this.status_banner = Some(format!("Daemon connection error: {err}"));
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn attach_live_session(&mut self, live: LiveSession, cx: &mut Context<Self>) {
        if let Some(prev) = self.active_session.take() {
            prev.close();
        }
        let initial_snap = live.snapshot();
        let mut rx = live.subscribe_views();
        self.active_session = Some(live);
        self.session_view = initial_snap;
        self.sync_composer_placeholder(cx);
        self.ensure_card_inputs(cx);
        self.scroll_handle.scroll_to_bottom();

        let watch_task = cx.spawn(async move |this, cx| {
            while rx.changed().await.is_ok() {
                let snap = rx.borrow_and_update().clone();
                let updated = this.update(cx, |this, cx| {
                    let prev_len = this.session_view.milestones.len();
                    let had_active = this.session_view.active_turn.is_some();
                    this.session_view = snap;
                    this.sync_composer_placeholder(cx);
                    this.ensure_card_inputs(cx);
                    if this.session_view.milestones.len() > prev_len
                        || this.session_view.active_turn.is_some() != had_active
                        || this.session_view.active_turn.is_some()
                    {
                        this.scroll_handle.scroll_to_bottom();
                    }
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
            }
        });
        self._session_watch_task = Some(watch_task);
        cx.notify();
    }

    fn sync_composer_placeholder(&self, cx: &mut Context<Self>) {
        let name = self
            .session_view
            .meta
            .as_ref()
            .map(|m| m.name.as_str())
            .unwrap_or("Home Stream");
        let placeholder = format!("Message {name}…");
        self.composer
            .update(cx, |input, cx| input.set_placeholder(placeholder, cx));
    }

    fn ensure_card_inputs(&mut self, cx: &mut Context<Self>) {
        let theme = GpuiTheme::new(self.scheme.clone());
        let pending = self.session_view.pending_cards.clone();

        for card in pending {
            let form = self.card_forms.entry(card.card_id.clone()).or_default();
            form.seed_from_spec(&card.spec);
            let seeded_text: Vec<(String, String)> = form
                .text_fields
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();

            for (field_id, initial) in seeded_text {
                let key = format!("{}:{field_id}", card.card_id.0);
                if self.card_inputs.contains_key(&key) {
                    continue;
                }
                let placeholder = placeholder_for_field(&card.spec, &field_id)
                    .unwrap_or_else(|| format!("Enter {field_id}…"));
                let input = cx.new(|cx| {
                    let mut ti = TextInput::new(placeholder, theme.clone(), cx);
                    if !initial.is_empty() {
                        ti.set_value(initial, cx);
                    }
                    ti
                });
                let cid = card.card_id.clone();
                let fid = field_id.clone();
                let sub = cx.subscribe(&input, move |this, _, event, _| {
                    if let TextInputEvent::Changed(val) = event {
                        this.card_forms
                            .entry(cid.clone())
                            .or_default()
                            .text_fields
                            .insert(fid.clone(), val.clone());
                    }
                });
                self._subscriptions.push(sub);
                self.card_inputs.insert(key, input);
            }
        }
    }

    fn submit_prompt(&mut self, raw: String, cx: &mut Context<Self>) {
        let trimmed = raw.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        let Some(session) = self.active_session.clone() else {
            return;
        };
        self.composer.update(cx, |input, cx| input.clear(cx));

        let rt = self.tokio.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let res = session
                .send_prompt(trimmed)
                .await
                .map_err(|e| e.to_string());
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Err(err)) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    this.status_banner = Some(format!("Prompt error: {err}"));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn create_new_session(&mut self, cx: &mut Context<Self>) {
        let name = self.new_session_input.read(cx).value().trim().to_owned();
        if name.is_empty() {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        self.new_session_input.update(cx, |i, cx| i.clear(cx));
        self.show_new_session_bar = false;

        let rt = self.tokio.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let res = async {
                let live = client
                    .create_session(name, None, None)
                    .await
                    .map_err(|e| e.to_string())?;
                let sessions = client.list_sessions().await.map_err(|e| e.to_string())?;
                Ok::<_, String>((live, sessions))
            }
            .await;
            let _ = tx.send(res);
        });

        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |this, cx| match res {
                    Ok((live, sessions)) => {
                        this.sessions = sessions;
                        this.status_banner = None;
                        this.attach_live_session(live, cx);
                    }
                    Err(err) => {
                        this.status_banner = Some(format!("Create session error: {err}"));
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn handle_action(&mut self, cmd: UiActionCommand, window: &mut Window, cx: &mut Context<Self>) {
        match cmd {
            UiActionCommand::SwitchSession(session_id) => {
                if self.session_view.session_id == session_id {
                    return;
                }
                let Some(client) = self.client.clone() else {
                    return;
                };
                let rt = self.tokio.clone();
                let (tx, rx) = tokio::sync::oneshot::channel();
                rt.spawn(async move {
                    let res = client
                        .open_session(session_id)
                        .await
                        .map_err(|e| e.to_string());
                    let _ = tx.send(res);
                });
                cx.spawn(async move |this, cx| {
                    if let Ok(res) = rx.await {
                        let _ = this.update(cx, |this, cx| match res {
                            Ok(live) => {
                                this.status_banner = None;
                                this.attach_live_session(live, cx);
                            }
                            Err(err) => {
                                this.status_banner = Some(format!("Switch session failed: {err}"));
                                cx.notify();
                            }
                        });
                    }
                })
                .detach();
            }

            UiActionCommand::ToggleNewSessionBar => {
                self.show_new_session_bar = !self.show_new_session_bar;
                if self.show_new_session_bar {
                    window.focus(&self.new_session_input.focus_handle(cx));
                }
                cx.notify();
            }

            UiActionCommand::CreateSession => {
                self.create_new_session(cx);
            }

            UiActionCommand::SwitchPreset(preset) => {
                self.preset = preset;
                self.scheme = Colourscheme::builtin(preset);
                let theme = GpuiTheme::new(self.scheme.clone());
                self.composer
                    .update(cx, |input, cx| input.set_theme(theme.clone(), cx));
                self.new_session_input
                    .update(cx, |input, cx| input.set_theme(theme.clone(), cx));
                for input in self.card_inputs.values() {
                    input.update(cx, |i, cx| i.set_theme(theme.clone(), cx));
                }
                cx.notify();
            }

            UiActionCommand::PlaceCutoff => {
                let Some(session) = self.active_session.clone() else {
                    return;
                };
                let rt = self.tokio.clone();
                let (tx, rx) = tokio::sync::oneshot::channel();
                rt.spawn(async move {
                    let res = session.insert_cutoff(None).await.map_err(|e| e.to_string());
                    let _ = tx.send(res);
                });
                cx.spawn(async move |this, cx| {
                    if let Ok(Err(err)) = rx.await {
                        let _ = this.update(cx, |this, cx| {
                            this.status_banner = Some(format!("Cutoff error: {err}"));
                            cx.notify();
                        });
                    }
                })
                .detach();
            }

            UiActionCommand::CompactSession => {
                let Some(session) = self.active_session.clone() else {
                    return;
                };
                self.status_banner = Some("Compacting context…".into());
                cx.notify();
                let rt = self.tokio.clone();
                let (tx, rx) = tokio::sync::oneshot::channel();
                rt.spawn(async move {
                    let res = session.compact(None).await.map_err(|e| e.to_string());
                    let _ = tx.send(res);
                });
                cx.spawn(async move |this, cx| {
                    if let Ok(res) = rx.await {
                        let _ = this.update(cx, |this, cx| {
                            match res {
                                Ok(()) => this.status_banner = None,
                                Err(err) => {
                                    this.status_banner = Some(format!("Compaction error: {err}"));
                                }
                            }
                            cx.notify();
                        });
                    }
                })
                .detach();
            }

            UiActionCommand::ToggleCutoffSummary(seq) => {
                self.disclosure.toggle_cutoff(seq);
                cx.notify();
            }

            UiActionCommand::ToggleMemoryDrawer => {
                self.memory.open = !self.memory.open;
                if self.memory.open && self.memory.overview.is_none() {
                    self.fetch_memory_overview(cx);
                } else {
                    cx.notify();
                }
            }

            UiActionCommand::RefreshMemory => {
                self.fetch_memory_overview(cx);
            }

            UiActionCommand::SelectMemoryTopic(slug) => {
                let Some(client) = self.client.clone() else {
                    return;
                };
                self.memory.loading_topic = Some(slug.clone());
                self.memory.error = None;
                cx.notify();

                let rt = self.tokio.clone();
                let (tx, rx) = tokio::sync::oneshot::channel();
                rt.spawn(async move {
                    let res = client.memory_topic(slug).await.map_err(|e| e.to_string());
                    let _ = tx.send(res);
                });
                cx.spawn(async move |this, cx| {
                    if let Ok(res) = rx.await {
                        let _ = this.update(cx, |this, cx| {
                            this.memory.loading_topic = None;
                            match res {
                                Ok(topic) => this.memory.selected_topic = Some(topic),
                                Err(err) => this.memory.error = Some(err),
                            }
                            cx.notify();
                        });
                    }
                })
                .detach();
            }

            UiActionCommand::ClearSelectedMemoryTopic => {
                self.memory.selected_topic = None;
                cx.notify();
            }

            UiActionCommand::LoadOlderHistory => {
                if self.loading_history {
                    return;
                }
                let Some(session) = self.active_session.clone() else {
                    return;
                };
                self.loading_history = true;
                cx.notify();

                let rt = self.tokio.clone();
                let (tx, rx) = tokio::sync::oneshot::channel();
                rt.spawn(async move {
                    let res = session
                        .load_older_history(50)
                        .await
                        .map_err(|e| e.to_string());
                    let _ = tx.send(res);
                });
                cx.spawn(async move |this, cx| {
                    if let Ok(res) = rx.await {
                        let _ = this.update(cx, |this, cx| {
                            this.loading_history = false;
                            if let Err(err) = res {
                                this.status_banner = Some(format!("History load failed: {err}"));
                            }
                            cx.notify();
                        });
                    }
                })
                .detach();
            }

            UiActionCommand::ToggleTool {
                call_id,
                artifact_id,
            } => {
                let expanded = self.disclosure.toggle_tool(call_id);
                if expanded
                    && let Some(aid) = artifact_id
                    && !self.artifacts.contains_key(&aid)
                    && let Some(client) = self.client.clone()
                {
                    self.artifacts
                        .insert(aid.clone(), ArtifactLoadState::Loading);
                    let fetch_id = aid.clone();
                    let rt = self.tokio.clone();
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    rt.spawn(async move {
                        let res = client
                            .fetch_artifact(fetch_id)
                            .await
                            .map_err(|e| e.to_string());
                        let _ = tx.send(res);
                    });
                    cx.spawn(async move |this, cx| {
                        if let Ok(res) = rx.await {
                            let _ = this.update(cx, |this, cx| {
                                let state = match res {
                                    Ok((mime, content)) => {
                                        ArtifactLoadState::Loaded { mime, content }
                                    }
                                    Err(err) => ArtifactLoadState::Failed(err),
                                };
                                this.artifacts.insert(aid, state);
                                cx.notify();
                            });
                        }
                    })
                    .detach();
                }
                cx.notify();
            }

            UiActionCommand::ToggleThinking(seq) => {
                self.disclosure.toggle_thinking(seq);
                cx.notify();
            }

            UiActionCommand::ToggleActiveThinking => {
                self.disclosure.active_thinking_expanded =
                    !self.disclosure.active_thinking_expanded;
                cx.notify();
            }

            UiActionCommand::ToggleCollapsible { key, default_open } => {
                self.disclosure.toggle_collapsible(key, default_open);
                cx.notify();
            }

            UiActionCommand::AbortTurn => {
                let Some(session) = self.active_session.clone() else {
                    return;
                };
                let rt = self.tokio.clone();
                rt.spawn(async move {
                    if let Err(err) = session.abort_active_turn().await {
                        warn!(%err, "abort active turn failed");
                    }
                });
            }

            UiActionCommand::DismissPanel(panel_id) => {
                let Some(session) = self.active_session.clone() else {
                    return;
                };
                let rt = self.tokio.clone();
                rt.spawn(async move {
                    if let Err(err) = session.dismiss_panel(panel_id).await {
                        warn!(%err, "dismiss panel failed");
                    }
                });
            }

            UiActionCommand::ResolveConfirm { card_id, accepted } => {
                let Some(handle) = self
                    .active_session
                    .as_ref()
                    .and_then(|s| s.pending_card(&card_id))
                else {
                    return;
                };
                self.tokio.spawn(async move {
                    let _ = handle.confirm(accepted).await;
                });
            }

            UiActionCommand::ResolveSelect { card_id, option_id } => {
                let Some(handle) = self
                    .active_session
                    .as_ref()
                    .and_then(|s| s.pending_card(&card_id))
                else {
                    return;
                };
                self.tokio.spawn(async move {
                    let _ = handle.select(option_id).await;
                });
            }

            UiActionCommand::ResolveText { card_id, field_key } => {
                let Some(handle) = self
                    .active_session
                    .as_ref()
                    .and_then(|s| s.pending_card(&card_id))
                else {
                    return;
                };
                let val = self
                    .card_forms
                    .get(&card_id)
                    .and_then(|f| f.text_fields.get(&field_key))
                    .cloned()
                    .unwrap_or_default();
                self.tokio.spawn(async move {
                    let _ = handle.submit_text(val).await;
                });
            }

            UiActionCommand::ResolveDismiss(card_id) => {
                let Some(handle) = self
                    .active_session
                    .as_ref()
                    .and_then(|s| s.pending_card(&card_id))
                else {
                    return;
                };
                self.tokio.spawn(async move {
                    let _ = handle.dismiss().await;
                });
            }

            UiActionCommand::DispatchCardAction { card_id, action_id } => {
                let Some(handle) = self
                    .active_session
                    .as_ref()
                    .and_then(|s| s.pending_card(&card_id))
                else {
                    return;
                };
                let data = self
                    .card_forms
                    .get(&card_id)
                    .map(CardFormState::to_action_json)
                    .unwrap_or_else(|| serde_json::json!({}));
                self.tokio.spawn(async move {
                    let _ = handle.dispatch(action_id, data).await;
                });
            }

            UiActionCommand::UpdateCardSelect {
                card_id,
                field_id,
                option_id,
            } => {
                self.card_forms
                    .entry(card_id)
                    .or_default()
                    .select_fields
                    .insert(field_id, option_id);
                cx.notify();
            }

            UiActionCommand::ToggleCardField {
                card_id,
                field_id,
                current,
            } => {
                self.card_forms
                    .entry(card_id)
                    .or_default()
                    .toggle_fields
                    .insert(field_id, !current);
                cx.notify();
            }
        }
    }

    fn fetch_memory_overview(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        self.memory.loading = true;
        self.memory.error = None;
        cx.notify();

        let rt = self.tokio.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        rt.spawn(async move {
            let res = client.memory_overview().await.map_err(|e| e.to_string());
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    this.memory.loading = false;
                    match res {
                        Ok(overview) => this.memory.overview = Some(overview),
                        Err(err) => this.memory.error = Some(err),
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }
}

fn placeholder_for_field(spec: &UiCardSpec, field_id: &str) -> Option<String> {
    match spec {
        UiCardSpec::NativeDialog(NativeDialogSpec::Input { placeholder, .. }) => {
            placeholder.clone()
        }
        UiCardSpec::NativeDialog(NativeDialogSpec::Editor { .. }) => Some("Enter text…".into()),
        UiCardSpec::Declarative { root, .. } => find_node_placeholder(root, field_id),
        _ => None,
    }
}

fn find_node_placeholder(node: &UiNode, field_id: &str) -> Option<String> {
    match node {
        UiNode::TextInput {
            field_id: id,
            placeholder,
            ..
        } if id == field_id => placeholder.clone(),
        UiNode::Stack { children, .. } | UiNode::Collapsible { children, .. } => children
            .iter()
            .find_map(|c| find_node_placeholder(c, field_id)),
        _ => None,
    }
}

impl Focusable for DesktopAppView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for DesktopAppView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let frame = WorkspaceFrame::project(
            self.sessions.clone(),
            &self.session_view,
            self.preset,
            &self.disclosure,
            &self.artifacts,
            &self.card_forms,
        )
        .with_memory(self.memory.clone());
        let theme = GpuiTheme::new(self.scheme.clone());
        let is_turn_active = self.session_view.active_turn.is_some();

        let weak = cx.weak_entity();
        let dispatch: ActionDispatcher = Arc::new(move |cmd, window, cx| {
            let _ = weak.update(cx, |this, cx| this.handle_action(cmd, window, cx));
        });

        let renderer = GpuiRenderer::new(
            dispatch,
            self.scroll_handle.clone(),
            self.card_inputs.clone(),
            Some(self.new_session_input.clone()),
            self.show_new_session_bar,
            self.status_banner.clone(),
            self.loading_history,
        );
        let main_body = renderer.render_frame(&frame, &self.scheme);

        let send_or_abort = if is_turn_active {
            div()
                .id("composer-abort-btn")
                .px_4()
                .py_2()
                .rounded_md()
                .bg(theme.color(ThemeToken::StatusError))
                .text_color(theme.color(ThemeToken::FgInverse))
                .text_size(px(13.0))
                .font_weight(FontWeight::SEMIBOLD)
                .cursor_pointer()
                .on_click(cx.listener(|this, _, window, cx| {
                    this.handle_action(UiActionCommand::AbortTurn, window, cx);
                }))
                .child("Abort")
        } else {
            div()
                .id("composer-send-btn")
                .px_4()
                .py_2()
                .rounded_md()
                .bg(theme.color(ThemeToken::AccentPrimary))
                .text_color(theme.color(ThemeToken::FgInverse))
                .text_size(px(13.0))
                .font_weight(FontWeight::SEMIBOLD)
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| {
                    let value = this.composer.read(cx).value().to_owned();
                    this.submit_prompt(value, cx);
                }))
                .child("Send")
        };

        let composer_dock = div()
            .w_full()
            .bg(theme.color(ThemeToken::BgSurface))
            .border_t_1()
            .border_color(theme.color(ThemeToken::BorderSubtle))
            .px_6()
            .py_3()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2p5()
                    .w_full()
                    .max_w(px(820.0))
                    .mx_auto()
                    .child(self.composer.clone())
                    .child(send_or_abort),
            );

        div()
            .track_focus(&self.focus_handle)
            .flex()
            .flex_col()
            .size_full()
            .bg(theme.color(ThemeToken::BgCanvas))
            .child(main_body)
            .child(composer_dock)
    }
}
