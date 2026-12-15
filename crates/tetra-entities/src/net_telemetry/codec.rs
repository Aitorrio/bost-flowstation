//! Telemetry codec — bitcode-based binary serialization of [`TelemetryEvent`]s.

use crate::{net_telemetry::events::TelemetryEvent, network::transports::NetworkError};

// ---------------------------------------------------------------------------
// Codecs
// ---------------------------------------------------------------------------

/// Codec for telemetry events using bitcode for serialization.
#[derive(Default)]
pub struct TelemetryCodecBitcode;

impl TelemetryCodecBitcode {
    /// Encode a [`TelemetryEvent`] to bitcode bytes.
    pub fn encode(&self, event: &TelemetryEvent) -> Vec<u8> {
        bitcode::encode(event)
    }

    /// Decode bitcode bytes into a [`TelemetryEvent`].
    pub fn decode(&self, payload: &[u8]) -> Result<TelemetryEvent, NetworkError> {
        bitcode::decode(payload).map_err(|e| NetworkError::SerializationError(format!("telemetry decode: {}", e)))
    }
}

/// Codec for telemetry events using JSON for serialization.
#[derive(Default)]
pub struct TelemetryCodecJson;

impl TelemetryCodecJson {
    /// Encode a [`TelemetryEvent`] to JSON bytes.
    pub fn encode(&self, event: &TelemetryEvent) -> Vec<u8> {
        if let TelemetryEvent::MsRssi { issi, rssi_dbfs } = event {
            if let Some(reference) = crate::rssi_reference::reading(*rssi_dbfs) {
                return encode_referenced_rssi(*issi, *rssi_dbfs, reference);
            }
        }
        serde_json::to_vec(event).unwrap_or_default()
    }

    /// Decode JSON bytes into a [`TelemetryEvent`].
    pub fn decode(&self, payload: &[u8]) -> Result<TelemetryEvent, NetworkError> {
        serde_json::from_slice(payload).map_err(|e| NetworkError::SerializationError(format!("telemetry decode: {}", e)))
    }
}

/// Extend the externally tagged JSON event without changing the existing Rust event or bitcode.
fn encode_referenced_rssi(issi: u32, rssi_dbfs: f32, reference: crate::rssi_reference::ReferencedRssi) -> Vec<u8> {
    #[derive(serde::Serialize)]
    enum Event {
        MsRssi {
            issi: u32,
            rssi_dbfs: f32,
            #[serde(flatten)]
            reference: crate::rssi_reference::ReferencedRssi,
        },
    }
    serde_json::to_vec(&Event::MsRssi { issi, rssi_dbfs, reference }).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_reports_preserve_json_and_bitcode_wire_values() {
        let samples = [
            serde_json::json!({"RadioStateSnapshot":{"cell":0,"generation":2,"radios":[{
                "issi":1234567,"energy_saving_mode":1,"rssi_dbfs":-33.5,
                "last_uplink_age_ms":1500,"authenticated":null,"registration_encrypted":false
            }]}}),
            serde_json::json!({"CellControlSnapshot":{"cell":0,"generation":2,
                "mcch_slots":[{"carrier_num":1527,"ts":1}]
            }}),
            serde_json::json!({"CellControlSnapshot":{"cell":1,"generation":2,"mcch_slots":[]}}),
            serde_json::json!({"TelemetryLinkLatency":{"rtt_ms":null,"source":"station_websocket_ping_pong"}}),
            serde_json::json!({"SysResourceSnapshot":{"generation":2,"cpu_logical_cores":4,
                "cpu_busy_percent":null,"memory_total_bytes":8000000000u64,
                "memory_available_bytes":6000000000u64,
                "board_model":"Raspberry Pi 5 Model B Rev 1.0","memory_installed_bytes":8589934592u64
            }}),
        ];
        for expected in samples {
            let event: TelemetryEvent = serde_json::from_value(expected.clone()).unwrap();
            let json = TelemetryCodecJson.encode(&event);
            assert_eq!(serde_json::from_slice::<serde_json::Value>(&json).unwrap(), expected);
            let binary = TelemetryCodecBitcode.encode(&event);
            let restored = TelemetryCodecBitcode.decode(&binary).unwrap();
            assert_eq!(serde_json::to_value(restored).unwrap(), expected);
        }
    }

    #[test]
    fn default_registration_bitcode_bytes_unchanged() {
        let bytes = [0x00, 0x00, 0x87, 0xd6, 0x12, 0x00];
        let event = TelemetryCodecBitcode.decode(&bytes).unwrap();
        assert!(matches!(event, TelemetryEvent::MsRegistration { issi: 1234567 }));
        assert_eq!(TelemetryCodecBitcode.encode(&event), bytes);
    }

    #[test]
    fn test_roundtrip_bitcode_registration() {
        let codec = TelemetryCodecBitcode;
        let event = TelemetryEvent::MsRegistration { issi: 1234 };
        let bytes = codec.encode(&event);
        let decoded = codec.decode(&bytes).unwrap();
        let TelemetryEvent::MsRegistration { issi } = decoded else {
            panic!("expected Registration");
        };
        assert_eq!(issi, 1234);
    }

    #[test]
    fn test_json_rssi_unchanged_without_a_reference() {
        let event = TelemetryEvent::MsRssi { issi: 1234, rssi_dbfs: -35.0 };
        assert_eq!(TelemetryCodecJson.encode(&event), serde_json::to_vec(&event).unwrap());
    }

    #[test]
    fn test_referenced_rssi_preserves_raw_event_and_legacy_decode() {
        let reference = crate::rssi_reference::reading_from_offset(-35.0, -50.0).unwrap();
        let payload = encode_referenced_rssi(1234, -35.0, reference);
        let value: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        let rssi = &value["MsRssi"];
        assert_eq!(rssi["rssi_dbfs"], -35.0);
        assert_eq!(rssi["rssi_dbm"], -85.0);
        assert_eq!(rssi["rssi_dbm_mode"], "one-point-reference");
        assert_eq!(rssi["rssi_offset_db"], -50.0);
        assert!(matches!(TelemetryCodecJson.decode(&payload), Ok(TelemetryEvent::MsRssi { issi: 1234, rssi_dbfs }) if rssi_dbfs == -35.0));
    }

    #[test]
    fn test_roundtrip_json_registration() {
        let codec = TelemetryCodecJson;
        let event = TelemetryEvent::MsRegistration { issi: 1234 };
        let bytes = codec.encode(&event);
        let decoded = codec.decode(&bytes).unwrap();
        let TelemetryEvent::MsRegistration { issi } = decoded else {
            panic!("expected Registration");
        };
        assert_eq!(issi, 1234);
    }

    #[test]
    fn test_decode_invalid_bytes() {
        let codec = TelemetryCodecBitcode;
        assert!(codec.decode(&[0xFF, 0x00]).is_err());
    }
}
