use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ai_bot_client::{
    BuiltinPreset, Colourscheme, DaemonClient, DaemonTransport, FrameStream, SessionView,
    TransportError,
};
use ai_bot_daemon::{AgentInput, AgentOutput, EngineConfig, FakeAgentAdapter, SessionEngine};
use ai_bot_desktop::{
    ArtifactLoadState, CardFormState, DaemonConnection, DisclosureState, HeadlessSnapshotAdapter,
    LaunchConfig, MemoryInspectorView, StreamEntry, UiRenderer, WorkspaceFrame,
};
use ai_bot_protocol::{
    AttachScope, ButtonTone, CommandAck, CommandEnvelope, CutoffReason, DeltaKind, EpochId,
    KeyValueRow, MemoryBounds, MemoryOverview, MemoryTopicContent, MemoryTopicSummary, MessageRole,
    NativeDialogSpec, PanelId, ReadQuery, ReadResult, SelectOption, StackDirection, TextRole,
    ThemeToken, TokenUsage, ToolCallId, TurnOutcome, UiCardId, UiCardSpec, UiNode, UiSurface,
};
use async_trait::async_trait;
use futures_util::StreamExt;
use tempfile::TempDir;
use tokio::sync::watch;

#[derive(Clone)]
struct InMemoryAdapter {
    engine: SessionEngine,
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
    rx: &mut watch::Receiver<Arc<SessionView>>,
    pred: impl Fn(&SessionView) -> bool,
) -> Arc<SessionView> {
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
async fn headless_renderer_covers_progressive_disclosure_sdui_cutoffs_and_themes() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("desktop-e2e.db");

    let card_inline = UiCardId("card-diff-approval".into());
    let card_modal = UiCardId("card-confirm-deploy".into());
    let card_panel = UiCardId("card-ext-panel".into());
    let panel_id = PanelId("panel-ext-review".into());
    let tool_id = ToolCallId("call-git-diff".into());

    let c_inline = card_inline.clone();
    let c_modal = card_modal.clone();
    let c_panel = card_panel.clone();
    let p_id = panel_id.clone();
    let t_id = tool_id.clone();

    let runtime = FakeAgentAdapter::with_handler(Arc::new(move |_spec, mut rx, tx| {
        let c_inline = c_inline.clone();
        let c_modal = c_modal.clone();
        let c_panel = c_panel.clone();
        let p_id = p_id.clone();
        let t_id = t_id.clone();

        tokio::spawn(async move {
            while let Some(input) = rx.recv().await {
                if let AgentInput::StartTurn { turn_id, .. } = input {
                    let _ = tx
                        .send(AgentOutput::Delta {
                            turn_id: turn_id.clone(),
                            kind: DeltaKind::Thinking {
                                chunk: "Inspecting workspace diff carefully...".into(),
                            },
                        })
                        .await;
                    let _ = tx
                        .send(AgentOutput::ToolStarted {
                            turn_id: turn_id.clone(),
                            tool_call_id: t_id.clone(),
                            tool_name: "git_diff".into(),
                            args_summary: "crates/ai-bot-desktop".into(),
                        })
                        .await;
                    let _ = tx
                        .send(AgentOutput::ToolCompleted {
                            turn_id: turn_id.clone(),
                            tool_call_id: t_id.clone(),
                            ok: true,
                            output_summary: "2 files changed".into(),
                            full_output: Some((
                                "text/x-diff".into(),
                                "+fn render() {}\n-fn stub() {}".into(),
                            )),
                        })
                        .await;
                    let _ = tx
                        .send(AgentOutput::MessageCompleted {
                            turn_id: turn_id.clone(),
                            role: MessageRole::Assistant,
                            content: "## Ready\n\nUpdated **GPUI** shell with `ThemeToken`.\n\n```rust\nlet x = 1;\n```".into(),
                            thinking: Some("Checked every semantic token against TOML.".into()),
                            usage: TokenUsage::default(),
                        })
                        .await;
                    let _ = tx
                        .send(AgentOutput::UiCardRequested {
                            turn_id: Some(turn_id.clone()),
                            card_id: c_inline.clone(),
                            surface: UiSurface::InlineCard,
                            spec: UiCardSpec::Declarative {
                                schema_version: 1,
                                title: Some("Extension Proposal".into()),
                                root: UiNode::Stack {
                                    direction: StackDirection::Column,
                                    gap: 8,
                                    children: vec![
                                        UiNode::Badge {
                                            label: "Verified".into(),
                                            tone: ThemeToken::StatusSuccess,
                                        },
                                        UiNode::Diff {
                                            path: Some("ext/weather.ts".into()),
                                            unified_diff: "@@ -1 +1 @@\n-old\n+new".into(),
                                        },
                                        UiNode::KeyValue {
                                            rows: vec![KeyValueRow {
                                                key: "Typecheck".into(),
                                                value: "Passed".into(),
                                                tone: Some(ThemeToken::StatusSuccess),
                                            }],
                                        },
                                        UiNode::Collapsible {
                                            summary: "Audit notes".into(),
                                            default_open: false,
                                            children: vec![UiNode::Text {
                                                content: "No unsafe calls".into(),
                                                role: TextRole::Muted,
                                                color: None,
                                            }],
                                        },
                                        UiNode::Select {
                                            field_id: "scope".into(),
                                            label: Some("Scope".into()),
                                            options: vec![
                                                SelectOption {
                                                    id: "home".into(),
                                                    label: "Home Stream".into(),
                                                    description: None,
                                                },
                                                SelectOption {
                                                    id: "all".into(),
                                                    label: "All Sessions".into(),
                                                    description: None,
                                                },
                                            ],
                                            selected_id: Some("home".into()),
                                        },
                                        UiNode::Toggle {
                                            field_id: "auto_reload".into(),
                                            label: "Auto reload".into(),
                                            checked: true,
                                        },
                                        UiNode::Button {
                                            action_id: "approve".into(),
                                            label: "Approve".into(),
                                            tone: ButtonTone::Primary,
                                            disabled: false,
                                        },
                                    ],
                                },
                            },
                            blocking: false,
                        })
                        .await;
                    let _ = tx
                        .send(AgentOutput::UiCardRequested {
                            turn_id: Some(turn_id.clone()),
                            card_id: c_modal.clone(),
                            surface: UiSurface::ModalDialog,
                            spec: UiCardSpec::NativeDialog(NativeDialogSpec::Confirm {
                                title: "Run tests?".into(),
                                message: "Execute workspace tests now.".into(),
                            }),
                            blocking: true,
                        })
                        .await;
                    let _ = tx
                        .send(AgentOutput::UiCardRequested {
                            turn_id: Some(turn_id.clone()),
                            card_id: c_panel.clone(),
                            surface: UiSurface::ContextualPanel {
                                panel_id: p_id.clone(),
                                title: "Extension Status".into(),
                            },
                            spec: UiCardSpec::Declarative {
                                schema_version: 1,
                                title: None,
                                root: UiNode::Progress {
                                    label: Some("Ready".into()),
                                    fraction: Some(1.0),
                                },
                            },
                            blocking: false,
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

    let engine = SessionEngine::open(EngineConfig::new(&db_path), Arc::new(runtime))
        .await
        .expect("open engine");
    let transport = Arc::new(InMemoryAdapter {
        engine: engine.clone(),
    });
    let client = DaemonClient::new(transport, "desktop-test");

    let sessions = client.list_sessions().await.expect("list sessions");
    let home = client.open_home().await.expect("open home");
    let mut rx = home.subscribe_views();

    home.send_prompt("Show desktop review")
        .await
        .expect("send prompt");

    let snap = wait_for_view(&mut rx, |v| {
        v.active_turn.is_none()
            && v.pending_cards.len() >= 2
            && v.contextual_panels.contains_key(&panel_id)
    })
    .await;

    let mut disclosure = DisclosureState::default();
    let mut artifacts = BTreeMap::new();
    let card_forms: BTreeMap<UiCardId, CardFormState> = BTreeMap::new();
    let renderer = HeadlessSnapshotAdapter;

    // 1. Default progressive disclosure: tool pill & thinking trace are collapsed.
    let frame = WorkspaceFrame::project(
        sessions.clone(),
        &snap,
        BuiltinPreset::Bamboo,
        &disclosure,
        &artifacts,
        &card_forms,
    );
    let bamboo_out = renderer.render_frame(&frame, &Colourscheme::builtin(BuiltinPreset::Bamboo));
    let text = bamboo_out.to_pretty_text();
    assert!(text.contains("[tool:collapsed:ok] git_diff (crates/ai-bot-desktop)"));
    assert!(text.contains("[thinking:collapsed]"));
    assert!(text.contains("[md:h2] Ready"));
    assert!(text.contains("[md:code:rust] let x = 1;"));
    assert!(text.contains("collapsible:closed(Audit notes)"));
    assert!(text.contains("[modal] confirm(Run tests?: Execute workspace tests now.)"));
    assert!(text.contains("[panel:panel-ext-review] Extension Status"));
    assert!(
        bamboo_out
            .resolved_tokens_used
            .contains(&ThemeToken::DiffAddBg)
    );
    assert!(
        bamboo_out
            .resolved_tokens_used
            .contains(&ThemeToken::DiffRemoveFg)
    );

    // 2. Live Colourscheme switching yields distinct semantic palette resolution across all 3 presets.
    let gruvbox_out = renderer.render_frame(&frame, &Colourscheme::builtin(BuiltinPreset::Gruvbox));
    let onedark_out = renderer.render_frame(&frame, &Colourscheme::builtin(BuiltinPreset::OneDark));
    assert_ne!(bamboo_out.canvas_rgba, gruvbox_out.canvas_rgba);
    assert_ne!(gruvbox_out.canvas_rgba, onedark_out.canvas_rgba);
    assert_ne!(bamboo_out.accent_rgba, onedark_out.accent_rgba);

    // 3. Expand tool pill & lazily fetch Artifact via DaemonClient::fetch_artifact.
    let artifact_id = frame
        .entries
        .iter()
        .find_map(|e| match e {
            StreamEntry::ToolPill {
                tool_call_id,
                details_ref,
                ..
            } if *tool_call_id == tool_id => details_ref.clone(),
            _ => None,
        })
        .expect("tool pill should carry artifact ref");
    let thinking_seq = frame
        .entries
        .iter()
        .find_map(|e| match e {
            StreamEntry::AssistantMessage {
                seq,
                thinking: Some(_),
                ..
            } => Some(*seq),
            _ => None,
        })
        .expect("assistant message should carry thinking");

    disclosure.toggle_tool(tool_id.clone());
    disclosure.toggle_thinking(thinking_seq);
    let (mime, content) = client
        .fetch_artifact(artifact_id.clone())
        .await
        .expect("fetch artifact");
    artifacts.insert(artifact_id, ArtifactLoadState::Loaded { mime, content });

    let expanded_frame = WorkspaceFrame::project(
        sessions.clone(),
        &snap,
        BuiltinPreset::Bamboo,
        &disclosure,
        &artifacts,
        &card_forms,
    );
    let expanded_text = renderer
        .render_frame(
            &expanded_frame,
            &Colourscheme::builtin(BuiltinPreset::Bamboo),
        )
        .to_pretty_text();
    assert!(expanded_text.contains("[tool:open:ok] git_diff"));
    assert!(expanded_text.contains("artifact(text/x-diff): +fn render()"));
    assert!(expanded_text.contains("[thinking:open] Checked every semantic token"));

    // 4. Resolve modal confirm, dispatch inline SDUI card, dismiss panel, and place Epoch Cutoff.
    home.pending_card(&card_modal)
        .expect("modal handle")
        .confirm(true)
        .await
        .expect("confirm modal");
    home.pending_card(&card_inline)
        .expect("inline handle")
        .dispatch(
            "approve",
            serde_json::json!({"scope": "home", "auto_reload": true}),
        )
        .await
        .expect("dispatch card action");
    home.dismiss_panel(panel_id.clone())
        .await
        .expect("dismiss panel");
    let new_epoch = home
        .insert_cutoff(Some("After review".into()))
        .await
        .expect("place cutoff");
    assert_eq!(new_epoch, EpochId(2));

    let final_snap = wait_for_view(&mut rx, |v| {
        v.meta
            .as_ref()
            .is_some_and(|m| m.active_epoch == EpochId(2))
            && v.contextual_panels.is_empty()
            && !v.pending_cards.iter().any(|c| c.card_id == card_modal)
            && !v.pending_cards.iter().any(|c| c.card_id == card_inline)
    })
    .await;

    let final_frame = WorkspaceFrame::project(
        sessions,
        &final_snap,
        BuiltinPreset::Gruvbox,
        &disclosure,
        &artifacts,
        &card_forms,
    );
    let final_out =
        renderer.render_frame(&final_frame, &Colourscheme::builtin(BuiltinPreset::Gruvbox));
    let final_text = final_out.to_pretty_text();
    assert!(final_out.modal_titles.is_empty());
    assert!(final_out.panel_titles.is_empty());
    assert!(final_text.contains("[cutoff] Epoch 1 -> Epoch 2 · After review"));
    assert!(final_text.contains("resolved: Action: approve"));

    home.close();
    engine.shutdown().await;
}

#[test]
fn zero_hardcoded_colors_in_desktop_sources() {
    let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let forbidden = [
        "gpui::rgb(",
        "gpui::hsla(",
        "gpui::white(",
        "gpui::black(",
        "gpui::red(",
        "gpui::green(",
        "gpui::blue(",
        "gpui::yellow(",
        " rgb(",
        " hsla(",
    ];

    for entry in std::fs::read_dir(&src_dir).expect("read src dir") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let filename = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let source = std::fs::read_to_string(&path).expect("read rs file");

        for pattern in forbidden {
            assert!(
                !source.contains(pattern),
                "forbidden hardcoded color pattern `{pattern}` found in {}",
                path.display()
            );
        }

        let rgba_calls = source.matches("gpui::rgba(").count();
        if filename == "renderer.rs" {
            assert_eq!(
                rgba_calls, 1,
                "gpui::rgba conversion should appear exactly once in GpuiTheme::color"
            );
        } else {
            assert_eq!(
                rgba_calls,
                0,
                "gpui::rgba must only be used inside GpuiTheme::color, not in {}",
                path.display()
            );
        }
    }
}

#[tokio::test]
async fn local_daemon_auto_spawn_roundtrip_over_loopback_ws() {
    let daemon_bin = ai_bot_desktop::daemon_launcher::resolve_daemon_binary(None);
    if !daemon_bin.is_file() {
        // When `ai-bot-desktop` tests run without pre-building `ai-bot-daemon`, skip cleanly.
        return;
    }

    let dir = TempDir::new().expect("tempdir");
    let cfg = LaunchConfig {
        daemon_bin: Some(daemon_bin),
        data_dir: Some(dir.path().to_path_buf()),
        runtime_mode: Some("fake".into()),
        ..Default::default()
    };

    let conn = DaemonConnection::connect_or_spawn(cfg)
        .await
        .expect("auto-spawn local daemon");
    assert!(conn.is_local_managed());

    let client = conn.client("desktop-autospawn-test");
    let home = client.open_home().await.expect("open home over WS");
    let mut rx = home.subscribe_views();

    home.send_prompt("ping local daemon")
        .await
        .expect("send prompt");
    let snap = wait_for_view(&mut rx, |v| {
        v.active_turn.is_none() && v.milestones.len() >= 3
    })
    .await;
    assert!(snap.milestones.len() >= 3);

    home.close();
    drop(conn);
}

#[tokio::test]
async fn compaction_divider_telemetry_and_memory_inspector_projection() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("desktop-m4.db");

    let adapter = FakeAgentAdapter::with_handler(Arc::new(|_spec, mut rx, tx| {
        tokio::spawn(async move {
            while let Some(input) = rx.recv().await {
                match input {
                    AgentInput::StartTurn { turn_id, .. } => {
                        let usage = TokenUsage {
                            input_tokens: 1_500,
                            output_tokens: 400,
                            cache_read_tokens: 8_500,
                            cache_write_tokens: 0,
                        };
                        let _ = tx
                            .send(AgentOutput::MessageCompleted {
                                turn_id: turn_id.clone(),
                                role: MessageRole::Assistant,
                                content: "Cached response.".into(),
                                thinking: None,
                                usage,
                            })
                            .await;
                        let _ = tx
                            .send(AgentOutput::TurnFinished {
                                turn_id,
                                outcome: TurnOutcome::Completed,
                                error: None,
                                total_usage: usage,
                            })
                            .await;
                    }
                    AgentInput::Compact { .. } => {
                        let _ = tx
                            .send(AgentOutput::CompactionCompleted {
                                reason: CutoffReason::CompactionManual,
                                summary: "## Goal\nShip Milestone 4 cleanly".into(),
                                tokens_before: Some(120_000),
                                tokens_after: Some(22_000),
                                usage: TokenUsage::default(),
                            })
                            .await;
                    }
                    AgentInput::Shutdown => break,
                    _ => {}
                }
            }
        })
    }));

    let engine = SessionEngine::open(EngineConfig::new(&db_path), Arc::new(adapter))
        .await
        .expect("open engine");
    let client = DaemonClient::new(
        Arc::new(InMemoryAdapter {
            engine: engine.clone(),
        }),
        "desktop-m4",
    );
    let home = client.open_home().await.expect("open home");
    let mut rx = home.subscribe_views();

    home.send_prompt("hello cached").await.expect("send prompt");
    let view_after_turn = wait_for_view(&mut rx, |v| {
        v.active_turn.is_none() && v.milestones.len() >= 3
    })
    .await;

    let renderer = HeadlessSnapshotAdapter;
    let scheme = Colourscheme::builtin(BuiltinPreset::Bamboo);
    let disclosure = DisclosureState::default();
    let frame1 = WorkspaceFrame::project(
        client.list_sessions().await.expect("sessions"),
        &view_after_turn,
        BuiltinPreset::Bamboo,
        &disclosure,
        &BTreeMap::new(),
        &BTreeMap::new(),
    );
    let snap1 = renderer.render_frame(&frame1, &scheme);
    assert_eq!(
        snap1.telemetry_summary.as_deref(),
        Some("10.0k ctx · 85% cached")
    );
    assert!(
        snap1
            .resolved_tokens_used
            .contains(&ThemeToken::StatusSuccess)
    );

    // Trigger compaction and verify collapsed -> expanded summary divider + Memory drawer snapshot.
    home.compact(None).await.expect("compact");
    let view_after_compact = wait_for_view(&mut rx, |v| v.active_epoch() == EpochId(2)).await;
    let cutoff_seq = view_after_compact
        .milestones
        .iter()
        .find(|m| matches!(m.kind, ai_bot_protocol::MilestoneKind::EpochCutoff { .. }))
        .expect("compaction cutoff")
        .seq;

    let memory_view = MemoryInspectorView {
        open: true,
        loading: false,
        overview: Some(MemoryOverview {
            core_content: "# Core\n- Theme: bamboo\n".into(),
            core_lines: 2,
            core_bytes: 23,
            bounds: MemoryBounds::default(),
            topics: vec![MemoryTopicSummary {
                slug: "homelab".into(),
                title: "Homelab".into(),
                lines: 4,
                bytes: 80,
            }],
        }),
        selected_topic: Some(MemoryTopicContent {
            slug: "homelab".into(),
            title: "Homelab".into(),
            content: "# Homelab\nTailscale + Podman".into(),
            lines: 2,
            bytes: 28,
        }),
        loading_topic: None,
        error: None,
    };

    let collapsed_frame = WorkspaceFrame::project(
        client.list_sessions().await.expect("sessions"),
        &view_after_compact,
        BuiltinPreset::Bamboo,
        &disclosure,
        &BTreeMap::new(),
        &BTreeMap::new(),
    )
    .with_memory(memory_view.clone());
    let collapsed_snap = renderer.render_frame(&collapsed_frame, &scheme);
    let collapsed_text = collapsed_snap.to_pretty_text();
    assert!(
        collapsed_text.contains("[cutoff] Epoch 1 -> Epoch 2 · Compacted (120.0k -> 22.0k tok)")
    );
    assert!(collapsed_text.contains("[cutoff-summary:collapsed]"));
    assert!(collapsed_text.contains("[memory:core] 2/120 lines · 23/8192 bytes"));
    assert!(collapsed_text.contains("[memory:topic-open:homelab] # Homelab"));

    let mut expanded_disclosure = disclosure.clone();
    expanded_disclosure.toggle_cutoff(cutoff_seq);
    let expanded_frame = WorkspaceFrame::project(
        client.list_sessions().await.expect("sessions"),
        &view_after_compact,
        BuiltinPreset::Bamboo,
        &expanded_disclosure,
        &BTreeMap::new(),
        &BTreeMap::new(),
    )
    .with_memory(memory_view);
    let expanded_text = renderer
        .render_frame(&expanded_frame, &scheme)
        .to_pretty_text();
    assert!(expanded_text.contains("[cutoff-summary:open] ## Goal\nShip Milestone 4 cleanly"));

    home.close();
    engine.shutdown().await;
}
