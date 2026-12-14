use std::sync::Arc;

use ai_bot_protocol::{AttachScope, CommandEnvelope, ProtocolError, ReadQuery};
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::StreamExt;

use crate::engine::SessionEngine;

#[derive(Clone)]
pub struct ServerState {
    pub engine: SessionEngine,
    pub bearer_token: Arc<String>,
}

/// Thin Axum transport adapter translating 3 narrow routes (`/v1/command`, `/v1/query`, `/v1/stream`)
/// plus `/healthz` onto `SessionEngine`'s interface with bearer-token auth.
pub fn router(engine: SessionEngine, bearer_token: impl Into<String>) -> Router {
    let state = ServerState {
        engine,
        bearer_token: Arc::new(bearer_token.into()),
    };
    Router::new()
        .route("/healthz", get(healthz))
        .route("/v1/command", post(handle_command))
        .route("/v1/query", post(handle_query))
        .route("/v1/stream", get(handle_stream))
        .with_state(state)
}

async fn healthz() -> &'static str {
    "ok"
}

fn verify_bearer(headers: &HeaderMap, expected: &str) -> bool {
    let Some(val) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let Some(provided) = val.strip_prefix("Bearer ") else {
        return false;
    };
    constant_time_eq(provided.as_bytes(), expected.as_bytes())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn handle_command(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(cmd): Json<CommandEnvelope>,
) -> impl IntoResponse {
    if !verify_bearer(&headers, &state.bearer_token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(Err(ProtocolError::Unauthorized)),
        );
    }
    let res = state.engine.execute(cmd).await;
    (StatusCode::OK, Json(res))
}

async fn handle_query(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Json(query): Json<ReadQuery>,
) -> impl IntoResponse {
    if !verify_bearer(&headers, &state.bearer_token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(Err(ProtocolError::Unauthorized)),
        );
    }
    let res = state.engine.query(query).await;
    (StatusCode::OK, Json(res))
}

async fn handle_stream(
    State(state): State<ServerState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    if !verify_bearer(&headers, &state.bearer_token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    ws.on_upgrade(move |socket| drive_ws(state.engine, socket))
        .into_response()
}

async fn drive_ws(engine: SessionEngine, mut socket: WebSocket) {
    let Some(Ok(Message::Text(raw))) = socket.recv().await else {
        return;
    };
    let scope = match serde_json::from_str::<AttachScope>(raw.as_str()) {
        Ok(s) => s,
        Err(err) => {
            let err_frame = serde_json::to_string(&Err::<ai_bot_protocol::StreamFrame, _>(
                ProtocolError::InvalidCommand {
                    reason: err.to_string(),
                },
            ))
            .unwrap_or_default();
            let _ = socket.send(Message::Text(err_frame.into())).await;
            return;
        }
    };

    let mut stream = match engine.attach(scope).await {
        Ok(s) => s,
        Err(err) => {
            let err_frame = serde_json::to_string(&Err::<ai_bot_protocol::StreamFrame, _>(err))
                .unwrap_or_default();
            let _ = socket.send(Message::Text(err_frame.into())).await;
            return;
        }
    };

    while let Some(item) = stream.next().await {
        let Ok(payload) = serde_json::to_string(&item) else {
            break;
        };
        if socket.send(Message::Text(payload.into())).await.is_err() {
            break;
        }
    }
}
