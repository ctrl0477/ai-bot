use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ai_bot_protocol::{
    ActiveTurnCatchUp, Actor, ArtifactId, AttachScope, Command, CommandAck, CommandEffect,
    CommandEnvelope, CutoffReason, DeltaEvent, DeltaKind, EpochId, MemoryBounds, MilestoneKind,
    MilestoneRecord, ModelConfig, PanelId, ProtocolError, ReadQuery, ReadResult, SecretCredential,
    Seq, SessionId, SessionMeta, SessionPatch, StackDirection, StreamCursor, StreamFrame, TextRole,
    ThemeToken, ToolCallId, TurnId, TurnOutcome, UiCardId, UiCardSpec, UiNode, UiSurface,
};
use futures_core::Stream;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{Row, SqlitePool};
use thiserror::Error;
use tokio::sync::{Mutex, RwLock, broadcast, mpsc, watch};
use tracing::info;
use uuid::Uuid;

use crate::memory::MemoryStore;
use crate::runtime::{AgentInput, AgentOutput, AgentRuntime, AgentSpawnSpec, RuntimeError};
use crate::secrets::{SecretsError, SecretsStore};

pub type EngineEventStream = Pin<Box<dyn Stream<Item = Result<StreamFrame, ProtocolError>> + Send>>;

#[derive(Debug, Error)]
pub enum EngineInitError {
    #[error("sqlite error: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("migration error: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    #[error("secrets store error: {0}")]
    Secrets(#[from] SecretsError),
}

#[derive(Clone, Debug)]
pub struct EngineConfig {
    pub sqlite_path: PathBuf,
    pub secrets_dir: Option<PathBuf>,
    pub memory_dir: Option<PathBuf>,
    pub memory_bounds: MemoryBounds,
    pub broadcast_capacity: usize,
    pub idle_hibernation_after: Duration,
}

impl EngineConfig {
    pub fn new(sqlite_path: impl Into<PathBuf>) -> Self {
        Self {
            sqlite_path: sqlite_path.into(),
            secrets_dir: None,
            memory_dir: None,
            memory_bounds: MemoryBounds::default(),
            broadcast_capacity: 512,
            idle_hibernation_after: Duration::from_secs(15 * 60),
        }
    }

    pub fn with_secrets_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.secrets_dir = Some(dir.into());
        self
    }

    pub fn with_memory_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.memory_dir = Some(dir.into());
        self
    }

    pub fn with_memory_bounds(mut self, bounds: MemoryBounds) -> Self {
        self.memory_bounds = bounds;
        self
    }

    pub fn with_idle_hibernation(mut self, duration: Duration) -> Self {
        self.idle_hibernation_after = duration;
        self
    }

    fn resolved_secrets_dir(&self) -> PathBuf {
        if let Some(dir) = &self.secrets_dir {
            return dir.clone();
        }
        match self.sqlite_path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.join("pi-agent"),
            _ => PathBuf::from(".ai-bot-agent"),
        }
    }

    fn resolved_memory_dir(&self) -> PathBuf {
        if let Some(dir) = &self.memory_dir {
            return dir.clone();
        }
        match self.sqlite_path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.join("memory"),
            _ => PathBuf::from(".ai-bot-memory"),
        }
    }
}

#[derive(Clone, Debug)]
enum LiveSignal {
    Milestone(MilestoneRecord),
    Delta(DeltaEvent),
}

struct ActiveTurnState {
    turn_id: TurnId,
    epoch_id: EpochId,
    started_seq: Seq,
    last_delta_seq: u64,
    text: String,
    thinking: String,
    tool_outputs: BTreeMap<ToolCallId, String>,
}

impl ActiveTurnState {
    fn snapshot(&self, session_id: &SessionId) -> ActiveTurnCatchUp {
        ActiveTurnCatchUp {
            session_id: session_id.clone(),
            turn_id: self.turn_id.clone(),
            epoch_id: self.epoch_id,
            started_seq: self.started_seq,
            last_delta_seq: self.last_delta_seq,
            text: self.text.clone(),
            thinking: self.thinking.clone(),
            tool_outputs: self
                .tool_outputs
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        }
    }
}

struct SessionRuntimeState {
    latest_seq: Seq,
    active_epoch: EpochId,
    context_gen: u64,
    active_turn: Option<ActiveTurnState>,
    agent_input: Option<mpsc::Sender<AgentInput>>,
    runtime_generation: u64,
    last_activity: Instant,
    pending_blocking_cards: HashSet<UiCardId>,
}

struct SessionCoordinator {
    session_id: SessionId,
    state: Mutex<SessionRuntimeState>,
    live_tx: broadcast::Sender<LiveSignal>,
}

struct EngineInner {
    pool: SqlitePool,
    runtime: Arc<dyn AgentRuntime>,
    secrets: SecretsStore,
    memory: MemoryStore,
    broadcast_capacity: usize,
    idle_hibernation_after: Duration,
    coordinators: RwLock<HashMap<SessionId, Arc<SessionCoordinator>>>,
    workspace_tx: broadcast::Sender<SessionMeta>,
    shutdown_tx: watch::Sender<bool>,
}

/// Deep module owning Sessions, SQLite WAL Milestone durability, active-Turn catch-up,
/// discrete Epoch Cutoffs, SDUI action resolution, and transparent Pi sidecar lifecycle.
#[derive(Clone)]
pub struct SessionEngine {
    inner: Arc<EngineInner>,
}

impl SessionEngine {
    /// Entry point 1: opens SQLite WAL, runs migrations, and guarantees the Home Stream exists.
    pub async fn open(
        config: EngineConfig,
        runtime: Arc<dyn AgentRuntime>,
    ) -> Result<Self, EngineInitError> {
        let uri = format!("sqlite://{}", config.sqlite_path.display());
        let opts = SqliteConnectOptions::from_str(&uri)?
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .foreign_keys(true);

        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .connect_with(opts)
            .await?;

        sqlx::migrate!("./migrations").run(&pool).await?;

        let secrets = SecretsStore::open(config.resolved_secrets_dir())?;
        let memory = MemoryStore::new(config.resolved_memory_dir(), config.memory_bounds);
        let (workspace_tx, _) = broadcast::channel(128);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let engine = Self {
            inner: Arc::new(EngineInner {
                pool,
                runtime,
                secrets,
                memory,
                broadcast_capacity: config.broadcast_capacity.max(16),
                idle_hibernation_after: config.idle_hibernation_after,
                coordinators: RwLock::new(HashMap::new()),
                workspace_tx,
                shutdown_tx,
            }),
        };

        engine.ensure_home_stream().await?;
        engine.spawn_idle_reaper(shutdown_rx);
        Ok(engine)
    }

    /// Returns a handle to the daemon's restricted provider secrets store.
    pub fn secrets(&self) -> &SecretsStore {
        &self.inner.secrets
    }

    /// Returns a handle to the daemon's bounded Markdown Memory store.
    pub fn memory(&self) -> &MemoryStore {
        &self.inner.memory
    }

    fn spawn_idle_reaper(&self, mut shutdown_rx: watch::Receiver<bool>) {
        let idle_after = self.inner.idle_hibernation_after;
        if idle_after.is_zero() {
            return;
        }
        let sweep_interval =
            (idle_after / 2).clamp(Duration::from_millis(20), Duration::from_secs(5));
        let engine = self.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(sweep_interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        engine.hibernate_idle_sessions().await;
                    }
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                }
            }
        });
    }

    async fn hibernate_idle_sessions(&self) {
        let idle_after = self.inner.idle_hibernation_after;
        let coords: Vec<Arc<SessionCoordinator>> = {
            let guard = self.inner.coordinators.read().await;
            guard.values().cloned().collect()
        };
        let now = Instant::now();
        for coord in coords {
            let to_shutdown = {
                let mut guard = coord.state.lock().await;
                if guard.agent_input.is_some()
                    && guard.active_turn.is_none()
                    && guard.pending_blocking_cards.is_empty()
                    && now.saturating_duration_since(guard.last_activity) >= idle_after
                {
                    guard.agent_input.take()
                } else {
                    None
                }
            };
            if let Some(tx) = to_shutdown {
                info!(session_id = %coord.session_id.0, "hibernating idle agent sidecar");
                let _ = tx.send(AgentInput::Shutdown).await;
            }
        }
    }

    /// Entry point 2: executes any idempotent state-mutating Command.
    pub async fn execute(&self, env: CommandEnvelope) -> Result<CommandAck, ProtocolError> {
        if let Some(existing) = self.lookup_idempotency(&env.id.0).await? {
            return Ok(existing);
        }

        let ack = match env.command {
            Command::CreateSession { name, cwd, model } => {
                self.handle_create_session(&env.id.0, name, cwd, model)
                    .await?
            }
            Command::UpdateSession { session_id, patch } => {
                self.handle_update_session(&env.id.0, session_id, patch)
                    .await?
            }
            Command::SubmitTurn {
                session_id,
                text,
                attachments,
            } => {
                self.handle_submit_turn(&env.id.0, env.actor, session_id, text, attachments)
                    .await?
            }
            Command::AbortTurn {
                session_id,
                turn_id,
            } => {
                self.handle_abort_turn(&env.id.0, session_id, turn_id)
                    .await?
            }
            Command::PlaceCutoff { session_id, label } => {
                self.handle_place_cutoff(&env.id.0, session_id, label)
                    .await?
            }
            Command::CompactSession {
                session_id,
                instructions,
            } => {
                self.handle_compact_session(&env.id.0, session_id, instructions)
                    .await?
            }
            Command::ResolveUiAction {
                session_id,
                card_id,
                action,
            } => {
                self.handle_resolve_ui_action(&env.id.0, env.actor, session_id, card_id, action)
                    .await?
            }
            Command::DismissPanel {
                session_id,
                panel_id,
            } => {
                self.handle_dismiss_panel(&env.id.0, session_id, panel_id)
                    .await?
            }
            Command::ConfigureSecret {
                provider,
                credential,
            } => self.handle_configure_secret(&env.id.0, provider, credential)?,
            Command::RemoveSecret { provider } => self.handle_remove_secret(&env.id.0, provider)?,
        };

        self.record_idempotency(&env.id.0, &ack).await?;
        Ok(ack)
    }

    /// Entry point 3: attaches to Workspace or a Session with gapless catch-up, active-Turn
    /// snapshot, server-side lag self-healing, and live fan-out.
    pub async fn attach(&self, scope: AttachScope) -> Result<EngineEventStream, ProtocolError> {
        match scope {
            AttachScope::Workspace => self.attach_workspace().await,
            AttachScope::Session { session_id, cursor } => {
                self.attach_session(session_id, cursor).await
            }
        }
    }

    /// Entry point 4: read-only queries (`ListSessions`, `HistoryPage`, `Artifact`, `DaemonHealth`).
    pub async fn query(&self, query: ReadQuery) -> Result<ReadResult, ProtocolError> {
        match query {
            ReadQuery::ListSessions => {
                let sessions = self.load_all_sessions().await?;
                Ok(ReadResult::Sessions { sessions })
            }
            ReadQuery::HistoryPage {
                session_id,
                before_seq,
                limit,
            } => {
                let _ = self.load_session_meta(&session_id).await?;
                let (milestones, has_more) = self
                    .query_milestones_before(&session_id, before_seq, limit)
                    .await?;
                Ok(ReadResult::HistoryPage {
                    milestones,
                    has_more,
                })
            }
            ReadQuery::Artifact { id } => {
                let row = sqlx::query("SELECT mime, content FROM artifacts WHERE id = ?1")
                    .bind(&id.0)
                    .fetch_optional(&self.inner.pool)
                    .await
                    .map_err(internal_err)?;
                match row {
                    Some(r) => Ok(ReadResult::Artifact {
                        id,
                        mime: r.get::<String, _>("mime"),
                        content: r.get::<String, _>("content"),
                    }),
                    None => Err(ProtocolError::ArtifactNotFound { id }),
                }
            }
            ReadQuery::DaemonHealth => {
                let sessions = self.load_all_sessions().await?;
                let coords = self.inner.coordinators.read().await;
                let mut awake = 0_u32;
                for coord in coords.values() {
                    if coord.state.lock().await.agent_input.is_some() {
                        awake += 1;
                    }
                }
                Ok(ReadResult::DaemonHealth {
                    awake_runtimes: awake,
                    session_count: sessions.len() as u32,
                })
            }
            ReadQuery::ListSecretProviders => {
                let providers = self.inner.secrets.list_providers().map_err(internal_err)?;
                Ok(ReadResult::SecretProviders { providers })
            }
            ReadQuery::MemoryOverview => {
                let overview = self.inner.memory.overview()?;
                Ok(ReadResult::MemoryOverview { overview })
            }
            ReadQuery::MemoryTopic { slug } => {
                let topic = self.inner.memory.read_topic(&slug)?;
                Ok(ReadResult::MemoryTopic { topic })
            }
        }
    }

    /// Gracefully shuts down the idle reaper, all awake sidecars, and the SQLite WAL pool.
    pub async fn shutdown(&self) {
        let _ = self.inner.shutdown_tx.send(true);
        let coords: Vec<Arc<SessionCoordinator>> = {
            let guard = self.inner.coordinators.read().await;
            guard.values().cloned().collect()
        };
        for coord in coords {
            let sender = coord.state.lock().await.agent_input.take();
            if let Some(tx) = sender {
                let _ = tx.send(AgentInput::Shutdown).await;
            }
        }
        self.inner.pool.close().await;
    }

    async fn ensure_home_stream(&self) -> Result<(), EngineInitError> {
        let now = now_ms();
        sqlx::query(
            "INSERT OR IGNORE INTO sessions \
             (id, name, is_home, cwd, model_json, active_epoch, latest_seq, archived, created_at_ms, updated_at_ms) \
             VALUES (?1, 'Home', 1, NULL, NULL, 1, 0, 0, ?2, ?2)",
        )
        .bind(SessionId::HOME_RAW)
        .bind(now)
        .execute(&self.inner.pool)
        .await?;
        Ok(())
    }

    async fn coordinator_for(
        &self,
        session_id: &SessionId,
    ) -> Result<Arc<SessionCoordinator>, ProtocolError> {
        {
            let guard = self.inner.coordinators.read().await;
            if let Some(coord) = guard.get(session_id) {
                return Ok(coord.clone());
            }
        }

        let meta = self.load_session_meta(session_id).await?;
        let context_gen = self.load_session_context_gen(session_id).await?;
        let mut guard = self.inner.coordinators.write().await;
        if let Some(coord) = guard.get(session_id) {
            return Ok(coord.clone());
        }
        let (live_tx, _) = broadcast::channel(self.inner.broadcast_capacity);
        let coord = Arc::new(SessionCoordinator {
            session_id: session_id.clone(),
            state: Mutex::new(SessionRuntimeState {
                latest_seq: meta.latest_seq,
                active_epoch: meta.active_epoch,
                context_gen,
                active_turn: None,
                agent_input: None,
                runtime_generation: 0,
                last_activity: Instant::now(),
                pending_blocking_cards: HashSet::new(),
            }),
            live_tx,
        });
        guard.insert(session_id.clone(), coord.clone());
        Ok(coord)
    }

    async fn handle_create_session(
        &self,
        cmd_id: &str,
        name: String,
        cwd: Option<String>,
        model: Option<ModelConfig>,
    ) -> Result<CommandAck, ProtocolError> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(ProtocolError::InvalidCommand {
                reason: "session name cannot be empty".into(),
            });
        }
        let session_id = SessionId(Uuid::new_v4().to_string());
        let model_json = model
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(internal_err)?;
        let now = now_ms();

        sqlx::query(
            "INSERT INTO sessions \
             (id, name, is_home, cwd, model_json, active_epoch, latest_seq, archived, created_at_ms, updated_at_ms) \
             VALUES (?1, ?2, 0, ?3, ?4, 1, 0, 0, ?5, ?5)",
        )
        .bind(&session_id.0)
        .bind(trimmed)
        .bind(&cwd)
        .bind(&model_json)
        .bind(now)
        .execute(&self.inner.pool)
        .await
        .map_err(internal_err)?;

        let meta = SessionMeta {
            id: session_id.clone(),
            name: trimmed.to_owned(),
            is_home: false,
            cwd,
            model,
            active_epoch: EpochId::INITIAL,
            latest_seq: Seq::ZERO,
            active_turn: None,
            archived: false,
        };
        let _ = self.inner.workspace_tx.send(meta);

        Ok(CommandAck {
            command_id: ai_bot_protocol::CommandId(cmd_id.to_owned()),
            session_id,
            commit_seq: Seq::ZERO,
            effect: CommandEffect::SessionCreated,
        })
    }

    async fn handle_update_session(
        &self,
        cmd_id: &str,
        session_id: SessionId,
        patch: SessionPatch,
    ) -> Result<CommandAck, ProtocolError> {
        if session_id.is_home() && patch.archived == Some(true) {
            return Err(ProtocolError::HomeStreamProtected);
        }

        let coord = self.coordinator_for(&session_id).await?;
        let mut meta = self.load_session_meta(&session_id).await?;

        let mut cwd_changed = false;
        let mut new_model_to_apply: Option<ModelConfig> = None;

        if let Some(name) = patch.name {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                return Err(ProtocolError::InvalidCommand {
                    reason: "session name cannot be empty".into(),
                });
            }
            meta.name = trimmed.to_owned();
        }
        if let Some(cwd) = patch.cwd {
            if meta.cwd != cwd {
                cwd_changed = true;
            }
            meta.cwd = cwd;
        }
        if let Some(model) = patch.model {
            if meta.model != model {
                new_model_to_apply = model.clone();
            }
            meta.model = model;
        }
        if let Some(archived) = patch.archived {
            meta.archived = archived;
        }

        let model_json = meta
            .model
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(internal_err)?;

        let (commit_seq, recycle_tx, set_model_tx) = {
            let mut guard = coord.state.lock().await;
            sqlx::query(
                "UPDATE sessions SET name = ?1, cwd = ?2, model_json = ?3, archived = ?4, updated_at_ms = ?5 WHERE id = ?6",
            )
            .bind(&meta.name)
            .bind(&meta.cwd)
            .bind(&model_json)
            .bind(i64::from(meta.archived))
            .bind(now_ms())
            .bind(&session_id.0)
            .execute(&self.inner.pool)
            .await
            .map_err(internal_err)?;

            meta.latest_seq = guard.latest_seq.next();
            meta.active_turn = guard.active_turn.as_ref().map(|t| t.turn_id.clone());
            let rec = self
                .commit_milestone_locked(
                    &coord,
                    &mut guard,
                    MilestoneKind::SessionUpdated { meta: meta.clone() },
                )
                .await?;
            guard.last_activity = Instant::now();

            let recycle_tx = if cwd_changed && guard.active_turn.is_none() {
                guard.agent_input.take()
            } else {
                None
            };
            let set_model_tx = if recycle_tx.is_none() {
                guard.agent_input.clone()
            } else {
                None
            };

            (rec.seq, recycle_tx, set_model_tx)
        };
        let _ = self.inner.workspace_tx.send(meta);

        if let Some(tx) = recycle_tx {
            let _ = tx.send(AgentInput::Shutdown).await;
        } else if let (Some(tx), Some(model)) = (set_model_tx, new_model_to_apply) {
            let _ = tx.send(AgentInput::SetModel { model }).await;
        }

        Ok(CommandAck {
            command_id: ai_bot_protocol::CommandId(cmd_id.to_owned()),
            session_id,
            commit_seq,
            effect: CommandEffect::SessionUpdated,
        })
    }

    async fn handle_submit_turn(
        &self,
        cmd_id: &str,
        actor: Actor,
        session_id: SessionId,
        text: String,
        attachments: Vec<ArtifactId>,
    ) -> Result<CommandAck, ProtocolError> {
        let coord = self.coordinator_for(&session_id).await?;
        let meta = self.load_session_meta(&session_id).await?;

        let (turn_id, epoch_id, commit_seq, agent_tx) = {
            let mut guard = coord.state.lock().await;
            if let Some(active) = &guard.active_turn {
                return Err(ProtocolError::TurnInProgress {
                    turn_id: active.turn_id.clone(),
                });
            }

            let agent_tx = self
                .ensure_agent_awake_locked(&coord, &mut guard, &meta)
                .await?;

            let turn_id = TurnId(Uuid::new_v4().to_string());
            let epoch_id = guard.active_epoch;
            let rec = self
                .commit_milestone_locked(
                    &coord,
                    &mut guard,
                    MilestoneKind::TurnStarted {
                        turn_id: turn_id.clone(),
                        actor,
                        prompt: text.clone(),
                        attachments: attachments.clone(),
                    },
                )
                .await?;

            guard.last_activity = Instant::now();
            guard.active_turn = Some(ActiveTurnState {
                turn_id: turn_id.clone(),
                epoch_id,
                started_seq: rec.seq,
                last_delta_seq: 0,
                text: String::new(),
                thinking: String::new(),
                tool_outputs: BTreeMap::new(),
            });

            (turn_id, epoch_id, rec.seq, agent_tx)
        };

        agent_tx
            .send(AgentInput::StartTurn {
                turn_id: turn_id.clone(),
                epoch_id,
                prompt: text,
                attachments,
            })
            .await
            .map_err(|_| ProtocolError::RuntimeUnavailable {
                reason: "agent runtime input channel closed".into(),
            })?;

        Ok(CommandAck {
            command_id: ai_bot_protocol::CommandId(cmd_id.to_owned()),
            session_id,
            commit_seq,
            effect: CommandEffect::TurnStarted { turn_id, epoch_id },
        })
    }

    async fn handle_abort_turn(
        &self,
        cmd_id: &str,
        session_id: SessionId,
        turn_id: TurnId,
    ) -> Result<CommandAck, ProtocolError> {
        let coord = self.coordinator_for(&session_id).await?;
        let (agent_tx, seq) = {
            let guard = coord.state.lock().await;
            let active =
                guard
                    .active_turn
                    .as_ref()
                    .ok_or_else(|| ProtocolError::TurnNotActive {
                        turn_id: turn_id.clone(),
                    })?;
            if active.turn_id != turn_id {
                return Err(ProtocolError::TurnNotActive { turn_id });
            }
            (guard.agent_input.clone(), guard.latest_seq)
        };

        if let Some(tx) = agent_tx {
            let _ = tx.send(AgentInput::AbortTurn { turn_id }).await;
        }

        Ok(CommandAck {
            command_id: ai_bot_protocol::CommandId(cmd_id.to_owned()),
            session_id,
            commit_seq: seq,
            effect: CommandEffect::TurnAborted,
        })
    }

    async fn handle_place_cutoff(
        &self,
        cmd_id: &str,
        session_id: SessionId,
        label: Option<String>,
    ) -> Result<CommandAck, ProtocolError> {
        let coord = self.coordinator_for(&session_id).await?;
        let (new_epoch, commit_seq, agent_tx) = {
            let mut guard = coord.state.lock().await;
            if let Some(active) = &guard.active_turn {
                return Err(ProtocolError::TurnInProgress {
                    turn_id: active.turn_id.clone(),
                });
            }
            let previous_epoch = guard.active_epoch;
            let new_epoch = previous_epoch.next();
            let new_context_gen = guard.context_gen.saturating_add(1);
            guard.active_epoch = new_epoch;
            guard.context_gen = new_context_gen;

            sqlx::query(
                "UPDATE sessions SET active_epoch = ?1, context_gen = ?2, updated_at_ms = ?3 WHERE id = ?4",
            )
            .bind(new_epoch.0 as i64)
            .bind(new_context_gen as i64)
            .bind(now_ms())
            .bind(&session_id.0)
            .execute(&self.inner.pool)
            .await
            .map_err(internal_err)?;

            let rec = self
                .commit_milestone_locked(
                    &coord,
                    &mut guard,
                    MilestoneKind::EpochCutoff {
                        new_epoch,
                        previous_epoch,
                        label,
                        reason: CutoffReason::Manual,
                        summary: None,
                        tokens_before: None,
                        tokens_after: None,
                    },
                )
                .await?;
            guard.last_activity = Instant::now();
            // Recycle any awake sidecar so the next Turn spawns deterministically against
            // `--session-id <session>-e<new_context_gen>` with an immutable fresh Epoch prefix.
            let old_agent_tx = guard.agent_input.take();
            (new_epoch, rec.seq, old_agent_tx)
        };

        if let Some(tx) = agent_tx {
            let _ = tx.send(AgentInput::Shutdown).await;
        }

        Ok(CommandAck {
            command_id: ai_bot_protocol::CommandId(cmd_id.to_owned()),
            session_id,
            commit_seq,
            effect: CommandEffect::CutoffPlaced {
                epoch_id: new_epoch,
            },
        })
    }

    async fn handle_compact_session(
        &self,
        cmd_id: &str,
        session_id: SessionId,
        instructions: Option<String>,
    ) -> Result<CommandAck, ProtocolError> {
        let coord = self.coordinator_for(&session_id).await?;
        let meta = self.load_session_meta(&session_id).await?;
        let (commit_seq, agent_tx) = {
            let mut guard = coord.state.lock().await;
            if let Some(active) = &guard.active_turn {
                return Err(ProtocolError::TurnInProgress {
                    turn_id: active.turn_id.clone(),
                });
            }
            let tx = self
                .ensure_agent_awake_locked(&coord, &mut guard, &meta)
                .await?;
            guard.last_activity = Instant::now();
            (guard.latest_seq, tx)
        };

        agent_tx
            .send(AgentInput::Compact { instructions })
            .await
            .map_err(|_| ProtocolError::RuntimeUnavailable {
                reason: "agent runtime closed before accepting compact command".into(),
            })?;

        Ok(CommandAck {
            command_id: ai_bot_protocol::CommandId(cmd_id.to_owned()),
            session_id,
            commit_seq,
            effect: CommandEffect::CompactionTriggered,
        })
    }

    async fn handle_resolve_ui_action(
        &self,
        cmd_id: &str,
        actor: Actor,
        session_id: SessionId,
        card_id: UiCardId,
        action: ai_bot_protocol::UiActionPayload,
    ) -> Result<CommandAck, ProtocolError> {
        let coord = self.coordinator_for(&session_id).await?;
        let (commit_seq, agent_tx) = {
            let mut guard = coord.state.lock().await;
            let row =
                sqlx::query("SELECT resolved FROM ui_cards WHERE card_id = ?1 AND session_id = ?2")
                    .bind(&card_id.0)
                    .bind(&session_id.0)
                    .fetch_optional(&self.inner.pool)
                    .await
                    .map_err(internal_err)?;

            let Some(row) = row else {
                return Err(ProtocolError::UiCardNotFound { card_id });
            };
            if row.get::<i64, _>("resolved") != 0 {
                return Err(ProtocolError::UiCardAlreadyResolved { card_id });
            }

            sqlx::query("UPDATE ui_cards SET resolved = 1 WHERE card_id = ?1")
                .bind(&card_id.0)
                .execute(&self.inner.pool)
                .await
                .map_err(internal_err)?;

            guard.pending_blocking_cards.remove(&card_id);
            guard.last_activity = Instant::now();
            let rec = self
                .commit_milestone_locked(
                    &coord,
                    &mut guard,
                    MilestoneKind::UiActionResolved {
                        card_id: card_id.clone(),
                        action: action.clone(),
                        resolved_by: actor,
                    },
                )
                .await?;
            (rec.seq, guard.agent_input.clone())
        };

        if let Some(tx) = agent_tx {
            let _ = tx
                .send(AgentInput::ResolveUiAction { card_id, action })
                .await;
        }

        Ok(CommandAck {
            command_id: ai_bot_protocol::CommandId(cmd_id.to_owned()),
            session_id,
            commit_seq,
            effect: CommandEffect::UiActionResolved,
        })
    }

    async fn handle_dismiss_panel(
        &self,
        cmd_id: &str,
        session_id: SessionId,
        panel_id: PanelId,
    ) -> Result<CommandAck, ProtocolError> {
        let coord = self.coordinator_for(&session_id).await?;
        let mut guard = coord.state.lock().await;
        sqlx::query("UPDATE ui_cards SET resolved = 1 WHERE session_id = ?1 AND panel_id = ?2")
            .bind(&session_id.0)
            .bind(&panel_id.0)
            .execute(&self.inner.pool)
            .await
            .map_err(internal_err)?;

        let rec = self
            .commit_milestone_locked(
                &coord,
                &mut guard,
                MilestoneKind::UiCardEmitted {
                    turn_id: None,
                    card_id: UiCardId(Uuid::new_v4().to_string()),
                    surface: UiSurface::ContextualPanel {
                        panel_id: panel_id.clone(),
                        title: String::new(),
                    },
                    spec: UiCardSpec::DismissPanel { panel_id },
                    blocking: false,
                },
            )
            .await?;

        Ok(CommandAck {
            command_id: ai_bot_protocol::CommandId(cmd_id.to_owned()),
            session_id,
            commit_seq: rec.seq,
            effect: CommandEffect::PanelDismissed,
        })
    }

    fn handle_configure_secret(
        &self,
        cmd_id: &str,
        provider: String,
        credential: SecretCredential,
    ) -> Result<CommandAck, ProtocolError> {
        let normalized = provider.trim().to_owned();
        self.inner
            .secrets
            .set_credential(&normalized, credential)
            .map_err(|err| match err {
                SecretsError::InvalidProvider(msg) | SecretsError::InvalidCredential(msg) => {
                    ProtocolError::InvalidCommand { reason: msg }
                }
                other => internal_err(other),
            })?;
        Ok(CommandAck {
            command_id: ai_bot_protocol::CommandId(cmd_id.to_owned()),
            session_id: SessionId::home(),
            commit_seq: Seq::ZERO,
            effect: CommandEffect::SecretConfigured {
                provider: normalized,
            },
        })
    }

    fn handle_remove_secret(
        &self,
        cmd_id: &str,
        provider: String,
    ) -> Result<CommandAck, ProtocolError> {
        let normalized = provider.trim().to_owned();
        self.inner
            .secrets
            .remove_credential(&normalized)
            .map_err(|err| match err {
                SecretsError::InvalidProvider(msg) => ProtocolError::InvalidCommand { reason: msg },
                other => internal_err(other),
            })?;
        Ok(CommandAck {
            command_id: ai_bot_protocol::CommandId(cmd_id.to_owned()),
            session_id: SessionId::home(),
            commit_seq: Seq::ZERO,
            effect: CommandEffect::SecretRemoved {
                provider: normalized,
            },
        })
    }

    async fn ensure_agent_awake_locked(
        &self,
        coord: &Arc<SessionCoordinator>,
        guard: &mut SessionRuntimeState,
        meta: &SessionMeta,
    ) -> Result<mpsc::Sender<AgentInput>, ProtocolError> {
        if let Some(tx) = &guard.agent_input
            && !tx.is_closed()
        {
            return Ok(tx.clone());
        }

        let spec = AgentSpawnSpec {
            session_id: coord.session_id.clone(),
            cwd: meta.cwd.clone(),
            model: meta.model.clone(),
            epoch_id: guard.active_epoch,
            context_gen: guard.context_gen,
        };
        let channel = self
            .inner
            .runtime
            .spawn(spec)
            .await
            .map_err(|err: RuntimeError| ProtocolError::RuntimeUnavailable {
                reason: err.to_string(),
            })?;

        guard.runtime_generation = guard.runtime_generation.wrapping_add(1);
        let generation = guard.runtime_generation;
        guard.last_activity = Instant::now();
        let tx = channel.input.clone();
        guard.agent_input = Some(channel.input);

        let engine = self.clone();
        let coord_clone = coord.clone();
        tokio::spawn(async move {
            engine
                .drive_agent_output(coord_clone, generation, channel.output)
                .await;
        });

        Ok(tx)
    }

    async fn drive_agent_output(
        &self,
        coord: Arc<SessionCoordinator>,
        generation: u64,
        mut rx: mpsc::Receiver<AgentOutput>,
    ) {
        while let Some(out) = rx.recv().await {
            match out {
                AgentOutput::Delta { turn_id, kind } => {
                    let mut guard = coord.state.lock().await;
                    guard.last_activity = Instant::now();
                    let Some(active) = guard.active_turn.as_mut() else {
                        continue;
                    };
                    if active.turn_id != turn_id {
                        continue;
                    }
                    active.last_delta_seq += 1;
                    match &kind {
                        DeltaKind::Text { chunk } => active.text.push_str(chunk),
                        DeltaKind::Thinking { chunk } => active.thinking.push_str(chunk),
                        DeltaKind::ToolOutput {
                            tool_call_id,
                            chunk,
                        } => {
                            active
                                .tool_outputs
                                .entry(tool_call_id.clone())
                                .or_default()
                                .push_str(chunk);
                        }
                    }
                    let ev = DeltaEvent {
                        session_id: coord.session_id.clone(),
                        turn_id,
                        delta_seq: active.last_delta_seq,
                        kind,
                    };
                    let _ = coord.live_tx.send(LiveSignal::Delta(ev));
                }
                AgentOutput::ToolStarted {
                    turn_id,
                    tool_call_id,
                    tool_name,
                    args_summary,
                } => {
                    let mut guard = coord.state.lock().await;
                    let _ = self
                        .commit_milestone_locked(
                            &coord,
                            &mut guard,
                            MilestoneKind::ToolStarted {
                                turn_id,
                                tool_call_id,
                                tool_name,
                                args_summary,
                            },
                        )
                        .await;
                }
                AgentOutput::ToolCompleted {
                    turn_id,
                    tool_call_id,
                    ok,
                    output_summary,
                    full_output,
                } => {
                    let details_ref = if let Some((mime, content)) = full_output {
                        self.store_artifact(&mime, &content).await.ok()
                    } else {
                        None
                    };
                    let mut guard = coord.state.lock().await;
                    let _ = self
                        .commit_milestone_locked(
                            &coord,
                            &mut guard,
                            MilestoneKind::ToolCompleted {
                                turn_id,
                                tool_call_id,
                                ok,
                                output_summary,
                                details_ref,
                            },
                        )
                        .await;
                }
                AgentOutput::MessageCompleted {
                    turn_id,
                    role,
                    content,
                    thinking,
                    usage,
                } => {
                    let mut guard = coord.state.lock().await;
                    let _ = self
                        .commit_milestone_locked(
                            &coord,
                            &mut guard,
                            MilestoneKind::MessageCompleted {
                                turn_id,
                                role,
                                content,
                                thinking,
                                usage,
                            },
                        )
                        .await;
                }
                AgentOutput::UiCardRequested {
                    turn_id,
                    card_id,
                    surface,
                    spec,
                    blocking,
                } => {
                    let mut guard = coord.state.lock().await;
                    guard.last_activity = Instant::now();
                    if blocking {
                        guard.pending_blocking_cards.insert(card_id.clone());
                    }
                    let surface_kind = match &surface {
                        UiSurface::InlineCard => "inline_card",
                        UiSurface::ContextualPanel { .. } => "contextual_panel",
                        UiSurface::ModalDialog => "modal_dialog",
                    };
                    let panel_id = match &surface {
                        UiSurface::ContextualPanel { panel_id, .. } => Some(panel_id.0.clone()),
                        _ => None,
                    };
                    let next_seq = guard.latest_seq.next();
                    if matches!(spec, UiCardSpec::DismissPanel { .. }) {
                        if let Some(pid) = &panel_id {
                            let _ = sqlx::query(
                                "UPDATE ui_cards SET resolved = 1 WHERE session_id = ?1 AND panel_id = ?2",
                            )
                            .bind(&coord.session_id.0)
                            .bind(pid)
                            .execute(&self.inner.pool)
                            .await;
                        }
                    } else {
                        let _ = sqlx::query(
                            "INSERT OR REPLACE INTO ui_cards (card_id, session_id, surface_kind, panel_id, emitted_seq, resolved) \
                             VALUES (?1, ?2, ?3, ?4, ?5, 0)",
                        )
                        .bind(&card_id.0)
                        .bind(&coord.session_id.0)
                        .bind(surface_kind)
                        .bind(&panel_id)
                        .bind(next_seq.0 as i64)
                        .execute(&self.inner.pool)
                        .await;
                    }
                    let _ = self
                        .commit_milestone_locked(
                            &coord,
                            &mut guard,
                            MilestoneKind::UiCardEmitted {
                                turn_id,
                                card_id,
                                surface,
                                spec,
                                blocking,
                            },
                        )
                        .await;
                }
                AgentOutput::TurnFinished {
                    turn_id,
                    outcome,
                    error,
                    total_usage,
                } => {
                    let mut guard = coord.state.lock().await;
                    guard.last_activity = Instant::now();
                    if guard
                        .active_turn
                        .as_ref()
                        .is_some_and(|t| t.turn_id == turn_id)
                    {
                        guard.active_turn = None;
                    }
                    let _ = self
                        .commit_milestone_locked(
                            &coord,
                            &mut guard,
                            MilestoneKind::TurnFinished {
                                turn_id,
                                outcome,
                                error,
                                total_usage,
                            },
                        )
                        .await;
                }
                AgentOutput::CompactionStarted { .. } => {
                    let mut guard = coord.state.lock().await;
                    guard.last_activity = Instant::now();
                }
                AgentOutput::CompactionCompleted {
                    reason,
                    summary,
                    tokens_before,
                    tokens_after,
                    ..
                } => {
                    let mut guard = coord.state.lock().await;
                    guard.last_activity = Instant::now();
                    let previous_epoch = guard.active_epoch;
                    let new_epoch = previous_epoch.next();
                    guard.active_epoch = new_epoch;
                    // Note: `context_gen` intentionally stays unchanged so hibernated Sessions
                    // resume Pi's compacted JSONL file containing the CompactionEntry summary.
                    let _ = sqlx::query(
                        "UPDATE sessions SET active_epoch = ?1, updated_at_ms = ?2 WHERE id = ?3",
                    )
                    .bind(new_epoch.0 as i64)
                    .bind(now_ms())
                    .bind(&coord.session_id.0)
                    .execute(&self.inner.pool)
                    .await;

                    let label = match reason {
                        CutoffReason::CompactionThreshold => Some("Auto-compaction".into()),
                        CutoffReason::CompactionOverflow => Some("Overflow compaction".into()),
                        CutoffReason::CompactionManual => Some("Compacted".into()),
                        CutoffReason::Manual => None,
                    };
                    let _ = self
                        .commit_milestone_locked(
                            &coord,
                            &mut guard,
                            MilestoneKind::EpochCutoff {
                                new_epoch,
                                previous_epoch,
                                label,
                                reason,
                                summary: Some(summary),
                                tokens_before,
                                tokens_after,
                            },
                        )
                        .await;
                }
                AgentOutput::CompactionFailed { reason, error } => {
                    let mut guard = coord.state.lock().await;
                    guard.last_activity = Instant::now();
                    let active_turn_id = guard.active_turn.as_ref().map(|t| t.turn_id.clone());
                    let badge = match reason {
                        CutoffReason::CompactionThreshold => "Auto-Compaction",
                        CutoffReason::CompactionOverflow => "Overflow Recovery",
                        _ => "Compaction",
                    };
                    let _ = self
                        .commit_milestone_locked(
                            &coord,
                            &mut guard,
                            MilestoneKind::UiCardEmitted {
                                turn_id: active_turn_id,
                                card_id: UiCardId(format!("compact-err-{}", Uuid::new_v4())),
                                surface: UiSurface::InlineCard,
                                spec: UiCardSpec::Declarative {
                                    schema_version: 1,
                                    title: None,
                                    root: UiNode::Stack {
                                        direction: StackDirection::Row,
                                        gap: 8,
                                        children: vec![
                                            UiNode::Badge {
                                                label: badge.into(),
                                                tone: ThemeToken::StatusWarn,
                                            },
                                            UiNode::Text {
                                                content: error,
                                                role: TextRole::Body,
                                                color: Some(ThemeToken::FgSecondary),
                                            },
                                        ],
                                    },
                                },
                                blocking: false,
                            },
                        )
                        .await;
                }
            }
        }

        // Sidecar exited: only mutate state if this generation is still the active runtime
        // (avoids clobbering a freshly respawned sidecar after hibernation or Epoch Cutoff).
        let mut guard = coord.state.lock().await;
        if guard.runtime_generation != generation {
            return;
        }
        guard.agent_input = None;
        guard.pending_blocking_cards.clear();
        if let Some(active) = guard.active_turn.take() {
            let _ = self
                .commit_milestone_locked(
                    &coord,
                    &mut guard,
                    MilestoneKind::TurnFinished {
                        turn_id: active.turn_id,
                        outcome: TurnOutcome::Failed,
                        error: Some("agent runtime exited unexpectedly".into()),
                        total_usage: ai_bot_protocol::TokenUsage::default(),
                    },
                )
                .await;
        }
    }

    /// Allocates strictly monotonic `Seq`, commits to SQLite WAL, then broadcasts live.
    async fn commit_milestone_locked(
        &self,
        coord: &SessionCoordinator,
        guard: &mut SessionRuntimeState,
        kind: MilestoneKind,
    ) -> Result<MilestoneRecord, ProtocolError> {
        let next_seq = guard.latest_seq.next();
        let now = now_ms();
        let record = MilestoneRecord {
            session_id: coord.session_id.clone(),
            seq: next_seq,
            epoch_id: guard.active_epoch,
            timestamp_ms: now,
            kind,
        };
        let kind_json = serde_json::to_string(&record.kind).map_err(internal_err)?;

        let mut tx = self.inner.pool.begin().await.map_err(internal_err)?;
        sqlx::query(
            "INSERT INTO milestones (session_id, seq, epoch_id, timestamp_ms, kind_json) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .bind(&record.session_id.0)
        .bind(record.seq.0 as i64)
        .bind(record.epoch_id.0 as i64)
        .bind(record.timestamp_ms)
        .bind(&kind_json)
        .execute(&mut *tx)
        .await
        .map_err(internal_err)?;

        sqlx::query("UPDATE sessions SET latest_seq = ?1, updated_at_ms = ?2 WHERE id = ?3")
            .bind(record.seq.0 as i64)
            .bind(now)
            .bind(&record.session_id.0)
            .execute(&mut *tx)
            .await
            .map_err(internal_err)?;

        tx.commit().await.map_err(internal_err)?;

        guard.latest_seq = next_seq;
        let _ = coord.live_tx.send(LiveSignal::Milestone(record.clone()));
        Ok(record)
    }

    async fn attach_workspace(&self) -> Result<EngineEventStream, ProtocolError> {
        let mut rx = self.inner.workspace_tx.subscribe();
        let sessions = self.load_all_sessions().await?;
        let (tx, out_rx) = mpsc::channel(64);
        tokio::spawn(async move {
            if tx
                .send(Ok(StreamFrame::WorkspaceSnapshot { sessions }))
                .await
                .is_err()
            {
                return;
            }
            while let Ok(meta) = rx.recv().await {
                let frame = StreamFrame::Milestone(MilestoneRecord {
                    session_id: meta.id.clone(),
                    seq: meta.latest_seq,
                    epoch_id: meta.active_epoch,
                    timestamp_ms: now_ms(),
                    kind: MilestoneKind::SessionUpdated { meta },
                });
                if tx.send(Ok(frame)).await.is_err() {
                    break;
                }
            }
        });
        Ok(Box::pin(ReceiverStream(out_rx)))
    }

    async fn attach_session(
        &self,
        session_id: SessionId,
        cursor: StreamCursor,
    ) -> Result<EngineEventStream, ProtocolError> {
        let coord = self.coordinator_for(&session_id).await?;
        // Subscribe BEFORE snapshotting so zero events are missed between SQLite and live tail.
        let mut live_rx = coord.live_tx.subscribe();

        let (watermark_seq, active_snap) = {
            let guard = coord.state.lock().await;
            (
                guard.latest_seq,
                guard.active_turn.as_ref().map(|t| t.snapshot(&session_id)),
            )
        };

        let (milestones, has_more_before) = match cursor {
            StreamCursor::After { seq } => {
                let items = self
                    .query_milestones_range(&session_id, seq, watermark_seq)
                    .await?;
                (items, false)
            }
            StreamCursor::Tail { limit } => {
                self.query_milestones_tail(&session_id, watermark_seq, limit)
                    .await?
            }
        };
        let active_ui = self.query_open_ui_milestones(&session_id).await?;

        let (tx, out_rx) = mpsc::channel(128);
        let engine = self.clone();
        let coord_clone = coord.clone();
        tokio::spawn(async move {
            let mut last_durable_seq = watermark_seq;
            let mut snap_turn_id = active_snap.as_ref().map(|s| s.turn_id.clone());
            let mut snap_delta_seq = active_snap.as_ref().map(|s| s.last_delta_seq).unwrap_or(0);

            if tx
                .send(Ok(StreamFrame::ReplayBatch {
                    session_id: session_id.clone(),
                    milestones,
                    active_ui,
                    has_more_before,
                    watermark_seq,
                }))
                .await
                .is_err()
            {
                return;
            }
            if let Some(snap) = active_snap
                && tx
                    .send(Ok(StreamFrame::ActiveTurnCatchUp(snap)))
                    .await
                    .is_err()
            {
                return;
            }
            if tx
                .send(Ok(StreamFrame::CaughtUp { watermark_seq }))
                .await
                .is_err()
            {
                return;
            }

            loop {
                match live_rx.recv().await {
                    Ok(LiveSignal::Milestone(rec)) => {
                        if rec.seq <= last_durable_seq {
                            continue;
                        }
                        last_durable_seq = rec.seq;
                        if matches!(rec.kind, MilestoneKind::TurnFinished { .. }) {
                            snap_turn_id = None;
                            snap_delta_seq = 0;
                        }
                        if tx.send(Ok(StreamFrame::Milestone(rec))).await.is_err() {
                            break;
                        }
                    }
                    Ok(LiveSignal::Delta(delta)) => {
                        if snap_turn_id.as_ref() == Some(&delta.turn_id)
                            && delta.delta_seq <= snap_delta_seq
                        {
                            continue;
                        }
                        if tx.send(Ok(StreamFrame::Delta(delta))).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        // Server-side lag self-healing: re-read SQLite from last_durable_seq + fresh snapshot.
                        let (new_watermark, fresh_snap) = {
                            let guard = coord_clone.state.lock().await;
                            (
                                guard.latest_seq,
                                guard.active_turn.as_ref().map(|t| t.snapshot(&session_id)),
                            )
                        };
                        let Ok(missed) = engine
                            .query_milestones_range(&session_id, last_durable_seq, new_watermark)
                            .await
                        else {
                            break;
                        };
                        let Ok(open_ui) = engine.query_open_ui_milestones(&session_id).await else {
                            break;
                        };
                        last_durable_seq = new_watermark;
                        snap_turn_id = fresh_snap.as_ref().map(|s| s.turn_id.clone());
                        snap_delta_seq = fresh_snap.as_ref().map(|s| s.last_delta_seq).unwrap_or(0);

                        if tx
                            .send(Ok(StreamFrame::ReplayBatch {
                                session_id: session_id.clone(),
                                milestones: missed,
                                active_ui: open_ui,
                                has_more_before: false,
                                watermark_seq: new_watermark,
                            }))
                            .await
                            .is_err()
                        {
                            break;
                        }
                        if let Some(snap) = fresh_snap
                            && tx
                                .send(Ok(StreamFrame::ActiveTurnCatchUp(snap)))
                                .await
                                .is_err()
                        {
                            break;
                        }
                        if tx
                            .send(Ok(StreamFrame::CaughtUp {
                                watermark_seq: new_watermark,
                            }))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        Ok(Box::pin(ReceiverStream(out_rx)))
    }

    async fn lookup_idempotency(&self, cmd_id: &str) -> Result<Option<CommandAck>, ProtocolError> {
        let row = sqlx::query("SELECT ack_json FROM command_idempotency WHERE command_id = ?1")
            .bind(cmd_id)
            .fetch_optional(&self.inner.pool)
            .await
            .map_err(internal_err)?;
        match row {
            Some(r) => {
                let raw: String = r.get("ack_json");
                let ack = serde_json::from_str(&raw).map_err(internal_err)?;
                Ok(Some(ack))
            }
            None => Ok(None),
        }
    }

    async fn record_idempotency(
        &self,
        cmd_id: &str,
        ack: &CommandAck,
    ) -> Result<(), ProtocolError> {
        let raw = serde_json::to_string(ack).map_err(internal_err)?;
        sqlx::query(
            "INSERT OR IGNORE INTO command_idempotency (command_id, ack_json, created_at_ms) \
             VALUES (?1, ?2, ?3)",
        )
        .bind(cmd_id)
        .bind(&raw)
        .bind(now_ms())
        .execute(&self.inner.pool)
        .await
        .map_err(internal_err)?;
        Ok(())
    }

    async fn store_artifact(&self, mime: &str, content: &str) -> Result<ArtifactId, ProtocolError> {
        let id = ArtifactId(Uuid::new_v4().to_string());
        sqlx::query(
            "INSERT INTO artifacts (id, mime, content, created_at_ms) VALUES (?1, ?2, ?3, ?4)",
        )
        .bind(&id.0)
        .bind(mime)
        .bind(content)
        .bind(now_ms())
        .execute(&self.inner.pool)
        .await
        .map_err(internal_err)?;
        Ok(id)
    }

    async fn load_session_meta(
        &self,
        session_id: &SessionId,
    ) -> Result<SessionMeta, ProtocolError> {
        let row = sqlx::query(
            "SELECT id, name, is_home, cwd, model_json, active_epoch, latest_seq, archived \
             FROM sessions WHERE id = ?1",
        )
        .bind(&session_id.0)
        .fetch_optional(&self.inner.pool)
        .await
        .map_err(internal_err)?;

        let Some(row) = row else {
            return Err(ProtocolError::SessionNotFound {
                session_id: session_id.clone(),
            });
        };
        let mut meta = decode_session_row(&row)?;
        if let Some(coord) = self.inner.coordinators.read().await.get(session_id) {
            meta.active_turn = coord
                .state
                .lock()
                .await
                .active_turn
                .as_ref()
                .map(|t| t.turn_id.clone());
        }
        Ok(meta)
    }

    async fn load_session_context_gen(&self, session_id: &SessionId) -> Result<u64, ProtocolError> {
        let row = sqlx::query("SELECT context_gen FROM sessions WHERE id = ?1")
            .bind(&session_id.0)
            .fetch_optional(&self.inner.pool)
            .await
            .map_err(internal_err)?;
        let Some(row) = row else {
            return Err(ProtocolError::SessionNotFound {
                session_id: session_id.clone(),
            });
        };
        let raw = row.get::<i64, _>("context_gen");
        Ok(raw.max(1) as u64)
    }

    async fn load_all_sessions(&self) -> Result<Vec<SessionMeta>, ProtocolError> {
        let rows = sqlx::query(
            "SELECT id, name, is_home, cwd, model_json, active_epoch, latest_seq, archived \
             FROM sessions ORDER BY is_home DESC, updated_at_ms DESC",
        )
        .fetch_all(&self.inner.pool)
        .await
        .map_err(internal_err)?;

        let coords = self.inner.coordinators.read().await;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let mut meta = decode_session_row(&row)?;
            if let Some(coord) = coords.get(&meta.id) {
                meta.active_turn = coord
                    .state
                    .lock()
                    .await
                    .active_turn
                    .as_ref()
                    .map(|t| t.turn_id.clone());
            }
            out.push(meta);
        }
        Ok(out)
    }

    async fn query_milestones_range(
        &self,
        session_id: &SessionId,
        after_seq: Seq,
        up_to_seq: Seq,
    ) -> Result<Vec<MilestoneRecord>, ProtocolError> {
        let rows = sqlx::query(
            "SELECT session_id, seq, epoch_id, timestamp_ms, kind_json FROM milestones \
             WHERE session_id = ?1 AND seq > ?2 AND seq <= ?3 ORDER BY seq ASC",
        )
        .bind(&session_id.0)
        .bind(after_seq.0 as i64)
        .bind(up_to_seq.0 as i64)
        .fetch_all(&self.inner.pool)
        .await
        .map_err(internal_err)?;
        rows.iter().map(decode_milestone_row).collect()
    }

    async fn query_milestones_tail(
        &self,
        session_id: &SessionId,
        up_to_seq: Seq,
        limit: u16,
    ) -> Result<(Vec<MilestoneRecord>, bool), ProtocolError> {
        let fetch_limit = i64::from(limit.max(1)) + 1;
        let rows = sqlx::query(
            "SELECT session_id, seq, epoch_id, timestamp_ms, kind_json FROM milestones \
             WHERE session_id = ?1 AND seq <= ?2 ORDER BY seq DESC LIMIT ?3",
        )
        .bind(&session_id.0)
        .bind(up_to_seq.0 as i64)
        .bind(fetch_limit)
        .fetch_all(&self.inner.pool)
        .await
        .map_err(internal_err)?;

        let has_more = rows.len() > usize::from(limit.max(1));
        let mut records: Vec<MilestoneRecord> = rows
            .iter()
            .take(usize::from(limit.max(1)))
            .map(decode_milestone_row)
            .collect::<Result<_, _>>()?;
        records.reverse();
        Ok((records, has_more))
    }

    async fn query_milestones_before(
        &self,
        session_id: &SessionId,
        before_seq: Seq,
        limit: u16,
    ) -> Result<(Vec<MilestoneRecord>, bool), ProtocolError> {
        let fetch_limit = i64::from(limit.max(1)) + 1;
        let rows = sqlx::query(
            "SELECT session_id, seq, epoch_id, timestamp_ms, kind_json FROM milestones \
             WHERE session_id = ?1 AND seq < ?2 ORDER BY seq DESC LIMIT ?3",
        )
        .bind(&session_id.0)
        .bind(before_seq.0 as i64)
        .bind(fetch_limit)
        .fetch_all(&self.inner.pool)
        .await
        .map_err(internal_err)?;

        let has_more = rows.len() > usize::from(limit.max(1));
        let mut records: Vec<MilestoneRecord> = rows
            .iter()
            .take(usize::from(limit.max(1)))
            .map(decode_milestone_row)
            .collect::<Result<_, _>>()?;
        records.reverse();
        Ok((records, has_more))
    }

    async fn query_open_ui_milestones(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<MilestoneRecord>, ProtocolError> {
        let rows = sqlx::query(
            "SELECT m.session_id, m.seq, m.epoch_id, m.timestamp_ms, m.kind_json \
             FROM milestones m \
             INNER JOIN ui_cards u ON u.session_id = m.session_id AND u.emitted_seq = m.seq \
             WHERE u.session_id = ?1 AND u.resolved = 0 \
             ORDER BY m.seq ASC",
        )
        .bind(&session_id.0)
        .fetch_all(&self.inner.pool)
        .await
        .map_err(internal_err)?;
        rows.iter().map(decode_milestone_row).collect()
    }
}

struct ReceiverStream<T>(mpsc::Receiver<T>);

impl<T> Stream for ReceiverStream<T> {
    type Item = T;

    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.0.poll_recv(cx)
    }
}

fn decode_session_row(row: &sqlx::sqlite::SqliteRow) -> Result<SessionMeta, ProtocolError> {
    let model_json: Option<String> = row.get("model_json");
    let model = model_json
        .map(|raw| serde_json::from_str::<ModelConfig>(&raw))
        .transpose()
        .map_err(internal_err)?;
    Ok(SessionMeta {
        id: SessionId(row.get("id")),
        name: row.get("name"),
        is_home: row.get::<i64, _>("is_home") != 0,
        cwd: row.get("cwd"),
        model,
        active_epoch: EpochId(row.get::<i64, _>("active_epoch") as u64),
        latest_seq: Seq(row.get::<i64, _>("latest_seq") as u64),
        active_turn: None,
        archived: row.get::<i64, _>("archived") != 0,
    })
}

fn decode_milestone_row(row: &sqlx::sqlite::SqliteRow) -> Result<MilestoneRecord, ProtocolError> {
    let kind_json: String = row.get("kind_json");
    let kind: MilestoneKind = serde_json::from_str(&kind_json).map_err(internal_err)?;
    Ok(MilestoneRecord {
        session_id: SessionId(row.get("session_id")),
        seq: Seq(row.get::<i64, _>("seq") as u64),
        epoch_id: EpochId(row.get::<i64, _>("epoch_id") as u64),
        timestamp_ms: row.get("timestamp_ms"),
        kind,
    })
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn internal_err(err: impl std::fmt::Display) -> ProtocolError {
    ProtocolError::Internal {
        reason: err.to_string(),
    }
}
