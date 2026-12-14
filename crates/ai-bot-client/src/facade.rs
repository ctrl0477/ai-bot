use std::sync::Arc;
use std::time::Duration;

use ai_bot_protocol::{
    Actor, ArtifactId, AttachScope, Command, CommandAck, CommandEffect, CommandEnvelope, CommandId,
    EpochId, MemoryOverview, MemoryTopicContent, ModelConfig, PanelId, ProtocolError, ReadQuery,
    ReadResult, SecretCredential, SecretProviderSummary, SessionId, SessionMeta, SessionPatch,
    StreamCursor, TurnId, UiActionPayload, UiCardId, UiCardSpec,
};
use futures_util::StreamExt;
use thiserror::Error;
use tokio::sync::{RwLock, watch};
use uuid::Uuid;

use crate::state::{ConnectionState, SessionView};
use crate::transport::{DaemonTransport, TransportError};

const DEFAULT_TAIL_LIMIT: u16 = 100;

#[derive(Debug, Error)]
pub enum ClientError {
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error("unexpected daemon reply: {0}")]
    UnexpectedReply(&'static str),
    #[error("no active turn in session")]
    NoActiveTurn,
    #[error("session stream closed before initial catch-up")]
    InitialAttachFailed,
}

/// Ergonomic client facade shared by GPUI desktop views and future mobile shells.
#[derive(Clone)]
pub struct DaemonClient {
    transport: Arc<dyn DaemonTransport>,
    actor: Actor,
}

impl DaemonClient {
    pub fn new(transport: Arc<dyn DaemonTransport>, client_id: impl Into<String>) -> Self {
        Self {
            transport,
            actor: Actor::User {
                client_id: client_id.into(),
            },
        }
    }

    /// Opens the guaranteed Home Stream and awaits initial `CaughtUp` hydration.
    pub async fn open_home(&self) -> Result<LiveSession, ClientError> {
        self.open_session(SessionId::home()).await
    }

    /// Opens an existing Session with cold-start tail hydration and auto-reconnect.
    pub async fn open_session(&self, session_id: SessionId) -> Result<LiveSession, ClientError> {
        self.open_session_with_limit(session_id, DEFAULT_TAIL_LIMIT)
            .await
    }

    pub async fn open_session_with_limit(
        &self,
        session_id: SessionId,
        tail_limit: u16,
    ) -> Result<LiveSession, ClientError> {
        let sessions = self.list_sessions().await?;
        let initial_meta = sessions.into_iter().find(|s| s.id == session_id);
        LiveSession::attach(
            self.transport.clone(),
            self.actor.clone(),
            session_id,
            initial_meta,
            tail_limit,
        )
        .await
    }

    pub async fn create_session(
        &self,
        name: impl Into<String>,
        cwd: Option<String>,
        model: Option<ModelConfig>,
    ) -> Result<LiveSession, ClientError> {
        let ack = self
            .execute(Command::CreateSession {
                name: name.into(),
                cwd,
                model,
            })
            .await?;
        self.open_session(ack.session_id).await
    }

    pub async fn list_sessions(&self) -> Result<Vec<SessionMeta>, ClientError> {
        match self.transport.query(ReadQuery::ListSessions).await? {
            ReadResult::Sessions { sessions } => Ok(sessions),
            _ => Err(ClientError::UnexpectedReply("expected Sessions")),
        }
    }

    pub async fn fetch_artifact(&self, id: ArtifactId) -> Result<(String, String), ClientError> {
        match self.transport.query(ReadQuery::Artifact { id }).await? {
            ReadResult::Artifact { mime, content, .. } => Ok((mime, content)),
            _ => Err(ClientError::UnexpectedReply("expected Artifact")),
        }
    }

    pub async fn health(&self) -> Result<(u32, u32), ClientError> {
        match self.transport.query(ReadQuery::DaemonHealth).await? {
            ReadResult::DaemonHealth {
                awake_runtimes,
                session_count,
            } => Ok((awake_runtimes, session_count)),
            _ => Err(ClientError::UnexpectedReply("expected DaemonHealth")),
        }
    }

    /// Configures a provider API key in the daemon's restricted secrets store (write-only).
    pub async fn configure_api_key(
        &self,
        provider: impl Into<String>,
        key: impl Into<String>,
    ) -> Result<(), ClientError> {
        self.configure_secret(
            provider,
            SecretCredential::ApiKey {
                key: key.into(),
                env: None,
            },
        )
        .await
    }

    /// Configures a provider API key or OAuth credential in the daemon's restricted secrets store.
    pub async fn configure_secret(
        &self,
        provider: impl Into<String>,
        credential: SecretCredential,
    ) -> Result<(), ClientError> {
        self.execute(Command::ConfigureSecret {
            provider: provider.into(),
            credential,
        })
        .await?;
        Ok(())
    }

    /// Removes a provider credential from the daemon's restricted secrets store.
    pub async fn remove_secret(&self, provider: impl Into<String>) -> Result<(), ClientError> {
        self.execute(Command::RemoveSecret {
            provider: provider.into(),
        })
        .await?;
        Ok(())
    }

    /// Lists configured provider names and credential kinds (never returns raw secrets).
    pub async fn list_secret_providers(&self) -> Result<Vec<SecretProviderSummary>, ClientError> {
        match self.transport.query(ReadQuery::ListSecretProviders).await? {
            ReadResult::SecretProviders { providers } => Ok(providers),
            _ => Err(ClientError::UnexpectedReply("expected SecretProviders")),
        }
    }

    /// Reads `memory/core.md`, hard ceiling bounds, and the topic file index.
    pub async fn memory_overview(&self) -> Result<MemoryOverview, ClientError> {
        match self.transport.query(ReadQuery::MemoryOverview).await? {
            ReadResult::MemoryOverview { overview } => Ok(overview),
            _ => Err(ClientError::UnexpectedReply("expected MemoryOverview")),
        }
    }

    /// Lazily reads a single Markdown Memory topic file (`memory/topics/<slug>.md`).
    pub async fn memory_topic(
        &self,
        slug: impl Into<String>,
    ) -> Result<MemoryTopicContent, ClientError> {
        match self
            .transport
            .query(ReadQuery::MemoryTopic { slug: slug.into() })
            .await?
        {
            ReadResult::MemoryTopic { topic } => Ok(topic),
            _ => Err(ClientError::UnexpectedReply("expected MemoryTopic")),
        }
    }

    async fn execute(&self, command: Command) -> Result<CommandAck, ClientError> {
        let env = CommandEnvelope {
            id: CommandId(Uuid::new_v4().to_string()),
            actor: self.actor.clone(),
            command,
        };
        Ok(self.transport.execute(env).await?)
    }
}

struct LiveSessionInner {
    session_id: SessionId,
    transport: Arc<dyn DaemonTransport>,
    actor: Actor,
    state: RwLock<SessionView>,
    tx: watch::Sender<Arc<SessionView>>,
    shutdown: watch::Sender<bool>,
}

/// Auto-reconnecting, reactive handle for a single Session publishing coalesced `Arc<SessionView>` snapshots.
#[derive(Clone)]
pub struct LiveSession {
    inner: Arc<LiveSessionInner>,
}

impl LiveSession {
    async fn attach(
        transport: Arc<dyn DaemonTransport>,
        actor: Actor,
        session_id: SessionId,
        initial_meta: Option<SessionMeta>,
        tail_limit: u16,
    ) -> Result<Self, ClientError> {
        let mut initial_view = SessionView::new(session_id.clone());
        initial_view.meta = initial_meta;

        let initial_stream = transport
            .attach(AttachScope::Session {
                session_id: session_id.clone(),
                cursor: StreamCursor::Tail { limit: tail_limit },
            })
            .await?;

        let (tx, _rx) = watch::channel(Arc::new(initial_view.clone()));
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let inner = Arc::new(LiveSessionInner {
            session_id: session_id.clone(),
            transport,
            actor,
            state: RwLock::new(initial_view),
            tx,
            shutdown: shutdown_tx,
        });

        let session = Self {
            inner: inner.clone(),
        };

        // Drive initial stream until first `CaughtUp` so callers receive hydrated state.
        let mut stream = initial_stream;
        loop {
            match stream.next().await {
                Some(Ok(frame)) => {
                    let is_caught_up = {
                        let mut guard = inner.state.write().await;
                        guard.apply(&frame);
                        let caught = guard.caught_up;
                        let _ = inner.tx.send_replace(Arc::new(guard.clone()));
                        caught
                    };
                    if is_caught_up {
                        break;
                    }
                }
                Some(Err(err)) => return Err(ClientError::Transport(err)),
                None => return Err(ClientError::InitialAttachFailed),
            }
        }

        // Spawn background stream & auto-reconnect loop.
        let bg = inner.clone();
        tokio::spawn(async move {
            let mut active_stream = Some(stream);
            let mut attempt: u32 = 0;

            loop {
                if *shutdown_rx.borrow() {
                    break;
                }

                let Some(mut s) = active_stream.take() else {
                    attempt = attempt.saturating_add(1);
                    {
                        let mut guard = bg.state.write().await;
                        guard.connection = ConnectionState::Reconnecting { attempt };
                        let _ = bg.tx.send_replace(Arc::new(guard.clone()));
                    }
                    let backoff = Duration::from_millis((100_u64 << attempt.min(6)).min(5_000));
                    tokio::select! {
                        _ = tokio::time::sleep(backoff) => {}
                        _ = shutdown_rx.changed() => break,
                    }

                    let cursor = {
                        let guard = bg.state.read().await;
                        StreamCursor::After {
                            seq: guard.resume_cursor(),
                        }
                    };
                    match bg
                        .transport
                        .attach(AttachScope::Session {
                            session_id: bg.session_id.clone(),
                            cursor,
                        })
                        .await
                    {
                        Ok(new_stream) => {
                            attempt = 0;
                            active_stream = Some(new_stream);
                        }
                        Err(TransportError::Rejected(ProtocolError::SessionNotFound {
                            ..
                        })) => {
                            let mut guard = bg.state.write().await;
                            guard.connection = ConnectionState::Disconnected;
                            let _ = bg.tx.send_replace(Arc::new(guard.clone()));
                            break;
                        }
                        Err(_) => continue,
                    }
                    continue;
                };

                loop {
                    tokio::select! {
                        _ = shutdown_rx.changed() => return,
                        next = s.next() => {
                            match next {
                                Some(Ok(frame)) => {
                                    let mut guard = bg.state.write().await;
                                    if guard.apply(&frame) {
                                        let _ = bg.tx.send_replace(Arc::new(guard.clone()));
                                    }
                                }
                                Some(Err(_)) | None => break,
                            }
                        }
                    }
                }
            }
        });

        Ok(session)
    }

    pub fn id(&self) -> &SessionId {
        &self.inner.session_id
    }

    /// Cheap lock-free read of the latest render-ready `SessionView` snapshot.
    pub fn snapshot(&self) -> Arc<SessionView> {
        self.inner.tx.borrow().clone()
    }

    /// Coalesced reactive notifications for GPUI `cx.notify()` or mobile UI redraws.
    pub fn subscribe_views(&self) -> watch::Receiver<Arc<SessionView>> {
        self.inner.tx.subscribe()
    }

    pub async fn send_prompt(&self, text: impl Into<String>) -> Result<TurnId, ClientError> {
        let ack = self
            .execute(Command::SubmitTurn {
                session_id: self.inner.session_id.clone(),
                text: text.into(),
                attachments: vec![],
            })
            .await?;
        match ack.effect {
            CommandEffect::TurnStarted { turn_id, .. } => Ok(turn_id),
            _ => Err(ClientError::UnexpectedReply("expected TurnStarted")),
        }
    }

    pub async fn abort_active_turn(&self) -> Result<(), ClientError> {
        let turn_id = self
            .snapshot()
            .active_turn
            .as_ref()
            .map(|t| t.turn_id.clone())
            .ok_or(ClientError::NoActiveTurn)?;
        self.execute(Command::AbortTurn {
            session_id: self.inner.session_id.clone(),
            turn_id,
        })
        .await?;
        Ok(())
    }

    pub async fn insert_cutoff(&self, label: Option<String>) -> Result<EpochId, ClientError> {
        let ack = self
            .execute(Command::PlaceCutoff {
                session_id: self.inner.session_id.clone(),
                label,
            })
            .await?;
        match ack.effect {
            CommandEffect::CutoffPlaced { epoch_id } => Ok(epoch_id),
            _ => Err(ClientError::UnexpectedReply("expected CutoffPlaced")),
        }
    }

    /// Triggers Pi context compaction for this Session (advancing the Epoch on completion).
    pub async fn compact(&self, instructions: Option<String>) -> Result<(), ClientError> {
        let ack = self
            .execute(Command::CompactSession {
                session_id: self.inner.session_id.clone(),
                instructions,
            })
            .await?;
        match ack.effect {
            CommandEffect::CompactionTriggered => Ok(()),
            _ => Err(ClientError::UnexpectedReply("expected CompactionTriggered")),
        }
    }

    pub async fn update_settings(&self, patch: SessionPatch) -> Result<(), ClientError> {
        self.execute(Command::UpdateSession {
            session_id: self.inner.session_id.clone(),
            patch,
        })
        .await?;
        Ok(())
    }

    pub async fn dismiss_panel(&self, panel_id: PanelId) -> Result<(), ClientError> {
        self.execute(Command::DismissPanel {
            session_id: self.inner.session_id.clone(),
            panel_id,
        })
        .await?;
        Ok(())
    }

    /// Loads an older page of Milestones before the earliest loaded `Seq` (scroll-back).
    pub async fn load_older_history(&self, limit: u16) -> Result<bool, ClientError> {
        let Some(before_seq) = self.snapshot().oldest_loaded_seq() else {
            return Ok(false);
        };
        match self
            .inner
            .transport
            .query(ReadQuery::HistoryPage {
                session_id: self.inner.session_id.clone(),
                before_seq,
                limit,
            })
            .await?
        {
            ReadResult::HistoryPage {
                milestones,
                has_more,
            } => {
                let mut guard = self.inner.state.write().await;
                guard.prepend_history(milestones, has_more);
                let _ = self.inner.tx.send_replace(Arc::new(guard.clone()));
                Ok(has_more)
            }
            _ => Err(ClientError::UnexpectedReply("expected HistoryPage")),
        }
    }

    /// Returns a consuming capability handle only if `card_id` is currently pending in this Session.
    pub fn pending_card(&self, card_id: &UiCardId) -> Option<UiCardHandle> {
        let snap = self.snapshot();
        snap.pending_cards
            .iter()
            .find(|c| c.card_id == *card_id)
            .map(|c| UiCardHandle {
                session: self.clone(),
                card_id: c.card_id.clone(),
                spec: c.spec.clone(),
            })
    }

    pub fn pending_cards(&self) -> Vec<UiCardHandle> {
        self.snapshot()
            .pending_cards
            .iter()
            .map(|c| UiCardHandle {
                session: self.clone(),
                card_id: c.card_id.clone(),
                spec: c.spec.clone(),
            })
            .collect()
    }

    /// Stops the background reconnect task cleanly.
    pub fn close(&self) {
        let _ = self.inner.shutdown.send(true);
    }

    async fn execute(&self, command: Command) -> Result<CommandAck, ClientError> {
        let env = CommandEnvelope {
            id: CommandId(Uuid::new_v4().to_string()),
            actor: self.inner.actor.clone(),
            command,
        };
        Ok(self.inner.transport.execute(env).await?)
    }
}

/// Consuming single-use capability handle for resolving a pending UI Card or native Pi dialog.
pub struct UiCardHandle {
    session: LiveSession,
    card_id: UiCardId,
    spec: UiCardSpec,
}

impl UiCardHandle {
    pub fn card_id(&self) -> &UiCardId {
        &self.card_id
    }

    pub fn spec(&self) -> &UiCardSpec {
        &self.spec
    }

    pub async fn confirm(self, accepted: bool) -> Result<(), ClientError> {
        self.resolve(UiActionPayload::Confirm { accepted }).await
    }

    pub async fn select(self, option_id: impl Into<String>) -> Result<(), ClientError> {
        self.resolve(UiActionPayload::Select {
            option_id: option_id.into(),
        })
        .await
    }

    pub async fn submit_text(self, value: impl Into<String>) -> Result<(), ClientError> {
        self.resolve(UiActionPayload::Text {
            value: value.into(),
        })
        .await
    }

    pub async fn dispatch(
        self,
        action_id: impl Into<String>,
        data: serde_json::Value,
    ) -> Result<(), ClientError> {
        self.resolve(UiActionPayload::CardAction {
            action_id: action_id.into(),
            data,
        })
        .await
    }

    pub async fn dismiss(self) -> Result<(), ClientError> {
        self.resolve(UiActionPayload::Dismissed).await
    }

    async fn resolve(self, action: UiActionPayload) -> Result<(), ClientError> {
        self.session
            .execute(Command::ResolveUiAction {
                session_id: self.session.id().clone(),
                card_id: self.card_id,
                action,
            })
            .await?;
        Ok(())
    }
}
