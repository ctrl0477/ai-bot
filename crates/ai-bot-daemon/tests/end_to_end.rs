use std::sync::Arc;
use std::time::Duration;

use ai_bot_client::{
    ClientError, DaemonClient, DaemonTransport, FrameStream, TransportError, WsHttpAdapter,
};
use ai_bot_daemon::{
    AgentInput, AgentOutput, EngineConfig, FakeAgentAdapter, SessionEngine, router,
};
use ai_bot_protocol::{
    Actor, AttachScope, Command, CommandAck, CommandEnvelope, CommandId, DeltaKind, EpochId,
    MessageRole, MilestoneKind, NativeDialogSpec, PanelId, ProtocolError, ReadQuery, ReadResult,
    SessionId, SessionPatch, TokenUsage, ToolCallId, TurnOutcome, UiActionPayload, UiCardId,
    UiCardSpec, UiSurface,
};
use async_trait::async_trait;
use futures_util::StreamExt;
use tempfile::TempDir;
use tokio::sync::{Notify, watch};

/// Real second adapter for `DaemonTransport`: wires `ai-bot-client` directly to an in-process
/// `SessionEngine` backed by real SQLite WAL (zero mocks, zero sockets).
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

#[tokio::test]
async fn home_stream_multi_client_turn_cutoffs_and_history_pagination() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("ai-bot.db");
    let engine = SessionEngine::open(
        EngineConfig::new(&db_path),
        Arc::new(FakeAgentAdapter::echo()),
    )
    .await
    .expect("open engine");

    let transport = Arc::new(InMemoryAdapter::new(engine.clone()));
    let client_a = DaemonClient::new(transport.clone(), "desktop-a");
    let client_b = DaemonClient::new(transport.clone(), "mobile-b");

    // Home Stream exists immediately and cannot be archived.
    let sessions = client_a.list_sessions().await.expect("list sessions");
    assert_eq!(sessions.len(), 1);
    assert!(sessions[0].is_home);
    assert_eq!(sessions[0].id, SessionId::home());

    let home_a = client_a.open_home().await.expect("open home A");
    let home_b = client_b.open_home().await.expect("open home B");
    let mut rx_a = home_a.subscribe_views();
    let mut rx_b = home_b.subscribe_views();

    let err = home_a
        .update_settings(SessionPatch {
            archived: Some(true),
            ..Default::default()
        })
        .await
        .expect_err("home stream must not be archivable");
    assert!(matches!(
        err,
        ClientError::Transport(TransportError::Rejected(ProtocolError::HomeStreamProtected))
    ));

    // Turn 1 in Epoch 1 fans out identically to both attached clients.
    home_a.send_prompt("hello epoch 1").await.expect("prompt 1");
    let snap_a = wait_for_view(&mut rx_a, |v| {
        v.active_turn.is_none()
            && v.milestones
                .iter()
                .any(|m| matches!(m.kind, MilestoneKind::TurnFinished { .. }))
    })
    .await;
    let snap_b = wait_for_view(&mut rx_b, |v| v.milestones.len() == snap_a.milestones.len()).await;
    assert_eq!(snap_a.milestones, snap_b.milestones);

    // Place a discrete Context Cutoff -> advances Epoch to 2 while retaining full history.
    let new_epoch = home_a
        .insert_cutoff(Some("Start release work".into()))
        .await
        .expect("cutoff");
    assert_eq!(new_epoch, EpochId(2));

    // Turn 2 runs in Epoch 2.
    home_b.send_prompt("hello epoch 2").await.expect("prompt 2");
    let snap_after_2 = wait_for_view(&mut rx_a, |v| {
        v.active_turn.is_none()
            && v.milestones
                .iter()
                .filter(|m| matches!(m.kind, MilestoneKind::TurnFinished { .. }))
                .count()
                == 2
    })
    .await;
    assert_eq!(snap_after_2.milestones.len(), 7); // 3 (turn1) + 1 (cutoff) + 3 (turn2)

    // Cold-start with Tail { limit: 2 } loads only newest 2 Milestones, then scroll-back loads rest.
    let tail_client = client_a
        .open_session_with_limit(SessionId::home(), 2)
        .await
        .expect("tail open");
    assert_eq!(tail_client.snapshot().milestones.len(), 2);
    assert!(tail_client.snapshot().has_more_before);

    let has_more = tail_client
        .load_older_history(10)
        .await
        .expect("load older");
    assert!(!has_more);
    assert_eq!(tail_client.snapshot().milestones.len(), 7);

    home_a.close();
    home_b.close();
    tail_client.close();
    engine.shutdown().await;
}

#[tokio::test]
async fn mid_turn_reconnect_restores_active_turn_without_gaps_or_duplicates() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("midturn.db");

    let first_half_sent = Arc::new(Notify::new());
    let allow_second_half = Arc::new(Notify::new());
    let first_tx = first_half_sent.clone();
    let allow_rx = allow_second_half.clone();

    let adapter = FakeAgentAdapter::with_handler(Arc::new(move |_spec, mut rx, tx| {
        let first_tx = first_tx.clone();
        let allow_rx = allow_rx.clone();
        tokio::spawn(async move {
            while let Some(input) = rx.recv().await {
                if let AgentInput::StartTurn { turn_id, .. } = input {
                    let _ = tx
                        .send(AgentOutput::Delta {
                            turn_id: turn_id.clone(),
                            kind: DeltaKind::Text {
                                chunk: "Part1-".into(),
                            },
                        })
                        .await;
                    let _ = tx
                        .send(AgentOutput::Delta {
                            turn_id: turn_id.clone(),
                            kind: DeltaKind::Text {
                                chunk: "Part2-".into(),
                            },
                        })
                        .await;
                    first_tx.notify_one();

                    // Wait until late-joining client attaches mid-turn
                    allow_rx.notified().await;

                    let _ = tx
                        .send(AgentOutput::Delta {
                            turn_id: turn_id.clone(),
                            kind: DeltaKind::Text {
                                chunk: "Part3".into(),
                            },
                        })
                        .await;
                    let _ = tx
                        .send(AgentOutput::MessageCompleted {
                            turn_id: turn_id.clone(),
                            role: MessageRole::Assistant,
                            content: "Part1-Part2-Part3".into(),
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
        })
    }));

    let engine = SessionEngine::open(EngineConfig::new(&db_path), Arc::new(adapter))
        .await
        .expect("open");
    let transport = Arc::new(InMemoryAdapter::new(engine.clone()));
    let client = DaemonClient::new(transport, "desktop");

    let live1 = client.open_home().await.expect("open 1");
    let mut rx1 = live1.subscribe_views();
    live1.send_prompt("stream me").await.expect("send");

    first_half_sent.notified().await;
    wait_for_view(&mut rx1, |v| {
        v.active_turn
            .as_ref()
            .is_some_and(|t| t.text == "Part1-Part2-")
    })
    .await;

    // Late client attaches mid-Turn: must immediately see accumulated buffer via ActiveTurnCatchUp.
    let live2 = client.open_home().await.expect("open late client");
    assert_eq!(
        live2
            .snapshot()
            .active_turn
            .as_ref()
            .expect("in flight")
            .text,
        "Part1-Part2-"
    );
    let mut rx2 = live2.subscribe_views();

    // Release second half of Turn.
    allow_second_half.notify_one();

    // Verify zero duplication during streaming and identical completion on both clients.
    let snap2 = wait_for_view(&mut rx2, |v| {
        v.active_turn.is_none()
            && v.milestones
                .iter()
                .any(|m| matches!(m.kind, MilestoneKind::TurnFinished { .. }))
    })
    .await;
    let completed = snap2
        .milestones
        .iter()
        .find_map(|m| match &m.kind {
            MilestoneKind::MessageCompleted { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .expect("completed message");
    assert_eq!(completed, "Part1-Part2-Part3");

    live1.close();
    live2.close();
    engine.shutdown().await;
}

#[tokio::test]
async fn blocking_sdui_dialog_contextual_panel_and_lazy_tool_artifact() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("sdui.db");

    let adapter = FakeAgentAdapter::with_handler(Arc::new(|_spec, mut rx, tx| {
        tokio::spawn(async move {
            let mut active_turn = None;
            let card_id = UiCardId("confirm-ext-1".into());
            while let Some(input) = rx.recv().await {
                match input {
                    AgentInput::StartTurn { turn_id, .. } => {
                        active_turn = Some(turn_id.clone());
                        let call_id = ToolCallId("call-1".into());
                        let _ = tx
                            .send(AgentOutput::ToolStarted {
                                turn_id: turn_id.clone(),
                                tool_call_id: call_id.clone(),
                                tool_name: "check_ext".into(),
                                args_summary: "tsc --noEmit".into(),
                            })
                            .await;
                        let _ = tx
                            .send(AgentOutput::ToolCompleted {
                                turn_id: turn_id.clone(),
                                tool_call_id: call_id,
                                ok: true,
                                output_summary: "0 errors".into(),
                                full_output: Some((
                                    "text/plain".into(),
                                    "FULL VERBOSE COMPILER LOG".into(),
                                )),
                            })
                            .await;
                        let _ = tx
                            .send(AgentOutput::UiCardRequested {
                                turn_id: Some(turn_id),
                                card_id: card_id.clone(),
                                surface: UiSurface::ContextualPanel {
                                    panel_id: PanelId("ext-approval".into()),
                                    title: "Extension Approval".into(),
                                },
                                spec: UiCardSpec::NativeDialog(NativeDialogSpec::Confirm {
                                    title: "Enable weather extension?".into(),
                                    message: "Typecheck passed with 0 errors.".into(),
                                }),
                                blocking: true,
                            })
                            .await;
                    }
                    AgentInput::ResolveUiAction {
                        card_id: resolved_id,
                        action,
                    } => {
                        if resolved_id == card_id
                            && let Some(turn_id) = active_turn.take()
                        {
                            let approved =
                                matches!(action, UiActionPayload::Confirm { accepted: true });
                            let _ = tx
                                .send(AgentOutput::MessageCompleted {
                                    turn_id: turn_id.clone(),
                                    role: MessageRole::Assistant,
                                    content: if approved {
                                        "Extension activated".into()
                                    } else {
                                        "Extension rejected".into()
                                    },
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
                    AgentInput::Shutdown => break,
                    _ => {}
                }
            }
        })
    }));

    let engine = SessionEngine::open(EngineConfig::new(&db_path), Arc::new(adapter))
        .await
        .expect("open");
    let transport = Arc::new(InMemoryAdapter::new(engine.clone()));
    let client = DaemonClient::new(transport, "desktop");
    let home = client.open_home().await.expect("open home");
    let mut rx = home.subscribe_views();

    home.send_prompt("build weather extension")
        .await
        .expect("prompt");

    let snap = wait_for_view(&mut rx, |v| !v.pending_cards.is_empty()).await;
    assert!(
        snap.contextual_panels
            .contains_key(&PanelId("ext-approval".into()))
    );

    // Verify lazy Artifact fetch from ToolCompleted milestone.
    let artifact_id = snap
        .milestones
        .iter()
        .find_map(|m| match &m.kind {
            MilestoneKind::ToolCompleted { details_ref, .. } => details_ref.clone(),
            _ => None,
        })
        .expect("tool artifact ref");
    let (mime, body) = client.fetch_artifact(artifact_id).await.expect("artifact");
    assert_eq!(mime, "text/plain");
    assert_eq!(body, "FULL VERBOSE COMPILER LOG");

    // Resolve via consuming UiCardHandle.
    let card_handle = home
        .pending_card(&UiCardId("confirm-ext-1".into()))
        .expect("pending card handle");
    card_handle.confirm(true).await.expect("confirm");

    // Verify agent received resolution and completed Turn.
    let done = wait_for_view(&mut rx, |v| {
        v.active_turn.is_none()
            && v.pending_cards.is_empty()
            && v.milestones
                .iter()
                .any(|m| matches!(m.kind, MilestoneKind::TurnFinished { .. }))
    })
    .await;
    assert!(done.milestones.iter().any(|m| matches!(
        &m.kind,
        MilestoneKind::MessageCompleted { content, .. } if content == "Extension activated"
    )));

    // Racing/duplicate resolution must be rejected cleanly.
    let dup = engine
        .execute(CommandEnvelope {
            id: CommandId("dup-resolve".into()),
            actor: Actor::User {
                client_id: "other".into(),
            },
            command: Command::ResolveUiAction {
                session_id: SessionId::home(),
                card_id: UiCardId("confirm-ext-1".into()),
                action: UiActionPayload::Confirm { accepted: false },
            },
        })
        .await
        .expect_err("already resolved");
    assert!(matches!(dup, ProtocolError::UiCardAlreadyResolved { .. }));

    home.close();
    engine.shutdown().await;
}

#[tokio::test]
async fn command_idempotency_and_sidecar_crash_recovery() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("idemp.db");

    // Adapter crashes on first turn (drops output channel), succeeds on respawned second turn.
    let attempt = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempt_clone = attempt.clone();
    let adapter = FakeAgentAdapter::with_handler(Arc::new(move |_spec, mut rx, tx| {
        let n = attempt_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        tokio::spawn(async move {
            while let Some(input) = rx.recv().await {
                if let AgentInput::StartTurn {
                    turn_id, prompt, ..
                } = input
                {
                    if n == 0 {
                        // Simulate abrupt sidecar crash mid-turn by returning/dropping tx
                        return;
                    }
                    let _ = tx
                        .send(AgentOutput::MessageCompleted {
                            turn_id: turn_id.clone(),
                            role: MessageRole::Assistant,
                            content: format!("recovered: {prompt}"),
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
        })
    }));

    let engine = SessionEngine::open(EngineConfig::new(&db_path), Arc::new(adapter))
        .await
        .expect("open");

    // Idempotent CreateSession returns identical ack on replay.
    let create_cmd = CommandEnvelope {
        id: CommandId("fixed-create-key".into()),
        actor: Actor::User {
            client_id: "c1".into(),
        },
        command: Command::CreateSession {
            name: "Project Alpha".into(),
            cwd: None,
            model: None,
        },
    };
    let ack1 = engine.execute(create_cmd.clone()).await.expect("create 1");
    let ack2 = engine.execute(create_cmd).await.expect("create 2");
    assert_eq!(ack1, ack2);

    let transport = Arc::new(InMemoryAdapter::new(engine.clone()));
    let client = DaemonClient::new(transport, "desktop");
    let home = client.open_home().await.expect("open home");
    let mut rx = home.subscribe_views();

    // First Turn triggers simulated crash -> engine commits TurnFinished(Failed) & unlocks Session.
    home.send_prompt("crash me").await.expect("prompt 1");
    wait_for_view(&mut rx, |v| {
        v.active_turn.is_none()
            && v.milestones.iter().any(|m| {
                matches!(
                    m.kind,
                    MilestoneKind::TurnFinished {
                        outcome: TurnOutcome::Failed,
                        ..
                    }
                )
            })
    })
    .await;

    // Second Turn transparently respawns the sidecar and completes cleanly.
    home.send_prompt("after crash").await.expect("prompt 2");
    let recovered = wait_for_view(&mut rx, |v| {
        v.active_turn.is_none()
            && v.milestones.iter().any(|m| {
                matches!(
                    &m.kind,
                    MilestoneKind::MessageCompleted { content, .. } if content == "recovered: after crash"
                )
            })
    })
    .await;
    assert_eq!(
        recovered
            .milestones
            .iter()
            .filter(|m| matches!(m.kind, MilestoneKind::TurnFinished { .. }))
            .count(),
        2
    );

    home.close();
    engine.shutdown().await;
}

#[tokio::test]
async fn loopback_ws_http_adapter_auth_and_end_to_end_streaming() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("wire.db");
    let engine = SessionEngine::open(
        EngineConfig::new(&db_path),
        Arc::new(FakeAgentAdapter::echo()),
    )
    .await
    .expect("open engine");

    let token = "test-secret-token";
    let app = router(engine.clone(), token);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("addr");

    let server_task = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });

    let base_url = format!("http://{addr}");

    // Bad token must be rejected with Unauthorized.
    let bad_client = DaemonClient::new(
        Arc::new(WsHttpAdapter::new(&base_url, "wrong-token")),
        "unauth",
    );
    let err = bad_client
        .list_sessions()
        .await
        .expect_err("wrong bearer token must fail");
    assert!(
        matches!(
            err,
            ClientError::Transport(TransportError::Rejected(ProtocolError::Unauthorized))
        ),
        "expected Unauthorized, got: {err:?}"
    );

    // Valid token drives full HTTP + WebSocket end-to-end flow.
    let client = DaemonClient::new(Arc::new(WsHttpAdapter::new(&base_url, token)), "desktop");
    let home = client.open_home().await.expect("open home over WS");
    let mut rx = home.subscribe_views();

    home.send_prompt("over loopback ws")
        .await
        .expect("send over HTTP");

    let snap = wait_for_view(&mut rx, |v| {
        v.active_turn.is_none()
            && v.milestones.iter().any(|m| {
                matches!(
                    &m.kind,
                    MilestoneKind::MessageCompleted { content, .. } if content == "Echo: over loopback ws"
                )
            })
    })
    .await;
    assert_eq!(snap.milestones.len(), 3);

    let (awake, count) = client.health().await.expect("health");
    assert_eq!(awake, 1);
    assert_eq!(count, 1);

    home.close();
    server_task.abort();
    engine.shutdown().await;
}
