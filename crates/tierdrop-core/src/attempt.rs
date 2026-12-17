//! One-attempt subprocess supervisor: pipe readers, watchdog, and process-group teardown.

use crate::adapters;
use crate::watchdog::{Verdict, Watchdog, WatchdogConfig};
use crate::{Adapter, Event};
use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

const POLL_INTERVAL: Duration = Duration::from_millis(200);
const STDERR_TAIL_LINES: usize = 50;

/// Result of supervising a single provider process.
#[derive(Debug, Clone, PartialEq)]
pub struct AttemptOutcome {
    pub verdict: Verdict,
    pub events: Vec<Event>,
    pub cost_usd: f64,
}

enum Line {
    Out(String),
    Err(String),
    Eof,
}

/// Spawn and supervise one provider command until a terminal verdict or exit.
pub fn run_attempt(
    adapter: &mut dyn Adapter,
    mut cmd: Command,
    cfg: &WatchdogConfig,
    on_event: &mut dyn FnMut(&Event),
) -> io::Result<AttemptOutcome> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = cmd.spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("child stdout was not piped"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("child stderr was not piped"))?;

    let (tx, rx) = mpsc::channel();
    spawn_reader(stdout, tx.clone(), Line::Out);
    spawn_reader(stderr, tx, Line::Err);

    let started_ms = adapters::now_ms();
    let mut watchdog = Watchdog::new(*cfg, started_ms);
    let mut events = Vec::new();
    let mut stderr_tail: VecDeque<String> = VecDeque::with_capacity(STDERR_TAIL_LINES);
    let mut verdict: Option<Verdict> = None;
    let mut eof_count = 0usize;
    let mut exited: Option<std::process::ExitStatus> = None;

    while eof_count < 2 {
        match rx.recv_timeout(POLL_INTERVAL) {
            Ok(Line::Out(line)) => {
                let now = adapters::now_ms();
                let parsed = adapter.parse(&line);
                ingest_events(
                    parsed,
                    now,
                    &mut watchdog,
                    &mut events,
                    on_event,
                    &mut verdict,
                );
            }
            Ok(Line::Err(line)) => {
                if stderr_tail.len() == STDERR_TAIL_LINES {
                    stderr_tail.pop_front();
                }
                stderr_tail.push_back(line.clone());
                let now = adapters::now_ms();
                let parsed = adapter.parse_stderr(&line);
                ingest_events(
                    parsed,
                    now,
                    &mut watchdog,
                    &mut events,
                    on_event,
                    &mut verdict,
                );
            }
            Ok(Line::Eof) => {
                eof_count += 1;
            }
            Err(RecvTimeoutError::Timeout) => {
                // The CLI itself exited but a grandchild still holds a pipe open:
                // nothing more will come from the CLI, so stop draining now instead
                // of waiting the full silence timeout.
                if let Ok(Some(status)) = child.try_wait() {
                    signal_process_group(&child);
                    exited = Some(status);
                    break;
                }
                let now = adapters::now_ms();
                if let Some(Verdict::Hung) = watchdog.tick(now) {
                    if let Some(done_or_failed) = verdict {
                        // A Done/Failed verdict was already observed, but the child never closed
                        // its pipes; kill the process group so we do not hang while draining.
                        kill_process_group(&mut child);
                        let cost_usd = compute_cost(&events);
                        return Ok(AttemptOutcome {
                            verdict: done_or_failed,
                            events,
                            cost_usd,
                        });
                    }
                    events.push(Event::Hang);
                    if let Some(ev) = events.last() {
                        on_event(ev);
                    }
                    verdict = Some(Verdict::Hung);
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }

        if matches!(verdict, Some(Verdict::Quota { .. } | Verdict::Hung)) {
            kill_process_group(&mut child);
            let cost_usd = compute_cost(&events);
            return Ok(AttemptOutcome {
                verdict: verdict.expect("matched Some"),
                events,
                cost_usd,
            });
        }
    }

    let status = match exited {
        Some(s) => s,
        None => child.wait()?,
    };
    let verdict = match verdict {
        Some(v) => v,
        None => {
            let now = adapters::now_ms();
            let tail = stderr_tail.make_contiguous().join("\n");
            let exit_events = adapter.on_exit(status.code(), &tail);
            let mut exit_verdict = None;
            ingest_events(
                exit_events,
                now,
                &mut watchdog,
                &mut events,
                on_event,
                &mut exit_verdict,
            );
            exit_verdict.unwrap_or_else(|| Verdict::Failed {
                error: Some("exited without a result".to_string()),
                duration_ms: now.saturating_sub(started_ms),
            })
        }
    };

    let cost_usd = compute_cost(&events);
    Ok(AttemptOutcome {
        verdict,
        events,
        cost_usd,
    })
}

fn spawn_reader<R: Read + Send + 'static>(
    reader: R,
    tx: mpsc::Sender<Line>,
    wrap: fn(String) -> Line,
) {
    std::thread::spawn(move || {
        let mut buf_reader = BufReader::new(reader);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match buf_reader.read_until(b'\n', &mut buf) {
                Ok(0) => break,
                Ok(_) => {
                    while matches!(buf.last(), Some(b'\n' | b'\r')) {
                        buf.pop();
                    }
                    let line = String::from_utf8_lossy(&buf).into_owned();
                    if tx.send(wrap(line)).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = tx.send(Line::Eof);
    });
}

fn ingest_events(
    parsed: Vec<Event>,
    now_ms: u64,
    watchdog: &mut Watchdog,
    events: &mut Vec<Event>,
    on_event: &mut dyn FnMut(&Event),
    verdict: &mut Option<Verdict>,
) {
    for ev in parsed {
        events.push(ev);
        let pushed = events.last().expect("just pushed");
        on_event(pushed);
        if let Some(v) = watchdog.observe(pushed, now_ms) {
            if verdict.is_none() {
                *verdict = Some(v);
            }
        }
    }
}

fn kill_process_group(child: &mut Child) {
    signal_process_group(child);
    #[cfg(not(unix))]
    {
        let _ = child.kill();
    }
    let _ = child.wait();
}

/// SIGKILL the child's whole process group (unix). Does not reap the child.
fn signal_process_group(child: &Child) {
    #[cfg(unix)]
    {
        let pgid = child.id() as libc::pid_t;
        if pgid > 0 {
            // SAFETY: The child was spawned in its own process group (`process_group(0)`),
            // so `-pgid` targets only that group. If the leader was already reaped, the
            // group id stays reserved while any member (an orphaned grandchild) is alive.
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }
    #[cfg(not(unix))]
    let _ = child;
}

fn compute_cost(events: &[Event]) -> f64 {
    if let Some(cost) = events.iter().rev().find_map(|e| match e {
        Event::TurnEnd {
            cost_usd: Some(c), ..
        } => Some(*c),
        _ => None,
    }) {
        return cost;
    }
    events
        .iter()
        .filter_map(|e| match e {
            Event::Usage {
                cost_usd: Some(c), ..
            } => Some(*c),
            _ => None,
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Handoff, Probe, Provider, Task};

    struct SilentAdapter;

    impl Adapter for SilentAdapter {
        fn provider(&self) -> Provider {
            Provider::Claude
        }
        fn probe(&self) -> Probe {
            Probe::default()
        }
        fn command(&self, _task: &Task, _resume: Option<&Handoff>) -> Command {
            Command::new("true")
        }
        fn parse(&mut self, _line: &str) -> Vec<Event> {
            Vec::new()
        }
        fn on_exit(&mut self, _code: Option<i32>, _stderr: &str) -> Vec<Event> {
            Vec::new()
        }
    }

    #[test]
    fn compute_cost_prefers_last_turn_end_otherwise_sums_usage() {
        let usage_only = vec![
            Event::Usage {
                input_tokens: 10,
                output_tokens: 5,
                cost_usd: Some(0.01),
            },
            Event::Usage {
                input_tokens: 20,
                output_tokens: 10,
                cost_usd: Some(0.025),
            },
            Event::TurnEnd {
                ok: true,
                error: None,
                duration_ms: None,
                cost_usd: None,
            },
        ];
        assert!((compute_cost(&usage_only) - 0.035).abs() < 1e-9);

        let with_turn_end = vec![
            Event::Usage {
                input_tokens: 10,
                output_tokens: 5,
                cost_usd: Some(0.01),
            },
            Event::TurnEnd {
                ok: true,
                error: None,
                duration_ms: None,
                cost_usd: Some(0.05),
            },
            Event::TurnEnd {
                ok: true,
                error: None,
                duration_ms: None,
                cost_usd: Some(0.09),
            },
        ];
        assert!((compute_cost(&with_turn_end) - 0.09).abs() < 1e-9);

        assert_eq!(compute_cost(&[]), 0.0);
    }

    #[test]
    fn exit_without_verdict_becomes_failed_result() {
        let mut adapter = SilentAdapter;
        let cmd = Command::new("true");
        let outcome = run_attempt(&mut adapter, cmd, &WatchdogConfig::default(), &mut |_| {})
            .expect("spawn true");
        assert!(matches!(
            outcome.verdict,
            Verdict::Failed {
                error: Some(ref msg),
                ..
            } if msg == "exited without a result"
        ));
        assert_eq!(outcome.cost_usd, 0.0);
    }

    struct StderrQuotaAdapter;

    impl Adapter for StderrQuotaAdapter {
        fn provider(&self) -> Provider {
            Provider::Opencode
        }
        fn probe(&self) -> Probe {
            Probe::default()
        }
        fn command(&self, _task: &Task, _resume: Option<&Handoff>) -> Command {
            Command::new("sh")
        }
        fn parse(&mut self, _line: &str) -> Vec<Event> {
            Vec::new()
        }
        fn parse_stderr(&mut self, line: &str) -> Vec<Event> {
            if line.contains("quota") {
                vec![Event::QuotaExhausted {
                    resets_at: Some(9_999),
                }]
            } else {
                Vec::new()
            }
        }
        fn on_exit(&mut self, _code: Option<i32>, _stderr: &str) -> Vec<Event> {
            Vec::new()
        }
    }

    #[test]
    fn live_stderr_quota_kills_hanging_process_immediately() {
        let mut adapter = StderrQuotaAdapter;
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo 'quota reached' >&2; sleep 60"]);
        let start = std::time::Instant::now();
        let outcome = run_attempt(&mut adapter, cmd, &WatchdogConfig::default(), &mut |_| {})
            .expect("spawn sh");
        assert!(start.elapsed() < Duration::from_secs(5));
        assert_eq!(
            outcome.verdict,
            Verdict::Quota {
                resets_at: Some(9_999)
            }
        );
    }

    struct CaptureTailAdapter {
        tail: Option<String>,
    }

    impl Adapter for CaptureTailAdapter {
        fn provider(&self) -> Provider {
            Provider::Claude
        }
        fn probe(&self) -> Probe {
            Probe::default()
        }
        fn command(&self, _task: &Task, _resume: Option<&Handoff>) -> Command {
            Command::new("sh")
        }
        fn parse(&mut self, _line: &str) -> Vec<Event> {
            Vec::new()
        }
        fn on_exit(&mut self, code: Option<i32>, stderr: &str) -> Vec<Event> {
            self.tail = Some(stderr.to_string());
            adapters::close_on_exit(false, code, stderr)
        }
    }

    #[test]
    fn stderr_tail_keeps_last_50_lines() {
        let mut adapter = CaptureTailAdapter { tail: None };
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "i=1; while [ $i -le 60 ]; do echo \"line-$i\" >&2; i=$((i+1)); done; exit 1",
        ]);
        let outcome = run_attempt(&mut adapter, cmd, &WatchdogConfig::default(), &mut |_| {})
            .expect("spawn sh");
        assert!(matches!(outcome.verdict, Verdict::Failed { .. }));
        let tail = adapter.tail.expect("on_exit called");
        let lines: Vec<&str> = tail.lines().collect();
        assert_eq!(lines.len(), 50);
        assert_eq!(lines.first().copied(), Some("line-11"));
        assert_eq!(lines.last().copied(), Some("line-60"));
    }
}
