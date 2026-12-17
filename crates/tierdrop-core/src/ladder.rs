//! Provider priority ladder and runtime availability state.

use crate::Provider;
use std::collections::{HashMap, HashSet};
use std::fmt;

/// Ordered, deduplicated list of providers to try for a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ladder {
    rungs: Vec<Provider>,
}

/// Validation errors when constructing a [`Ladder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LadderError {
    Empty,
    Duplicate(Provider),
}

impl fmt::Display for LadderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LadderError::Empty => write!(f, "ladder must contain at least one provider"),
            LadderError::Duplicate(p) => write!(f, "duplicate provider '{p}' in ladder"),
        }
    }
}

impl std::error::Error for LadderError {}

impl Ladder {
    pub fn new(rungs: Vec<Provider>) -> Result<Self, LadderError> {
        if rungs.is_empty() {
            return Err(LadderError::Empty);
        }
        let mut seen = HashSet::with_capacity(rungs.len());
        for &p in &rungs {
            if !seen.insert(p) {
                return Err(LadderError::Duplicate(p));
            }
        }
        Ok(Self { rungs })
    }

    pub fn rungs(&self) -> &[Provider] {
        &self.rungs
    }

    /// First rung that `state` says is available at `now_ms`.
    pub fn pick(&self, state: &LadderState, now_ms: u64) -> Option<Provider> {
        self.rungs
            .iter()
            .copied()
            .find(|&p| state.is_available(p, now_ms))
    }
}

/// Mutable availability state shared across attempts and runs.
#[derive(Debug, Clone, Default)]
pub struct LadderState {
    exhausted: HashMap<Provider, Option<u64>>,
    broken: HashSet<Provider>,
}

impl LadderState {
    /// Unavailable until `resets_at` (ms); `None` = for the rest of this process.
    pub fn mark_exhausted(&mut self, p: Provider, resets_at: Option<u64>) {
        self.exhausted.insert(p, resets_at);
    }

    pub fn mark_broken(&mut self, p: Provider) {
        self.broken.insert(p);
    }

    /// True if `p` is neither broken nor currently exhausted at `now_ms`.
    pub fn is_available(&self, p: Provider, now_ms: u64) -> bool {
        if self.broken.contains(&p) {
            return false;
        }
        match self.exhausted.get(&p) {
            None => true,
            Some(None) => false,
            Some(Some(resets_at)) => now_ms >= *resets_at,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_empty_and_duplicates() {
        assert_eq!(Ladder::new(vec![]), Err(LadderError::Empty));
        assert_eq!(
            Ladder::new(vec![Provider::Claude, Provider::Codex, Provider::Claude]),
            Err(LadderError::Duplicate(Provider::Claude))
        );
        assert!(LadderError::Empty.to_string().contains("at least one"));
        assert!(LadderError::Duplicate(Provider::Codex)
            .to_string()
            .contains("codex"));
    }

    #[test]
    fn picks_first_available_and_respects_reset_and_broken() {
        let ladder = Ladder::new(vec![Provider::Opencode, Provider::Codex, Provider::Claude])
            .expect("valid ladder");
        assert_eq!(
            ladder.rungs(),
            &[Provider::Opencode, Provider::Codex, Provider::Claude]
        );

        let mut state = LadderState::default();
        assert_eq!(ladder.pick(&state, 1_000), Some(Provider::Opencode));

        // Exhaust Opencode until 5_000.
        state.mark_exhausted(Provider::Opencode, Some(5_000));
        assert!(!state.is_available(Provider::Opencode, 4_999));
        assert_eq!(ladder.pick(&state, 4_999), Some(Provider::Codex));
        // Once reset passes, Opencode is picked again.
        assert!(state.is_available(Provider::Opencode, 5_000));
        assert_eq!(ladder.pick(&state, 5_000), Some(Provider::Opencode));

        // Broken overrides even an expired exhaustion.
        state.mark_broken(Provider::Opencode);
        assert!(!state.is_available(Provider::Opencode, 10_000));
        assert_eq!(ladder.pick(&state, 10_000), Some(Provider::Codex));

        // Exhaust remaining rungs indefinitely.
        state.mark_exhausted(Provider::Codex, None);
        state.mark_exhausted(Provider::Claude, None);
        assert_eq!(ladder.pick(&state, u64::MAX), None);
    }
}
