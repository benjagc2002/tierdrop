//! Shared fake CLI adapter for integration tests.

use std::path::PathBuf;
use std::process::Command;
use tierdrop_core::adapters;
use tierdrop_core::{Adapter, Event, Handoff, Probe, Provider, Task};

pub struct FakeAdapter {
    provider: Provider,
    choose_script: Box<dyn Fn(&Task) -> String + Send + Sync>,
    saw_turn_end: bool,
}

impl FakeAdapter {
    pub fn new(provider: Provider, script_name: &str) -> Self {
        let name = script_name.to_string();
        Self {
            provider,
            choose_script: Box::new(move |_| name.clone()),
            saw_turn_end: false,
        }
    }

    #[allow(dead_code)]
    pub fn with_selector<F>(provider: Provider, choose_script: F) -> Self
    where
        F: Fn(&Task) -> String + Send + Sync + 'static,
    {
        Self {
            provider,
            choose_script: Box::new(choose_script),
            saw_turn_end: false,
        }
    }

    fn script_path(&self, task: &Task) -> PathBuf {
        let script_name = (self.choose_script)(task);
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fake-clis")
            .join(script_name)
    }
}

impl Adapter for FakeAdapter {
    fn provider(&self) -> Provider {
        self.provider
    }

    fn probe(&self) -> Probe {
        Probe {
            installed: true,
            version: Some("fake-1".into()),
        }
    }

    fn command(&self, task: &Task, _resume: Option<&Handoff>) -> Command {
        let mut cmd = Command::new("sh");
        cmd.arg(self.script_path(task)).current_dir(&task.cwd);
        cmd
    }

    fn parse(&mut self, line: &str) -> Vec<Event> {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            return Vec::new();
        };
        match v.get("type").and_then(|t| t.as_str()) {
            Some("start") => {
                let session_id = v
                    .get("session")
                    .and_then(|s| s.as_str())
                    .unwrap_or_default()
                    .to_string();
                vec![Event::Session {
                    session_id,
                    model: None,
                }]
            }
            Some("message") => {
                let text = v
                    .get("text")
                    .and_then(|t| t.as_str())
                    .unwrap_or_default()
                    .to_string();
                vec![Event::Message(text)]
            }
            Some("usage") => vec![Event::Usage {
                input_tokens: v.get("input_tokens").and_then(|n| n.as_u64()).unwrap_or(0),
                output_tokens: v.get("output_tokens").and_then(|n| n.as_u64()).unwrap_or(0),
                cost_usd: v.get("cost_usd").and_then(|c| c.as_f64()),
            }],
            Some("result") => {
                self.saw_turn_end = true;
                let ok = v.get("status").and_then(|s| s.as_str()) == Some("success");
                let error = if ok {
                    None
                } else {
                    v.get("error")
                        .and_then(|e| e.as_str())
                        .map(str::to_string)
                        .or_else(|| Some("fake result failed".to_string()))
                };
                vec![Event::TurnEnd {
                    ok,
                    error,
                    duration_ms: None,
                    cost_usd: None,
                }]
            }
            _ => Vec::new(),
        }
    }

    fn on_exit(&mut self, code: Option<i32>, stderr: &str) -> Vec<Event> {
        adapters::close_on_exit(self.saw_turn_end, code, stderr)
    }
}
