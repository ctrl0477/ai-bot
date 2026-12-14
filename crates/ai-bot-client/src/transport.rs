use std::pin::Pin;

use ai_bot_protocol::{
    AttachScope, CommandAck, CommandEnvelope, ProtocolError, ReadQuery, ReadResult, StreamFrame,
};
use async_trait::async_trait;
use futures_core::Stream;
use futures_util::{SinkExt, StreamExt};
use thiserror::Error;
use tokio_tungstenite::tungstenite::{
    Message as WsMessage, client::IntoClientRequest, http::HeaderValue,
};

pub type FrameStream = Pin<Box<dyn Stream<Item = Result<StreamFrame, TransportError>> + Send>>;

#[derive(Debug, Error)]
pub enum TransportError {
    #[error("daemon unreachable: {0}")]
    Unreachable(String),
    #[error("wire framing error: {0}")]
    Framing(String),
    #[error("daemon rejected request: {0}")]
    Rejected(#[from] ProtocolError),
    #[error("stream closed")]
    StreamClosed,
}

/// Narrow remote-but-owned seam unifying production loopback/remote WS+HTTP (`WsHttpAdapter`)
/// and deterministic in-process tests (`InMemoryAdapter`).
#[async_trait]
pub trait DaemonTransport: Send + Sync {
    async fn execute(&self, cmd: CommandEnvelope) -> Result<CommandAck, TransportError>;
    async fn attach(&self, scope: AttachScope) -> Result<FrameStream, TransportError>;
    async fn query(&self, query: ReadQuery) -> Result<ReadResult, TransportError>;
}

/// Production adapter speaking HTTP (`/v1/command`, `/v1/query`) + WebSocket (`/v1/stream`)
/// with bearer-token auth. Identical for local loopback and remote Tailscale/SSH connections.
#[derive(Clone, Debug)]
pub struct WsHttpAdapter {
    base_url: String,
    bearer_token: String,
    http: reqwest::Client,
}

impl WsHttpAdapter {
    pub fn new(base_url: impl Into<String>, bearer_token: impl Into<String>) -> Self {
        let base_url = base_url.into().trim_end_matches('/').to_owned();
        Self {
            base_url,
            bearer_token: bearer_token.into(),
            http: reqwest::Client::new(),
        }
    }

    fn ws_stream_url(&self) -> Result<String, TransportError> {
        let ws_base = if let Some(rest) = self.base_url.strip_prefix("https://") {
            format!("wss://{rest}")
        } else if let Some(rest) = self.base_url.strip_prefix("http://") {
            format!("ws://{rest}")
        } else if self.base_url.starts_with("ws://") || self.base_url.starts_with("wss://") {
            self.base_url.clone()
        } else {
            return Err(TransportError::Unreachable(format!(
                "unsupported daemon URL scheme: {}",
                self.base_url
            )));
        };
        Ok(format!("{ws_base}/v1/stream"))
    }
}

#[async_trait]
impl DaemonTransport for WsHttpAdapter {
    async fn execute(&self, cmd: CommandEnvelope) -> Result<CommandAck, TransportError> {
        let url = format!("{}/v1/command", self.base_url);
        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.bearer_token)
            .json(&cmd)
            .send()
            .await
            .map_err(|e| TransportError::Unreachable(e.to_string()))?;

        if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
            return Err(TransportError::Rejected(ProtocolError::Unauthorized));
        }

        let parsed: Result<CommandAck, ProtocolError> = resp
            .json()
            .await
            .map_err(|e| TransportError::Framing(e.to_string()))?;
        parsed.map_err(TransportError::Rejected)
    }

    async fn query(&self, query: ReadQuery) -> Result<ReadResult, TransportError> {
        let url = format!("{}/v1/query", self.base_url);
        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.bearer_token)
            .json(&query)
            .send()
            .await
            .map_err(|e| TransportError::Unreachable(e.to_string()))?;

        if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
            return Err(TransportError::Rejected(ProtocolError::Unauthorized));
        }

        let parsed: Result<ReadResult, ProtocolError> = resp
            .json()
            .await
            .map_err(|e| TransportError::Framing(e.to_string()))?;
        parsed.map_err(TransportError::Rejected)
    }

    async fn attach(&self, scope: AttachScope) -> Result<FrameStream, TransportError> {
        let ws_url = self.ws_stream_url()?;
        let mut req = ws_url
            .into_client_request()
            .map_err(|e| TransportError::Framing(e.to_string()))?;
        let auth_val = HeaderValue::from_str(&format!("Bearer {}", self.bearer_token))
            .map_err(|e| TransportError::Framing(e.to_string()))?;
        req.headers_mut().insert("Authorization", auth_val);

        let (mut ws, _resp) = tokio_tungstenite::connect_async(req)
            .await
            .map_err(|e| TransportError::Unreachable(e.to_string()))?;

        let init_payload =
            serde_json::to_string(&scope).map_err(|e| TransportError::Framing(e.to_string()))?;
        ws.send(WsMessage::Text(init_payload.into()))
            .await
            .map_err(|e| TransportError::Unreachable(e.to_string()))?;

        let stream = ws.filter_map(|item| async move {
            match item {
                Ok(WsMessage::Text(raw)) => {
                    match serde_json::from_str::<Result<StreamFrame, ProtocolError>>(raw.as_str()) {
                        Ok(Ok(frame)) => Some(Ok(frame)),
                        Ok(Err(proto_err)) => Some(Err(TransportError::Rejected(proto_err))),
                        Err(err) => Some(Err(TransportError::Framing(err.to_string()))),
                    }
                }
                Ok(WsMessage::Close(_)) => None,
                Ok(_) => None,
                Err(err) => Some(Err(TransportError::Unreachable(err.to_string()))),
            }
        });

        Ok(Box::pin(stream))
    }
}
