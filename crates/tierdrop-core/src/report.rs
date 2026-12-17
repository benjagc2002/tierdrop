//! Pure aggregation and rendering of attempt telemetry into per-provider reports.

use crate::telemetry::AttemptLine;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::fmt::Write;

/// Aggregated statistics for a single provider across recorded attempts.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProviderStats {
    pub provider: String,
    pub attempts: usize,
    pub done: usize,
    pub failed: usize,
    pub quota: usize,
    pub hung: usize,
    pub success_rate: f64,
    pub p50_duration_ms: u64,
    pub p95_duration_ms: u64,
    pub p50_first_output_ms: Option<u64>,
    pub max_silence_ms: u64,
    pub cost_usd: f64,
    pub top_errors: Vec<(String, usize)>,
}

/// Overall summary report across recorded telemetry lines.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Report {
    pub runs: usize,
    pub tasks: usize,
    pub attempts: usize,
    pub fallbacks: usize,
    pub cost_usd: f64,
    pub providers: Vec<ProviderStats>,
}

/// Build a [`Report`] from telemetry lines.
///
/// `since_ms`: keep lines with `started_ms >= since_ms`.
/// `tasks` = distinct `(run_id, task)`; `fallbacks` = tasks that used more than one provider.
pub fn build(lines: &[AttemptLine], since_ms: Option<u64>) -> Report {
    let filtered: Vec<&AttemptLine> = lines
        .iter()
        .filter(|line| since_ms.is_none_or(|min| line.started_ms >= min))
        .collect();

    let mut run_ids: HashSet<&str> = HashSet::new();
    let mut task_providers: HashMap<(&str, usize), HashSet<&str>> = HashMap::new();
    let mut by_provider: HashMap<&str, Vec<&AttemptLine>> = HashMap::new();
    let mut total_cost = 0.0_f64;

    for line in &filtered {
        run_ids.insert(line.run_id.as_str());
        task_providers
            .entry((line.run_id.as_str(), line.task))
            .or_default()
            .insert(line.provider.as_str());
        by_provider
            .entry(line.provider.as_str())
            .or_default()
            .push(line);
        if let Some(cost) = line.cost_usd {
            if cost.is_finite() && cost > 0.0 {
                total_cost += cost;
            }
        }
    }

    let fallbacks = task_providers
        .values()
        .filter(|providers| providers.len() > 1)
        .count();

    let mut providers: Vec<ProviderStats> = by_provider
        .into_iter()
        .map(|(provider, items)| build_provider_stats(provider, &items))
        .collect();

    providers.sort_by(|a, b| {
        b.attempts
            .cmp(&a.attempts)
            .then_with(|| a.provider.cmp(&b.provider))
    });

    Report {
        runs: run_ids.len(),
        tasks: task_providers.len(),
        attempts: filtered.len(),
        fallbacks,
        cost_usd: total_cost,
        providers,
    }
}

fn build_provider_stats(provider: &str, items: &[&AttemptLine]) -> ProviderStats {
    let attempts = items.len();
    let mut done = 0usize;
    let mut failed = 0usize;
    let mut quota = 0usize;
    let mut hung = 0usize;
    let mut durations = Vec::with_capacity(attempts);
    let mut first_outputs = Vec::new();
    let mut max_silence_ms = 0u64;
    let mut cost_usd = 0.0_f64;
    let mut error_counts: HashMap<&str, usize> = HashMap::new();

    for item in items {
        match item.outcome.as_str() {
            "done" => done += 1,
            "failed" => failed += 1,
            "quota" => quota += 1,
            "hung" => hung += 1,
            _ => {}
        }
        durations.push(item.duration_ms);
        if let Some(first) = item.first_output_ms {
            first_outputs.push(first);
        }
        if item.max_silence_ms > max_silence_ms {
            max_silence_ms = item.max_silence_ms;
        }
        if let Some(cost) = item.cost_usd {
            if cost.is_finite() && cost > 0.0 {
                cost_usd += cost;
            }
        }
        if let Some(err) = item.error.as_deref() {
            if !err.is_empty() {
                *error_counts.entry(err).or_insert(0) += 1;
            }
        }
    }

    durations.sort_unstable();
    first_outputs.sort_unstable();

    let mut top_errors: Vec<(String, usize)> = error_counts
        .into_iter()
        .map(|(msg, count)| (msg.to_string(), count))
        .collect();
    top_errors.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    top_errors.truncate(3);

    ProviderStats {
        provider: provider.to_string(),
        attempts,
        done,
        failed,
        quota,
        hung,
        success_rate: if attempts > 0 {
            done as f64 / attempts as f64
        } else {
            0.0
        },
        p50_duration_ms: nearest_rank(&durations, 50),
        p95_duration_ms: nearest_rank(&durations, 95),
        p50_first_output_ms: if first_outputs.is_empty() {
            None
        } else {
            Some(nearest_rank(&first_outputs, 50))
        },
        max_silence_ms,
        cost_usd,
        top_errors,
    }
}

fn nearest_rank(sorted: &[u64], percentile: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = ((sorted.len() as u128) * (percentile as u128)).div_ceil(100) as usize;
    let idx = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[idx]
}

/// Human table (stdout). Durations as `"1.2s"` / `"3m04s"`; success as `"83%"`; cost `"-"` when 0.
pub fn render(r: &Report) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "runs: {}  tasks: {}  attempts: {}  fallbacks: {}  cost: {}",
        r.runs,
        r.tasks,
        r.attempts,
        r.fallbacks,
        format_cost(r.cost_usd),
    );
    if r.providers.is_empty() {
        return out;
    }
    out.push('\n');
    let _ = writeln!(
        out,
        "{:<12} {:>8} {:>5} {:>6} {:>5} {:>5} {:>7} {:>7} {:>7} {:>9} {:>7} {:>9}",
        "provider",
        "attempts",
        "done",
        "failed",
        "quota",
        "hung",
        "success",
        "p50",
        "p95",
        "first_out",
        "max_sil",
        "cost"
    );
    for p in &r.providers {
        let success = format!("{}%", (p.success_rate * 100.0).round() as u64);
        let p50 = format_duration(p.p50_duration_ms);
        let p95 = format_duration(p.p95_duration_ms);
        let first_out = p
            .p50_first_output_ms
            .map(format_duration)
            .unwrap_or_else(|| "-".to_string());
        let max_sil = format_duration(p.max_silence_ms);
        let cost = format_cost(p.cost_usd);
        let _ = writeln!(
            out,
            "{:<12} {:>8} {:>5} {:>6} {:>5} {:>5} {:>7} {:>7} {:>7} {:>9} {:>7} {:>9}",
            p.provider,
            p.attempts,
            p.done,
            p.failed,
            p.quota,
            p.hung,
            success,
            p50,
            p95,
            first_out,
            max_sil,
            cost
        );
    }

    let errors: Vec<(&str, &str, usize)> = r
        .providers
        .iter()
        .flat_map(|p| {
            p.top_errors
                .iter()
                .map(move |(msg, count)| (p.provider.as_str(), msg.as_str(), *count))
        })
        .collect();
    if !errors.is_empty() {
        out.push_str("\ntop errors:\n");
        for (provider, msg, count) in errors {
            let _ = writeln!(out, "  {provider} ({count}): {msg}");
        }
    }
    out
}

fn format_duration(ms: u64) -> String {
    let tenths = ms.saturating_add(50) / 100;
    if tenths < 600 {
        format!("{}.{}s", tenths / 10, tenths % 10)
    } else {
        let total_secs = ms.saturating_add(500) / 1_000;
        let mins = total_secs / 60;
        let secs = total_secs % 60;
        format!("{mins}m{secs:02}s")
    }
}

fn format_cost(cost: f64) -> String {
    if cost.is_finite() && cost > 0.0 {
        format!("${cost:.4}")
    } else {
        "-".to_string()
    }
}

/// Parse `"30m"`, `"12h"`, `"7d"` (and `"s"`) into milliseconds.
pub fn parse_since(s: &str) -> Option<u64> {
    let s = s.trim();
    let unit = s.chars().next_back()?;
    let num_str = &s[..s.len() - unit.len_utf8()];
    if num_str.is_empty() || !num_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: u64 = num_str.parse().ok()?;
    if n == 0 {
        return None;
    }
    let unit_ms: u64 = match unit {
        's' => 1_000,
        'm' => 60_000,
        'h' => 3_600_000,
        'd' => 86_400_000,
        _ => return None,
    };
    n.checked_mul(unit_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::too_many_arguments)]
    fn line(
        run_id: &str,
        task: usize,
        provider: &str,
        outcome: &str,
        error: Option<&str>,
        started_ms: u64,
        duration_ms: u64,
        first_output_ms: Option<u64>,
        max_silence_ms: u64,
        cost_usd: Option<f64>,
    ) -> AttemptLine {
        AttemptLine {
            v: 1,
            run_id: run_id.to_string(),
            task,
            provider: provider.to_string(),
            outcome: outcome.to_string(),
            error: error.map(str::to_string),
            started_ms,
            duration_ms,
            first_output_ms,
            max_silence_ms,
            tool_calls: 0,
            cost_usd,
        }
    }

    #[test]
    fn build_computes_percentiles_fallbacks_since_and_top_errors() {
        let lines = vec![
            // Old attempt filtered out by since_ms.
            line(
                "r0",
                1,
                "claude",
                "done",
                None,
                1_000,
                5_000,
                Some(500),
                500,
                Some(0.5),
            ),
            // Run 1, task 1: opencode quota -> codex done (fallback #1).
            line(
                "r1",
                1,
                "opencode",
                "quota",
                None,
                10_000,
                1_000,
                Some(100),
                900,
                None,
            ),
            line(
                "r1",
                1,
                "codex",
                "done",
                None,
                11_000,
                2_000,
                Some(200),
                500,
                Some(0.01),
            ),
            // Run 1, task 2: opencode failed twice (same provider -> NOT a fallback).
            line(
                "r1",
                2,
                "opencode",
                "failed",
                Some("beta err"),
                12_000,
                3_000,
                None,
                3_000,
                None,
            ),
            line(
                "r1",
                2,
                "opencode",
                "failed",
                Some("alpha err"),
                13_000,
                4_000,
                Some(300),
                1_500,
                None,
            ),
            // Run 2, task 1: opencode failed x2 + hung -> codex done (fallback #2).
            line(
                "r2",
                1,
                "opencode",
                "failed",
                Some("zebra err"),
                14_000,
                5_000,
                Some(400),
                2_000,
                None,
            ),
            line(
                "r2",
                1,
                "opencode",
                "failed",
                Some("alpha err"),
                15_000,
                6_000,
                Some(500),
                2_500,
                None,
            ),
            line(
                "r2",
                1,
                "opencode",
                "failed",
                Some("delta err"),
                16_000,
                7_000,
                None,
                7_000,
                None,
            ),
            line(
                "r2",
                1,
                "opencode",
                "hung",
                None,
                17_000,
                184_000,
                Some(600),
                183_400,
                None,
            ),
            line(
                "r2",
                1,
                "codex",
                "done",
                None,
                18_000,
                1_200,
                Some(150),
                300,
                Some(0.02),
            ),
        ];

        let report = build(&lines, Some(10_000));
        assert_eq!(report.runs, 2);
        assert_eq!(report.tasks, 3);
        assert_eq!(report.attempts, 9);
        assert_eq!(report.fallbacks, 2);
        assert!((report.cost_usd - 0.03).abs() < 1e-9);
        assert_eq!(report.providers.len(), 2);

        // Sorted by attempts desc: opencode (7) then codex (2).
        let oc = &report.providers[0];
        assert_eq!(oc.provider, "opencode");
        assert_eq!(oc.attempts, 7);
        assert_eq!(oc.done, 0);
        assert_eq!(oc.failed, 5);
        assert_eq!(oc.quota, 1);
        assert_eq!(oc.hung, 1);
        assert_eq!(oc.success_rate, 0.0);
        // Durations: [1000, 3000, 4000, 5000, 6000, 7000, 184000]
        // n=7 -> p50 rank=ceil(3.5)=4 -> idx 3 -> 5000; p95 rank=ceil(6.65)=7 -> idx 6 -> 184000
        assert_eq!(oc.p50_duration_ms, 5_000);
        assert_eq!(oc.p95_duration_ms, 184_000);
        // First outputs (5 non-None): [100, 300, 400, 500, 600] -> rank=ceil(2.5)=3 -> idx 2 -> 400
        assert_eq!(oc.p50_first_output_ms, Some(400));
        assert_eq!(oc.max_silence_ms, 183_400);
        assert_eq!(oc.cost_usd, 0.0);
        // top_errors: alpha err (2), then ties at 1 sorted asc: beta err, delta err (zebra dropped).
        assert_eq!(
            oc.top_errors,
            vec![
                ("alpha err".to_string(), 2),
                ("beta err".to_string(), 1),
                ("delta err".to_string(), 1),
            ]
        );

        let cx = &report.providers[1];
        assert_eq!(cx.provider, "codex");
        assert_eq!(cx.attempts, 2);
        assert_eq!(cx.done, 2);
        assert!((cx.success_rate - 1.0).abs() < 1e-9);
        // Durations: [1200, 2000] -> p50 idx 0 = 1200, p95 idx 1 = 2000
        assert_eq!(cx.p50_duration_ms, 1_200);
        assert_eq!(cx.p95_duration_ms, 2_000);
        assert_eq!(cx.p50_first_output_ms, Some(150));
        assert!((cx.cost_usd - 0.03).abs() < 1e-9);
    }

    #[test]
    fn build_sorts_tied_providers_alphabetically_and_handles_no_first_output() {
        let lines = vec![
            line(
                "r1", 1, "opencode", "failed", None, 100, 500, None, 500, None,
            ),
            line("r1", 2, "claude", "done", None, 200, 500, None, 500, None),
        ];
        let report = build(&lines, None);
        assert_eq!(report.providers[0].provider, "claude");
        assert_eq!(report.providers[1].provider, "opencode");
        assert_eq!(report.providers[0].p50_first_output_ms, None);
    }

    #[test]
    fn render_formats_durations_success_percent_cost_and_errors() {
        let report = Report {
            runs: 2,
            tasks: 6,
            attempts: 7,
            fallbacks: 1,
            cost_usd: 0.042,
            providers: vec![
                ProviderStats {
                    provider: "codex".into(),
                    attempts: 6,
                    done: 5,
                    failed: 1,
                    quota: 0,
                    hung: 0,
                    success_rate: 5.0 / 6.0,
                    p50_duration_ms: 1_200,
                    p95_duration_ms: 184_000,
                    p50_first_output_ms: Some(400),
                    max_silence_ms: 2_500,
                    cost_usd: 0.042,
                    top_errors: vec![("boom".into(), 1)],
                },
                ProviderStats {
                    provider: "opencode".into(),
                    attempts: 1,
                    done: 0,
                    failed: 0,
                    quota: 1,
                    hung: 0,
                    success_rate: 0.0,
                    p50_duration_ms: 500,
                    p95_duration_ms: 500,
                    p50_first_output_ms: None,
                    max_silence_ms: 500,
                    cost_usd: 0.0,
                    top_errors: vec![],
                },
            ],
        };
        let rendered = render(&report);
        assert!(rendered.contains("runs: 2"));
        assert!(rendered.contains("fallbacks: 1"));
        assert!(rendered.contains("codex"));
        assert!(rendered.contains("83%"));
        assert!(rendered.contains("1.2s"));
        assert!(rendered.contains("3m04s"));
        assert!(rendered.contains("$0.0420"));
        assert!(rendered.contains("opencode"));
        assert!(rendered.contains("0%"));
        assert!(rendered.contains(" -"));
        assert!(rendered.contains("codex (1): boom"));
    }

    #[test]
    fn parse_since_parses_valid_durations_and_rejects_invalid() {
        assert_eq!(parse_since("30m"), Some(30 * 60_000));
        assert_eq!(parse_since("12h"), Some(12 * 3_600_000));
        assert_eq!(parse_since("7d"), Some(7 * 86_400_000));
        assert_eq!(parse_since("15s"), Some(15_000));
        assert_eq!(parse_since(" 7d "), Some(7 * 86_400_000));

        assert_eq!(parse_since(""), None);
        assert_eq!(parse_since("0d"), None);
        assert_eq!(parse_since("-5m"), None);
        assert_eq!(parse_since("7"), None);
        assert_eq!(parse_since("7w"), None);
        assert_eq!(parse_since("abc"), None);
        assert_eq!(parse_since("7ñ"), None);
        assert_eq!(parse_since("99999999999999999999d"), None);
    }
}
