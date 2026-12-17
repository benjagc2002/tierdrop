//! Daily spending budget and persistent JSON ledger.

use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const MS_PER_DAY: u64 = 86_400_000;
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Action to take once daily spending reaches the configured cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnExceed {
    Warn,
    Stop,
}

/// Daily spending limit configuration.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Budget {
    pub daily_usd: f64,
    pub on_exceed: OnExceed,
}

/// Cumulative spend for a single UTC day (`now_ms / 86_400_000`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Ledger {
    pub day: u64,
    pub spent_usd: f64,
}

/// Result of checking a [`Ledger`] against a [`Budget`].
#[derive(Debug, Clone, PartialEq)]
pub enum BudgetCheck {
    Ok { remaining_usd: f64 },
    Warn { spent_usd: f64, cap_usd: f64 },
    Stop { spent_usd: f64, cap_usd: f64 },
}

fn utc_day(now_ms: u64) -> u64 {
    now_ms / MS_PER_DAY
}

impl Ledger {
    /// Rolls over to a fresh day (spent 0) when `now_ms`'s day differs, then adds cost.
    pub fn charge(&mut self, cost_usd: f64, now_ms: u64) {
        let today = utc_day(now_ms);
        if self.day != today {
            self.day = today;
            self.spent_usd = 0.0;
        }
        if cost_usd.is_finite() && cost_usd > 0.0 {
            self.spent_usd += cost_usd;
        }
    }

    /// Amount spent on `now_ms`'s UTC day (`0.0` if the ledger belongs to another day).
    pub fn spent_today(&self, now_ms: u64) -> f64 {
        if self.day == utc_day(now_ms) {
            self.spent_usd
        } else {
            0.0
        }
    }

    /// Load a ledger from disk; a missing file returns `Ledger::default()`.
    pub fn load(path: &Path) -> io::Result<Ledger> {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Ledger::default()),
            Err(e) => Err(e),
        }
    }

    /// Persist the ledger atomically (creates parent directories, writes a temporary file, renames).
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let data = serde_json::to_vec_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

        let base = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("ledger");
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(".{base}.tmp.{}.{seq}", std::process::id());
        let tmp_path = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
            _ => PathBuf::from(tmp_name),
        };

        std::fs::write(&tmp_path, data)?;
        if let Err(e) = std::fs::rename(&tmp_path, path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e);
        }
        Ok(())
    }
}

impl Budget {
    /// `spent >= daily_usd` -> `Warn` or `Stop` per `on_exceed`; else `Ok`.
    pub fn check(&self, ledger: &Ledger, now_ms: u64) -> BudgetCheck {
        let spent = ledger.spent_today(now_ms);
        if spent >= self.daily_usd {
            match self.on_exceed {
                OnExceed::Warn => BudgetCheck::Warn {
                    spent_usd: spent,
                    cap_usd: self.daily_usd,
                },
                OnExceed::Stop => BudgetCheck::Stop {
                    spent_usd: spent,
                    cap_usd: self.daily_usd,
                },
            }
        } else {
            BudgetCheck::Ok {
                remaining_usd: self.daily_usd - spent,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ledger_charges_and_rolls_over_utc_day() {
        let day1 = 10 * MS_PER_DAY + 123;
        let day2 = 11 * MS_PER_DAY + 1;
        let mut ledger = Ledger::default();

        ledger.charge(1.25, day1);
        ledger.charge(0.75, day1 + 5_000);
        assert_eq!(ledger.day, 10);
        assert!((ledger.spent_today(day1) - 2.0).abs() < 1e-9);

        // On the next UTC day, spent_today is 0 and charge resets the total.
        assert_eq!(ledger.spent_today(day2), 0.0);
        ledger.charge(0.5, day2);
        assert_eq!(ledger.day, 11);
        assert!((ledger.spent_today(day2) - 0.5).abs() < 1e-9);
    }

    #[test]
    fn budget_check_handles_ok_warn_stop_and_day_rollover() {
        let day1 = 20 * MS_PER_DAY;
        let day2 = 21 * MS_PER_DAY;
        let mut ledger = Ledger::default();
        ledger.charge(3.0, day1);

        let warn_budget = Budget {
            daily_usd: 5.0,
            on_exceed: OnExceed::Warn,
        };
        assert_eq!(
            warn_budget.check(&ledger, day1),
            BudgetCheck::Ok { remaining_usd: 2.0 }
        );

        ledger.charge(2.0, day1);
        assert_eq!(
            warn_budget.check(&ledger, day1),
            BudgetCheck::Warn {
                spent_usd: 5.0,
                cap_usd: 5.0,
            }
        );

        let stop_budget = Budget {
            daily_usd: 5.0,
            on_exceed: OnExceed::Stop,
        };
        assert_eq!(
            stop_budget.check(&ledger, day1),
            BudgetCheck::Stop {
                spent_usd: 5.0,
                cap_usd: 5.0,
            }
        );

        // Next day resets available budget.
        assert_eq!(
            stop_budget.check(&ledger, day2),
            BudgetCheck::Ok { remaining_usd: 5.0 }
        );
    }

    #[test]
    fn ledger_load_missing_and_save_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "tierdrop-budget-test-{}-{}",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let path = dir.join("nested").join("ledger.json");

        assert_eq!(Ledger::load(&path).unwrap(), Ledger::default());

        let ledger = Ledger {
            day: 42,
            spent_usd: 1.75,
        };
        ledger.save(&path).unwrap();
        assert_eq!(Ledger::load(&path).unwrap(), ledger);

        // Clean up temporary directory.
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn on_exceed_serializes_as_snake_case() {
        assert_eq!(serde_json::to_string(&OnExceed::Warn).unwrap(), "\"warn\"");
        assert_eq!(serde_json::to_string(&OnExceed::Stop).unwrap(), "\"stop\"");
    }
}
