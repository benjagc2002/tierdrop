//! Normalized events emitted by adapters while an agent runs.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    Started,
    Output(String),
    Usage {
        input_tokens: u64,
        output_tokens: u64,
        cost_usd: Option<f64>,
    },
    QuotaExhausted,
    Hang,
    Finished {
        exit_code: i32,
    },
    Error(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serde_roundtrip_all_variants() {
        let events = vec![
            Event::Started,
            Event::Output("hello".into()),
            Event::Usage {
                input_tokens: 10,
                output_tokens: 20,
                cost_usd: Some(0.01),
            },
            Event::Usage {
                input_tokens: 1,
                output_tokens: 2,
                cost_usd: None,
            },
            Event::QuotaExhausted,
            Event::Hang,
            Event::Finished { exit_code: 1 },
            Event::Error("boom".into()),
        ];
        for e in events {
            let json = serde_json::to_string(&e).unwrap();
            let back: Event = serde_json::from_str(&json).unwrap();
            assert_eq!(back, e, "json: {json}");
        }
    }

    #[test]
    fn json_shape_is_stable() {
        assert_eq!(
            serde_json::to_string(&Event::Started).unwrap(),
            "\"started\""
        );
        assert_eq!(
            serde_json::to_string(&Event::Finished { exit_code: 0 }).unwrap(),
            r#"{"finished":{"exit_code":0}}"#
        );
    }
}
