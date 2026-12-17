//! Append-only NDJSON telemetry log for provider attempts.

use crate::fallback::AttemptRecord;
use crate::watchdog::Verdict;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;

/// Current schema version written to [`AttemptLine::v`].
pub const SCHEMA_VERSION: u32 = 1;

const MAX_ERROR_CHARS: usize = 200;

/// One NDJSON record describing a single provider attempt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttemptLine {
    pub v: u32,
    pub run_id: String,
    pub task: usize,
    pub provider: String,
    pub outcome: String,
    pub error: Option<String>,
    pub started_ms: u64,
    pub duration_ms: u64,
    pub first_output_ms: Option<u64>,
    pub max_silence_ms: u64,
    pub tool_calls: u32,
    pub cost_usd: Option<f64>,
}

impl AttemptLine {
    /// Convert an [`AttemptRecord`] into a serializable telemetry line.
    pub fn from_record(run_id: &str, task: usize, r: &AttemptRecord) -> Self {
        let (outcome, error) = match &r.verdict {
            Verdict::Done => ("done", None),
            Verdict::Failed { error, .. } => ("failed", first_line_truncated(error.as_deref())),
            Verdict::Quota { .. } => ("quota", None),
            Verdict::Hung => ("hung", None),
        };
        let cost_usd = if r.cost_usd.is_finite() && r.cost_usd > 0.0 {
            Some(r.cost_usd)
        } else {
            None
        };
        Self {
            v: SCHEMA_VERSION,
            run_id: run_id.to_string(),
            task,
            provider: r.provider.name().to_string(),
            outcome: outcome.to_string(),
            error,
            started_ms: r.started_ms,
            duration_ms: r.duration_ms,
            first_output_ms: r.first_output_ms,
            max_silence_ms: r.max_silence_ms,
            tool_calls: r.tool_calls,
            cost_usd,
        }
    }
}

fn first_line_truncated(error: Option<&str>) -> Option<String> {
    let first = error.and_then(|text| text.lines().map(str::trim).find(|l| !l.is_empty()))?;
    Some(clip_chars(first, MAX_ERROR_CHARS))
}

fn clip_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut out: String = s.chars().take(max - 1).collect();
    out.push('…');
    out
}

/// Append lines (one JSON object per line). Creates parent dirs. Opened with append mode;
/// one `write_all` per line so concurrent tierdrop processes do not interleave.
pub fn append(path: &Path, lines: &[AttemptLine]) -> io::Result<()> {
    if lines.is_empty() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    for line in lines {
        let mut encoded = serde_json::to_string(line)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        encoded.push('\n');
        file.write_all(encoded.as_bytes())?;
    }
    Ok(())
}

/// Read every line; malformed lines are skipped (counted in the return value).
pub fn read_all(path: &Path) -> io::Result<(Vec<AttemptLine>, usize)> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut out = Vec::new();
    let mut malformed = 0usize;
    for raw in reader.lines() {
        let line = raw?;
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<AttemptLine>(&line) {
            Ok(parsed) => out.push(parsed),
            Err(_) => malformed += 1,
        }
    }
    Ok((out, malformed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Provider;
    use tempfile::TempDir;

    fn sample_record(provider: Provider, verdict: Verdict, cost_usd: f64) -> AttemptRecord {
        AttemptRecord {
            provider,
            verdict,
            cost_usd,
            started_ms: 1_700_000_000_000,
            duration_ms: 1_250,
            first_output_ms: Some(120),
            max_silence_ms: 400,
            tool_calls: 3,
        }
    }

    #[test]
    fn from_record_maps_outcomes_cost_and_error_truncation() {
        let done = AttemptLine::from_record(
            "100-42",
            1,
            &sample_record(Provider::Codex, Verdict::Done, 0.015),
        );
        assert_eq!(done.v, 1);
        assert_eq!(done.run_id, "100-42");
        assert_eq!(done.task, 1);
        assert_eq!(done.provider, "codex");
        assert_eq!(done.outcome, "done");
        assert_eq!(done.error, None);
        assert_eq!(done.started_ms, 1_700_000_000_000);
        assert_eq!(done.duration_ms, 1_250);
        assert_eq!(done.first_output_ms, Some(120));
        assert_eq!(done.max_silence_ms, 400);
        assert_eq!(done.tool_calls, 3);
        assert_eq!(done.cost_usd, Some(0.015));

        let quota = AttemptLine::from_record(
            "100-42",
            2,
            &sample_record(
                Provider::Opencode,
                Verdict::Quota { resets_at: Some(1) },
                0.0,
            ),
        );
        assert_eq!(quota.outcome, "quota");
        assert_eq!(quota.error, None);
        assert_eq!(quota.cost_usd, None);

        let hung = AttemptLine::from_record(
            "100-42",
            3,
            &sample_record(Provider::Claude, Verdict::Hung, -0.0),
        );
        assert_eq!(hung.outcome, "hung");
        assert_eq!(hung.error, None);
        assert_eq!(hung.cost_usd, None);

        let long_first = format!("  \n  {}\nsecond line ignored", "é".repeat(250));
        let failed = AttemptLine::from_record(
            "100-42",
            4,
            &sample_record(
                Provider::Antigravity,
                Verdict::Failed {
                    error: Some(long_first),
                    duration_ms: 50,
                },
                f64::NAN,
            ),
        );
        assert_eq!(failed.provider, "antigravity");
        assert_eq!(failed.outcome, "failed");
        assert_eq!(failed.cost_usd, None);
        let err = failed.error.expect("truncated error");
        assert_eq!(err.chars().count(), 200);
        assert!(err.ends_with('…'));
        assert!(!err.contains("second line"));

        let blank_err = AttemptLine::from_record(
            "100-42",
            5,
            &sample_record(
                Provider::Claude,
                Verdict::Failed {
                    error: Some("   \n\t ".into()),
                    duration_ms: 10,
                },
                0.0,
            ),
        );
        assert_eq!(blank_err.error, None);
    }

    #[test]
    fn append_and_read_all_roundtrip_and_skip_malformed_lines() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("nested").join("attempts.ndjson");

        let l1 = AttemptLine::from_record(
            "1-10",
            1,
            &sample_record(Provider::Opencode, Verdict::Quota { resets_at: None }, 0.0),
        );
        let l2 = AttemptLine::from_record(
            "1-10",
            1,
            &sample_record(Provider::Codex, Verdict::Done, 0.002),
        );

        append(&path, std::slice::from_ref(&l1)).unwrap();
        // Inject a malformed line and a blank line between appends.
        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(f, "{{not valid json").unwrap();
            writeln!(f).unwrap();
            writeln!(f, r#"{{"v":1,"incomplete":true}}"#).unwrap();
        }
        append(&path, std::slice::from_ref(&l2)).unwrap();

        let (lines, malformed) = read_all(&path).unwrap();
        assert_eq!(malformed, 2);
        assert_eq!(lines, vec![l1, l2]);
    }
}
