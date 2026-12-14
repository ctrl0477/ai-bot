use std::io::{self, Read};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ai_bot_daemon::{
    AgentRuntime, EngineConfig, FakeAgentAdapter, PiRpcAdapter, PiRpcConfig, SecretsStore,
    SessionEngine, router,
};
use ai_bot_protocol::{ProviderSecretKind, SecretCredential};
use tracing::info;
use uuid::Uuid;

struct DaemonPaths {
    db_path: PathBuf,
    agent_dir: PathBuf,
    sessions_dir: PathBuf,
    memory_dir: PathBuf,
}

impl DaemonPaths {
    fn from_env() -> Self {
        let data_dir = std::env::var("AI_BOT_DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(".ai-bot-data"));
        let db_path = std::env::var("AI_BOT_DB")
            .map(PathBuf::from)
            .unwrap_or_else(|_| data_dir.join("ai-bot.db"));
        let agent_dir = data_dir.join("pi-agent");
        let sessions_dir = data_dir.join("pi-sessions");
        let memory_dir = std::env::var("AI_BOT_MEMORY_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| data_dir.join("memory"));
        Self {
            db_path,
            agent_dir,
            sessions_dir,
            memory_dir,
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("serve") => run_server().await,
        Some("secrets") => run_secrets_cli(&args[1..]),
        Some("-h" | "--help" | "help") => {
            print_usage();
            Ok(())
        }
        Some(other) => {
            eprintln!("Unknown subcommand: {other}");
            print_usage();
            std::process::exit(2);
        }
    }
}

async fn run_server() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "ai_bot_daemon=info,tower_http=info".into()),
        )
        .init();

    let paths = DaemonPaths::from_env();
    if let Some(parent) = paths.db_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    let bind: SocketAddr = std::env::var("AI_BOT_BIND")
        .unwrap_or_else(|_| "127.0.0.1:4770".to_owned())
        .parse()?;
    let token = std::env::var("AI_BOT_TOKEN").unwrap_or_else(|_| {
        let generated = Uuid::new_v4().to_string();
        info!("generated ephemeral bearer token (set AI_BOT_TOKEN to configure)");
        generated
    });
    let idle_secs: u64 = std::env::var("AI_BOT_IDLE_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(15 * 60);

    let secrets = SecretsStore::open(&paths.agent_dir)?;
    let memory_bounds = ai_bot_daemon::MemoryStore::from_env(&paths.memory_dir).bounds();
    let runtime_mode = std::env::var("AI_BOT_RUNTIME").unwrap_or_else(|_| "pi".into());
    let runtime: Arc<dyn AgentRuntime> = if runtime_mode.eq_ignore_ascii_case("fake") {
        info!("using FakeAgentAdapter (AI_BOT_RUNTIME=fake)");
        Arc::new(FakeAgentAdapter::echo())
    } else {
        let pi_cfg = PiRpcConfig::new(&paths.sessions_dir, secrets)
            .with_memory_dir(&paths.memory_dir)
            .with_memory_bounds(memory_bounds);
        info!(
            pi_bin = %pi_cfg.program.display(),
            agent_dir = %pi_cfg.secrets.agent_dir().display(),
            memory_dir = %paths.memory_dir.display(),
            extensions = pi_cfg.builtin_extensions.len(),
            "using PiRpcAdapter"
        );
        Arc::new(PiRpcAdapter::new(pi_cfg))
    };

    let engine_cfg = EngineConfig::new(&paths.db_path)
        .with_secrets_dir(&paths.agent_dir)
        .with_memory_dir(&paths.memory_dir)
        .with_memory_bounds(memory_bounds)
        .with_idle_hibernation(Duration::from_secs(idle_secs));

    let engine = SessionEngine::open(engine_cfg, runtime).await?;
    let app = router(engine.clone(), token);

    let listener = tokio::net::TcpListener::bind(bind).await?;
    info!(%bind, db = %paths.db_path.display(), "ai-bot-daemon listening");

    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            info!("shutting down ai-bot-daemon");
            engine.shutdown().await;
        })
        .await?;

    Ok(())
}

fn run_secrets_cli(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let paths = DaemonPaths::from_env();
    let store = SecretsStore::open(&paths.agent_dir)?;

    match args.first().map(String::as_str) {
        Some("list") => {
            let providers = store.list_providers()?;
            if providers.is_empty() {
                println!("No provider credentials configured.");
            } else {
                for entry in providers {
                    let kind = match entry.kind {
                        ProviderSecretKind::ApiKey => "api_key",
                        ProviderSecretKind::OAuth => "oauth",
                    };
                    println!("{}\t{}", entry.provider, kind);
                }
            }
            Ok(())
        }
        Some("set") => {
            let Some(provider) = args.get(1) else {
                return Err(
                    "usage: ai-bot-daemon secrets set <provider> [--key <key> | --key-stdin]"
                        .into(),
                );
            };
            let key = match args.get(2).map(String::as_str) {
                Some("--key") => args.get(3).cloned().ok_or("missing value after --key")?,
                Some("--key-stdin") | None => {
                    let mut buf = String::new();
                    io::stdin().read_to_string(&mut buf)?;
                    buf.trim().to_owned()
                }
                Some(flag) => {
                    return Err(
                        format!("unknown flag '{flag}'; expected --key or --key-stdin").into(),
                    );
                }
            };
            store.set_credential(provider, SecretCredential::ApiKey { key, env: None })?;
            println!("Stored credential for provider '{provider}'.");
            Ok(())
        }
        Some("remove") => {
            let Some(provider) = args.get(1) else {
                return Err("usage: ai-bot-daemon secrets remove <provider>".into());
            };
            if store.remove_credential(provider)? {
                println!("Removed credential for provider '{provider}'.");
            } else {
                println!("No credential stored for provider '{provider}'.");
            }
            Ok(())
        }
        Some("import-pi") => {
            let source = match args.get(1) {
                Some(p) => PathBuf::from(p),
                None => {
                    let home = std::env::var("HOME")
                        .map_err(|_| "HOME not set; pass explicit auth.json path")?;
                    PathBuf::from(home).join(".pi/agent/auth.json")
                }
            };
            let count = store.import_from_file(&source)?;
            println!(
                "Imported {count} provider credential(s) from {} into {}.",
                source.display(),
                store.auth_path().display()
            );
            Ok(())
        }
        _ => {
            eprintln!(
                "Usage:\n  ai-bot-daemon secrets list\n  ai-bot-daemon secrets set <provider> [--key <key> | --key-stdin]\n  ai-bot-daemon secrets remove <provider>\n  ai-bot-daemon secrets import-pi [path-to-auth.json]"
            );
            std::process::exit(2);
        }
    }
}

fn print_usage() {
    println!(
        "ai-bot-daemon — headless 24/7 ai-bot server\n\n\
         USAGE:\n  \
           ai-bot-daemon [serve]\n  \
           ai-bot-daemon secrets <list|set|remove|import-pi>\n\n\
         ENVIRONMENT:\n  \
           AI_BOT_BIND       Listen address (default: 127.0.0.1:4770)\n  \
           AI_BOT_DATA_DIR   Daemon data directory (default: .ai-bot-data)\n  \
           AI_BOT_DB         Override SQLite WAL path (default: <DATA_DIR>/ai-bot.db)\n  \
           AI_BOT_TOKEN      Bearer auth token (generated if unset)\n  \
           AI_BOT_RUNTIME    'pi' (default) or 'fake'\n  \
           AI_BOT_PI_BIN     Override path to `pi` executable\n  \
           AI_BOT_IDLE_SECS  Idle sidecar hibernation seconds (default: 900)"
    );
}
