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

    /// Turn one line of CLI output into zero or more events.
    fn parse(&mut self, line: &str) -> Vec<Event>;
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
            vec![Event::Output(line.to_string())]
        }
    }

    #[test]
    fn trait_is_object_safe_and_usable() {
        let mut a: Box<dyn Adapter> = Box::new(Echo);
        assert_eq!(a.provider(), Provider::Claude);
        assert!(a.probe().installed);
        let cmd = a.command(&Task::new("hi", "."), None);
        assert_eq!(cmd.get_program(), "echo");
        assert_eq!(a.parse("x"), vec![Event::Output("x".into())]);
    }
}
