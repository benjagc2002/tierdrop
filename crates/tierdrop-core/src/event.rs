//! Normalized events emitted by adapters while an agent runs.
//!
//! Adapters *translate*, they do not *decide*: "this provider is out of quota"
//! is an event; "so switch to the next one" is the ladder's job.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    /// The CLI reported its session (used to resume) and the model actually serving it.
    Session {
        session_id: String,
        model: Option<String>,
    },
    /// Streaming assistant text.
    TextDelta(String),
    /// A complete assistant message.
    Message(String),
    ToolStart {
        id: String,
        name: String,
        /// Raw detail: the command, the path, the JSON arguments.
        detail: Option<String>,
    },
    ToolEnd {
        id: String,
        ok: bool,
        output: Option<String>,
    },
    Usage {
        input_tokens: u64,
        output_tokens: u64,
        cost_usd: Option<f64>,
    },
    /// Out of quota / rate limited. `resets_at` is Unix milliseconds when known.
    QuotaExhausted { resets_at: Option<u64> },
    /// The turn closed, either because the CLI said so or because the process exited.
    TurnEnd {
        ok: bool,
        error: Option<String>,
        duration_ms: Option<u64>,
        cost_usd: Option<f64>,
    },
    /// Emitted by the watchdog, never by adapters.
    Hang,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serde_roundtrip_all_variants() {
        let events = vec![
            Event::Session {
                session_id: "s1".into(),
                model: Some("m".into()),
            },
            Event::TextDelta("he".into()),
            Event::Message("hello".into()),
            Event::ToolStart {
                id: "t1".into(),
                name: "bash".into(),
                detail: Some("ls".into()),
            },
            Event::ToolEnd {
                id: "t1".into(),
                ok: true,
                output: None,
            },
            Event::Usage {
                input_tokens: 10,
                output_tokens: 20,
                cost_usd: Some(0.01),
            },
            Event::QuotaExhausted { resets_at: None },
            Event::TurnEnd {
                ok: false,
                error: Some("boom".into()),
                duration_ms: Some(5),
                cost_usd: None,
            },
            Event::Hang,
        ];
        for e in events {
            let json = serde_json::to_string(&e).unwrap();
            let back: Event = serde_json::from_str(&json).unwrap();
            assert_eq!(back, e, "json: {json}");
        }
    }

    #[test]
    fn json_shape_is_stable() {
        assert_eq!(serde_json::to_string(&Event::Hang).unwrap(), "\"hang\"");
        assert_eq!(
            serde_json::to_string(&Event::QuotaExhausted { resets_at: None }).unwrap(),
            r#"{"quota_exhausted":{"resets_at":null}}"#
        );
    }
}
