use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use ai_bot_daemon::{EngineConfig, FakeAgentAdapter, SessionEngine, router};
use tracing::info;
use uuid::Uuid;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "ai_bot_daemon=info,tower_http=info".into()),
        )
        .init();

    let bind: SocketAddr = std::env::var("AI_BOT_BIND")
        .unwrap_or_else(|_| "127.0.0.1:4770".to_owned())
        .parse()?;
    let db_path =
        PathBuf::from(std::env::var("AI_BOT_DB").unwrap_or_else(|_| "ai-bot.db".to_owned()));
    let token = std::env::var("AI_BOT_TOKEN").unwrap_or_else(|_| {
        let generated = Uuid::new_v4().to_string();
        info!("generated ephemeral bearer token (set AI_BOT_TOKEN to configure)");
        generated
    });

    let engine = SessionEngine::open(
        EngineConfig::new(db_path),
        Arc::new(FakeAgentAdapter::echo()),
    )
    .await?;
    let app = router(engine.clone(), token);

    let listener = tokio::net::TcpListener::bind(bind).await?;
    info!(%bind, "ai-bot-daemon listening");

    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            info!("shutting down ai-bot-daemon");
            engine.shutdown().await;
        })
        .await?;

    Ok(())
}
