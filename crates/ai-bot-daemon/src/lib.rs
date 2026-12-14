//! Headless 24/7 daemon for `ai-bot` (zero GUI/GPUI dependencies).

pub mod engine;
pub mod runtime;
pub mod server;

pub use engine::{EngineConfig, EngineEventStream, EngineInitError, SessionEngine};
pub use runtime::{
    AgentChannel, AgentInput, AgentOutput, AgentRuntime, AgentSpawnSpec, FakeAgentAdapter,
    RuntimeError,
};
pub use server::router;
