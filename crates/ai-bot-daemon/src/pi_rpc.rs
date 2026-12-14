use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use ai_bot_protocol::{
    CutoffReason, DeltaKind, EpochId, MemoryBounds, MessageRole, NativeDialogSpec, PanelId,
    SelectOption, SessionId, StackDirection, TextRole, ThemeToken, TokenUsage, ToolCallId, TurnId,
    TurnOutcome, UiActionPayload, UiCardId, UiCardSpec, UiNode, UiSurface,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::runtime::{
    AgentChannel, AgentInput, AgentOutput, AgentRuntime, AgentSpawnSpec, RuntimeError,
};
use crate::secrets::SecretsStore;

const DEFAULT_ARTIFACT_THRESHOLD_BYTES: usize = 2048;
const DEFAULT_SHUTDOWN_GRACE: Duration = Duration::from_secs(3);

/// Configuration for `PiRpcAdapter`, spawning one supervised `pi --mode rpc` sidecar
/// per active Session on Node.js LTS.
#[derive(Clone, Debug)]
pub struct PiRpcConfig {
    /// Executable to launch (e.g., `pi` or `node` when paired with `prefix_args`).
    pub program: PathBuf,
    /// Arguments prepended before `--mode rpc` (e.g., a script path in tests).
    pub prefix_args: Vec<String>,
    /// Extra CLI arguments appended after standard Pi RPC flags (e.g., `--no-approve`).
    pub extra_args: Vec<String>,
    /// Root directory storing per-Session Pi JSONL session files.
    pub sessions_dir: PathBuf,
    /// Optional directory for two-tier Markdown Memory (`core.md` + `topics/*.md`).
    pub memory_dir: Option<PathBuf>,
    /// Hard ceilings passed to the built-in `ai-bot-context-memory` Pi extension.
    pub memory_bounds: MemoryBounds,
    /// Built-in Pi extension paths loaded via `--extension <path>` on spawn.
    pub builtin_extensions: Vec<PathBuf>,
    /// Restricted secrets store providing `--agent-dir` and subprocess env sanitization.
    pub secrets: SecretsStore,
    /// Maximum time to wait after closing stdin before force-killing a sidecar.
    pub shutdown_grace: Duration,
    /// Tool outputs larger than this byte threshold are stored out-of-band as lazy `Artifact`s.
    pub artifact_threshold_bytes: usize,
    /// Sets `PI_OFFLINE=1` when `true` to disable startup catalog/version network calls.
    pub offline: bool,
}

impl PiRpcConfig {
    /// Creates a production `PiRpcConfig` using auto-discovered `pi` binary and daemon directories.
    pub fn new(sessions_dir: impl Into<PathBuf>, secrets: SecretsStore) -> Self {
        let sessions_dir = sessions_dir.into();
        let memory_dir = sessions_dir
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.join("memory"));
        let builtin_extensions = discover_context_memory_extension().into_iter().collect();
        Self {
            program: discover_pi_binary(),
            prefix_args: Vec::new(),
            extra_args: vec!["--no-approve".into()],
            sessions_dir,
            memory_dir,
            memory_bounds: MemoryBounds::default(),
            builtin_extensions,
            secrets,
            shutdown_grace: DEFAULT_SHUTDOWN_GRACE,
            artifact_threshold_bytes: DEFAULT_ARTIFACT_THRESHOLD_BYTES,
            offline: false,
        }
    }

    pub fn with_memory_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.memory_dir = Some(dir.into());
        self
    }

    pub fn with_memory_bounds(mut self, bounds: MemoryBounds) -> Self {
        self.memory_bounds = bounds;
        self
    }

    pub fn with_builtin_extensions(mut self, extensions: Vec<PathBuf>) -> Self {
        self.builtin_extensions = extensions;
        self
    }
}

/// Discovers the built-in `ai-bot-context-memory` Pi extension via `AI_BOT_CONTEXT_EXTENSION`
/// or standard relative workspace/install locations.
pub fn discover_context_memory_extension() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("AI_BOT_CONTEXT_EXTENSION") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            if path.exists() {
                return Some(path);
            }
        }
    }

    let relative = Path::new("packages/pi-bridge/src/extensions/context-memory.ts");
    if let Ok(cwd) = std::env::current_dir() {
        let candidate = cwd.join(relative);
        if candidate.exists() {
            return Some(candidate);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().skip(1).take(5) {
            let candidate = ancestor.join(relative);
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }
    let manifest_candidate = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(relative);
    if manifest_candidate.exists() {
        return Some(manifest_candidate);
    }
    None
}

/// Discovers the `pi` executable via `AI_BOT_PI_BIN`, standard install locations, or `PATH`.
pub fn discover_pi_binary() -> PathBuf {
    if let Ok(explicit) = std::env::var("AI_BOT_PI_BIN") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }

    let mut candidates = vec![
        PathBuf::from("/opt/homebrew/bin/pi"),
        PathBuf::from("/usr/local/bin/pi"),
    ];
    if let Ok(home) = std::env::var("HOME") {
        candidates.push(PathBuf::from(home).join(".pi/agent/bin/pi"));
    }
    for candidate in candidates {
        if candidate.exists() {
            return candidate;
        }
    }

    PathBuf::from("pi")
}

/// Formats a deterministic, Pi-valid `--session-id` for `(session_id, epoch_id)`.
///
/// Pi requires session IDs to start and end with an ASCII alphanumeric character and contain
/// only `[A-Za-z0-9._-]`.
pub fn format_epoch_session_id(session_id: &SessionId, epoch_id: EpochId) -> String {
    let base = sanitize_id_segment(&session_id.0);
    format!("{base}-e{}", epoch_id.0)
}

fn sanitize_id_segment(raw: &str) -> String {
    let mut sanitized: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    if sanitized.is_empty() || !sanitized.as_bytes()[0].is_ascii_alphanumeric() {
        sanitized.insert(0, 's');
    }
    sanitized
}

/// Production adapter at the `AgentRuntime` seam speaking strict `\n`-delimited JSONL
/// to a supervised per-Session `pi --mode rpc` subprocess.
#[derive(Clone, Debug)]
pub struct PiRpcAdapter {
    config: PiRpcConfig,
}

impl PiRpcAdapter {
    pub fn new(config: PiRpcConfig) -> Self {
        Self { config }
    }
}

#[async_trait]
impl AgentRuntime for PiRpcAdapter {
    async fn spawn(&self, spec: AgentSpawnSpec) -> Result<AgentChannel, RuntimeError> {
        let session_slug = sanitize_id_segment(&spec.session_id.0);
        let session_dir = self.config.sessions_dir.join(&session_slug);
        std::fs::create_dir_all(&session_dir)
            .map_err(|err| RuntimeError::SpawnFailed(format!("create session dir: {err}")))?;

        let pi_session_id =
            format_epoch_session_id(&spec.session_id, EpochId(spec.context_gen.max(1)));

        let mut cmd = Command::new(&self.config.program);
        cmd.args(&self.config.prefix_args);
        cmd.args(["--mode", "rpc"]);
        cmd.arg("--agent-dir").arg(self.config.secrets.agent_dir());
        cmd.arg("--session-dir").arg(&session_dir);
        cmd.arg("--session-id").arg(&pi_session_id);

        if let Some(model) = &spec.model {
            cmd.arg("--provider").arg(&model.provider);
            cmd.arg("--model").arg(&model.model_id);
            cmd.arg("--thinking").arg(model.thinking.as_pi_str());
        }

        for ext_path in &self.config.builtin_extensions {
            if ext_path.exists() {
                cmd.arg("--extension").arg(ext_path);
            }
        }

        cmd.args(&self.config.extra_args);

        if let Some(cwd) = &spec.cwd {
            cmd.current_dir(Path::new(cwd));
        }

        // Security boundary: strip all provider API keys and daemon tokens from child env.
        self.config.secrets.scrub_command_env(&mut cmd);
        cmd.env("AI_BOT_SESSION_ID", &spec.session_id.0);
        if let Some(memory_dir) = &self.config.memory_dir {
            cmd.env("AI_BOT_MEMORY_DIR", memory_dir);
        }
        cmd.env(
            "AI_BOT_CORE_MEMORY_MAX_LINES",
            self.config.memory_bounds.max_core_lines.to_string(),
        );
        cmd.env(
            "AI_BOT_CORE_MEMORY_MAX_BYTES",
            self.config.memory_bounds.max_core_bytes.to_string(),
        );
        cmd.env(
            "AI_BOT_TOPIC_MEMORY_MAX_BYTES",
            self.config.memory_bounds.max_topic_bytes.to_string(),
        );
        cmd.env(
            "AI_BOT_MAX_MEMORY_TOPICS",
            self.config.memory_bounds.max_topics.to_string(),
        );
        if self.config.offline {
            cmd.env("PI_OFFLINE", "1");
        }

        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|err| {
            RuntimeError::SpawnFailed(format!(
                "spawn `{}` failed: {err}",
                self.config.program.display()
            ))
        })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| RuntimeError::SpawnFailed("child stdin not piped".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| RuntimeError::SpawnFailed("child stdout not piped".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| RuntimeError::SpawnFailed("child stderr not piped".into()))?;

        let (in_tx, in_rx) = mpsc::channel(64);
        let (out_tx, out_rx) = mpsc::channel(256);

        // Drain stderr continuously so diagnostics never stall Pi's pipe buffer.
        let session_id_for_err = spec.session_id.0.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            let mut buf = Vec::with_capacity(512);
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let line = String::from_utf8_lossy(&buf);
                        let trimmed = line.trim_end_matches(['\r', '\n']);
                        if !trimmed.is_empty() {
                            debug!(session_id = %session_id_for_err, "pi stderr: {trimmed}");
                        }
                    }
                }
            }
        });

        // Strict LF (`\n`) byte framing reader — never splits on Unicode U+2028/U+2029.
        let (stdout_tx, stdout_rx) = mpsc::channel::<Vec<u8>>(256);
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut buf = Vec::with_capacity(4096);
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf).await {
                    Ok(0) => break,
                    Ok(_) => {
                        if buf.last() == Some(&b'\n') {
                            buf.pop();
                        }
                        if buf.last() == Some(&b'\r') {
                            buf.pop();
                        }
                        if buf.is_empty() {
                            continue;
                        }
                        if stdout_tx.send(buf.clone()).await.is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        warn!("pi stdout read error: {err}");
                        break;
                    }
                }
            }
        });

        let supervisor = PiSupervisor {
            session_id: spec.session_id.0.clone(),
            child,
            stdin: Some(stdin),
            in_rx,
            stdout_rx,
            out_tx,
            shutdown_grace: self.config.shutdown_grace,
            artifact_threshold_bytes: self.config.artifact_threshold_bytes,
        };

        tokio::spawn(async move {
            supervisor.run().await;
        });

        Ok(AgentChannel {
            input: in_tx,
            output: out_rx,
        })
    }
}

struct ActivePiTurn {
    turn_id: TurnId,
    prompt_req_id: String,
    total_usage: TokenUsage,
    last_stop_reason: Option<String>,
    last_error: Option<String>,
    tool_partial_text: HashMap<ToolCallId, String>,
}

impl ActivePiTurn {
    fn new(turn_id: TurnId, prompt_req_id: String) -> Self {
        Self {
            turn_id,
            prompt_req_id,
            total_usage: TokenUsage::default(),
            last_stop_reason: None,
            last_error: None,
            tool_partial_text: HashMap::new(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum PendingDialogKind {
    Confirm,
    Select,
    Input,
    Editor,
}

struct PiSupervisor {
    session_id: String,
    child: Child,
    stdin: Option<ChildStdin>,
    in_rx: mpsc::Receiver<AgentInput>,
    stdout_rx: mpsc::Receiver<Vec<u8>>,
    out_tx: mpsc::Sender<AgentOutput>,
    shutdown_grace: Duration,
    artifact_threshold_bytes: usize,
}

impl PiSupervisor {
    async fn run(mut self) {
        let mut next_req_id: u64 = 0;
        let mut active_turn: Option<ActivePiTurn> = None;
        let mut pending_compact: Option<PendingCompact> = None;
        let mut pending_dialogs: HashMap<UiCardId, PendingDialogKind> = HashMap::new();

        let mut alloc_req_id = || -> String {
            next_req_id += 1;
            format!("req-{next_req_id}")
        };

        loop {
            tokio::select! {
                maybe_input = self.in_rx.recv() => {
                    let Some(input) = maybe_input else {
                        break;
                    };
                    match input {
                        AgentInput::StartTurn { turn_id, prompt, .. } => {
                            let req_id = alloc_req_id();
                            let payload = json!({
                                "id": req_id,
                                "type": "prompt",
                                "message": prompt,
                            });
                            if let Some(writer) = self.stdin.as_mut() {
                                if let Err(err) = write_jsonl_line(writer, &payload).await {
                                    warn!(session_id = %self.session_id, "failed writing prompt to pi stdin: {err}");
                                    let _ = self.out_tx
                                        .send(AgentOutput::TurnFinished {
                                            turn_id,
                                            outcome: TurnOutcome::Failed,
                                            error: Some(format!("failed writing to pi stdin: {err}")),
                                            total_usage: TokenUsage::default(),
                                        })
                                        .await;
                                    break;
                                }
                                active_turn = Some(ActivePiTurn::new(turn_id, req_id));
                            } else {
                                let _ = self.out_tx
                                    .send(AgentOutput::TurnFinished {
                                        turn_id,
                                        outcome: TurnOutcome::Failed,
                                        error: Some("pi sidecar stdin closed".into()),
                                        total_usage: TokenUsage::default(),
                                    })
                                    .await;
                                break;
                            }
                        }
                        AgentInput::AbortTurn { .. } => {
                            let req_id = alloc_req_id();
                            let payload = json!({
                                "id": req_id,
                                "type": "abort",
                            });
                            if let Some(writer) = self.stdin.as_mut()
                                && let Err(err) = write_jsonl_line(writer, &payload).await
                            {
                                warn!(session_id = %self.session_id, "failed writing abort to pi stdin: {err}");
                            }
                        }
                        AgentInput::SetModel { model } => {
                            if let Some(writer) = self.stdin.as_mut() {
                                let req_model = json!({
                                    "id": alloc_req_id(),
                                    "type": "set_model",
                                    "provider": model.provider,
                                    "modelId": model.model_id,
                                });
                                if let Err(err) = write_jsonl_line(writer, &req_model).await {
                                    warn!(session_id = %self.session_id, "failed writing set_model to pi stdin: {err}");
                                }
                                let req_thinking = json!({
                                    "id": alloc_req_id(),
                                    "type": "set_thinking_level",
                                    "level": model.thinking.as_pi_str(),
                                });
                                if let Err(err) = write_jsonl_line(writer, &req_thinking).await {
                                    warn!(session_id = %self.session_id, "failed writing set_thinking_level to pi stdin: {err}");
                                }
                            }
                        }
                        AgentInput::ResetEpoch { .. } => {
                            let payload = json!({
                                "id": alloc_req_id(),
                                "type": "new_session",
                            });
                            if let Some(writer) = self.stdin.as_mut()
                                && let Err(err) = write_jsonl_line(writer, &payload).await
                            {
                                warn!(session_id = %self.session_id, "failed writing new_session to pi stdin: {err}");
                            }
                        }
                        AgentInput::Compact { instructions } => {
                            let req_id = alloc_req_id();
                            let payload = match instructions
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                Some(custom) => json!({
                                    "id": req_id,
                                    "type": "compact",
                                    "customInstructions": custom,
                                }),
                                None => json!({
                                    "id": req_id,
                                    "type": "compact",
                                }),
                            };
                            if let Some(writer) = self.stdin.as_mut() {
                                if let Err(err) = write_jsonl_line(writer, &payload).await {
                                    warn!(session_id = %self.session_id, "failed writing compact to pi stdin: {err}");
                                    let _ = self
                                        .out_tx
                                        .send(AgentOutput::CompactionFailed {
                                            reason: CutoffReason::CompactionManual,
                                            error: format!("failed writing compact command: {err}"),
                                        })
                                        .await;
                                } else {
                                    pending_compact = Some(PendingCompact {
                                        req_id,
                                        emitted_end: false,
                                    });
                                }
                            } else {
                                let _ = self
                                    .out_tx
                                    .send(AgentOutput::CompactionFailed {
                                        reason: CutoffReason::CompactionManual,
                                        error: "pi sidecar stdin closed".into(),
                                    })
                                    .await;
                            }
                        }
                        AgentInput::ResolveUiAction { card_id, action } => {
                            let dialog_kind = pending_dialogs.remove(&card_id);
                            let payload = encode_extension_ui_response(&card_id, dialog_kind, &action);
                            if let Some(writer) = self.stdin.as_mut()
                                && let Err(err) = write_jsonl_line(writer, &payload).await
                            {
                                warn!(session_id = %self.session_id, "failed writing extension_ui_response: {err}");
                            }
                        }
                        AgentInput::Shutdown => {
                            // Drop stdin so Pi receives EOF and performs orderly shutdown.
                            drop(self.stdin.take());
                            break;
                        }
                    }
                }
                maybe_line = self.stdout_rx.recv() => {
                    let Some(raw_line) = maybe_line else {
                        // Child stdout closed (process exited).
                        break;
                    };
                    let record: Value = match serde_json::from_slice(&raw_line) {
                        Ok(v) => v,
                        Err(err) => {
                            warn!(session_id = %self.session_id, "ignoring malformed JSONL from pi stdout: {err}");
                            continue;
                        }
                    };
                    handle_pi_record(
                        &self.session_id,
                        &record,
                        &mut active_turn,
                        &mut pending_compact,
                        &mut pending_dialogs,
                        &self.out_tx,
                        self.artifact_threshold_bytes,
                    )
                    .await;
                }
            }
        }

        // Ensure stdin is closed so Pi begins orderly shutdown if not already exiting.
        drop(self.stdin.take());

        if tokio::time::timeout(self.shutdown_grace, self.child.wait())
            .await
            .is_err()
        {
            warn!(session_id = %self.session_id, "pi sidecar did not exit within grace period; terminating");
            let _ = self.child.kill().await;
            let _ = self.child.wait().await;
        }
    }
}

async fn write_jsonl_line(stdin: &mut ChildStdin, payload: &Value) -> std::io::Result<()> {
    let mut bytes = serde_json::to_vec(payload)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    bytes.push(b'\n');
    stdin.write_all(&bytes).await?;
    stdin.flush().await
}

fn encode_extension_ui_response(
    card_id: &UiCardId,
    dialog_kind: Option<PendingDialogKind>,
    action: &UiActionPayload,
) -> Value {
    match action {
        UiActionPayload::Dismissed => json!({
            "type": "extension_ui_response",
            "id": card_id.0,
            "cancelled": true,
        }),
        UiActionPayload::Confirm { accepted } => json!({
            "type": "extension_ui_response",
            "id": card_id.0,
            "confirmed": accepted,
        }),
        UiActionPayload::Select { option_id } => json!({
            "type": "extension_ui_response",
            "id": card_id.0,
            "value": option_id,
        }),
        UiActionPayload::Text { value } => match dialog_kind {
            Some(PendingDialogKind::Confirm) => json!({
                "type": "extension_ui_response",
                "id": card_id.0,
                "confirmed": value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("yes"),
            }),
            _ => json!({
                "type": "extension_ui_response",
                "id": card_id.0,
                "value": value,
            }),
        },
        UiActionPayload::CardAction { action_id, data } => json!({
            "type": "extension_ui_response",
            "id": card_id.0,
            "value": { "action_id": action_id, "data": data },
        }),
    }
}

struct PendingCompact {
    req_id: String,
    emitted_end: bool,
}

fn parse_compaction_reason(raw: Option<&str>) -> CutoffReason {
    match raw {
        Some("threshold") => CutoffReason::CompactionThreshold,
        Some("overflow") => CutoffReason::CompactionOverflow,
        _ => CutoffReason::CompactionManual,
    }
}

async fn handle_pi_record(
    session_id: &str,
    record: &Value,
    active_turn: &mut Option<ActivePiTurn>,
    pending_compact: &mut Option<PendingCompact>,
    pending_dialogs: &mut HashMap<UiCardId, PendingDialogKind>,
    out_tx: &mpsc::Sender<AgentOutput>,
    artifact_threshold_bytes: usize,
) {
    let Some(kind) = record.get("type").and_then(Value::as_str) else {
        return;
    };

    match kind {
        "response" => {
            let command = record.get("command").and_then(Value::as_str).unwrap_or("");
            let success = record
                .get("success")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let req_id = record.get("id").and_then(Value::as_str);

            if command == "prompt"
                && let Some(turn) = active_turn.as_ref()
                && req_id == Some(turn.prompt_req_id.as_str())
            {
                if !success {
                    let error = record
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("pi rejected prompt")
                        .to_owned();
                    let finished = active_turn.take().expect("checked above");
                    let _ = out_tx
                        .send(AgentOutput::TurnFinished {
                            turn_id: finished.turn_id,
                            outcome: TurnOutcome::Failed,
                            error: Some(error),
                            total_usage: finished.total_usage,
                        })
                        .await;
                    return;
                }
                let disposition = record
                    .get("data")
                    .and_then(|d| d.get("disposition"))
                    .and_then(Value::as_str);
                if disposition == Some("handled") {
                    let finished = active_turn.take().expect("checked above");
                    let _ = out_tx
                        .send(AgentOutput::TurnFinished {
                            turn_id: finished.turn_id,
                            outcome: TurnOutcome::Completed,
                            error: None,
                            total_usage: finished.total_usage,
                        })
                        .await;
                }
            } else if command == "compact"
                && pending_compact
                    .as_ref()
                    .is_some_and(|p| req_id.is_none() || req_id == Some(p.req_id.as_str()))
            {
                let pending = pending_compact.take().expect("checked above");
                if !pending.emitted_end {
                    if success {
                        let data = record.get("data");
                        let summary = data
                            .and_then(|d| d.get("summary"))
                            .and_then(Value::as_str)
                            .unwrap_or("Context compacted.")
                            .to_owned();
                        let tokens_before = data
                            .and_then(|d| d.get("tokensBefore"))
                            .and_then(Value::as_u64);
                        let tokens_after = data
                            .and_then(|d| d.get("estimatedTokensAfter"))
                            .and_then(Value::as_u64);
                        let usage = parse_usage(data.and_then(|d| d.get("usage")));
                        let _ = out_tx
                            .send(AgentOutput::CompactionCompleted {
                                reason: CutoffReason::CompactionManual,
                                summary,
                                tokens_before,
                                tokens_after,
                                usage,
                            })
                            .await;
                    } else {
                        let error = record
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("compaction failed")
                            .to_owned();
                        let _ = out_tx
                            .send(AgentOutput::CompactionFailed {
                                reason: CutoffReason::CompactionManual,
                                error,
                            })
                            .await;
                    }
                }
            } else if !success {
                let error = record
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown rpc error");
                warn!(%session_id, command, "pi rpc command failed: {error}");
            }
        }
        "message_update" => {
            let Some(turn) = active_turn.as_ref() else {
                return;
            };
            let Some(ev) = record.get("assistantMessageEvent") else {
                return;
            };
            match ev.get("type").and_then(Value::as_str) {
                Some("text_delta") => {
                    if let Some(chunk) = ev.get("delta").and_then(Value::as_str)
                        && !chunk.is_empty()
                    {
                        let _ = out_tx
                            .send(AgentOutput::Delta {
                                turn_id: turn.turn_id.clone(),
                                kind: DeltaKind::Text {
                                    chunk: chunk.to_owned(),
                                },
                            })
                            .await;
                    }
                }
                Some("thinking_delta") => {
                    if let Some(chunk) = ev.get("delta").and_then(Value::as_str)
                        && !chunk.is_empty()
                    {
                        let _ = out_tx
                            .send(AgentOutput::Delta {
                                turn_id: turn.turn_id.clone(),
                                kind: DeltaKind::Thinking {
                                    chunk: chunk.to_owned(),
                                },
                            })
                            .await;
                    }
                }
                _ => {}
            }
        }
        "tool_execution_start" => {
            let Some(turn) = active_turn.as_ref() else {
                return;
            };
            let call_id = record
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned();
            let tool_name = record
                .get("toolName")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_owned();
            let args_summary = summarize_tool_args(&tool_name, record.get("args"));
            let _ = out_tx
                .send(AgentOutput::ToolStarted {
                    turn_id: turn.turn_id.clone(),
                    tool_call_id: ToolCallId(call_id),
                    tool_name,
                    args_summary,
                })
                .await;
        }
        "tool_execution_update" => {
            let Some(turn) = active_turn.as_mut() else {
                return;
            };
            let call_id = ToolCallId(
                record
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned(),
            );
            let latest_text = extract_tool_result_text(record.get("partialResult"));
            if latest_text.is_empty() {
                return;
            }
            let delta_chunk = match turn.tool_partial_text.get(&call_id) {
                Some(prev) if latest_text.starts_with(prev.as_str()) => {
                    latest_text[prev.len()..].to_owned()
                }
                _ => latest_text.clone(),
            };
            turn.tool_partial_text.insert(call_id.clone(), latest_text);

            if !delta_chunk.is_empty() {
                let _ = out_tx
                    .send(AgentOutput::Delta {
                        turn_id: turn.turn_id.clone(),
                        kind: DeltaKind::ToolOutput {
                            tool_call_id: call_id,
                            chunk: delta_chunk,
                        },
                    })
                    .await;
            }
        }
        "tool_execution_end" => {
            let Some(turn) = active_turn.as_mut() else {
                return;
            };
            let call_id = ToolCallId(
                record
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned(),
            );
            turn.tool_partial_text.remove(&call_id);
            let is_error = record
                .get("isError")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let full_text = extract_tool_result_text(record.get("result"));
            let (output_summary, full_output) =
                split_summary_and_artifact(&full_text, artifact_threshold_bytes);

            let _ = out_tx
                .send(AgentOutput::ToolCompleted {
                    turn_id: turn.turn_id.clone(),
                    tool_call_id: call_id,
                    ok: !is_error,
                    output_summary,
                    full_output,
                })
                .await;
        }
        "message_end" => {
            let Some(turn) = active_turn.as_mut() else {
                return;
            };
            let Some(msg) = record.get("message") else {
                return;
            };
            if msg.get("role").and_then(Value::as_str) != Some("assistant") {
                return;
            }
            let (content, thinking) = extract_assistant_content(msg.get("content"));
            let usage = parse_usage(msg.get("usage"));
            turn.total_usage.input_tokens += usage.input_tokens;
            turn.total_usage.output_tokens += usage.output_tokens;
            turn.total_usage.cache_read_tokens += usage.cache_read_tokens;
            turn.total_usage.cache_write_tokens += usage.cache_write_tokens;

            if let Some(stop_reason) = msg.get("stopReason").and_then(Value::as_str) {
                turn.last_stop_reason = Some(stop_reason.to_owned());
            }
            if let Some(err_msg) = msg.get("errorMessage").and_then(Value::as_str)
                && !err_msg.is_empty()
            {
                turn.last_error = Some(err_msg.to_owned());
            }

            if !content.is_empty() || thinking.is_some() {
                let _ = out_tx
                    .send(AgentOutput::MessageCompleted {
                        turn_id: turn.turn_id.clone(),
                        role: MessageRole::Assistant,
                        content,
                        thinking,
                        usage,
                    })
                    .await;
            }
        }
        "agent_settled" => {
            let Some(turn) = active_turn.take() else {
                return;
            };
            let aborted = record
                .get("aborted")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let outcome = if aborted || turn.last_stop_reason.as_deref() == Some("aborted") {
                TurnOutcome::Aborted
            } else if turn.last_stop_reason.as_deref() == Some("error") || turn.last_error.is_some()
            {
                TurnOutcome::Failed
            } else {
                TurnOutcome::Completed
            };
            let _ = out_tx
                .send(AgentOutput::TurnFinished {
                    turn_id: turn.turn_id,
                    outcome,
                    error: turn.last_error,
                    total_usage: turn.total_usage,
                })
                .await;
        }
        "compaction_start" => {
            let reason = parse_compaction_reason(record.get("reason").and_then(Value::as_str));
            let _ = out_tx.send(AgentOutput::CompactionStarted { reason }).await;
        }
        "compaction_end" => {
            let reason = parse_compaction_reason(record.get("reason").and_then(Value::as_str));
            let aborted = record
                .get("aborted")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if let Some(pending) = pending_compact.as_mut() {
                pending.emitted_end = true;
            }
            if aborted {
                let _ = out_tx
                    .send(AgentOutput::CompactionFailed {
                        reason,
                        error: "Compaction was cancelled".into(),
                    })
                    .await;
            } else if let Some(res) = record.get("result").filter(|v| v.is_object()) {
                let summary = res
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or("Context compacted.")
                    .to_owned();
                let tokens_before = res.get("tokensBefore").and_then(Value::as_u64);
                let tokens_after = res.get("estimatedTokensAfter").and_then(Value::as_u64);
                let usage = parse_usage(res.get("usage"));
                let _ = out_tx
                    .send(AgentOutput::CompactionCompleted {
                        reason,
                        summary,
                        tokens_before,
                        tokens_after,
                        usage,
                    })
                    .await;
            } else {
                let error = record
                    .get("errorMessage")
                    .and_then(Value::as_str)
                    .unwrap_or("compaction failed")
                    .to_owned();
                let _ = out_tx
                    .send(AgentOutput::CompactionFailed { reason, error })
                    .await;
            }
        }
        "extension_ui_request" => {
            let turn_id = active_turn.as_ref().map(|t| t.turn_id.clone());
            handle_extension_ui_request(record, turn_id, pending_dialogs, out_tx).await;
        }
        "extension_error" => {
            let ext_path = record
                .get("extensionPath")
                .and_then(Value::as_str)
                .unwrap_or("extension");
            let error = record
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown extension error");
            warn!(%session_id, ext_path, "pi extension_error: {error}");
            let _ = out_tx
                .send(AgentOutput::UiCardRequested {
                    turn_id: active_turn.as_ref().map(|t| t.turn_id.clone()),
                    card_id: UiCardId(format!("ext-err-{}", uuid::Uuid::new_v4())),
                    surface: UiSurface::InlineCard,
                    spec: UiCardSpec::Declarative {
                        schema_version: 1,
                        title: Some("Extension Error".into()),
                        root: UiNode::Stack {
                            direction: StackDirection::Column,
                            gap: 4,
                            children: vec![
                                UiNode::Badge {
                                    label: ext_path.to_owned(),
                                    tone: ThemeToken::StatusError,
                                },
                                UiNode::Text {
                                    content: error.to_owned(),
                                    role: TextRole::Body,
                                    color: Some(ThemeToken::FgPrimary),
                                },
                            ],
                        },
                    },
                    blocking: false,
                })
                .await;
        }
        _ => {}
    }
}

async fn handle_extension_ui_request(
    record: &Value,
    turn_id: Option<TurnId>,
    pending_dialogs: &mut HashMap<UiCardId, PendingDialogKind>,
    out_tx: &mpsc::Sender<AgentOutput>,
) {
    let Some(id) = record.get("id").and_then(Value::as_str) else {
        return;
    };
    let Some(method) = record.get("method").and_then(Value::as_str) else {
        return;
    };
    let card_id = UiCardId(id.to_owned());

    match method {
        "confirm" => {
            let title = record
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Confirm")
                .to_owned();
            let message = record
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            pending_dialogs.insert(card_id.clone(), PendingDialogKind::Confirm);
            let _ = out_tx
                .send(AgentOutput::UiCardRequested {
                    turn_id,
                    card_id,
                    surface: UiSurface::ModalDialog,
                    spec: UiCardSpec::NativeDialog(NativeDialogSpec::Confirm { title, message }),
                    blocking: true,
                })
                .await;
        }
        "select" => {
            let title = record
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Select")
                .to_owned();
            let options = record
                .get("options")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|opt| {
                            if let Some(s) = opt.as_str() {
                                Some(SelectOption {
                                    id: s.to_owned(),
                                    label: s.to_owned(),
                                    description: None,
                                })
                            } else {
                                opt.as_object().and_then(|o| {
                                    let label = o.get("label").and_then(Value::as_str)?;
                                    let id = o
                                        .get("id")
                                        .or_else(|| o.get("value"))
                                        .and_then(Value::as_str)
                                        .unwrap_or(label);
                                    let description = o
                                        .get("description")
                                        .and_then(Value::as_str)
                                        .map(ToOwned::to_owned);
                                    Some(SelectOption {
                                        id: id.to_owned(),
                                        label: label.to_owned(),
                                        description,
                                    })
                                })
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();
            pending_dialogs.insert(card_id.clone(), PendingDialogKind::Select);
            let _ = out_tx
                .send(AgentOutput::UiCardRequested {
                    turn_id,
                    card_id,
                    surface: UiSurface::ModalDialog,
                    spec: UiCardSpec::NativeDialog(NativeDialogSpec::Select { title, options }),
                    blocking: true,
                })
                .await;
        }
        "input" => {
            let title = record
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Input")
                .to_owned();
            let placeholder = record
                .get("placeholder")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            pending_dialogs.insert(card_id.clone(), PendingDialogKind::Input);
            let _ = out_tx
                .send(AgentOutput::UiCardRequested {
                    turn_id,
                    card_id,
                    surface: UiSurface::ModalDialog,
                    spec: UiCardSpec::NativeDialog(NativeDialogSpec::Input { title, placeholder }),
                    blocking: true,
                })
                .await;
        }
        "editor" => {
            let title = record
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Edit")
                .to_owned();
            let prefill = record
                .get("prefill")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            pending_dialogs.insert(card_id.clone(), PendingDialogKind::Editor);
            let _ = out_tx
                .send(AgentOutput::UiCardRequested {
                    turn_id,
                    card_id,
                    surface: UiSurface::ModalDialog,
                    spec: UiCardSpec::NativeDialog(NativeDialogSpec::Editor { title, prefill }),
                    blocking: true,
                })
                .await;
        }
        "notify" => {
            let message = record
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let tone = match record.get("notifyType").and_then(Value::as_str) {
                Some("warning") => ThemeToken::StatusWarn,
                Some("error") => ThemeToken::StatusError,
                _ => ThemeToken::StatusInfo,
            };
            let label = match tone {
                ThemeToken::StatusWarn => "Warning",
                ThemeToken::StatusError => "Error",
                _ => "Notice",
            };
            let _ = out_tx
                .send(AgentOutput::UiCardRequested {
                    turn_id,
                    card_id,
                    surface: UiSurface::InlineCard,
                    spec: UiCardSpec::Declarative {
                        schema_version: 1,
                        title: None,
                        root: UiNode::Stack {
                            direction: StackDirection::Row,
                            gap: 8,
                            children: vec![
                                UiNode::Badge {
                                    label: label.into(),
                                    tone,
                                },
                                UiNode::Text {
                                    content: message,
                                    role: TextRole::Body,
                                    color: Some(ThemeToken::FgPrimary),
                                },
                            ],
                        },
                    },
                    blocking: false,
                })
                .await;
        }
        "setStatus" => {
            let Some(key) = record.get("statusKey").and_then(Value::as_str) else {
                return;
            };
            let panel_id = PanelId(format!("status:{key}"));
            let status_text = record
                .get("statusText")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let spec = match status_text {
                Some(text) => UiCardSpec::Declarative {
                    schema_version: 1,
                    title: Some(key.to_owned()),
                    root: UiNode::Text {
                        content: text.to_owned(),
                        role: TextRole::Muted,
                        color: Some(ThemeToken::FgSecondary),
                    },
                },
                None => UiCardSpec::DismissPanel {
                    panel_id: panel_id.clone(),
                },
            };
            let _ = out_tx
                .send(AgentOutput::UiCardRequested {
                    turn_id,
                    card_id,
                    surface: UiSurface::ContextualPanel {
                        panel_id,
                        title: key.to_owned(),
                    },
                    spec,
                    blocking: false,
                })
                .await;
        }
        "setWidget" => {
            let Some(key) = record.get("widgetKey").and_then(Value::as_str) else {
                return;
            };
            let panel_id = PanelId(format!("widget:{key}"));
            let lines: Vec<String> = record
                .get("widgetLines")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let spec = if lines.is_empty() {
                UiCardSpec::DismissPanel {
                    panel_id: panel_id.clone(),
                }
            } else {
                UiCardSpec::Declarative {
                    schema_version: 1,
                    title: Some(key.to_owned()),
                    root: UiNode::Stack {
                        direction: StackDirection::Column,
                        gap: 4,
                        children: lines
                            .into_iter()
                            .map(|line| UiNode::Text {
                                content: line,
                                role: TextRole::Body,
                                color: Some(ThemeToken::FgPrimary),
                            })
                            .collect(),
                    },
                }
            };
            let _ = out_tx
                .send(AgentOutput::UiCardRequested {
                    turn_id,
                    card_id,
                    surface: UiSurface::ContextualPanel {
                        panel_id,
                        title: key.to_owned(),
                    },
                    spec,
                    blocking: false,
                })
                .await;
        }
        _ => {}
    }
}

fn summarize_tool_args(tool_name: &str, args: Option<&Value>) -> String {
    let Some(args) = args else {
        return String::new();
    };
    if let Some(obj) = args.as_object() {
        for preferred in ["command", "path", "file_path", "pattern", "query"] {
            if let Some(val) = obj.get(preferred).and_then(Value::as_str) {
                return truncate_single_line(val, 140);
            }
        }
    }
    let compact = serde_json::to_string(args).unwrap_or_else(|_| tool_name.to_owned());
    truncate_single_line(&compact, 140)
}

fn extract_tool_result_text(result: Option<&Value>) -> String {
    let Some(result) = result else {
        return String::new();
    };
    if let Some(s) = result.as_str() {
        return s.to_owned();
    }
    if let Some(content) = result.get("content").and_then(Value::as_array) {
        let mut out = String::new();
        for block in content {
            if block.get("type").and_then(Value::as_str) == Some("text")
                && let Some(text) = block.get("text").and_then(Value::as_str)
            {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            }
        }
        return out;
    }
    serde_json::to_string(result).unwrap_or_default()
}

fn split_summary_and_artifact(
    full_text: &str,
    threshold_bytes: usize,
) -> (String, Option<(String, String)>) {
    if full_text.len() > threshold_bytes {
        let preview = truncate_single_line(full_text, 200);
        let summary = format!("{preview} ({} bytes)", full_text.len());
        (summary, Some(("text/plain".into(), full_text.to_owned())))
    } else {
        (truncate_single_line(full_text, 240), None)
    }
}

fn extract_assistant_content(content: Option<&Value>) -> (String, Option<String>) {
    let Some(content) = content else {
        return (String::new(), None);
    };
    if let Some(s) = content.as_str() {
        return (s.to_owned(), None);
    }
    let Some(blocks) = content.as_array() else {
        return (String::new(), None);
    };
    let mut text = String::new();
    let mut thinking = String::new();
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(t) = block.get("text").and_then(Value::as_str) {
                    text.push_str(t);
                }
            }
            Some("thinking") => {
                if let Some(th) = block.get("thinking").and_then(Value::as_str) {
                    thinking.push_str(th);
                }
            }
            _ => {}
        }
    }
    let thinking_opt = if thinking.is_empty() {
        None
    } else {
        Some(thinking)
    };
    (text, thinking_opt)
}

fn parse_usage(usage: Option<&Value>) -> TokenUsage {
    let Some(u) = usage else {
        return TokenUsage::default();
    };
    TokenUsage {
        input_tokens: u.get("input").and_then(Value::as_u64).unwrap_or(0),
        output_tokens: u.get("output").and_then(Value::as_u64).unwrap_or(0),
        cache_read_tokens: u.get("cacheRead").and_then(Value::as_u64).unwrap_or(0),
        cache_write_tokens: u.get("cacheWrite").and_then(Value::as_u64).unwrap_or(0),
    }
}

fn truncate_single_line(input: &str, max_chars: usize) -> String {
    let single = input.replace(['\r', '\n'], " ");
    let trimmed = single.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_session_id_satisfies_pi_identifier_rules() {
        assert_eq!(
            format_epoch_session_id(&SessionId::home(), EpochId(1)),
            "home-e1"
        );
        assert_eq!(
            format_epoch_session_id(&SessionId("550e8400-e29b".into()), EpochId(3)),
            "550e8400-e29b-e3"
        );
        let weird = format_epoch_session_id(&SessionId("---my/session! ".into()), EpochId(2));
        assert!(weird.as_bytes()[0].is_ascii_alphanumeric());
        assert!(weird.ends_with("-e2"));
        assert!(
            weird
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        );
    }
}
