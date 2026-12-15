//! Supported agent CLIs.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// A coding-agent CLI that tierdrop can drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Claude,
    Codex,
    Gemini,
    Opencode,
    /// Google Antigravity's CLI (`agy`).
    Antigravity,
}

impl Provider {
    /// Every provider, in default ladder order.
    pub const ALL: [Provider; 5] = [
        Provider::Claude,
        Provider::Codex,
        Provider::Gemini,
        Provider::Opencode,
        Provider::Antigravity,
    ];

    /// Human-readable lowercase name, also used in `--ladder`.
    pub fn name(self) -> &'static str {
        match self {
            Provider::Claude => "claude",
            Provider::Codex => "codex",
            Provider::Gemini => "gemini",
            Provider::Opencode => "opencode",
            Provider::Antigravity => "antigravity",
        }
    }

    /// Executable name looked up on `PATH`.
    pub fn binary(self) -> &'static str {
        match self {
            Provider::Claude => "claude",
            Provider::Codex => "codex",
            Provider::Gemini => "gemini",
            Provider::Opencode => "opencode",
            Provider::Antigravity => "agy",
        }
    }
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Error returned when a provider name is not recognized.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownProvider(pub String);

impl fmt::Display for UnknownProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unknown provider '{}' (expected claude, codex, gemini, opencode or antigravity)",
            self.0
        )
    }
}

impl std::error::Error for UnknownProvider {}

impl FromStr for Provider {
    type Err = UnknownProvider;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let lower = s.trim().to_ascii_lowercase();
        Provider::ALL
            .into_iter()
            .find(|p| p.name() == lower)
            .ok_or(UnknownProvider(s.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_binaries() {
        assert_eq!(Provider::Claude.name(), "claude");
        assert_eq!(Provider::Codex.binary(), "codex");
        assert_eq!(Provider::Gemini.name(), "gemini");
        assert_eq!(Provider::Opencode.binary(), "opencode");
    }

    #[test]
    fn parse_roundtrip() {
        for p in Provider::ALL {
            assert_eq!(p.name().parse::<Provider>().unwrap(), p);
            assert_eq!(p.to_string(), p.name());
        }
        assert_eq!(" Claude ".parse::<Provider>().unwrap(), Provider::Claude);
        assert!("nope".parse::<Provider>().is_err());
    }

    #[test]
    fn serde_uses_lowercase() {
        let json = serde_json::to_string(&Provider::Opencode).unwrap();
        assert_eq!(json, "\"opencode\"");
        let back: Provider = serde_json::from_str(&json).unwrap();
        assert_eq!(back, Provider::Opencode);
    }
}
