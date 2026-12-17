//! Parsing of `tierdrop.toml` configuration.

use crate::budget::{Budget, OnExceed};
use crate::ladder::{Ladder, LadderError};
use crate::watchdog::WatchdogConfig;
use crate::Provider;
use serde::Deserialize;
use std::fmt;
use std::str::FromStr;

const DEFAULT_HANG_AFTER_SECS: u64 = 600;
const DEFAULT_FAST_FAIL_SECS: u64 = 15;

/// Parsed `tierdrop.toml` configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub ladder: Ladder,
    pub watchdog: WatchdogConfig,
    pub fast_fail_ms: u64,
    pub budget: Option<Budget>,
}

/// Errors produced while parsing or validating `tierdrop.toml`.
#[derive(Debug)]
pub enum ConfigError {
    Toml(String),
    Ladder(LadderError),
    UnknownProvider(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Toml(msg) => write!(f, "invalid config TOML: {msg}"),
            ConfigError::Ladder(err) => write!(f, "invalid ladder config: {err}"),
            ConfigError::UnknownProvider(name) => write!(f, "unknown provider '{name}' in config"),
        }
    }
}

impl std::error::Error for ConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ConfigError::Ladder(err) => Some(err),
            ConfigError::Toml(_) | ConfigError::UnknownProvider(_) => None,
        }
    }
}

#[derive(Deserialize)]
struct RawConfig {
    ladder: Vec<String>,
    hang_after_secs: Option<u64>,
    fast_fail_secs: Option<u64>,
    budget: Option<RawBudget>,
}

#[derive(Deserialize)]
struct RawBudget {
    daily_usd: f64,
    #[serde(default = "default_on_exceed")]
    on_exceed: OnExceed,
}

fn default_on_exceed() -> OnExceed {
    OnExceed::Warn
}

impl Config {
    pub fn from_toml(s: &str) -> Result<Config, ConfigError> {
        let raw: RawConfig = toml::from_str(s).map_err(|e| ConfigError::Toml(e.to_string()))?;

        let mut rungs = Vec::with_capacity(raw.ladder.len());
        for name in raw.ladder {
            let provider =
                Provider::from_str(&name).map_err(|e| ConfigError::UnknownProvider(e.0))?;
            rungs.push(provider);
        }
        let ladder = Ladder::new(rungs).map_err(ConfigError::Ladder)?;

        let hang_after_ms = raw
            .hang_after_secs
            .unwrap_or(DEFAULT_HANG_AFTER_SECS)
            .saturating_mul(1_000);
        let fast_fail_ms = raw
            .fast_fail_secs
            .unwrap_or(DEFAULT_FAST_FAIL_SECS)
            .saturating_mul(1_000);
        let budget = raw.budget.map(|b| Budget {
            daily_usd: b.daily_usd,
            on_exceed: b.on_exceed,
        });

        Ok(Config {
            ladder,
            watchdog: WatchdogConfig { hang_after_ms },
            fast_fail_ms,
            budget,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_config() {
        let toml = r#"
ladder = ["opencode", "antigravity", "codex", "claude"]
hang_after_secs = 120
fast_fail_secs = 10

[budget]
daily_usd = 5.0
on_exceed = "stop"
"#;
        let cfg = Config::from_toml(toml).unwrap();
        assert_eq!(
            cfg.ladder.rungs(),
            &[
                Provider::Opencode,
                Provider::Antigravity,
                Provider::Codex,
                Provider::Claude
            ]
        );
        assert_eq!(
            cfg.watchdog,
            WatchdogConfig {
                hang_after_ms: 120_000
            }
        );
        assert_eq!(cfg.fast_fail_ms, 10_000);
        assert_eq!(
            cfg.budget,
            Some(Budget {
                daily_usd: 5.0,
                on_exceed: OnExceed::Stop,
            })
        );
    }

    #[test]
    fn applies_defaults_for_optional_fields() {
        let cfg = Config::from_toml(r#"ladder = ["claude"]"#).unwrap();
        assert_eq!(cfg.ladder.rungs(), &[Provider::Claude]);
        assert_eq!(cfg.watchdog, WatchdogConfig::default());
        assert_eq!(cfg.fast_fail_ms, 15_000);
        assert_eq!(cfg.budget, None);

        let with_budget = Config::from_toml(
            r#"
ladder = ["codex"]
[budget]
daily_usd = 2.5
"#,
        )
        .unwrap();
        assert_eq!(
            with_budget.budget,
            Some(Budget {
                daily_usd: 2.5,
                on_exceed: OnExceed::Warn,
            })
        );
    }

    #[test]
    fn rejects_invalid_toml_unknown_provider_and_bad_ladder() {
        assert!(matches!(
            Config::from_toml("not valid = [toml"),
            Err(ConfigError::Toml(_))
        ));
        assert!(matches!(
            Config::from_toml(r#"ladder = ["claude", "bogus"]"#),
            Err(ConfigError::UnknownProvider(ref name)) if name == "bogus"
        ));
        assert!(matches!(
            Config::from_toml("ladder = []"),
            Err(ConfigError::Ladder(LadderError::Empty))
        ));
        assert!(matches!(
            Config::from_toml(r#"ladder = ["claude", "claude"]"#),
            Err(ConfigError::Ladder(LadderError::Duplicate(
                Provider::Claude
            )))
        ));
    }
}
