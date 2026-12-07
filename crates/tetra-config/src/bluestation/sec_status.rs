use std::collections::HashMap;

use serde::Deserialize;
use toml::Value;

/// Pre-coded status messages (`[status]`).
///
/// A radio sends a status with U-STATUS and gets no layer 3 answer in ETSI TS 100 392-2 (clause
/// 14.7.2: "Response expected: -"). The TETRA Interoperability Profile lets the network answer with
/// a status of its own: TCCA TTR 001-01 V7.0.0 clause 11.2 table 11 reserves FE00 "General status
/// acknowledgement", FE01 "General status negative acknowledgement" and the error codes FE02 to
/// FE08 for it, and clause 11.3 says when ("may"; an emergency request "shall" be acknowledged).
#[derive(Debug, Clone)]
pub struct CfgStatus {
    /// Answer a radio's status with a status acknowledgement (TTR 001-01 clause 11.3). Default
    /// true; `ack = false` for radios that show the answer as an incoming status.
    pub ack: bool,
}

impl Default for CfgStatus {
    fn default() -> Self {
        Self { ack: true }
    }
}

fn default_ack() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
pub struct CfgStatusDto {
    #[serde(default = "default_ack")]
    pub ack: bool,

    /// Captures any unrecognised key so parsing.rs can reject typos.
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}

impl Default for CfgStatusDto {
    fn default() -> Self {
        Self { ack: true, extra: HashMap::new() }
    }
}

pub fn apply_status_patch(dto: CfgStatusDto) -> CfgStatus {
    CfgStatus { ack: dto.ack }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ack_is_on_unless_switched_off() {
        assert!(CfgStatus::default().ack);
        let dto: CfgStatusDto = toml::from_str("").unwrap();
        assert!(apply_status_patch(dto).ack);
        let dto: CfgStatusDto = toml::from_str("ack = false").unwrap();
        assert!(dto.extra.is_empty());
        assert!(!apply_status_patch(dto).ack);
        let dto: CfgStatusDto = toml::from_str("acks = true").unwrap();
        assert_eq!(dto.extra.len(), 1, "a typo is kept for the parser to refuse");
    }
}
