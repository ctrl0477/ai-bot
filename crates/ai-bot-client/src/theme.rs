use std::collections::BTreeMap;

use ai_bot_protocol::ThemeToken;
use serde::Deserialize;
use thiserror::Error;

const ONE_DARK_TOML: &str = include_str!("../../../themes/one-dark.toml");
const GRUVBOX_TOML: &str = include_str!("../../../themes/gruvbox.toml");
const BAMBOO_TOML: &str = include_str!("../../../themes/bamboo.toml");

/// Built-in Colourscheme presets shipped with `ai-bot`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BuiltinPreset {
    OneDark,
    Gruvbox,
    Bamboo,
}

impl BuiltinPreset {
    pub const ALL: &'static [Self] = &[Self::OneDark, Self::Gruvbox, Self::Bamboo];

    pub fn id(self) -> &'static str {
        match self {
            Self::OneDark => "one-dark",
            Self::Gruvbox => "gruvbox",
            Self::Bamboo => "bamboo",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "one-dark" => Some(Self::OneDark),
            "gruvbox" => Some(Self::Gruvbox),
            "bamboo" => Some(Self::Bamboo),
            _ => None,
        }
    }
}

/// Appearance family for OS chrome hints.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Appearance {
    Dark,
    Light,
}

/// Concrete 8-bit sRGBA colour resolved from a semantic `ThemeToken`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub fn parse_hex(raw: &str) -> Result<Self, ThemeError> {
        let hex = raw
            .strip_prefix('#')
            .ok_or_else(|| ThemeError::InvalidHex {
                value: raw.to_owned(),
            })?;
        match hex.len() {
            6 => {
                let r = u8::from_str_radix(&hex[0..2], 16).map_err(|_| ThemeError::InvalidHex {
                    value: raw.to_owned(),
                })?;
                let g = u8::from_str_radix(&hex[2..4], 16).map_err(|_| ThemeError::InvalidHex {
                    value: raw.to_owned(),
                })?;
                let b = u8::from_str_radix(&hex[4..6], 16).map_err(|_| ThemeError::InvalidHex {
                    value: raw.to_owned(),
                })?;
                Ok(Self { r, g, b, a: 255 })
            }
            8 => {
                let r = u8::from_str_radix(&hex[0..2], 16).map_err(|_| ThemeError::InvalidHex {
                    value: raw.to_owned(),
                })?;
                let g = u8::from_str_radix(&hex[2..4], 16).map_err(|_| ThemeError::InvalidHex {
                    value: raw.to_owned(),
                })?;
                let b = u8::from_str_radix(&hex[4..6], 16).map_err(|_| ThemeError::InvalidHex {
                    value: raw.to_owned(),
                })?;
                let a = u8::from_str_radix(&hex[6..8], 16).map_err(|_| ThemeError::InvalidHex {
                    value: raw.to_owned(),
                })?;
                Ok(Self { r, g, b, a })
            }
            _ => Err(ThemeError::InvalidHex {
                value: raw.to_owned(),
            }),
        }
    }

    /// Packs into `0xRRGGBBAA` for native renderers (GPUI / mobile).
    pub fn to_u32_rgba(self) -> u32 {
        u32::from_be_bytes([self.r, self.g, self.b, self.a])
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ThemeError {
    #[error("failed to parse colourscheme TOML: {0}")]
    ParseToml(String),
    #[error("colourscheme is missing required semantic token: {token:?}")]
    MissingToken { token: ThemeToken },
    #[error("invalid hex colour `{value}` (expected #RRGGBB or #RRGGBBAA)")]
    InvalidHex { value: String },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawColourscheme {
    name: String,
    id: String,
    appearance: Appearance,
    tokens: BTreeMap<ThemeToken, String>,
}

/// Validated TOML Colourscheme guaranteeing every `ThemeToken` resolves to an `Rgba`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Colourscheme {
    pub name: String,
    pub id: String,
    pub appearance: Appearance,
    tokens: BTreeMap<ThemeToken, Rgba>,
}

impl Colourscheme {
    /// Parses and validates a TOML Colourscheme string, ensuring every semantic token is defined.
    pub fn from_toml(src: &str) -> Result<Self, ThemeError> {
        let raw: RawColourscheme =
            toml::from_str(src).map_err(|err| ThemeError::ParseToml(err.to_string()))?;

        let mut tokens = BTreeMap::new();
        for &token in ThemeToken::ALL {
            let hex = raw
                .tokens
                .get(&token)
                .ok_or(ThemeError::MissingToken { token })?;
            tokens.insert(token, Rgba::parse_hex(hex)?);
        }

        Ok(Self {
            name: raw.name,
            id: raw.id,
            appearance: raw.appearance,
            tokens,
        })
    }

    /// Loads one of the three built-in validated Colourscheme presets.
    pub fn builtin(preset: BuiltinPreset) -> Self {
        let raw = match preset {
            BuiltinPreset::OneDark => ONE_DARK_TOML,
            BuiltinPreset::Gruvbox => GRUVBOX_TOML,
            BuiltinPreset::Bamboo => BAMBOO_TOML,
        };
        Self::from_toml(raw).expect("built-in colourscheme preset must always be valid")
    }

    /// Resolves any semantic `ThemeToken` to its concrete `Rgba` colour.
    pub fn color(&self, token: ThemeToken) -> Rgba {
        *self
            .tokens
            .get(&token)
            .expect("validated Colourscheme guarantees all ThemeToken keys")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_builtin_presets_parse_and_resolve_every_token() {
        for &preset in BuiltinPreset::ALL {
            let scheme = Colourscheme::builtin(preset);
            assert_eq!(scheme.id, preset.id());
            for &token in ThemeToken::ALL {
                let c = scheme.color(token);
                assert_eq!(c.a, 255);
            }
        }
    }

    #[test]
    fn missing_token_is_rejected() {
        let broken = r##"
name = "Broken"
id = "broken"
appearance = "dark"

[tokens]
bg_canvas = "#111111"
"##;
        let err = Colourscheme::from_toml(broken).expect_err("missing tokens must fail");
        assert!(matches!(err, ThemeError::MissingToken { .. }));
    }

    #[test]
    fn invalid_hex_is_rejected() {
        let mut broken = ONE_DARK_TOML.replace("#1e2127", "not-a-color");
        let err = Colourscheme::from_toml(&broken).expect_err("bad hex must fail");
        assert!(matches!(err, ThemeError::InvalidHex { .. }));

        broken = ONE_DARK_TOML.replace("#1e2127", "#1e2127cc");
        let parsed = Colourscheme::from_toml(&broken).expect("8-digit hex with alpha must parse");
        assert_eq!(parsed.color(ThemeToken::BgCanvas).a, 0xcc);
    }
}
