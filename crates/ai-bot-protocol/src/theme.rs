use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// Semantic colour token keys resolved from a TOML Colourscheme (`one-dark`, `gruvbox`, `bamboo`).
///
/// Raw hex or RGB colors are forbidden in both GPUI views and declarative SDUI nodes;
/// every visual colour binding must reference one of these semantic tokens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum ThemeToken {
    BgCanvas,
    BgSurface,
    BgElevated,
    BgInput,
    BgSelection,
    BorderSubtle,
    BorderFocus,
    FgPrimary,
    FgSecondary,
    FgMuted,
    FgInverse,
    AccentPrimary,
    AccentSecondary,
    StatusInfo,
    StatusSuccess,
    StatusWarn,
    StatusError,
    DiffAddBg,
    DiffAddFg,
    DiffRemoveBg,
    DiffRemoveFg,
    SyntaxKeyword,
    SyntaxString,
    SyntaxComment,
    SyntaxNumber,
    SyntaxFunction,
    SyntaxType,
}

impl ThemeToken {
    /// Complete ordered list of every semantic token required by a valid Colourscheme.
    pub const ALL: &'static [Self] = &[
        Self::BgCanvas,
        Self::BgSurface,
        Self::BgElevated,
        Self::BgInput,
        Self::BgSelection,
        Self::BorderSubtle,
        Self::BorderFocus,
        Self::FgPrimary,
        Self::FgSecondary,
        Self::FgMuted,
        Self::FgInverse,
        Self::AccentPrimary,
        Self::AccentSecondary,
        Self::StatusInfo,
        Self::StatusSuccess,
        Self::StatusWarn,
        Self::StatusError,
        Self::DiffAddBg,
        Self::DiffAddFg,
        Self::DiffRemoveBg,
        Self::DiffRemoveFg,
        Self::SyntaxKeyword,
        Self::SyntaxString,
        Self::SyntaxComment,
        Self::SyntaxNumber,
        Self::SyntaxFunction,
        Self::SyntaxType,
    ];
}
