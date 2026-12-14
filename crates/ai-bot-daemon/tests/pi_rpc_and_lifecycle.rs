use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ai_bot_client::{DaemonClient, DaemonTransport, FrameStream, TransportError, WsHttpAdapter};
use ai_bot_daemon::{
    AgentInput, AgentOutput, EngineConfig, FakeAgentAdapter, PiRpcAdapter, PiRpcConfig,
    SCRUBBED_SECRET_ENV_VARS, SecretsStore, SessionEngine, router,
};
use ai_bot_protocol::{
    AttachScope, CommandAck, CommandEnvelope, CutoffReason, EpochId, MemoryBounds, MessageRole,
    MilestoneKind, ModelConfig, NativeDialogSpec, PanelId, ProviderSecretKind, ReadQuery,
    ReadResult, SecretCredential, SecretProviderSummary, SessionId, SessionPatch, ThinkingLevel,
    TokenUsage, TurnOutcome, UiCardId, UiCardSpec, UiSurface,
};
use async_trait::async_trait;
use futures_util::StreamExt;
use tempfile::TempDir;
use tokio::sync::watch;

#[derive(Clone)]
struct InMemoryAdapter {
    engine: SessionEngine,
}

impl InMemoryAdapter {
    fn new(engine: SessionEngine) -> Self {
        Self { engine }
    }
}

#[async_trait]
impl DaemonTransport for InMemoryAdapter {
    async fn execute(&self, cmd: CommandEnvelope) -> Result<CommandAck, TransportError> {
        self.engine
            .execute(cmd)
            .await
            .map_err(TransportError::Rejected)
    }

    async fn attach(&self, scope: AttachScope) -> Result<FrameStream, TransportError> {
        let stream = self
            .engine
            .attach(scope)
            .await
            .map_err(TransportError::Rejected)?;
        Ok(Box::pin(
            stream.map(|item| item.map_err(TransportError::Rejected)),
        ))
    }

    async fn query(&self, query: ReadQuery) -> Result<ReadResult, TransportError> {
        self.engine
            .query(query)
            .await
            .map_err(TransportError::Rejected)
    }
}

async fn wait_for_view(
    rx: &mut watch::Receiver<Arc<ai_bot_client::SessionView>>,
    pred: impl Fn(&ai_bot_client::SessionView) -> bool,
) -> Arc<ai_bot_client::SessionView> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let snap = rx.borrow().clone();
            if pred(&snap) {
                return snap;
            }
            rx.changed().await.expect("view channel open");
        }
    })
    .await
    .expect("timed out waiting for expected SessionView state")
}

async fn wait_for_health(client: &DaemonClient, expected_awake: u32) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (awake, _) = client.health().await.expect("health");
            if awake == expected_awake {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("timed out waiting for expected awake_runtimes count");
}

/// Writes a self-contained mock Pi RPC script (Python 3) that speaks Pi 1.10.0's exact
/// `\n`-delimited JSONL RPC protocol over stdin/stdout so `PiRpcAdapter` is exercised over
/// real OS pipes, signals, arguments, and environments.
fn write_mock_pi_script(dir: &TempDir) -> PathBuf {
    let script_path = dir.path().join("mock_pi_rpc.py");
    let script = r#"import json
import os
import sys

def emit(obj):
    sys.stdout.write(json.dumps(obj, ensure_ascii=False) + "\n")
    sys.stdout.flush()

def arg_value(flag):
    if flag in sys.argv:
        idx = sys.argv.index(flag)
        if idx + 1 < len(sys.argv):
            return sys.argv[idx + 1]
    return None

session_id = arg_value("--session-id")
agent_dir = arg_value("--agent-dir")
current_model = arg_value("--model") or "default-model"
current_thinking = arg_value("--thinking") or "medium"

sys.stderr.write(f"mock-pi started session={session_id} agent_dir={agent_dir}\n")
sys.stderr.flush()

pending_dialog_turn = None

for raw_line in sys.stdin.buffer:
    line = raw_line.rstrip(b"\r\n")
    if not line:
        continue
    cmd = json.loads(line.decode("utf-8"))
    ctype = cmd.get("type")
    req_id = cmd.get("id")

    if ctype == "set_model":
        current_model = f"{cmd.get('provider')}/{cmd.get('modelId')}"
        emit({"id": req_id, "type": "response", "command": "set_model", "success": True, "data": {"id": current_model}})
        continue

    if ctype == "set_thinking_level":
        current_thinking = cmd.get("level", current_thinking)
        emit({"id": req_id, "type": "response", "command": "set_thinking_level", "success": True})
        continue

    if ctype == "abort":
        emit({"id": req_id, "type": "response", "command": "abort", "success": True})
        emit({"type": "agent_settled", "aborted": True})
        continue

    if ctype == "compact":
        custom = cmd.get("customInstructions") or "default"
        summary = f"Goal: Compacted ({custom}) on {session_id}"
        result = {
            "summary": summary,
            "firstKeptEntryId": "entry-4",
            "tokensBefore": 96000,
            "estimatedTokensAfter": 18000,
            "usage": {"input": 4000, "output": 800, "cacheRead": 0, "cacheWrite": 0},
            "details": {},
        }
        emit({"type": "compaction_start", "reason": "manual"})
        emit({"type": "compaction_end", "reason": "manual", "result": result, "aborted": False, "willRetry": False})
        emit({"id": req_id, "type": "response", "command": "compact", "success": True, "data": result})
        continue

    if ctype == "extension_ui_response":
        if pending_dialog_turn is not None:
            confirmed = cmd.get("confirmed")
            value = cmd.get("value")
            cancelled = cmd.get("cancelled", False)
            summary = f"dialog_result:confirmed={confirmed}:value={value}:cancelled={cancelled}"
            emit({
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": summary}],
                    "stopReason": "stop",
                    "usage": {"input": 5, "output": 3, "cacheRead": 2, "cacheWrite": 0, "totalTokens": 10}
                }
            })
            emit({"type": "agent_settled", "aborted": False})
            pending_dialog_turn = None
        continue

    if ctype == "prompt":
        msg = cmd.get("message", "")

        if msg == "/handled":
            emit({"id": req_id, "type": "response", "command": "prompt", "success": True, "data": {"disposition": "handled"}})
            continue

        emit({"id": req_id, "type": "response", "command": "prompt", "success": True, "data": {"disposition": "started"}})

        if msg == "trigger-dialog":
            emit({"type": "extension_ui_request", "id": "ui-notify-1", "method": "notify", "message": "Checking policy", "notifyType": "warning"})
            emit({"type": "extension_ui_request", "id": "ui-status-1", "method": "setStatus", "statusKey": "gate", "statusText": "Awaiting approval"})
            emit({"type": "extension_ui_request", "id": "ui-widget-1", "method": "setWidget", "widgetKey": "checks", "widgetLines": ["tsc: ok", "lint: ok"]})
            emit({"type": "extension_ui_request", "id": "ui-confirm-1", "method": "confirm", "title": "Approve action?", "message": "Allow tool run?"})
            pending_dialog_turn = True
            continue

        if msg == "clear-widget":
            emit({"type": "extension_ui_request", "id": "ui-widget-clear", "method": "setWidget", "widgetKey": "checks"})
            emit({"type": "message_end", "message": {"role": "assistant", "content": [{"type": "text", "text": "cleared"}], "stopReason": "stop", "usage": {"input": 1, "output": 1, "cacheRead": 0, "cacheWrite": 0}}})
            emit({"type": "agent_settled", "aborted": False})
            continue

        if msg == "wait-for-abort":
            emit({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "contentIndex": 0, "delta": "starting..."}})
            continue

        if msg == "inspect-env":
            leaked = [k for k in os.environ.keys() if k.endswith("_API_KEY") or k == "AI_BOT_TOKEN"]
            has_auth_file = os.path.exists(os.path.join(agent_dir, "auth.json")) if agent_dir else False
            body = json.dumps({"session_id": session_id, "model": current_model, "thinking": current_thinking, "leaked": leaked, "has_auth_file": has_auth_file})
            emit({"type": "message_end", "message": {"role": "assistant", "content": [{"type": "text", "text": body}], "stopReason": "stop", "usage": {"input": 4, "output": 4, "cacheRead": 1, "cacheWrite": 0}}})
            emit({"type": "agent_settled", "aborted": False})
            continue

        if msg == "unicode-and-tools":
            # Include U+2028 (Line Separator) and U+2029 (Paragraph Separator) inside a single JSONL record
            # to verify strict LF (`\n`) framing never splits on Unicode separators.
            unicode_chunk = "Hello\u2028World\u2029!"
            emit({"type": "message_update", "assistantMessageEvent": {"type": "thinking_delta", "contentIndex": 0, "delta": "plan\u2028step"}})
            emit({"type": "tool_execution_start", "toolCallId": "tc-1", "toolName": "bash", "args": {"command": "cargo test"}})
            emit({"type": "tool_execution_update", "toolCallId": "tc-1", "toolName": "bash", "args": {"command": "cargo test"}, "partialResult": {"content": [{"type": "text", "text": "line1\n"}]}})
            emit({"type": "tool_execution_update", "toolCallId": "tc-1", "toolName": "bash", "args": {"command": "cargo test"}, "partialResult": {"content": [{"type": "text", "text": "line1\nline2\n"}]}})
            bulky = "PASS_ROW\n" * 400
            emit({"type": "tool_execution_end", "toolCallId": "tc-1", "toolName": "bash", "result": {"content": [{"type": "text", "text": bulky}]}, "isError": False})
            emit({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "contentIndex": 1, "delta": unicode_chunk}})
            emit({
                "type": "message_end",
                "message": {
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": "plan\u2028step"},
                        {"type": "text", "text": unicode_chunk}
                    ],
                    "stopReason": "stop",
                    "usage": {"input": 120, "output": 45, "cacheRead": 80, "cacheWrite": 10, "totalTokens": 255}
                }
            })
            emit({"type": "agent_settled", "aborted": False})
            continue

        # Default echo including session_id, model, and thinking level
        reply = f"sid={session_id} model={current_model} thinking={current_thinking} msg={msg}"
        emit({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "contentIndex": 0, "delta": reply}})
        emit({
            "type": "message_end",
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": reply}],
                "stopReason": "stop",
                "usage": {"input": 10, "output": 5, "cacheRead": 0, "cacheWrite": 0}
            }
        })
        emit({"type": "agent_settled", "aborted": False})
"#;
    fs::write(&script_path, script).expect("write mock pi script");
    script_path
}

fn mock_pi_adapter(dir: &TempDir, secrets: SecretsStore) -> PiRpcAdapter {
    let script_path = write_mock_pi_script(dir);
    let config = PiRpcConfig {
        program: PathBuf::from("/usr/bin/python3"),
        prefix_args: vec!["-u".into(), script_path.to_string_lossy().into_owned()],
        extra_args: Vec::new(),
        sessions_dir: dir.path().join("pi-sessions"),
        memory_dir: Some(dir.path().join("memory")),
        memory_bounds: MemoryBounds::default(),
        builtin_extensions: Vec::new(),
        secrets,
        shutdown_grace: Duration::from_secs(2),
        artifact_threshold_bytes: 512,
        offline: true,
    };
    PiRpcAdapter::new(config)
}

#[tokio::test]
async fn idle_hibernation_respawns_transparently_and_respects_blocking_dialogs() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("hibernate.db");

    let spawns = Arc::new(AtomicUsize::new(0));
    let shutdowns = Arc::new(AtomicUsize::new(0));
    let spawns_clone = spawns.clone();
    let shutdowns_clone = shutdowns.clone();

    let adapter = FakeAgentAdapter::with_handler(Arc::new(move |spec, mut rx, tx| {
        let n = spawns_clone.fetch_add(1, Ordering::SeqCst) + 1;
        let shutdowns_inner = shutdowns_clone.clone();
        tokio::spawn(async move {
            let mut held_turn = None;
            while let Some(input) = rx.recv().await {
                match input {
                    AgentInput::StartTurn {
                        turn_id, prompt, ..
                    } => {
                        if prompt == "block-ui" {
                            held_turn = Some(turn_id.clone());
                            let _ = tx
                                .send(AgentOutput::UiCardRequested {
                                    turn_id: Some(turn_id),
                                    card_id: UiCardId("hold-card".into()),
                                    surface: UiSurface::ModalDialog,
                                    spec: UiCardSpec::NativeDialog(NativeDialogSpec::Confirm {
                                        title: "Hold".into(),
                                        message: "Must not hibernate while pending".into(),
                                    }),
                                    blocking: true,
                                })
                                .await;
                        } else {
                            let _ = tx
                                .send(AgentOutput::MessageCompleted {
                                    turn_id: turn_id.clone(),
                                    role: MessageRole::Assistant,
                                    content: format!(
                                        "spawn={n} epoch={} {prompt}",
                                        spec.epoch_id.0
                                    ),
                                    thinking: None,
                                    usage: TokenUsage::default(),
                                })
                                .await;
                            let _ = tx
                                .send(AgentOutput::TurnFinished {
                                    turn_id,
                                    outcome: TurnOutcome::Completed,
                                    error: None,
                                    total_usage: TokenUsage::default(),
                                })
                                .await;
                        }
                    }
                    AgentInput::ResolveUiAction { .. } => {
                        if let Some(turn_id) = held_turn.take() {
                            let _ = tx
                                .send(AgentOutput::TurnFinished {
                                    turn_id,
                                    outcome: TurnOutcome::Completed,
                                    error: None,
                                    total_usage: TokenUsage::default(),
                                })
                                .await;
                        }
                    }
                    AgentInput::Shutdown => {
                        shutdowns_inner.fetch_add(1, Ordering::SeqCst);
                        break;
                    }
                    _ => {}
                }
            }
        })
    }));

    let cfg = EngineConfig::new(&db_path).with_idle_hibernation(Duration::from_millis(90));
    let engine = SessionEngine::open(cfg, Arc::new(adapter))
        .await
        .expect("open engine");
    let client = DaemonClient::new(Arc::new(InMemoryAdapter::new(engine.clone())), "desktop");
    let home = client.open_home().await.expect("open home");
    let mut rx = home.subscribe_views();

    // Turn 1 wakes sidecar #1.
    home.send_prompt("first").await.expect("prompt 1");
    wait_for_view(&mut rx, |v| {
        v.active_turn.is_none()
            && v.milestones
                .iter()
                .any(|m| matches!(&m.kind, MilestoneKind::MessageCompleted { content, .. } if content == "spawn=1 epoch=1 first"))
    })
    .await;
    assert_eq!(spawns.load(Ordering::SeqCst), 1);

    // Wait for automatic idle hibernation.
    wait_for_health(&client, 0).await;
    assert_eq!(shutdowns.load(Ordering::SeqCst), 1);

    // Turn 2 transparently respawns sidecar #2 in the same Epoch.
    home.send_prompt("second").await.expect("prompt 2");
    wait_for_view(&mut rx, |v| {
        v.active_turn.is_none()
            && v.milestones
                .iter()
                .any(|m| matches!(&m.kind, MilestoneKind::MessageCompleted { content, .. } if content == "spawn=2 epoch=1 second"))
    })
    .await;
    assert_eq!(spawns.load(Ordering::SeqCst), 2);

    // Trigger a blocking UI dialog and sleep past idle timeout -> must stay awake.
    home.send_prompt("block-ui").await.expect("block-ui");
    wait_for_view(&mut rx, |v| !v.pending_cards.is_empty()).await;
    tokio::time::sleep(Duration::from_millis(180)).await;
    let (awake, _) = client.health().await.expect("health");
    assert_eq!(
        awake, 1,
        "sidecar must not hibernate while blocking dialog is active"
    );

    // Resolve dialog -> Turn finishes -> sidecar hibernates cleanly afterward.
    home.pending_card(&UiCardId("hold-card".into()))
        .expect("pending card")
        .confirm(true)
        .await
        .expect("confirm");
    wait_for_view(&mut rx, |v| {
        v.active_turn.is_none() && v.pending_cards.is_empty()
    })
    .await;
    wait_for_health(&client, 0).await;

    home.close();
    engine.shutdown().await;
}

#[tokio::test]
async fn pi_rpc_adapter_strict_jsonl_unicode_tools_artifacts_dialogs_models_and_cutoffs() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("pi-e2e.db");
    let agent_dir = dir.path().join("pi-agent");
    let secrets = SecretsStore::open(&agent_dir).expect("open secrets");
    secrets
        .set_credential(
            "anthropic",
            SecretCredential::ApiKey {
                key: "sk-ant-test-only".into(),
                env: None,
            },
        )
        .expect("set secret");

    let adapter = mock_pi_adapter(&dir, secrets);
    let cfg = EngineConfig::new(&db_path)
        .with_secrets_dir(&agent_dir)
        .with_idle_hibernation(Duration::ZERO);
    let engine = SessionEngine::open(cfg, Arc::new(adapter))
        .await
        .expect("open engine");

    let client = DaemonClient::new(Arc::new(InMemoryAdapter::new(engine.clone())), "desktop");
    let home = client.open_home().await.expect("open home");
    let mut rx = home.subscribe_views();

    // 1. Strict LF framing with embedded U+2028/U+2029, thinking + text deltas, tool updates,
    //    and bulky output saved as lazy Artifact.
    home.send_prompt("unicode-and-tools")
        .await
        .expect("prompt 1");
    let snap1 = wait_for_view(&mut rx, |v| {
        v.active_turn.is_none()
            && v.milestones
                .iter()
                .any(|m| matches!(m.kind, MilestoneKind::TurnFinished { .. }))
    })
    .await;

    let msg = snap1
        .milestones
        .iter()
        .find_map(|m| match &m.kind {
            MilestoneKind::MessageCompleted {
                content,
                thinking,
                usage,
                ..
            } => Some((content.as_str(), thinking.as_deref(), *usage)),
            _ => None,
        })
        .expect("assistant message");
    assert_eq!(msg.0, "Hello\u{2028}World\u{2029}!");
    assert_eq!(msg.1, Some("plan\u{2028}step"));
    assert_eq!(msg.2.input_tokens, 120);
    assert_eq!(msg.2.output_tokens, 45);
    assert_eq!(msg.2.cache_read_tokens, 80);
    assert_eq!(msg.2.cache_write_tokens, 10);

    let artifact_id = snap1
        .milestones
        .iter()
        .find_map(|m| match &m.kind {
            MilestoneKind::ToolCompleted {
                ok, details_ref, ..
            } => {
                assert!(*ok);
                details_ref.clone()
            }
            _ => None,
        })
        .expect("bulky tool output stored as Artifact");
    let (mime, body) = client.fetch_artifact(artifact_id).await.expect("artifact");
    assert_eq!(mime, "text/plain");
    assert_eq!(body.matches("PASS_ROW").count(), 400);

    // 2. Native Pi extension_ui_request (notify + setStatus + setWidget + blocking confirm)
    //    and extension_ui_response round-trip over the single JSONL pipe.
    home.send_prompt("trigger-dialog")
        .await
        .expect("trigger dialog");
    let dialog_snap = wait_for_view(&mut rx, |v| {
        v.pending_cards
            .iter()
            .any(|c| c.card_id == UiCardId("ui-confirm-1".into()))
    })
    .await;
    assert!(
        dialog_snap
            .contextual_panels
            .contains_key(&PanelId("status:gate".into()))
    );
    assert!(
        dialog_snap
            .contextual_panels
            .contains_key(&PanelId("widget:checks".into()))
    );

    home.pending_card(&UiCardId("ui-confirm-1".into()))
        .expect("confirm handle")
        .confirm(true)
        .await
        .expect("confirm dialog");

    wait_for_view(&mut rx, |v| {
        v.active_turn.is_none()
            && v.milestones.iter().any(|m| {
                matches!(
                    &m.kind,
                    MilestoneKind::MessageCompleted { content, .. }
                        if content == "dialog_result:confirmed=True:value=None:cancelled=False"
                )
            })
    })
    .await;

    // Clearing a widget via setWidget without widgetLines dismisses its Contextual Panel.
    home.send_prompt("clear-widget")
        .await
        .expect("clear widget");
    let cleared_snap = wait_for_view(&mut rx, |v| {
        v.active_turn.is_none()
            && !v
                .contextual_panels
                .contains_key(&PanelId("widget:checks".into()))
    })
    .await;
    assert!(
        !cleared_snap
            .contextual_panels
            .contains_key(&PanelId("widget:checks".into()))
    );

    // 3. Live set_model + set_thinking_level forwarding on UpdateSession.
    home.update_settings(SessionPatch {
        model: Some(Some(ModelConfig {
            provider: "anthropic".into(),
            model_id: "claude-sonnet-4".into(),
            thinking: ThinkingLevel::High,
        })),
        ..Default::default()
    })
    .await
    .expect("update model");
    home.send_prompt("check-model").await.expect("check model");
    wait_for_view(&mut rx, |v| {
        v.active_turn.is_none()
            && v.milestones.iter().any(|m| {
                matches!(
                    &m.kind,
                    MilestoneKind::MessageCompleted { content, .. }
                        if content.contains("sid=home-e1")
                            && content.contains("model=anthropic/claude-sonnet-4")
                            && content.contains("thinking=high")
                )
            })
    })
    .await;

    // 4. Handled extension command disposition settles immediately without waiting for agent_settled.
    home.send_prompt("/handled").await.expect("handled prompt");
    let after_handled = wait_for_view(&mut rx, |v| {
        v.active_turn.is_none()
            && v.milestones
                .iter()
                .filter(|m| matches!(m.kind, MilestoneKind::TurnFinished { .. }))
                .count()
                == 5
    })
    .await;
    assert_eq!(
        after_handled
            .milestones
            .iter()
            .filter(|m| matches!(m.kind, MilestoneKind::TurnFinished { .. }))
            .count(),
        5
    );

    // 5. Abort in-flight Turn via Pi `abort` command -> TurnOutcome::Aborted.
    home.send_prompt("wait-for-abort")
        .await
        .expect("abort prompt");
    wait_for_view(&mut rx, |v| {
        v.active_turn
            .as_ref()
            .is_some_and(|t| t.text.contains("starting..."))
    })
    .await;
    home.abort_active_turn().await.expect("abort turn");
    wait_for_view(&mut rx, |v| {
        v.active_turn.is_none()
            && v.milestones.iter().any(|m| {
                matches!(
                    m.kind,
                    MilestoneKind::TurnFinished {
                        outcome: TurnOutcome::Aborted,
                        ..
                    }
                )
            })
    })
    .await;

    // 6. Epoch Cutoff recycles the sidecar into deterministic `--session-id home-e2`.
    let new_epoch = home
        .insert_cutoff(Some("Epoch 2".into()))
        .await
        .expect("cutoff");
    assert_eq!(new_epoch, EpochId(2));
    wait_for_health(&client, 0).await;

    home.send_prompt("after-cutoff")
        .await
        .expect("epoch 2 prompt");
    wait_for_view(&mut rx, |v| {
        v.active_turn.is_none()
            && v.milestones.iter().any(|m| {
                matches!(
                    &m.kind,
                    MilestoneKind::MessageCompleted { content, .. }
                        if content.contains("sid=home-e2") && content.contains("msg=after-cutoff")
                )
            })
    })
    .await;

    // 7. Verify child saw daemon-managed auth.json via --agent-dir and zero leaked API-key env vars.
    home.send_prompt("inspect-env").await.expect("inspect env");
    let env_snap = wait_for_view(&mut rx, |v| {
        v.active_turn.is_none() && v.milestones.iter().any(|m| {
            matches!(
                &m.kind,
                MilestoneKind::MessageCompleted { content, .. } if content.contains("has_auth_file")
            )
        })
    })
    .await;
    let env_json: serde_json::Value = env_snap
        .milestones
        .iter()
        .rev()
        .find_map(|m| match &m.kind {
            MilestoneKind::MessageCompleted { content, .. }
                if content.contains("has_auth_file") =>
            {
                serde_json::from_str(content).ok()
            }
            _ => None,
        })
        .expect("env inspection json");
    assert_eq!(env_json["session_id"], "home-e2");
    assert_eq!(env_json["has_auth_file"], true);
    assert_eq!(env_json["leaked"], serde_json::json!([]));

    home.close();
    engine.shutdown().await;
}

#[tokio::test]
async fn security_gate_secrets_wire_is_write_only_and_subprocess_env_is_scrubbed() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("sec.db");
    let agent_dir = dir.path().join("pi-agent");

    let cfg = EngineConfig::new(&db_path).with_secrets_dir(&agent_dir);
    let engine = SessionEngine::open(cfg, Arc::new(FakeAgentAdapter::echo()))
        .await
        .expect("open engine");

    let token = "daemon-bearer-secret-xyz";
    let app = router(engine.clone(), token);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server_task = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });

    let client = DaemonClient::new(
        Arc::new(WsHttpAdapter::new(format!("http://{addr}"), token)),
        "remote-desktop",
    );

    let mut custom_env = BTreeMap::new();
    custom_env.insert("CUSTOM_SECRET_VAR".into(), "custom-val".into());
    client
        .configure_secret(
            "anthropic",
            SecretCredential::ApiKey {
                key: "sk-ant-never-leak-me".into(),
                env: Some(custom_env),
            },
        )
        .await
        .expect("configure anthropic");
    client
        .configure_secret(
            "openai",
            SecretCredential::OAuth {
                access: "oauth-access-secret".into(),
                refresh: "oauth-refresh-secret".into(),
                expires: 1_900_000_000_000,
                extra: None,
            },
        )
        .await
        .expect("configure openai");

    let providers = client.list_secret_providers().await.expect("list");
    assert_eq!(
        providers,
        vec![
            SecretProviderSummary {
                provider: "anthropic".into(),
                kind: ProviderSecretKind::ApiKey,
            },
            SecretProviderSummary {
                provider: "openai".into(),
                kind: ProviderSecretKind::OAuth,
            },
        ]
    );

    // Ensure raw secrets were never persisted anywhere inside SQLite.
    let db_bytes = fs::read(&db_path).expect("read sqlite file");
    let db_lossy = String::from_utf8_lossy(&db_bytes);
    assert!(!db_lossy.contains("sk-ant-never-leak-me"));
    assert!(!db_lossy.contains("oauth-access-secret"));
    assert!(!db_lossy.contains("oauth-refresh-secret"));

    // Verify SecretsStore::scrub_command_env strips every provider key, AI_BOT_TOKEN, and custom env key
    // even when explicitly injected into a Command before scrubbing.
    let mut cmd = tokio::process::Command::new("/usr/bin/python3");
    cmd.args(["-c", "import json, os; print(json.dumps(dict(os.environ)))"]);
    for var in SCRUBBED_SECRET_ENV_VARS {
        cmd.env(var, "MUST_NOT_LEAK");
    }
    cmd.env("CUSTOM_SECRET_VAR", "MUST_NOT_LEAK");
    cmd.env("AI_BOT_SAFE_MARKER", "present");
    engine.secrets().scrub_command_env(&mut cmd);

    let output = cmd.output().await.expect("spawn python env check");
    assert!(output.status.success());
    let env_map: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(&output.stdout).expect("parse child env");
    assert_eq!(
        env_map.get("AI_BOT_SAFE_MARKER").and_then(|v| v.as_str()),
        Some("present")
    );
    for var in SCRUBBED_SECRET_ENV_VARS {
        assert!(
            !env_map.contains_key(*var),
            "secret env var {var} leaked into child process!"
        );
    }
    assert!(
        !env_map.contains_key("CUSTOM_SECRET_VAR"),
        "custom provider secret env var leaked into child process!"
    );

    client
        .remove_secret("anthropic")
        .await
        .expect("remove anthropic");
    let remaining = client
        .list_secret_providers()
        .await
        .expect("list after remove");
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].provider, "openai");

    // Verify Home Stream remains unaffected by secret commands.
    let sessions = client.list_sessions().await.expect("list sessions");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, SessionId::home());

    server_task.abort();
    engine.shutdown().await;
}

#[tokio::test]
async fn daemon_secrets_cli_set_list_remove_and_import() {
    use tokio::io::AsyncWriteExt;

    let dir = TempDir::new().expect("tempdir");
    let data_dir = dir.path().join("data");
    let bin = env!("CARGO_BIN_EXE_ai-bot-daemon");

    // `secrets set anthropic --key-stdin` reads key from stdin without exposing it in argv.
    let mut child = tokio::process::Command::new(bin)
        .args(["secrets", "set", "anthropic", "--key-stdin"])
        .env("AI_BOT_DATA_DIR", &data_dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn secrets set");
    child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(b"sk-ant-cli-secret\n")
        .await
        .expect("write key");
    drop(child.stdin.take());
    let out = child.wait_with_output().await.expect("wait set");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // `secrets list` prints provider + kind and never echoes the raw key.
    let list_out = tokio::process::Command::new(bin)
        .args(["secrets", "list"])
        .env("AI_BOT_DATA_DIR", &data_dir)
        .output()
        .await
        .expect("run list");
    assert!(list_out.status.success());
    let stdout = String::from_utf8_lossy(&list_out.stdout);
    assert!(stdout.contains("anthropic\tapi_key"), "stdout: {stdout}");
    assert!(!stdout.contains("sk-ant-cli-secret"));

    // `secrets import-pi <file>` imports existing Pi auth.json entries.
    let legacy = dir.path().join("legacy-auth.json");
    fs::write(
        &legacy,
        r#"{"openai":{"type":"oauth","access":"a","refresh":"r","expires":123}}"#,
    )
    .expect("write legacy");
    let imp_out = tokio::process::Command::new(bin)
        .args(["secrets", "import-pi", legacy.to_str().expect("utf8 path")])
        .env("AI_BOT_DATA_DIR", &data_dir)
        .output()
        .await
        .expect("run import-pi");
    assert!(imp_out.status.success());

    // `secrets remove anthropic` removes only anthropic.
    let rm_out = tokio::process::Command::new(bin)
        .args(["secrets", "remove", "anthropic"])
        .env("AI_BOT_DATA_DIR", &data_dir)
        .output()
        .await
        .expect("run remove");
    assert!(rm_out.status.success());

    let list_after = tokio::process::Command::new(bin)
        .args(["secrets", "list"])
        .env("AI_BOT_DATA_DIR", &data_dir)
        .output()
        .await
        .expect("run list after");
    let stdout_after = String::from_utf8_lossy(&list_after.stdout);
    assert!(!stdout_after.contains("anthropic"));
    assert!(
        stdout_after.contains("openai\toauth"),
        "stdout: {stdout_after}"
    );
}

#[tokio::test]
async fn compaction_advances_epoch_without_resetting_pi_session_until_manual_cutoff() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("compact.db");
    let agent_dir = dir.path().join("pi-agent");
    let memory_dir = dir.path().join("memory");
    let secrets = SecretsStore::open(&agent_dir).expect("open secrets");

    let adapter = mock_pi_adapter(&dir, secrets);
    let cfg = EngineConfig::new(&db_path)
        .with_secrets_dir(&agent_dir)
        .with_memory_dir(&memory_dir)
        .with_idle_hibernation(Duration::from_millis(120));
    let engine = SessionEngine::open(cfg, Arc::new(adapter))
        .await
        .expect("open engine");
    let client = DaemonClient::new(Arc::new(InMemoryAdapter::new(engine.clone())), "test-m4");

    let home = client.open_home().await.expect("open home");
    let mut rx = home.subscribe_views();

    // Turn 1 runs on context_gen=1 (`home-e1`).
    home.send_prompt("inspect-env").await.expect("turn 1");
    let snap1 = wait_for_view(&mut rx, |v| {
        v.active_turn.is_none()
            && v.milestones
                .iter()
                .any(|m| matches!(m.kind, MilestoneKind::MessageCompleted { .. }))
    })
    .await;
    let msg1: serde_json::Value = serde_json::from_str(
        snap1
            .milestones
            .iter()
            .find_map(|m| match &m.kind {
                MilestoneKind::MessageCompleted { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .expect("turn 1 reply"),
    )
    .expect("parse inspect-env json");
    assert_eq!(msg1["session_id"], "home-e1");

    // Manual compaction advances active_epoch 1 -> 2, records summary + token telemetry,
    // and emits exactly one EpochCutoff (no double emission from compaction_end + response).
    home.compact(Some("Keep milestone goals".into()))
        .await
        .expect("compact session");
    let snap_compact = wait_for_view(&mut rx, |v| v.active_epoch() == EpochId(2)).await;
    let cutoffs: Vec<_> = snap_compact
        .milestones
        .iter()
        .filter(|m| matches!(m.kind, MilestoneKind::EpochCutoff { .. }))
        .collect();
    assert_eq!(
        cutoffs.len(),
        1,
        "expected exactly 1 compaction EpochCutoff"
    );
    match &cutoffs[0].kind {
        MilestoneKind::EpochCutoff {
            previous_epoch,
            new_epoch,
            reason,
            summary,
            tokens_before,
            tokens_after,
            ..
        } => {
            assert_eq!(*previous_epoch, EpochId(1));
            assert_eq!(*new_epoch, EpochId(2));
            assert_eq!(*reason, CutoffReason::CompactionManual);
            assert!(
                summary
                    .as_deref()
                    .is_some_and(|s| s.contains("Keep milestone goals"))
            );
            assert_eq!(*tokens_before, Some(96_000));
            assert_eq!(*tokens_after, Some(18_000));
        }
        _ => unreachable!(),
    }

    // Let sidecar hibernate, then run Turn 2: MUST resume `home-e1` so compacted Pi session is kept!
    wait_for_health(&client, 0).await;
    home.send_prompt("inspect-env").await.expect("turn 2");
    let snap2 = wait_for_view(&mut rx, |v| {
        v.active_turn.is_none()
            && v.milestones
                .iter()
                .filter(|m| matches!(m.kind, MilestoneKind::MessageCompleted { .. }))
                .count()
                == 2
    })
    .await;
    let msg2: serde_json::Value = serde_json::from_str(
        snap2
            .milestones
            .iter()
            .rev()
            .find_map(|m| match &m.kind {
                MilestoneKind::MessageCompleted { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .expect("turn 2 reply"),
    )
    .expect("parse inspect-env json");
    assert_eq!(
        msg2["session_id"], "home-e1",
        "compacted session must stay on home-e1 across hibernation; got {msg2}"
    );

    // Manual Fresh Cutoff advances BOTH active_epoch (2 -> 3) AND context_gen (1 -> 2),
    // opening a brand-new blank Pi session (`home-e2`).
    let new_epoch = home
        .insert_cutoff(Some("Blank slate".into()))
        .await
        .expect("fresh cutoff");
    assert_eq!(new_epoch, EpochId(3));

    home.send_prompt("inspect-env").await.expect("turn 3");
    let snap3 = wait_for_view(&mut rx, |v| {
        v.active_turn.is_none()
            && v.milestones
                .iter()
                .filter(|m| matches!(m.kind, MilestoneKind::MessageCompleted { .. }))
                .count()
                == 3
    })
    .await;
    let msg3: serde_json::Value = serde_json::from_str(
        snap3
            .milestones
            .iter()
            .rev()
            .find_map(|m| match &m.kind {
                MilestoneKind::MessageCompleted { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .expect("turn 3 reply"),
    )
    .expect("parse inspect-env json");
    assert_eq!(
        msg3["session_id"], "home-e2",
        "manual cutoff must advance Pi session to home-e2; got {msg3}"
    );

    home.close();
    engine.shutdown().await;
}

#[tokio::test]
async fn memory_overview_and_topic_queries_through_daemon_client() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("memory.db");
    let memory_dir = dir.path().join("memory");
    fs::create_dir_all(memory_dir.join("topics")).expect("mkdir topics");
    fs::write(
        memory_dir.join("core.md"),
        "# Core\n- Prefers concise responses\n- Theme: bamboo\n",
    )
    .expect("write core");
    fs::write(
        memory_dir.join("topics/rust-notes.md"),
        "# Rust Notes\nUse deep modules and zero hardcoded colors.\n",
    )
    .expect("write topic");

    let cfg = EngineConfig::new(&db_path).with_memory_dir(&memory_dir);
    let engine = SessionEngine::open(cfg, Arc::new(FakeAgentAdapter::echo()))
        .await
        .expect("open engine");
    let client = DaemonClient::new(Arc::new(InMemoryAdapter::new(engine.clone())), "test-mem");

    let overview = client.memory_overview().await.expect("memory overview");
    assert_eq!(overview.core_lines, 3);
    assert!(overview.core_content.contains("Theme: bamboo"));
    assert_eq!(overview.topics.len(), 1);
    assert_eq!(overview.topics[0].slug, "rust-notes");
    assert_eq!(overview.topics[0].title, "Rust Notes");

    let topic = client
        .memory_topic("rust-notes")
        .await
        .expect("memory topic");
    assert!(topic.content.contains("zero hardcoded colors"));

    let missing = client.memory_topic("does-not-exist").await;
    assert!(missing.is_err());

    engine.shutdown().await;
}
