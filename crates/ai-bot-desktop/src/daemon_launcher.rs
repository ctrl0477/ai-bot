use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ai_bot_client::{DaemonClient, WsHttpAdapter};
use thiserror::Error;
use tracing::{info, warn};
use uuid::Uuid;

const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(15);
const HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, Error)]
pub enum LaunchError {
    #[error("AI_BOT_URL is set, but AI_BOT_TOKEN is missing")]
    MissingRemoteToken,
    #[error("failed to allocate loopback port for local daemon: {0}")]
    PortAllocation(#[source] std::io::Error),
    #[error("failed to spawn local ai-bot-daemon at `{path}`: {source}")]
    SpawnFailed {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("local ai-bot-daemon exited prematurely with status {status}")]
    ExitedEarly { status: String },
    #[error("timed out after {secs}s waiting for local ai-bot-daemon at {url}/healthz")]
    HealthTimeout { url: String, secs: u64 },
}

/// Configuration for connecting to a remote `ai-bot-daemon` or auto-spawning a local one.
#[derive(Clone, Debug)]
pub struct LaunchConfig {
    pub remote_url: Option<String>,
    pub bearer_token: Option<String>,
    pub daemon_bin: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
    pub runtime_mode: Option<String>,
    pub startup_timeout: Duration,
}

impl Default for LaunchConfig {
    fn default() -> Self {
        Self {
            remote_url: None,
            bearer_token: None,
            daemon_bin: None,
            data_dir: None,
            runtime_mode: None,
            startup_timeout: DEFAULT_STARTUP_TIMEOUT,
        }
    }
}

impl LaunchConfig {
    /// Reads desktop daemon connection settings from environment variables.
    ///
    /// - `AI_BOT_URL` + `AI_BOT_TOKEN`: connect to an existing remote/local daemon.
    /// - Otherwise auto-spawn a local `ai-bot-daemon` over loopback WS using `AI_BOT_DATA_DIR`,
    ///   `AI_BOT_DAEMON_BIN`, and optional `AI_BOT_RUNTIME`.
    pub fn from_env() -> Self {
        let remote_url = std::env::var("AI_BOT_URL")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let bearer_token = std::env::var("AI_BOT_TOKEN")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let daemon_bin = std::env::var("AI_BOT_DAEMON_BIN")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let data_dir = std::env::var("AI_BOT_DATA_DIR")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(default_data_dir);
        let runtime_mode = std::env::var("AI_BOT_RUNTIME")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        Self {
            remote_url,
            bearer_token,
            daemon_bin,
            data_dir,
            runtime_mode,
            startup_timeout: DEFAULT_STARTUP_TIMEOUT,
        }
    }
}

fn default_data_dir() -> Option<PathBuf> {
    std::env::var("HOME")
        .ok()
        .map(|home| PathBuf::from(home).join(".ai-bot"))
}

struct ManagedChild {
    child: Child,
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Active daemon endpoint (either remote or locally auto-spawned over loopback WS).
///
/// Dropping this handle terminates a locally spawned `ai-bot-daemon` cleanly.
pub struct DaemonConnection {
    base_url: String,
    bearer_token: String,
    is_local_managed: bool,
    _child: Option<ManagedChild>,
}

impl DaemonConnection {
    /// Connects to a configured remote daemon or auto-spawns a local `ai-bot-daemon` on loopback.
    pub async fn connect_or_spawn(config: LaunchConfig) -> Result<Self, LaunchError> {
        if let Some(url) = config.remote_url {
            let token = config.bearer_token.ok_or(LaunchError::MissingRemoteToken)?;
            let base_url = url.trim_end_matches('/').to_owned();
            info!(%base_url, "connecting to configured remote ai-bot-daemon");
            return Ok(Self {
                base_url,
                bearer_token: token,
                is_local_managed: false,
                _child: None,
            });
        }

        let port = allocate_loopback_port()?;
        let bind_addr = format!("127.0.0.1:{port}");
        let base_url = format!("http://{bind_addr}");
        let token = config
            .bearer_token
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let daemon_bin = resolve_daemon_binary(config.daemon_bin.as_deref());

        let mut cmd = Command::new(&daemon_bin);
        cmd.arg("serve")
            .env("AI_BOT_BIND", &bind_addr)
            .env("AI_BOT_TOKEN", &token)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());

        if let Some(data_dir) = &config.data_dir {
            cmd.env("AI_BOT_DATA_DIR", data_dir);
        }
        if let Some(mode) = &config.runtime_mode {
            cmd.env("AI_BOT_RUNTIME", mode);
        }

        info!(
            bin = %daemon_bin.display(),
            %base_url,
            "auto-spawning local ai-bot-daemon over loopback"
        );
        let child = cmd.spawn().map_err(|source| LaunchError::SpawnFailed {
            path: daemon_bin.display().to_string(),
            source,
        })?;
        let mut managed = ManagedChild { child };

        wait_for_health(&mut managed, &base_url, config.startup_timeout).await?;

        Ok(Self {
            base_url,
            bearer_token: token,
            is_local_managed: true,
            _child: Some(managed),
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn bearer_token(&self) -> &str {
        &self.bearer_token
    }

    pub fn is_local_managed(&self) -> bool {
        self.is_local_managed
    }

    /// Creates a `DaemonClient` backed by `WsHttpAdapter` (identical codepath for local & remote).
    pub fn client(&self, client_id: impl Into<String>) -> DaemonClient {
        let transport = Arc::new(WsHttpAdapter::new(&self.base_url, &self.bearer_token));
        DaemonClient::new(transport, client_id)
    }
}

fn allocate_loopback_port() -> Result<u16, LaunchError> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(LaunchError::PortAllocation)?;
    let port = listener
        .local_addr()
        .map_err(LaunchError::PortAllocation)?
        .port();
    drop(listener);
    Ok(port)
}

/// Discovers `ai-bot-daemon`: explicit override -> sibling of current exe -> `PATH`.
pub fn resolve_daemon_binary(explicit: Option<&Path>) -> PathBuf {
    if let Some(path) = explicit {
        return path.to_path_buf();
    }

    if let Ok(current_exe) = std::env::current_exe() {
        let bin_name = format!("ai-bot-daemon{}", std::env::consts::EXE_SUFFIX);
        let mut dir = current_exe.parent();
        for _ in 0..6 {
            let Some(candidate_dir) = dir else {
                break;
            };
            let candidate = candidate_dir.join(&bin_name);
            if candidate.is_file() {
                return candidate;
            }
            dir = candidate_dir.parent();
        }
    }

    PathBuf::from("ai-bot-daemon")
}

async fn wait_for_health(
    managed: &mut ManagedChild,
    base_url: &str,
    timeout: Duration,
) -> Result<(), LaunchError> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(1))
        .build()
        .unwrap_or_default();
    let health_url = format!("{base_url}/healthz");
    let deadline = Instant::now() + timeout;

    loop {
        if let Ok(Some(status)) = managed.child.try_wait() {
            return Err(LaunchError::ExitedEarly {
                status: status.to_string(),
            });
        }

        match client.get(&health_url).send().await {
            Ok(resp) if resp.status().is_success() => {
                info!(%base_url, "local ai-bot-daemon is healthy");
                return Ok(());
            }
            Ok(resp) => {
                warn!(status = %resp.status(), "daemon health probe returned non-success");
            }
            Err(_) => {}
        }

        if Instant::now() >= deadline {
            return Err(LaunchError::HealthTimeout {
                url: base_url.to_owned(),
                secs: timeout.as_secs(),
            });
        }

        tokio::time::sleep(HEALTH_POLL_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn remote_config_requires_token() {
        let cfg = LaunchConfig {
            remote_url: Some("http://100.64.0.1:4770".into()),
            bearer_token: None,
            ..Default::default()
        };
        let err = DaemonConnection::connect_or_spawn(cfg)
            .await
            .err()
            .expect("missing token should fail");
        assert!(matches!(err, LaunchError::MissingRemoteToken));
    }

    #[tokio::test]
    async fn remote_config_returns_non_managed_connection() {
        let cfg = LaunchConfig {
            remote_url: Some("https://agent.example.ts.net/".into()),
            bearer_token: Some("secret-token".into()),
            ..Default::default()
        };
        let conn = DaemonConnection::connect_or_spawn(cfg)
            .await
            .expect("remote config should succeed");
        assert_eq!(conn.base_url(), "https://agent.example.ts.net");
        assert_eq!(conn.bearer_token(), "secret-token");
        assert!(!conn.is_local_managed());
    }

    #[test]
    fn explicit_daemon_bin_takes_precedence() {
        let explicit = PathBuf::from("/custom/bin/ai-bot-daemon");
        assert_eq!(resolve_daemon_binary(Some(&explicit)), explicit);
    }
}
