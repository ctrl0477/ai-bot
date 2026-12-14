use std::sync::Arc;

use ai_bot_protocol::{
    ArtifactId, CutoffReason, DeltaKind, EpochId, MessageRole, ModelConfig, SessionId, TokenUsage,
    ToolCallId, TurnId, TurnOutcome, UiActionPayload, UiCardId, UiCardSpec, UiSurface,
};
use async_trait::async_trait;
use thiserror::Error;
use tokio::sync::mpsc;

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("failed to spawn agent runtime: {0}")]
    SpawnFailed(String),
    #[error("agent runtime channel closed")]
    Closed,
}

#[derive(Clone, Debug)]
pub struct AgentSpawnSpec {
    pub session_id: SessionId,
    pub cwd: Option<String>,
    pub model: Option<ModelConfig>,
    pub epoch_id: EpochId,
    /// Monotonic generation incremented only on hard manual Fresh Cutoffs (not Pi compaction)
    /// so Pi resumes compacted session JSONL files cleanly across idle hibernation.
    pub context_gen: u64,
}

#[derive(Clone, Debug)]
pub enum AgentInput {
    StartTurn {
        turn_id: TurnId,
        epoch_id: EpochId,
        prompt: String,
        attachments: Vec<ArtifactId>,
    },
    AbortTurn {
        turn_id: TurnId,
    },
    SetModel {
        model: ModelConfig,
    },
    ResetEpoch {
        new_epoch: EpochId,
    },
    Compact {
        instructions: Option<String>,
    },
    ResolveUiAction {
        card_id: UiCardId,
        action: UiActionPayload,
    },
    Shutdown,
}

#[derive(Clone, Debug)]
pub enum AgentOutput {
    Delta {
        turn_id: TurnId,
        kind: DeltaKind,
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
        /// Optional bulky `(mime, content)` saved as an `Artifact` for lazy progressive disclosure.
        full_output: Option<(String, String)>,
    },
    MessageCompleted {
        turn_id: TurnId,
        role: MessageRole,
        content: String,
        thinking: Option<String>,
        usage: TokenUsage,
    },
    UiCardRequested {
        turn_id: Option<TurnId>,
        card_id: UiCardId,
        surface: UiSurface,
        spec: UiCardSpec,
        blocking: bool,
    },
    TurnFinished {
        turn_id: TurnId,
        outcome: TurnOutcome,
        error: Option<String>,
        total_usage: TokenUsage,
    },
    CompactionStarted {
        reason: CutoffReason,
    },
    CompactionCompleted {
        reason: CutoffReason,
        summary: String,
        tokens_before: Option<u64>,
        tokens_after: Option<u64>,
        usage: TokenUsage,
    },
    CompactionFailed {
        reason: CutoffReason,
        error: String,
    },
}

pub struct AgentChannel {
    pub input: mpsc::Sender<AgentInput>,
    pub output: mpsc::Receiver<AgentOutput>,
}

/// External-process seam isolating `SessionEngine` from Pi RPC sidecars.
///
/// Two real adapters sit at this seam:
/// - `PiRpcAdapter` (M2: Node.js LTS `pi --mode rpc` over strict `\n`-delimited JSONL)
/// - `FakeAgentAdapter` (deterministic scripted behavior for tests and M1 verification)
#[async_trait]
pub trait AgentRuntime: Send + Sync {
    async fn spawn(&self, spec: AgentSpawnSpec) -> Result<AgentChannel, RuntimeError>;
}

/// Scripted handler invoked by `FakeAgentAdapter` when a Turn or UI action arrives.
pub type FakeTurnHandler = Arc<
    dyn Fn(
            AgentSpawnSpec,
            mpsc::Receiver<AgentInput>,
            mpsc::Sender<AgentOutput>,
        ) -> tokio::task::JoinHandle<()>
        + Send
        + Sync,
>;

/// Deterministic test adapter for `AgentRuntime`.
pub struct FakeAgentAdapter {
    handler: FakeTurnHandler,
}

impl FakeAgentAdapter {
    /// Creates a `FakeAgentAdapter` backed by a custom async driver per spawned Session.
    pub fn with_handler(handler: FakeTurnHandler) -> Self {
        Self { handler }
    }

    /// Default echo adapter: streams two word Deltas, commits `MessageCompleted`, and finishes.
    pub fn echo() -> Self {
        Self::with_handler(Arc::new(|_spec, mut rx, tx| {
            tokio::spawn(async move {
                while let Some(input) = rx.recv().await {
                    match input {
                        AgentInput::StartTurn {
                            turn_id, prompt, ..
                        } => {
                            let part1 = "Echo: ".to_owned();
                            let part2 = prompt.clone();
                            let _ = tx
                                .send(AgentOutput::Delta {
                                    turn_id: turn_id.clone(),
                                    kind: DeltaKind::Text {
                                        chunk: part1.clone(),
                                    },
                                })
                                .await;
                            let _ = tx
                                .send(AgentOutput::Delta {
                                    turn_id: turn_id.clone(),
                                    kind: DeltaKind::Text {
                                        chunk: part2.clone(),
                                    },
                                })
                                .await;
                            let full = format!("{part1}{part2}");
                            let _ = tx
                                .send(AgentOutput::MessageCompleted {
                                    turn_id: turn_id.clone(),
                                    role: MessageRole::Assistant,
                                    content: full,
                                    thinking: None,
                                    usage: TokenUsage {
                                        input_tokens: 10,
                                        output_tokens: 5,
                                        cache_read_tokens: 0,
                                        cache_write_tokens: 0,
                                    },
                                })
                                .await;
                            let _ = tx
                                .send(AgentOutput::TurnFinished {
                                    turn_id,
                                    outcome: TurnOutcome::Completed,
                                    error: None,
                                    total_usage: TokenUsage {
                                        input_tokens: 10,
                                        output_tokens: 5,
                                        cache_read_tokens: 0,
                                        cache_write_tokens: 0,
                                    },
                                })
                                .await;
                        }
                        AgentInput::AbortTurn { turn_id } => {
                            let _ = tx
                                .send(AgentOutput::TurnFinished {
                                    turn_id,
                                    outcome: TurnOutcome::Aborted,
                                    error: None,
                                    total_usage: TokenUsage::default(),
                                })
                                .await;
                        }
                        AgentInput::Compact { instructions } => {
                            let _ = tx
                                .send(AgentOutput::CompactionStarted {
                                    reason: CutoffReason::CompactionManual,
                                })
                                .await;
                            let summary = match instructions {
                                Some(inst) if !inst.trim().is_empty() => {
                                    format!("## Goal\nCompacted context ({})", inst.trim())
                                }
                                _ => "## Goal\nCompacted prior turns into a fresh Epoch summary."
                                    .into(),
                            };
                            let _ = tx
                                .send(AgentOutput::CompactionCompleted {
                                    reason: CutoffReason::CompactionManual,
                                    summary,
                                    tokens_before: Some(12_000),
                                    tokens_after: Some(2_400),
                                    usage: TokenUsage {
                                        input_tokens: 1_200,
                                        output_tokens: 240,
                                        cache_read_tokens: 0,
                                        cache_write_tokens: 0,
                                    },
                                })
                                .await;
                        }
                        AgentInput::SetModel { .. }
                        | AgentInput::ResetEpoch { .. }
                        | AgentInput::ResolveUiAction { .. } => {}
                        AgentInput::Shutdown => break,
                    }
                }
            })
        }))
    }
}

#[async_trait]
impl AgentRuntime for FakeAgentAdapter {
    async fn spawn(&self, spec: AgentSpawnSpec) -> Result<AgentChannel, RuntimeError> {
        let (in_tx, in_rx) = mpsc::channel(64);
        let (out_tx, out_rx) = mpsc::channel(128);
        let _handle = (self.handler)(spec, in_rx, out_tx);
        Ok(AgentChannel {
            input: in_tx,
            output: out_rx,
        })
    }
}
