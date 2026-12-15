//! The contract every agent CLI adapter implements.

use crate::{Event, Handoff, Provider, Task};
use std::process::Command;

/// Result of checking whether a provider's CLI is usable.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Probe {
    pub installed: bool,
    pub version: Option<String>,
}

pub trait Adapter {
    fn provider(&self) -> Provider;

    /// Check installation (used by `doctor`). Must not touch the network.
    fn probe(&self) -> Probe;

    /// Build the command that runs `task`, optionally resuming from a handoff.
    fn command(&self, task: &Task, resume: Option<&Handoff>) -> Command;

    /// Turn one line of stdout into zero or more events.
    /// Rule: anything not understood is ignored, never a panic.
    fn parse(&mut self, line: &str) -> Vec<Event>;

    /// One stderr line while the process is still running. Most CLIs say nothing
    /// useful there; some (OpenCode with `--print-logs`) only report quota there,
    /// while the process stays alive and silent.
    fn parse_stderr(&mut self, _line: &str) -> Vec<Event> {
        Vec::new()
    }

    /// The process exited. Close the turn if the CLI did not, using the exit code
    /// and the stderr tail. See [`crate::adapters::close_on_exit`].
    fn on_exit(&mut self, code: Option<i32>, stderr: &str) -> Vec<Event>;
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo;

    impl Adapter for Echo {
        fn provider(&self) -> Provider {
            Provider::Claude
        }
        fn probe(&self) -> Probe {
            Probe {
                installed: true,
                version: Some("1.0".into()),
            }
        }
        fn command(&self, task: &Task, _resume: Option<&Handoff>) -> Command {
            let mut c = Command::new("echo");
            c.arg(&task.prompt).current_dir(&task.cwd);
            c
        }
        fn parse(&mut self, line: &str) -> Vec<Event> {
            vec![Event::Message(line.to_string())]
        }
        fn on_exit(&mut self, code: Option<i32>, stderr: &str) -> Vec<Event> {
            crate::adapters::close_on_exit(false, code, stderr)
        }
    }

    #[test]
    fn trait_is_object_safe_and_usable() {
        let mut a: Box<dyn Adapter> = Box::new(Echo);
        assert_eq!(a.provider(), Provider::Claude);
        assert!(a.probe().installed);
        let cmd = a.command(&Task::new("hi", "."), None);
        assert_eq!(cmd.get_program(), "echo");
        assert_eq!(a.parse("x"), vec![Event::Message("x".into())]);
        assert!(a.parse_stderr("noise").is_empty());
    }
}
