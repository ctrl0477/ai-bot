use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// Unique identifier for a Session.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SessionId(pub String);

impl SessionId {
    /// Canonical raw identifier for the guaranteed, immutable Home Stream.
    pub const HOME_RAW: &'static str = "home";

    /// Returns the identifier of the persistent Home Stream.
    pub fn home() -> Self {
        Self(Self::HOME_RAW.to_owned())
    }

    /// Returns true if this identifier refers to the Home Stream.
    pub fn is_home(&self) -> bool {
        self.0 == Self::HOME_RAW
    }
}

/// Strictly monotonic per-Session sequence number for durable Milestones (starts at 1).
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, TS,
)]
#[ts(export)]
pub struct Seq(pub u64);

impl Seq {
    pub const ZERO: Self = Self(0);

    pub fn next(self) -> Self {
        Self(self.0 + 1)
    }
}

/// Discrete active-context Epoch within a Session (starts at 1, increments on Cutoff).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct EpochId(pub u64);

impl EpochId {
    pub const INITIAL: Self = Self(1);

    pub fn next(self) -> Self {
        Self(self.0 + 1)
    }
}

impl Default for EpochId {
    fn default() -> Self {
        Self::INITIAL
    }
}

/// Unique identifier for a Turn within a Session.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct TurnId(pub String);

/// Client- or Trigger-minted idempotency key for Command deduplication.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct CommandId(pub String);

/// Unique identifier for an emitted UI Card or native Pi dialog request.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct UiCardId(pub String);

/// Identifier for a Contextual Panel slot owned by an extension.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct PanelId(pub String);

/// Identifier for a persisted Trigger (cron/interval schedule or webhook).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct TriggerId(pub String);

/// Identifier for a tool invocation within a Turn.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ToolCallId(pub String);

/// Out-of-band identifier for bulky payloads (tool output, diffs, attachments).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct ArtifactId(pub String);
