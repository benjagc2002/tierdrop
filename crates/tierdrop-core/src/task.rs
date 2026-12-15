//! A unit of work handed to an agent.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// A task to run through one or more providers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Task {
    pub prompt: String,
    pub cwd: PathBuf,
    /// Optional spending cap in USD for this task.
    pub budget_usd: Option<f64>,
}

impl Task {
    pub fn new(prompt: impl Into<String>, cwd: impl Into<PathBuf>) -> Self {
        Task {
            prompt: prompt.into(),
            cwd: cwd.into(),
            budget_usd: None,
        }
    }

    pub fn with_budget(mut self, budget_usd: f64) -> Self {
        self.budget_usd = Some(budget_usd);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builder_sets_budget() {
        let t = Task::new("fix bug", "/tmp/x").with_budget(1.5);
        assert_eq!(t.prompt, "fix bug");
        assert_eq!(t.cwd, PathBuf::from("/tmp/x"));
        assert_eq!(t.budget_usd, Some(1.5));
    }
}
