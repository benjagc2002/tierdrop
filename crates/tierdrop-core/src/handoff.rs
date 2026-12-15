//! Context passed to the next provider when a task falls back.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Summary of work already done, so the next provider can resume.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Handoff {
    pub summary: String,
    pub files_touched: Vec<PathBuf>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serde_roundtrip() {
        let h = Handoff {
            summary: "did half".into(),
            files_touched: vec![PathBuf::from("src/main.rs")],
        };
        let json = serde_json::to_string(&h).unwrap();
        assert_eq!(serde_json::from_str::<Handoff>(&json).unwrap(), h);
    }
}
