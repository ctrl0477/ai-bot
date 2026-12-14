use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::{PanelId, ThemeToken};

/// Target surface for an emitted UI element.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "surface", rename_all = "snake_case")]
#[ts(export)]
pub enum UiSurface {
    /// Compact inline UI Card inside the Session stream.
    InlineCard,
    /// Optional dismissible Contextual Panel slot.
    ContextualPanel { panel_id: PanelId, title: String },
    /// Blocking dialog mapped from Pi `extension_ui_request`.
    ModalDialog,
}

/// Content carried by a `UiCardEmitted` Milestone.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[ts(export)]
pub enum UiCardSpec {
    /// Standard Pi RPC `extension_ui_request` dialog mapped to native primitives.
    NativeDialog(NativeDialogSpec),
    /// Rich declarative SDUI tree from `@ai-bot/sdk`, bound strictly to `ThemeToken` keys.
    Declarative {
        schema_version: u16,
        title: Option<String>,
        root: UiNode,
    },
    /// Dismisses a previously opened Contextual Panel.
    DismissPanel { panel_id: PanelId },
}

/// Native Pi `extension_ui_request` dialog variants.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "dialog", rename_all = "snake_case")]
#[ts(export)]
pub enum NativeDialogSpec {
    Confirm {
        title: String,
        message: String,
    },
    Select {
        title: String,
        options: Vec<SelectOption>,
    },
    Input {
        title: String,
        placeholder: Option<String>,
    },
    Editor {
        title: String,
        prefill: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct SelectOption {
    pub id: String,
    pub label: String,
    pub description: Option<String>,
}

/// User action payload returned when resolving a UI Card or native Pi dialog.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "action", rename_all = "snake_case")]
#[ts(export)]
pub enum UiActionPayload {
    Confirm {
        accepted: bool,
    },
    Select {
        option_id: String,
    },
    Text {
        value: String,
    },
    CardAction {
        action_id: String,
        data: serde_json::Value,
    },
    Dismissed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum StackDirection {
    Row,
    Column,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum TextRole {
    Title,
    Body,
    Muted,
    Code,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum ButtonTone {
    Primary,
    Secondary,
    Danger,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct KeyValueRow {
    pub key: String,
    pub value: String,
    pub tone: Option<ThemeToken>,
}

/// Curated declarative SDUI primitive AST rendered natively by GPUI and future mobile adapters.
///
/// Every colour styling option references `ThemeToken`—zero raw colors are representable.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TS)]
#[serde(tag = "node", rename_all = "snake_case")]
#[ts(export)]
pub enum UiNode {
    Stack {
        direction: StackDirection,
        gap: u8,
        children: Vec<UiNode>,
    },
    Text {
        content: String,
        role: TextRole,
        color: Option<ThemeToken>,
    },
    Badge {
        label: String,
        tone: ThemeToken,
    },
    Collapsible {
        summary: String,
        default_open: bool,
        children: Vec<UiNode>,
    },
    KeyValue {
        rows: Vec<KeyValueRow>,
    },
    Table {
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    Code {
        language: Option<String>,
        content: String,
    },
    Diff {
        path: Option<String>,
        unified_diff: String,
    },
    Progress {
        label: Option<String>,
        /// Optional determinate fraction in `0.0..=1.0`; `None` renders indeterminate.
        fraction: Option<f32>,
    },
    Button {
        action_id: String,
        label: String,
        tone: ButtonTone,
        disabled: bool,
    },
    TextInput {
        field_id: String,
        label: Option<String>,
        placeholder: Option<String>,
        initial_value: Option<String>,
    },
    Select {
        field_id: String,
        label: Option<String>,
        options: Vec<SelectOption>,
        selected_id: Option<String>,
    },
    Toggle {
        field_id: String,
        label: String,
        checked: bool,
    },
}
