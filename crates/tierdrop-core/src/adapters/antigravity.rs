//! Adapter for the `Antigravity` CLI. PLACEHOLDER: replaced by the real adapter (step 2).

use crate::{Adapter, Event, Handoff, Probe, Provider, Task};
use std::process::Command;

#[derive(Debug, Default)]
pub struct AntigravityAdapter {
    turn_ended: bool,
}

impl Adapter for AntigravityAdapter {
    fn provider(&self) -> Provider {
        Provider::Antigravity
    }
    fn probe(&self) -> Probe {
        Probe::default()
    }
    fn command(&self, task: &Task, _resume: Option<&Handoff>) -> Command {
        let mut c = Command::new(Provider::Antigravity.binary());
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
