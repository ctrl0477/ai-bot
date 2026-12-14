//! Headless 24/7 daemon for `ai-bot` (zero GUI/GPUI dependencies).

pub mod engine;
pub mod memory;
pub mod pi_rpc;
pub mod runtime;
pub mod secrets;
pub mod server;

pub use engine::{EngineConfig, EngineEventStream, EngineInitError, SessionEngine};
pub use memory::MemoryStore;
pub use pi_rpc::{
    PiRpcAdapter, PiRpcConfig, discover_context_memory_extension, discover_pi_binary,
    format_epoch_session_id,
};
pub use runtime::{
    AgentChannel, AgentInput, AgentOutput, AgentRuntime, AgentSpawnSpec, FakeAgentAdapter,
    RuntimeError,
};
pub use secrets::{SCRUBBED_SECRET_ENV_VARS, SecretsError, SecretsStore};
pub use server::router;
