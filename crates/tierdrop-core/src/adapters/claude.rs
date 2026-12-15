//! Adapter for the `Claude` CLI. PLACEHOLDER: replaced by the real adapter (step 2).

use crate::{Adapter, Event, Handoff, Probe, Provider, Task};
use std::process::Command;

#[derive(Debug, Default)]
pub struct ClaudeAdapter {
    turn_ended: bool,
}

impl Adapter for ClaudeAdapter {
    fn provider(&self) -> Provider {
        Provider::Claude
    }
    fn probe(&self) -> Probe {
        Probe::default()
    }
    fn command(&self, task: &Task, _resume: Option<&Handoff>) -> Command {
        let mut c = Command::new(Provider::Claude.binary());
        c.current_dir(&task.cwd);
        c
    }
    fn parse(&mut self, _line: &str) -> Vec<Event> {
        Vec::new()
    }
    fn on_exit(&mut self, code: Option<i32>, stderr: &str) -> Vec<Event> {
        let ended = self.turn_ended;
        self.turn_ended = true;
        crate::adapters::close_on_exit(ended, code, stderr)
    }
}
