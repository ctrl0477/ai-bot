use std::collections::{BTreeMap, BTreeSet};

use ai_bot_client::{
    BuiltinPreset, Colourscheme, ConnectionState, ContextualPanelView, PendingCardView, Rgba,
    SessionTelemetry, SessionView,
};
use ai_bot_protocol::{
    Actor, ArtifactId, ButtonTone, CutoffReason, EpochId, MemoryOverview, MemoryTopicContent,
    MessageRole, MilestoneKind, NativeDialogSpec, PanelId, Seq, SessionId, SessionMeta, TextRole,
    ThemeToken, ToolCallId, TurnId, TurnOutcome, UiActionPayload, UiCardId, UiCardSpec, UiNode,
    UiSurface,
};

use crate::markdown::{MarkdownBlock, parse_markdown, spans_to_plain_text};

/// Narrow `UiRenderer` seam (ADR-0001): satisfied by `GpuiRenderer` (native desktop)
/// and `HeadlessSnapshotAdapter` (deterministic tests).
pub trait UiRenderer {
    type Output;

    fn render_frame(&self, frame: &WorkspaceFrame, scheme: &Colourscheme) -> Self::Output;
}

/// Single-point conversion from semantic `ThemeToken` keys to GPUI `Hsla`.
///
/// Zero hardcoded colors are permitted outside this single conversion helper.
#[derive(Clone, Debug)]
pub struct GpuiTheme {
    scheme: Colourscheme,
}

impl GpuiTheme {
    pub fn new(scheme: Colourscheme) -> Self {
        Self { scheme }
    }

    pub fn scheme(&self) -> &Colourscheme {
        &self.scheme
    }

    pub fn color(&self, token: ThemeToken) -> gpui::Hsla {
        let c: Rgba = self.scheme.color(token);
        gpui::rgba(c.to_u32_rgba()).into()
    }

    pub fn color_with_alpha(&self, token: ThemeToken, alpha: f32) -> gpui::Hsla {
        self.color(token).opacity(alpha)
    }
}

/// Local progressive-disclosure toggles (collapsed by default for breathable minimalism).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DisclosureState {
    pub expanded_tools: BTreeSet<ToolCallId>,
    pub expanded_thinking: BTreeSet<Seq>,
    pub expanded_cutoffs: BTreeSet<Seq>,
    pub active_thinking_expanded: bool,
    pub collapsible_overrides: BTreeMap<String, bool>,
}

impl DisclosureState {
    pub fn is_tool_expanded(&self, call_id: &ToolCallId) -> bool {
        self.expanded_tools.contains(call_id)
    }

    pub fn toggle_tool(&mut self, call_id: ToolCallId) -> bool {
        if self.expanded_tools.contains(&call_id) {
            self.expanded_tools.remove(&call_id);
            false
        } else {
            self.expanded_tools.insert(call_id);
            true
        }
    }

    pub fn is_thinking_expanded(&self, seq: Seq) -> bool {
        self.expanded_thinking.contains(&seq)
    }

    pub fn toggle_thinking(&mut self, seq: Seq) -> bool {
        if self.expanded_thinking.contains(&seq) {
            self.expanded_thinking.remove(&seq);
            false
        } else {
            self.expanded_thinking.insert(seq);
            true
        }
    }

    pub fn is_cutoff_expanded(&self, seq: Seq) -> bool {
        self.expanded_cutoffs.contains(&seq)
    }

    pub fn toggle_cutoff(&mut self, seq: Seq) -> bool {
        if self.expanded_cutoffs.contains(&seq) {
            self.expanded_cutoffs.remove(&seq);
            false
        } else {
            self.expanded_cutoffs.insert(seq);
            true
        }
    }

    pub fn is_collapsible_open(&self, key: &str, default_open: bool) -> bool {
        self.collapsible_overrides
            .get(key)
            .copied()
            .unwrap_or(default_open)
    }

    pub fn toggle_collapsible(&mut self, key: String, default_open: bool) -> bool {
        let next = !self.is_collapsible_open(&key, default_open);
        self.collapsible_overrides.insert(key, next);
        next
    }
}

/// Collapsible Markdown Memory inspector drawer state (collapsed by default).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MemoryInspectorView {
    pub open: bool,
    pub loading: bool,
    pub overview: Option<MemoryOverview>,
    pub selected_topic: Option<MemoryTopicContent>,
    pub loading_topic: Option<String>,
    pub error: Option<String>,
}

/// Formats a token count compactly (e.g. `142.0k`, `2.4k`, `850`).
pub fn format_token_count(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

/// Formats subtle active-Epoch token & prompt-cache telemetry for the header status pill.
pub fn format_telemetry_summary(telemetry: &SessionTelemetry) -> Option<String> {
    let mut parts = Vec::new();
    if telemetry.last_context_tokens > 0 {
        parts.push(format!(
            "{} ctx",
            format_token_count(telemetry.last_context_tokens)
        ));
    }
    if let Some(pct) = telemetry.cache_hit_percent {
        parts.push(format!("{pct}% cached"));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" · "))
    }
}

/// Lazy-fetched Artifact loading state for expanded tool pills.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArtifactLoadState {
    Loading,
    Loaded { mime: String, content: String },
    Failed(String),
}

/// Interactive form values tracked locally for a pending SDUI UI Card or native dialog.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CardFormState {
    pub text_fields: BTreeMap<String, String>,
    pub select_fields: BTreeMap<String, String>,
    pub toggle_fields: BTreeMap<String, bool>,
}

impl CardFormState {
    pub fn seed_from_spec(&mut self, spec: &UiCardSpec) {
        match spec {
            UiCardSpec::Declarative { root, .. } => self.seed_from_node(root),
            UiCardSpec::NativeDialog(NativeDialogSpec::Input { .. }) => {
                self.text_fields.entry("input".into()).or_default();
            }
            UiCardSpec::NativeDialog(NativeDialogSpec::Editor { prefill, .. }) => {
                self.text_fields
                    .entry("editor".into())
                    .or_insert_with(|| prefill.clone().unwrap_or_default());
            }
            UiCardSpec::NativeDialog(NativeDialogSpec::Select { options, .. }) => {
                if let Some(first) = options.first() {
                    self.select_fields
                        .entry("select".into())
                        .or_insert_with(|| first.id.clone());
                }
            }
            UiCardSpec::NativeDialog(NativeDialogSpec::Confirm { .. })
            | UiCardSpec::DismissPanel { .. } => {}
        }
    }

    fn seed_from_node(&mut self, node: &UiNode) {
        match node {
            UiNode::Stack { children, .. } | UiNode::Collapsible { children, .. } => {
                for child in children {
                    self.seed_from_node(child);
                }
            }
            UiNode::TextInput {
                field_id,
                initial_value,
                ..
            } => {
                self.text_fields
                    .entry(field_id.clone())
                    .or_insert_with(|| initial_value.clone().unwrap_or_default());
            }
            UiNode::Select {
                field_id,
                options,
                selected_id,
                ..
            } => {
                let default = selected_id
                    .clone()
                    .or_else(|| options.first().map(|o| o.id.clone()))
                    .unwrap_or_default();
                self.select_fields
                    .entry(field_id.clone())
                    .or_insert(default);
            }
            UiNode::Toggle {
                field_id, checked, ..
            } => {
                self.toggle_fields
                    .entry(field_id.clone())
                    .or_insert(*checked);
            }
            _ => {}
        }
    }

    pub fn to_action_json(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        for (k, v) in &self.text_fields {
            map.insert(k.clone(), serde_json::Value::String(v.clone()));
        }
        for (k, v) in &self.select_fields {
            map.insert(k.clone(), serde_json::Value::String(v.clone()));
        }
        for (k, v) in &self.toggle_fields {
            map.insert(k.clone(), serde_json::Value::Bool(*v));
        }
        serde_json::Value::Object(map)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolPillStatus {
    Running,
    Succeeded,
    Failed,
}

/// Render-ready item in the single-stream conversation canvas.
#[derive(Clone, Debug, PartialEq)]
pub enum StreamEntry {
    UserMessage {
        seq: Seq,
        turn_id: TurnId,
        actor_label: String,
        prompt: String,
    },
    AssistantMessage {
        seq: Seq,
        turn_id: TurnId,
        role: MessageRole,
        blocks: Vec<MarkdownBlock>,
        thinking: Option<String>,
        thinking_expanded: bool,
    },
    ToolPill {
        seq: Seq,
        tool_call_id: ToolCallId,
        tool_name: String,
        args_summary: String,
        output_summary: Option<String>,
        live_output: Option<String>,
        status: ToolPillStatus,
        expanded: bool,
        details_ref: Option<ArtifactId>,
        artifact_state: Option<ArtifactLoadState>,
    },
    EpochDivider {
        seq: Seq,
        previous_epoch: EpochId,
        new_epoch: EpochId,
        label: Option<String>,
        reason: CutoffReason,
        summary: Option<String>,
        tokens_before: Option<u64>,
        tokens_after: Option<u64>,
        summary_expanded: bool,
    },
    InlineCard {
        seq: Seq,
        card_id: UiCardId,
        spec: UiCardSpec,
        pending: bool,
        blocking: bool,
        resolved_summary: Option<String>,
    },
    TurnStatusNote {
        seq: Seq,
        outcome: TurnOutcome,
        error: Option<String>,
    },
}

/// Live streaming Turn projection folded from ephemeral `Delta`s.
#[derive(Clone, Debug, PartialEq)]
pub struct ActiveStreamView {
    pub turn_id: TurnId,
    pub blocks: Vec<MarkdownBlock>,
    pub raw_text: String,
    pub thinking: Option<String>,
    pub thinking_expanded: bool,
}

/// Complete, pure render-ready projection passed across the `UiRenderer` seam.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkspaceFrame {
    pub sessions: Vec<SessionMeta>,
    pub active_session_id: SessionId,
    pub active_session_name: String,
    pub active_epoch: EpochId,
    pub telemetry: SessionTelemetry,
    pub connection: ConnectionState,
    pub has_more_before: bool,
    pub entries: Vec<StreamEntry>,
    pub active_stream: Option<ActiveStreamView>,
    pub modal_dialogs: Vec<PendingCardView>,
    pub contextual_panels: Vec<ContextualPanelView>,
    pub memory: MemoryInspectorView,
    pub pending_card_ids: BTreeSet<UiCardId>,
    pub preset: BuiltinPreset,
    pub disclosure: DisclosureState,
    pub card_forms: BTreeMap<UiCardId, CardFormState>,
}

impl WorkspaceFrame {
    /// Attaches collapsible Memory Inspector drawer state to a projected `WorkspaceFrame`.
    pub fn with_memory(mut self, memory: MemoryInspectorView) -> Self {
        self.memory = memory;
        self
    }
    /// Projects a `SessionView` + local progressive-disclosure & form state into a renderable frame.
    pub fn project(
        sessions: Vec<SessionMeta>,
        view: &SessionView,
        preset: BuiltinPreset,
        disclosure: &DisclosureState,
        artifacts: &BTreeMap<ArtifactId, ArtifactLoadState>,
        card_forms: &BTreeMap<UiCardId, CardFormState>,
    ) -> Self {
        let active_session_name = view
            .meta
            .as_ref()
            .map(|m| m.name.clone())
            .or_else(|| {
                sessions
                    .iter()
                    .find(|s| s.id == view.session_id)
                    .map(|s| s.name.clone())
            })
            .unwrap_or_else(|| {
                if view.session_id.is_home() {
                    "Home Stream".into()
                } else {
                    view.session_id.0.clone()
                }
            });

        let telemetry = view.telemetry();
        let active_epoch = telemetry.active_epoch;

        // Index resolved UI actions by card_id for inline summary pills.
        let mut resolved_actions: BTreeMap<UiCardId, String> = BTreeMap::new();
        for rec in &view.milestones {
            if let MilestoneKind::UiActionResolved {
                card_id, action, ..
            } = &rec.kind
            {
                resolved_actions.insert(card_id.clone(), format_action_summary(action));
            }
        }

        // Index pending card ids for quick lookup.
        let pending_ids: BTreeSet<UiCardId> = view
            .pending_cards
            .iter()
            .map(|c| c.card_id.clone())
            .collect();

        // Build stream entries, collapsing ToolStarted + ToolCompleted into one pill per tool call.
        let mut entries: Vec<StreamEntry> = Vec::new();
        let mut tool_index: BTreeMap<ToolCallId, usize> = BTreeMap::new();

        for rec in &view.milestones {
            match &rec.kind {
                MilestoneKind::TurnStarted {
                    turn_id,
                    actor,
                    prompt,
                    ..
                } => {
                    let actor_label = match actor {
                        Actor::User { .. } => "You".into(),
                        Actor::Trigger { trigger_id, label } => {
                            if label.trim().is_empty() {
                                format!("Trigger · {}", trigger_id.0)
                            } else {
                                format!("Trigger · {}", label.trim())
                            }
                        }
                        Actor::System => "System".into(),
                    };
                    entries.push(StreamEntry::UserMessage {
                        seq: rec.seq,
                        turn_id: turn_id.clone(),
                        actor_label,
                        prompt: prompt.clone(),
                    });
                }
                MilestoneKind::MessageCompleted {
                    turn_id,
                    role,
                    content,
                    thinking,
                    ..
                } => {
                    let clean_thinking = thinking
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    entries.push(StreamEntry::AssistantMessage {
                        seq: rec.seq,
                        turn_id: turn_id.clone(),
                        role: *role,
                        blocks: parse_markdown(content),
                        thinking: clean_thinking,
                        thinking_expanded: disclosure.is_thinking_expanded(rec.seq),
                    });
                }
                MilestoneKind::ToolStarted {
                    tool_call_id,
                    tool_name,
                    args_summary,
                    ..
                } => {
                    let live_output = view
                        .active_turn
                        .as_ref()
                        .and_then(|t| t.tool_outputs.get(tool_call_id))
                        .cloned();
                    let idx = entries.len();
                    tool_index.insert(tool_call_id.clone(), idx);
                    entries.push(StreamEntry::ToolPill {
                        seq: rec.seq,
                        tool_call_id: tool_call_id.clone(),
                        tool_name: tool_name.clone(),
                        args_summary: args_summary.clone(),
                        output_summary: None,
                        live_output,
                        status: ToolPillStatus::Running,
                        expanded: disclosure.is_tool_expanded(tool_call_id),
                        details_ref: None,
                        artifact_state: None,
                    });
                }
                MilestoneKind::ToolCompleted {
                    tool_call_id,
                    ok,
                    output_summary,
                    details_ref,
                    ..
                } => {
                    let status = if *ok {
                        ToolPillStatus::Succeeded
                    } else {
                        ToolPillStatus::Failed
                    };
                    let artifact_state = details_ref
                        .as_ref()
                        .and_then(|id| artifacts.get(id).cloned());
                    if let Some(&idx) = tool_index.get(tool_call_id)
                        && let Some(StreamEntry::ToolPill {
                            output_summary: out_slot,
                            status: status_slot,
                            details_ref: ref_slot,
                            artifact_state: art_slot,
                            ..
                        }) = entries.get_mut(idx)
                    {
                        *out_slot = Some(output_summary.clone());
                        *status_slot = status;
                        *ref_slot = details_ref.clone();
                        *art_slot = artifact_state;
                    } else {
                        entries.push(StreamEntry::ToolPill {
                            seq: rec.seq,
                            tool_call_id: tool_call_id.clone(),
                            tool_name: tool_call_id.0.clone(),
                            args_summary: String::new(),
                            output_summary: Some(output_summary.clone()),
                            live_output: None,
                            status,
                            expanded: disclosure.is_tool_expanded(tool_call_id),
                            details_ref: details_ref.clone(),
                            artifact_state,
                        });
                    }
                }
                MilestoneKind::EpochCutoff {
                    new_epoch,
                    previous_epoch,
                    label,
                    reason,
                    summary,
                    tokens_before,
                    tokens_after,
                } => {
                    entries.push(StreamEntry::EpochDivider {
                        seq: rec.seq,
                        previous_epoch: *previous_epoch,
                        new_epoch: *new_epoch,
                        label: label.clone(),
                        reason: *reason,
                        summary: summary.clone(),
                        tokens_before: *tokens_before,
                        tokens_after: *tokens_after,
                        summary_expanded: disclosure.is_cutoff_expanded(rec.seq),
                    });
                }
                MilestoneKind::UiCardEmitted {
                    card_id,
                    surface,
                    spec,
                    blocking,
                    ..
                } => {
                    if matches!(surface, UiSurface::InlineCard)
                        && !matches!(spec, UiCardSpec::DismissPanel { .. })
                    {
                        entries.push(StreamEntry::InlineCard {
                            seq: rec.seq,
                            card_id: card_id.clone(),
                            spec: spec.clone(),
                            pending: pending_ids.contains(card_id),
                            blocking: *blocking,
                            resolved_summary: resolved_actions.get(card_id).cloned(),
                        });
                    }
                }
                MilestoneKind::TurnFinished { outcome, error, .. } => {
                    if !matches!(outcome, TurnOutcome::Completed) || error.is_some() {
                        entries.push(StreamEntry::TurnStatusNote {
                            seq: rec.seq,
                            outcome: *outcome,
                            error: error.clone(),
                        });
                    }
                }
                MilestoneKind::UiActionResolved { .. } | MilestoneKind::SessionUpdated { .. } => {}
            }
        }

        let active_stream = view.active_turn.as_ref().map(|active| {
            let thinking = (!active.thinking.trim().is_empty()).then(|| active.thinking.clone());
            ActiveStreamView {
                turn_id: active.turn_id.clone(),
                blocks: if active.text.is_empty() {
                    Vec::new()
                } else {
                    parse_markdown(&active.text)
                },
                raw_text: active.text.clone(),
                thinking,
                thinking_expanded: disclosure.active_thinking_expanded,
            }
        });

        let modal_dialogs: Vec<PendingCardView> = view
            .pending_cards
            .iter()
            .filter(|c| matches!(c.surface, UiSurface::ModalDialog))
            .cloned()
            .collect();

        let contextual_panels: Vec<ContextualPanelView> =
            view.contextual_panels.values().cloned().collect();

        Self {
            sessions,
            active_session_id: view.session_id.clone(),
            active_session_name,
            active_epoch,
            telemetry,
            connection: view.connection.clone(),
            has_more_before: view.has_more_before,
            entries,
            active_stream,
            modal_dialogs,
            contextual_panels,
            memory: MemoryInspectorView::default(),
            pending_card_ids: pending_ids,
            preset,
            disclosure: disclosure.clone(),
            card_forms: card_forms.clone(),
        }
    }
}

fn format_action_summary(action: &UiActionPayload) -> String {
    match action {
        UiActionPayload::Confirm { accepted: true } => "Approved".into(),
        UiActionPayload::Confirm { accepted: false } => "Declined".into(),
        UiActionPayload::Select { option_id } => format!("Selected: {option_id}"),
        UiActionPayload::Text { value } => {
            let preview = value.trim();
            if preview.len() > 48 {
                format!("Submitted: {}…", &preview[..48])
            } else {
                format!("Submitted: {preview}")
            }
        }
        UiActionPayload::CardAction { action_id, .. } => format!("Action: {action_id}"),
        UiActionPayload::Dismissed => "Dismissed".into(),
    }
}

/// Deterministic output produced by `HeadlessSnapshotAdapter` for verifying rendering,
/// progressive disclosure, SDUI nodes, Contextual Panels, and semantic Colourscheme bindings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedSnapshot {
    pub colourscheme_id: String,
    pub canvas_rgba: Rgba,
    pub surface_rgba: Rgba,
    pub accent_rgba: Rgba,
    pub session_name: String,
    pub active_epoch: EpochId,
    pub telemetry_summary: Option<String>,
    pub has_more_before: bool,
    pub stream_lines: Vec<String>,
    pub modal_titles: Vec<String>,
    pub panel_titles: Vec<(PanelId, String)>,
    pub memory_lines: Vec<String>,
    pub resolved_tokens_used: BTreeSet<ThemeToken>,
}

impl RenderedSnapshot {
    pub fn to_pretty_text(&self) -> String {
        let mut lines = Vec::new();
        let telemetry = self
            .telemetry_summary
            .as_deref()
            .map(|t| format!(" telemetry=[{t}]"))
            .unwrap_or_default();
        lines.push(format!(
            "[header] session={} epoch={} theme={} has_more={}{telemetry}",
            self.session_name, self.active_epoch.0, self.colourscheme_id, self.has_more_before
        ));
        for line in &self.stream_lines {
            lines.push(line.clone());
        }
        for (panel_id, title) in &self.panel_titles {
            lines.push(format!("[panel:{}] {}", panel_id.0, title));
        }
        for line in &self.memory_lines {
            lines.push(line.clone());
        }
        for title in &self.modal_titles {
            lines.push(format!("[modal] {title}"));
        }
        lines.join("\n")
    }
}

/// Headless test adapter at the `UiRenderer` seam (zero GPU/window requirement).
#[derive(Clone, Copy, Debug, Default)]
pub struct HeadlessSnapshotAdapter;

impl UiRenderer for HeadlessSnapshotAdapter {
    type Output = RenderedSnapshot;

    fn render_frame(&self, frame: &WorkspaceFrame, scheme: &Colourscheme) -> RenderedSnapshot {
        let mut used = BTreeSet::new();
        let canvas_rgba = resolve(scheme, ThemeToken::BgCanvas, &mut used);
        let surface_rgba = resolve(scheme, ThemeToken::BgSurface, &mut used);
        let accent_rgba = resolve(scheme, ThemeToken::AccentPrimary, &mut used);
        resolve(scheme, ThemeToken::FgPrimary, &mut used);
        resolve(scheme, ThemeToken::BorderSubtle, &mut used);

        let mut stream_lines = Vec::new();

        for entry in &frame.entries {
            match entry {
                StreamEntry::UserMessage {
                    actor_label,
                    prompt,
                    ..
                } => {
                    stream_lines.push(format!("[user:{actor_label}] {prompt}"));
                }
                StreamEntry::AssistantMessage {
                    blocks,
                    thinking,
                    thinking_expanded,
                    ..
                } => {
                    if let Some(thought) = thinking {
                        resolve(scheme, ThemeToken::FgMuted, &mut used);
                        if *thinking_expanded {
                            stream_lines.push(format!("[thinking:open] {thought}"));
                        } else {
                            stream_lines.push(format!(
                                "[thinking:collapsed] {} chars",
                                thought.chars().count()
                            ));
                        }
                    }
                    for block in blocks {
                        stream_lines.push(render_markdown_snapshot(block, scheme, &mut used));
                    }
                }
                StreamEntry::ToolPill {
                    tool_name,
                    args_summary,
                    output_summary,
                    live_output,
                    status,
                    expanded,
                    artifact_state,
                    ..
                } => {
                    let status_token = match status {
                        ToolPillStatus::Running => ThemeToken::StatusInfo,
                        ToolPillStatus::Succeeded => ThemeToken::StatusSuccess,
                        ToolPillStatus::Failed => ThemeToken::StatusError,
                    };
                    resolve(scheme, status_token, &mut used);
                    let state_label = if *expanded { "open" } else { "collapsed" };
                    let status_label = match status {
                        ToolPillStatus::Running => "running",
                        ToolPillStatus::Succeeded => "ok",
                        ToolPillStatus::Failed => "err",
                    };
                    stream_lines.push(format!(
                        "[tool:{state_label}:{status_label}] {tool_name} ({args_summary})"
                    ));
                    if *expanded {
                        if let Some(summary) = output_summary {
                            stream_lines.push(format!("  summary: {summary}"));
                        }
                        if let Some(live) = live_output {
                            stream_lines.push(format!("  live: {live}"));
                        }
                        if let Some(art) = artifact_state {
                            match art {
                                ArtifactLoadState::Loading => {
                                    stream_lines.push("  artifact: loading".into());
                                }
                                ArtifactLoadState::Loaded { mime, content } => {
                                    stream_lines.push(format!("  artifact({mime}): {content}"));
                                }
                                ArtifactLoadState::Failed(err) => {
                                    stream_lines.push(format!("  artifact-error: {err}"));
                                }
                            }
                        }
                    }
                }
                StreamEntry::EpochDivider {
                    previous_epoch,
                    new_epoch,
                    label,
                    reason,
                    summary,
                    tokens_before,
                    tokens_after,
                    summary_expanded,
                    ..
                } => {
                    let token = if matches!(reason, CutoffReason::Manual) {
                        ThemeToken::AccentPrimary
                    } else {
                        ThemeToken::StatusInfo
                    };
                    resolve(scheme, token, &mut used);
                    let suffix = label
                        .as_deref()
                        .map(|l| format!(" · {l}"))
                        .unwrap_or_default();
                    let reduction = match (tokens_before, tokens_after) {
                        (Some(b), Some(a)) => format!(
                            " ({} -> {} tok)",
                            format_token_count(*b),
                            format_token_count(*a)
                        ),
                        (Some(b), None) => format!(" ({} tok)", format_token_count(*b)),
                        _ => String::new(),
                    };
                    stream_lines.push(format!(
                        "[cutoff] Epoch {} -> Epoch {}{suffix}{reduction}",
                        previous_epoch.0, new_epoch.0
                    ));
                    if let Some(text) = summary {
                        if *summary_expanded {
                            stream_lines.push(format!("  [cutoff-summary:open] {text}"));
                        } else {
                            stream_lines.push("  [cutoff-summary:collapsed]".into());
                        }
                    }
                }
                StreamEntry::InlineCard {
                    card_id,
                    spec,
                    pending,
                    resolved_summary,
                    ..
                } => {
                    let state = if *pending { "pending" } else { "resolved" };
                    stream_lines.push(format!(
                        "[card:{}:{state}] {}",
                        card_id.0,
                        render_spec_snapshot(
                            spec,
                            &card_id.0,
                            &frame.disclosure,
                            scheme,
                            &mut used
                        )
                    ));
                    if let Some(summary) = resolved_summary {
                        stream_lines.push(format!("  resolved: {summary}"));
                    }
                }
                StreamEntry::TurnStatusNote { outcome, error, .. } => {
                    resolve(scheme, ThemeToken::StatusWarn, &mut used);
                    let err_part = error
                        .as_deref()
                        .map(|e| format!(" ({e})"))
                        .unwrap_or_default();
                    stream_lines.push(format!("[turn-status] {outcome:?}{err_part}"));
                }
            }
        }

        if let Some(active) = &frame.active_stream {
            if let Some(thought) = &active.thinking {
                if active.thinking_expanded {
                    stream_lines.push(format!("[streaming:thinking:open] {thought}"));
                } else {
                    stream_lines.push(format!(
                        "[streaming:thinking:collapsed] {} chars",
                        thought.chars().count()
                    ));
                }
            }
            if !active.raw_text.is_empty() {
                stream_lines.push(format!("[streaming:text] {}", active.raw_text));
            }
        }

        let modal_titles = frame
            .modal_dialogs
            .iter()
            .map(|m| {
                render_spec_snapshot(&m.spec, &m.card_id.0, &frame.disclosure, scheme, &mut used)
            })
            .collect();

        let panel_titles = frame
            .contextual_panels
            .iter()
            .map(|p| {
                let body = render_spec_snapshot(
                    &p.spec,
                    &p.card_id.0,
                    &frame.disclosure,
                    scheme,
                    &mut used,
                );
                (p.panel_id.clone(), format!("{} :: {body}", p.title))
            })
            .collect();

        let telemetry_summary = format_telemetry_summary(&frame.telemetry);
        if let Some(pct) = frame.telemetry.cache_hit_percent {
            let token = if pct >= 60 {
                ThemeToken::StatusSuccess
            } else {
                ThemeToken::FgMuted
            };
            resolve(scheme, token, &mut used);
        }

        let mut memory_lines = Vec::new();
        if frame.memory.open {
            resolve(scheme, ThemeToken::BgSurface, &mut used);
            resolve(scheme, ThemeToken::FgSecondary, &mut used);
            if frame.memory.loading {
                memory_lines.push("[memory] loading".into());
            } else if let Some(err) = &frame.memory.error {
                resolve(scheme, ThemeToken::StatusError, &mut used);
                memory_lines.push(format!("[memory:error] {err}"));
            } else if let Some(overview) = &frame.memory.overview {
                memory_lines.push(format!(
                    "[memory:core] {}/{} lines · {}/{} bytes",
                    overview.core_lines,
                    overview.bounds.max_core_lines,
                    overview.core_bytes,
                    overview.bounds.max_core_bytes,
                ));
                for topic in &overview.topics {
                    memory_lines.push(format!(
                        "[memory:topic:{}] {} ({} lines)",
                        topic.slug, topic.title, topic.lines
                    ));
                }
                if let Some(selected) = &frame.memory.selected_topic {
                    memory_lines.push(format!(
                        "[memory:topic-open:{}] {}",
                        selected.slug,
                        selected.content.trim()
                    ));
                }
            }
        }

        RenderedSnapshot {
            colourscheme_id: scheme.id.clone(),
            canvas_rgba,
            surface_rgba,
            accent_rgba,
            session_name: frame.active_session_name.clone(),
            active_epoch: frame.active_epoch,
            telemetry_summary,
            has_more_before: frame.has_more_before,
            stream_lines,
            modal_titles,
            panel_titles,
            memory_lines,
            resolved_tokens_used: used,
        }
    }
}

fn resolve(scheme: &Colourscheme, token: ThemeToken, used: &mut BTreeSet<ThemeToken>) -> Rgba {
    used.insert(token);
    scheme.color(token)
}

fn render_markdown_snapshot(
    block: &MarkdownBlock,
    scheme: &Colourscheme,
    used: &mut BTreeSet<ThemeToken>,
) -> String {
    match block {
        MarkdownBlock::Heading { level, spans } => {
            format!("[md:h{level}] {}", spans_to_plain_text(spans))
        }
        MarkdownBlock::Paragraph(spans) => {
            if spans.iter().any(|s| s.code) {
                resolve(scheme, ThemeToken::BgElevated, used);
                resolve(scheme, ThemeToken::AccentSecondary, used);
            }
            format!("[md:p] {}", spans_to_plain_text(spans))
        }
        MarkdownBlock::BulletList(items) => {
            let joined = items
                .iter()
                .map(|i| spans_to_plain_text(i))
                .collect::<Vec<_>>()
                .join(" | ");
            format!("[md:ul] {joined}")
        }
        MarkdownBlock::OrderedList { start, items } => {
            let joined = items
                .iter()
                .map(|i| spans_to_plain_text(i))
                .collect::<Vec<_>>()
                .join(" | ");
            format!("[md:ol:{start}] {joined}")
        }
        MarkdownBlock::BlockQuote(spans) => {
            resolve(scheme, ThemeToken::FgSecondary, used);
            format!("[md:quote] {}", spans_to_plain_text(spans))
        }
        MarkdownBlock::CodeBlock { language, content } => {
            resolve(scheme, ThemeToken::BgSurface, used);
            let lang = language.as_deref().unwrap_or("plain");
            format!("[md:code:{lang}] {content}")
        }
        MarkdownBlock::Rule => "[md:hr]".into(),
    }
}

fn render_spec_snapshot(
    spec: &UiCardSpec,
    card_id: &str,
    disclosure: &DisclosureState,
    scheme: &Colourscheme,
    used: &mut BTreeSet<ThemeToken>,
) -> String {
    match spec {
        UiCardSpec::NativeDialog(dialog) => match dialog {
            NativeDialogSpec::Confirm { title, message } => {
                format!("confirm({title}: {message})")
            }
            NativeDialogSpec::Select { title, options } => {
                let labels: Vec<&str> = options.iter().map(|o| o.label.as_str()).collect();
                format!("select({title}: [{}])", labels.join(", "))
            }
            NativeDialogSpec::Input { title, .. } => format!("input({title})"),
            NativeDialogSpec::Editor { title, .. } => format!("editor({title})"),
        },
        UiCardSpec::Declarative { title, root, .. } => {
            let prefix = title
                .as_deref()
                .map(|t| format!("{t} => "))
                .unwrap_or_default();
            format!(
                "{prefix}{}",
                render_node_snapshot(root, card_id, "0", disclosure, scheme, used)
            )
        }
        UiCardSpec::DismissPanel { panel_id } => format!("dismiss({})", panel_id.0),
    }
}

fn render_node_snapshot(
    node: &UiNode,
    card_id: &str,
    path: &str,
    disclosure: &DisclosureState,
    scheme: &Colourscheme,
    used: &mut BTreeSet<ThemeToken>,
) -> String {
    match node {
        UiNode::Stack { children, .. } => {
            let rendered: Vec<String> = children
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    render_node_snapshot(
                        c,
                        card_id,
                        &format!("{path}.{i}"),
                        disclosure,
                        scheme,
                        used,
                    )
                })
                .collect();
            format!("stack[{}]", rendered.join("; "))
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
            resolve(scheme, token, used);
            format!("text({content})")
        }
        UiNode::Badge { label, tone } => {
            resolve(scheme, *tone, used);
            format!("badge({label})")
        }
        UiNode::Collapsible {
            summary,
            default_open,
            children,
        } => {
            let key = format!("{card_id}:{path}");
            let open = disclosure.is_collapsible_open(&key, *default_open);
            if open {
                let rendered: Vec<String> = children
                    .iter()
                    .enumerate()
                    .map(|(i, c)| {
                        render_node_snapshot(
                            c,
                            card_id,
                            &format!("{path}.{i}"),
                            disclosure,
                            scheme,
                            used,
                        )
                    })
                    .collect();
                format!("collapsible:open({summary} -> [{}])", rendered.join("; "))
            } else {
                format!("collapsible:closed({summary})")
            }
        }
        UiNode::KeyValue { rows } => {
            for r in rows {
                if let Some(tone) = r.tone {
                    resolve(scheme, tone, used);
                }
            }
            let pairs: Vec<String> = rows
                .iter()
                .map(|r| format!("{}={}", r.key, r.value))
                .collect();
            format!("kv({})", pairs.join(", "))
        }
        UiNode::Table { headers, rows } => {
            format!("table({} cols, {} rows)", headers.len(), rows.len())
        }
        UiNode::Code { language, content } => {
            resolve(scheme, ThemeToken::BgSurface, used);
            format!(
                "code({}: {} bytes)",
                language.as_deref().unwrap_or("plain"),
                content.len()
            )
        }
        UiNode::Diff { path, unified_diff } => {
            resolve(scheme, ThemeToken::DiffAddBg, used);
            resolve(scheme, ThemeToken::DiffAddFg, used);
            resolve(scheme, ThemeToken::DiffRemoveBg, used);
            resolve(scheme, ThemeToken::DiffRemoveFg, used);
            format!(
                "diff({}: {} lines)",
                path.as_deref().unwrap_or("patch"),
                unified_diff.lines().count()
            )
        }
        UiNode::Progress { label, fraction } => {
            resolve(scheme, ThemeToken::AccentPrimary, used);
            format!(
                "progress({}: {:?})",
                label.as_deref().unwrap_or(""),
                fraction
            )
        }
        UiNode::Button {
            action_id,
            label,
            tone,
            ..
        } => {
            let token = match tone {
                ButtonTone::Primary => ThemeToken::AccentPrimary,
                ButtonTone::Secondary => ThemeToken::BgElevated,
                ButtonTone::Danger => ThemeToken::StatusError,
            };
            resolve(scheme, token, used);
            format!("button({label}#{action_id})")
        }
        UiNode::TextInput { field_id, .. } => {
            resolve(scheme, ThemeToken::BgInput, used);
            format!("text_input({field_id})")
        }
        UiNode::Select {
            field_id, options, ..
        } => {
            resolve(scheme, ThemeToken::BgInput, used);
            format!("select({field_id}: {} opts)", options.len())
        }
        UiNode::Toggle {
            field_id,
            label,
            checked,
        } => {
            resolve(scheme, ThemeToken::AccentPrimary, used);
            format!("toggle({field_id}:{label}={checked})")
        }
    }
}
