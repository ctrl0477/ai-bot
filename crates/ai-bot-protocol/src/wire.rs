use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use ts_rs::TS;

use crate::{
    ArtifactId, CommandId, EpochId, PanelId, Seq, SessionId, ToolCallId, TriggerId, TurnId,
    UiActionPayload, UiCardId, UiCardSpec, UiSurface,
};

/// Originator of a Command or Milestone resolution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "actor", rename_all = "snake_case")]
#[ts(export)]
pub enum Actor {
    User {
        client_id: String,
    },
    Trigger {
        trigger_id: TriggerId,
        label: String,
    },
    System,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum ThinkingLevel {
    Off,
    Minimal,
    Low,
    #[default]
    Medium,
    High,
    Xhigh,
    Max,
}

impl ThinkingLevel {
    /// Returns the exact lowercase token expected by Pi RPC `set_thinking_level` / `--thinking`.
    pub const fn as_pi_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }
}

/// Kind of provider credential stored in the daemon's restricted secrets store.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum ProviderSecretKind {
    ApiKey,
    OAuth,
}

/// Non-secret summary returned by `ReadQuery::ListSecretProviders` (raw keys never leave the daemon).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SecretProviderSummary {
    pub provider: String,
    pub kind: ProviderSecretKind,
}

/// Write-only credential payload accepted by `Command::ConfigureSecret`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "credential", rename_all = "snake_case")]
#[ts(export)]
pub enum SecretCredential {
    ApiKey {
        key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env: Option<BTreeMap<String, String>>,
    },
    OAuth {
        access: String,
        refresh: String,
        expires: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        extra: Option<serde_json::Value>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ModelConfig {
    pub provider: String,
    pub model_id: String,
    pub thinking: ThinkingLevel,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SessionMeta {
    pub id: SessionId,
    pub name: String,
    pub is_home: bool,
    pub cwd: Option<String>,
    pub model: Option<ModelConfig>,
    pub active_epoch: EpochId,
    pub latest_seq: Seq,
    pub active_turn: Option<TurnId>,
    pub archived: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SessionPatch {
    pub name: Option<String>,
    pub cwd: Option<Option<String>>,
    pub model: Option<Option<ModelConfig>>,
    pub archived: Option<bool>,
}

/// Idempotent Command submitted to `SessionEngine` / `DaemonTransport`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct CommandEnvelope {
    pub id: CommandId,
    pub actor: Actor,
    pub command: Command,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(export)]
pub enum Command {
    CreateSession {
        name: String,
        cwd: Option<String>,
        model: Option<ModelConfig>,
    },
    UpdateSession {
        session_id: SessionId,
        patch: SessionPatch,
    },
    SubmitTurn {
        session_id: SessionId,
        text: String,
        attachments: Vec<ArtifactId>,
    },
    AbortTurn {
        session_id: SessionId,
        turn_id: TurnId,
    },
    PlaceCutoff {
        session_id: SessionId,
        label: Option<String>,
    },
    /// Triggers Pi context compaction for the Session, advancing the Epoch on completion.
    CompactSession {
        session_id: SessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instructions: Option<String>,
    },
    ResolveUiAction {
        session_id: SessionId,
        card_id: UiCardId,
        action: UiActionPayload,
    },
    DismissPanel {
        session_id: SessionId,
        panel_id: PanelId,
    },
    /// Write-only command to persist a provider API key or OAuth credential in the daemon's
    /// restricted secrets store. Never echoed in Milestones or query results.
    ConfigureSecret {
        provider: String,
        credential: SecretCredential,
    },
    /// Removes a provider credential from the daemon's restricted secrets store.
    RemoveSecret { provider: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct CommandAck {
    pub command_id: CommandId,
    pub session_id: SessionId,
    pub commit_seq: Seq,
    pub effect: CommandEffect,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "effect", rename_all = "snake_case")]
#[ts(export)]
pub enum CommandEffect {
    SessionCreated,
    SessionUpdated,
    TurnStarted { turn_id: TurnId, epoch_id: EpochId },
    TurnAborted,
    CutoffPlaced { epoch_id: EpochId },
    CompactionTriggered,
    UiActionResolved,
    PanelDismissed,
    SecretConfigured { provider: String },
    SecretRemoved { provider: String },
}

/// Read-only queries separated from state-mutating Commands.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "query", rename_all = "snake_case")]
#[ts(export)]
pub enum ReadQuery {
    ListSessions,
    HistoryPage {
        session_id: SessionId,
        before_seq: Seq,
        limit: u16,
    },
    Artifact {
        id: ArtifactId,
    },
    DaemonHealth,
    /// Lists configured provider names & credential kinds (never returns secret material).
    ListSecretProviders,
    /// Returns bounded `memory/core.md` content, ceiling stats, and topic index.
    MemoryOverview,
    /// Lazily reads a single Markdown topic file (`memory/topics/<slug>.md`).
    MemoryTopic {
        slug: String,
    },
}

/// Hard ceilings enforced on the two-tier Markdown Memory files (ADR-0005).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct MemoryBounds {
    pub max_core_lines: u32,
    pub max_core_bytes: u64,
    pub max_topic_bytes: u64,
    pub max_topics: u32,
}

impl Default for MemoryBounds {
    fn default() -> Self {
        Self {
            max_core_lines: 120,
            max_core_bytes: 8_192,
            max_topic_bytes: 32_768,
            max_topics: 64,
        }
    }
}

/// Compact metadata for one on-demand topic file (`memory/topics/<slug>.md`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct MemoryTopicSummary {
    pub slug: String,
    pub title: String,
    pub lines: u32,
    pub bytes: u64,
}

/// Overview of tiered Markdown Memory returned by `ReadQuery::MemoryOverview`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct MemoryOverview {
    pub core_content: String,
    pub core_lines: u32,
    pub core_bytes: u64,
    pub bounds: MemoryBounds,
    pub topics: Vec<MemoryTopicSummary>,
}

/// Full content of one topic file returned by `ReadQuery::MemoryTopic`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct MemoryTopicContent {
    pub slug: String,
    pub title: String,
    pub content: String,
    pub lines: u32,
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "result", rename_all = "snake_case")]
#[ts(export)]
pub enum ReadResult {
    Sessions {
        sessions: Vec<SessionMeta>,
    },
    HistoryPage {
        milestones: Vec<MilestoneRecord>,
        has_more: bool,
    },
    Artifact {
        id: ArtifactId,
        mime: String,
        content: String,
    },
    DaemonHealth {
        awake_runtimes: u32,
        session_count: u32,
    },
    SecretProviders {
        providers: Vec<SecretProviderSummary>,
    },
    MemoryOverview {
        overview: MemoryOverview,
    },
    MemoryTopic {
        topic: MemoryTopicContent,
    },
}

/// Attach cursor for a Session stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "cursor", rename_all = "snake_case")]
#[ts(export)]
pub enum StreamCursor {
    /// Exact reconnect catch-up for all durable Milestones strictly after `seq`.
    After { seq: Seq },
    /// Cold-start attach: returns at most `limit` newest Milestones plus open UI surfaces.
    Tail { limit: u16 },
}

/// Subscription scope passed to `SessionEngine::attach` / `DaemonTransport::attach`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "scope", rename_all = "snake_case")]
#[ts(export)]
pub enum AttachScope {
    Workspace,
    Session {
        session_id: SessionId,
        cursor: StreamCursor,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum MessageRole {
    User,
    Assistant,
    System,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum TurnOutcome {
    Completed,
    Aborted,
    Failed,
}

/// Cause of an `EpochCutoff` Milestone (manual blank reset vs Pi context compaction).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum CutoffReason {
    #[default]
    Manual,
    CompactionManual,
    CompactionThreshold,
    CompactionOverflow,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
}

impl TokenUsage {
    /// Total input-side tokens seen by the provider (uncached + cache read + cache write).
    pub const fn total_input(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens)
    }

    /// Accumulates another `TokenUsage` into `self`.
    pub fn add_assign(&mut self, other: TokenUsage) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(other.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(other.cache_write_tokens);
    }
}

/// Durable semantic Milestone committed to SQLite WAL before live fan-out.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct MilestoneRecord {
    pub session_id: SessionId,
    pub seq: Seq,
    pub epoch_id: EpochId,
    pub timestamp_ms: i64,
    pub kind: MilestoneKind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[ts(export)]
pub enum MilestoneKind {
    TurnStarted {
        turn_id: TurnId,
        actor: Actor,
        prompt: String,
        attachments: Vec<ArtifactId>,
    },
    MessageCompleted {
        turn_id: TurnId,
        role: MessageRole,
        content: String,
        thinking: Option<String>,
        usage: TokenUsage,
    },
    ToolStarted {
        turn_id: TurnId,
        tool_call_id: ToolCallId,
        tool_name: String,
        args_summary: String,
    },
    ToolCompleted {
        turn_id: TurnId,
        tool_call_id: ToolCallId,
        ok: bool,
        output_summary: String,
        details_ref: Option<ArtifactId>,
    },
    EpochCutoff {
        new_epoch: EpochId,
        previous_epoch: EpochId,
        label: Option<String>,
        #[serde(default)]
        reason: CutoffReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_before: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_after: Option<u64>,
    },
    UiCardEmitted {
        turn_id: Option<TurnId>,
        card_id: UiCardId,
        surface: UiSurface,
        spec: UiCardSpec,
        blocking: bool,
    },
    UiActionResolved {
        card_id: UiCardId,
        action: UiActionPayload,
        resolved_by: Actor,
    },
    TurnFinished {
        turn_id: TurnId,
        outcome: TurnOutcome,
        error: Option<String>,
        total_usage: TokenUsage,
    },
    SessionUpdated {
        meta: SessionMeta,
    },
}

/// Ephemeral high-frequency streaming chunk for an in-flight Turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct DeltaEvent {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    /// Strictly monotonic per TurnId (starts at 1).
    pub delta_seq: u64,
    pub kind: DeltaKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "delta", rename_all = "snake_case")]
#[ts(export)]
pub enum DeltaKind {
    Text {
        chunk: String,
    },
    Thinking {
        chunk: String,
    },
    ToolOutput {
        tool_call_id: ToolCallId,
        chunk: String,
    },
}

/// In-flight Turn buffer sent during reconnect catch-up so no streamed tokens are lost or duplicated.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ActiveTurnCatchUp {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub epoch_id: EpochId,
    pub started_seq: Seq,
    pub last_delta_seq: u64,
    pub text: String,
    pub thinking: String,
    pub tool_outputs: Vec<(ToolCallId, String)>,
}

/// Ordered wire frame emitted by `SessionEngine::attach` and `DaemonTransport::attach`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "frame", rename_all = "snake_case")]
#[ts(export)]
pub enum StreamFrame {
    WorkspaceSnapshot {
        sessions: Vec<SessionMeta>,
    },
    ReplayBatch {
        session_id: SessionId,
        milestones: Vec<MilestoneRecord>,
        /// Open Contextual Panels & unresolved UI Cards even when older than `Tail { limit }`.
        active_ui: Vec<MilestoneRecord>,
        has_more_before: bool,
        watermark_seq: Seq,
    },
    ActiveTurnCatchUp(ActiveTurnCatchUp),
    CaughtUp {
        watermark_seq: Seq,
    },
    Milestone(MilestoneRecord),
    Delta(DeltaEvent),
}

/// Canonical domain & wire errors crossing the client-daemon seam.
#[derive(Clone, Debug, PartialEq, Eq, Error, Serialize, Deserialize, TS)]
#[serde(tag = "code", rename_all = "snake_case")]
#[ts(export)]
pub enum ProtocolError {
    #[error("session not found: {session_id:?}")]
    SessionNotFound { session_id: SessionId },
    #[error("home stream is immutable and cannot be archived")]
    HomeStreamProtected,
    #[error("turn {turn_id:?} is already active in this session")]
    TurnInProgress { turn_id: TurnId },
    #[error("turn not active: {turn_id:?}")]
    TurnNotActive { turn_id: TurnId },
    #[error("ui card not found: {card_id:?}")]
    UiCardNotFound { card_id: UiCardId },
    #[error("ui card already resolved: {card_id:?}")]
    UiCardAlreadyResolved { card_id: UiCardId },
    #[error("artifact not found: {id:?}")]
    ArtifactNotFound { id: ArtifactId },
    #[error("memory topic not found: {slug}")]
    MemoryTopicNotFound { slug: String },
    #[error("invalid command: {reason}")]
    InvalidCommand { reason: String },
    #[error("unauthorized")]
    Unauthorized,
    #[error("agent runtime unavailable: {reason}")]
    RuntimeUnavailable { reason: String },
    #[error("internal daemon error: {reason}")]
    Internal { reason: String },
}
