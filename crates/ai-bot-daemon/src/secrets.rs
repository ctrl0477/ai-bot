use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ai_bot_protocol::{ProviderSecretKind, SecretCredential, SecretProviderSummary};
use serde_json::{Map, Value};
use thiserror::Error;
use tokio::process::Command;
use uuid::Uuid;

/// Provider and daemon secret environment variables stripped from every Pi sidecar subprocess
/// so credentials are never leaked into agent shell or tool child environments.
pub const SCRUBBED_SECRET_ENV_VARS: &[&str] = &[
    // Daemon auth
    "AI_BOT_TOKEN",
    // Anthropic
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_OAUTH_TOKEN",
    "ANTHROPIC_AUTH_TOKEN",
    // OpenAI / Azure
    "OPENAI_API_KEY",
    "AZURE_OPENAI_API_KEY",
    // Google / Vertex
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_CLOUD_API_KEY",
    // Routers & hosted LLM providers documented by Pi
    "OPENROUTER_API_KEY",
    "DEEPSEEK_API_KEY",
    "MISTRAL_API_KEY",
    "GROQ_API_KEY",
    "CEREBRAS_API_KEY",
    "XAI_API_KEY",
    "FIREWORKS_API_KEY",
    "TOGETHER_API_KEY",
    "BASETEN_API_KEY",
    "NVIDIA_API_KEY",
    "ANT_LING_API_KEY",
    "COPILOT_GITHUB_TOKEN",
    "AI_GATEWAY_API_KEY",
    "ZAI_API_KEY",
    "ZAI_CODING_CN_API_KEY",
    "OPENCODE_API_KEY",
    "RADIUS_API_KEY",
    "TYPESAFE_API_KEY",
    "HF_TOKEN",
    "KIMI_API_KEY",
    "META_API_KEY",
    "MINIMAX_API_KEY",
    "MINIMAX_CN_API_KEY",
    "MOONSHOT_API_KEY",
    "QWEN_TOKEN_PLAN_TEAM_API_KEY",
    "QWEN_TOKEN_PLAN_TEAM_CN_API_KEY",
    "QWEN_TOKEN_PLAN_INDIVIDUAL_API_KEY",
    "QWEN_TOKEN_PLAN_INDIVIDUAL_CN_API_KEY",
    "XIAOMI_API_KEY",
    "XIAOMI_TOKEN_PLAN_CN_API_KEY",
    "XIAOMI_TOKEN_PLAN_AMS_API_KEY",
    "XIAOMI_TOKEN_PLAN_SGP_API_KEY",
    // Cloud provider credentials
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_BEARER_TOKEN_BEDROCK",
    "CLOUDFLARE_API_KEY",
];

#[derive(Debug, Error)]
pub enum SecretsError {
    #[error("invalid provider name: {0}")]
    InvalidProvider(String),
    #[error("invalid credential: {0}")]
    InvalidCredential(String),
    #[error("secrets I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("secrets JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Deep local-substitutable module owning the daemon's restricted Pi `auth.json` store
/// and subprocess environment sanitization.
///
/// Credentials are stored strictly with `0700` directory / `0600` file permissions and read
/// directly by Pi's LLM runtime via `--agent-dir`, while all provider API-key environment
/// variables are stripped from spawned Pi subprocesses so agent shell/tool commands never
/// inherit them in `process.env`.
#[derive(Clone, Debug)]
pub struct SecretsStore {
    agent_dir: PathBuf,
    auth_path: PathBuf,
    lock: Arc<Mutex<()>>,
}

impl SecretsStore {
    /// Opens or initializes the restricted daemon agent directory (`0700`) and `auth.json` (`0600`).
    pub fn open(agent_dir: impl Into<PathBuf>) -> Result<Self, SecretsError> {
        let agent_dir = agent_dir.into();
        fs::create_dir_all(&agent_dir)?;
        set_dir_mode_0700(&agent_dir)?;

        let auth_path = agent_dir.join("auth.json");
        if auth_path.exists() {
            set_file_mode_0600(&auth_path)?;
        }

        Ok(Self {
            agent_dir,
            auth_path,
            lock: Arc::new(Mutex::new(())),
        })
    }

    /// Directory passed to Pi via `--agent-dir`.
    pub fn agent_dir(&self) -> &Path {
        &self.agent_dir
    }

    /// Path to the daemon-managed `auth.json` file.
    pub fn auth_path(&self) -> &Path {
        &self.auth_path
    }

    /// Persists a provider API key or OAuth credential atomically (`0600`).
    pub fn set_credential(
        &self,
        provider: &str,
        credential: SecretCredential,
    ) -> Result<(), SecretsError> {
        let provider = validate_provider_name(provider)?;
        let entry = encode_pi_auth_entry(credential)?;

        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut entries = self.read_auth_map_locked()?;
        entries.insert(provider.to_owned(), entry);
        self.write_auth_map_locked(&entries)
    }

    /// Removes a provider credential if present. Returns `true` if a record was removed.
    pub fn remove_credential(&self, provider: &str) -> Result<bool, SecretsError> {
        let provider = validate_provider_name(provider)?;

        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut entries = self.read_auth_map_locked()?;
        let removed = entries.remove(provider).is_some();
        if removed {
            self.write_auth_map_locked(&entries)?;
        }
        Ok(removed)
    }

    /// Lists configured providers and credential kinds (never returns raw secret values).
    pub fn list_providers(&self) -> Result<Vec<SecretProviderSummary>, SecretsError> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let entries = self.read_auth_map_locked()?;
        let mut out = Vec::with_capacity(entries.len());
        for (provider, value) in entries {
            let kind = classify_entry(&value);
            out.push(SecretProviderSummary { provider, kind });
        }
        Ok(out)
    }

    /// Imports credentials from an existing Pi `auth.json` file (e.g. `~/.pi/agent/auth.json`)
    /// into this restricted daemon store, preserving Pi's native schema.
    pub fn import_from_file(&self, source_path: &Path) -> Result<usize, SecretsError> {
        let raw = fs::read_to_string(source_path)?;
        let parsed: Value = serde_json::from_str(&raw)?;
        let Some(obj) = parsed.as_object() else {
            return Err(SecretsError::InvalidCredential(
                "auth.json root must be a JSON object".into(),
            ));
        };

        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut entries = self.read_auth_map_locked()?;
        let mut imported = 0_usize;
        for (provider, value) in obj {
            if validate_provider_name(provider).is_ok() && value.is_object() {
                entries.insert(provider.clone(), value.clone());
                imported += 1;
            }
        }
        self.write_auth_map_locked(&entries)?;
        Ok(imported)
    }

    /// Scrubs all provider API-key and daemon secret environment variables from a spawned Pi
    /// command so they are never inherited by Pi or any shell/tool child process it executes.
    pub fn scrub_command_env(&self, cmd: &mut Command) {
        for var in SCRUBBED_SECRET_ENV_VARS {
            cmd.env_remove(var);
        }
        // Also remove any custom env keys registered inside stored credentials' `env` blocks.
        for extra_var in self.collect_custom_env_keys() {
            cmd.env_remove(extra_var);
        }
    }

    fn collect_custom_env_keys(&self) -> BTreeSet<String> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(entries) = self.read_auth_map_locked() else {
            return BTreeSet::new();
        };
        let mut keys = BTreeSet::new();
        for value in entries.values() {
            if let Some(env_obj) = value.get("env").and_then(Value::as_object) {
                for key in env_obj.keys() {
                    keys.insert(key.clone());
                }
            }
        }
        keys
    }

    fn read_auth_map_locked(&self) -> Result<BTreeMap<String, Value>, SecretsError> {
        if !self.auth_path.exists() {
            return Ok(BTreeMap::new());
        }
        let raw = fs::read_to_string(&self.auth_path)?;
        if raw.trim().is_empty() {
            return Ok(BTreeMap::new());
        }
        let parsed: Value = serde_json::from_str(&raw)?;
        let Some(obj) = parsed.as_object() else {
            return Err(SecretsError::InvalidCredential(
                "auth.json root must be a JSON object".into(),
            ));
        };
        Ok(obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
    }

    fn write_auth_map_locked(&self, entries: &BTreeMap<String, Value>) -> Result<(), SecretsError> {
        fs::create_dir_all(&self.agent_dir)?;
        set_dir_mode_0700(&self.agent_dir)?;

        let mut json_obj = Map::with_capacity(entries.len());
        for (k, v) in entries {
            json_obj.insert(k.clone(), v.clone());
        }
        let bytes = serde_json::to_vec_pretty(&Value::Object(json_obj))?;

        let tmp_path = self
            .agent_dir
            .join(format!(".auth.json.tmp-{}", Uuid::new_v4()));
        {
            let mut file = create_file_mode_0600(&tmp_path)?;
            file.write_all(&bytes)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
        }
        set_file_mode_0600(&tmp_path)?;
        fs::rename(&tmp_path, &self.auth_path)?;
        set_file_mode_0600(&self.auth_path)?;
        Ok(())
    }
}

fn validate_provider_name(provider: &str) -> Result<&str, SecretsError> {
    let trimmed = provider.trim();
    if trimmed.is_empty() {
        return Err(SecretsError::InvalidProvider(
            "provider name cannot be empty".into(),
        ));
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(SecretsError::InvalidProvider(format!(
            "provider '{trimmed}' contains invalid characters"
        )));
    }
    Ok(trimmed)
}

fn encode_pi_auth_entry(credential: SecretCredential) -> Result<Value, SecretsError> {
    match credential {
        SecretCredential::ApiKey { key, env } => {
            if key.trim().is_empty() {
                return Err(SecretsError::InvalidCredential(
                    "API key cannot be empty".into(),
                ));
            }
            let mut map = Map::new();
            map.insert("type".into(), Value::String("api_key".into()));
            map.insert("key".into(), Value::String(key));
            if let Some(env_map) = env
                && !env_map.is_empty()
            {
                let env_json: Map<String, Value> = env_map
                    .into_iter()
                    .map(|(k, v)| (k, Value::String(v)))
                    .collect();
                map.insert("env".into(), Value::Object(env_json));
            }
            Ok(Value::Object(map))
        }
        SecretCredential::OAuth {
            access,
            refresh,
            expires,
            extra,
        } => {
            if access.trim().is_empty() || refresh.trim().is_empty() {
                return Err(SecretsError::InvalidCredential(
                    "OAuth access and refresh tokens cannot be empty".into(),
                ));
            }
            let mut map = match extra {
                Some(Value::Object(extra_map)) => extra_map,
                _ => Map::new(),
            };
            map.insert("type".into(), Value::String("oauth".into()));
            map.insert("access".into(), Value::String(access));
            map.insert("refresh".into(), Value::String(refresh));
            map.insert("expires".into(), Value::from(expires));
            Ok(Value::Object(map))
        }
    }
}

fn classify_entry(value: &Value) -> ProviderSecretKind {
    match value.get("type").and_then(Value::as_str) {
        Some("oauth") => ProviderSecretKind::OAuth,
        _ => ProviderSecretKind::ApiKey,
    }
}

#[cfg(unix)]
fn set_dir_mode_0700(path: &Path) -> Result<(), SecretsError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_dir_mode_0700(_path: &Path) -> Result<(), SecretsError> {
    Ok(())
}

#[cfg(unix)]
fn set_file_mode_0600(path: &Path) -> Result<(), SecretsError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_file_mode_0600(_path: &Path) -> Result<(), SecretsError> {
    Ok(())
}

#[cfg(unix)]
fn create_file_mode_0600(path: &Path) -> Result<fs::File, SecretsError> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    Ok(file)
}

#[cfg(not(unix))]
fn create_file_mode_0600(path: &Path) -> Result<fs::File, SecretsError> {
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn roundtrip_api_key_and_oauth_permissions_and_listing() {
        let dir = TempDir::new().expect("tempdir");
        let store = SecretsStore::open(dir.path().join("pi-agent")).expect("open store");

        let mut extra_env = BTreeMap::new();
        extra_env.insert("CLOUDFLARE_ACCOUNT_ID".into(), "acct-123".into());
        store
            .set_credential(
                "anthropic",
                SecretCredential::ApiKey {
                    key: "sk-ant-secret".into(),
                    env: None,
                },
            )
            .expect("set anthropic");
        store
            .set_credential(
                "cloudflare-workers-ai",
                SecretCredential::ApiKey {
                    key: "cf-secret".into(),
                    env: Some(extra_env),
                },
            )
            .expect("set cloudflare");
        store
            .set_credential(
                "openai",
                SecretCredential::OAuth {
                    access: "acc-1".into(),
                    refresh: "ref-1".into(),
                    expires: 1_900_000_000_000,
                    extra: Some(serde_json::json!({ "accountId": "user-42" })),
                },
            )
            .expect("set oauth");

        let providers = store.list_providers().expect("list");
        assert_eq!(
            providers,
            vec![
                SecretProviderSummary {
                    provider: "anthropic".into(),
                    kind: ProviderSecretKind::ApiKey,
                },
                SecretProviderSummary {
                    provider: "cloudflare-workers-ai".into(),
                    kind: ProviderSecretKind::ApiKey,
                },
                SecretProviderSummary {
                    provider: "openai".into(),
                    kind: ProviderSecretKind::OAuth,
                },
            ]
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(store.agent_dir())
                .expect("dir meta")
                .permissions()
                .mode()
                & 0o777;
            let file_mode = fs::metadata(store.auth_path())
                .expect("file meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(file_mode, 0o600);
        }

        // Verify Pi-native auth.json shape
        let raw: Value =
            serde_json::from_str(&fs::read_to_string(store.auth_path()).expect("read")).unwrap();
        assert_eq!(raw["anthropic"]["type"], "api_key");
        assert_eq!(raw["anthropic"]["key"], "sk-ant-secret");
        assert_eq!(raw["openai"]["type"], "oauth");
        assert_eq!(raw["openai"]["accountId"], "user-42");

        assert!(store.remove_credential("anthropic").expect("remove"));
        assert!(!store.remove_credential("anthropic").expect("remove again"));
        assert_eq!(store.list_providers().expect("list").len(), 2);
    }

    #[test]
    fn import_from_existing_pi_auth_file() {
        let dir = TempDir::new().expect("tempdir");
        let source = dir.path().join("legacy-auth.json");
        fs::write(
            &source,
            r#"{"anthropic":{"type":"api_key","key":"sk-legacy"},"google":{"type":"oauth","access":"a","refresh":"r","expires":123}}"#,
        )
        .expect("write legacy");

        let store = SecretsStore::open(dir.path().join("daemon-agent")).expect("open");
        let imported = store.import_from_file(&source).expect("import");
        assert_eq!(imported, 2);
        let list = store.list_providers().expect("list");
        assert_eq!(list.len(), 2);
    }
}
