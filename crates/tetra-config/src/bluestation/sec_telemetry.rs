use std::collections::HashMap;

use serde::Deserialize;
use toml::Value;

use super::config::{SecretField, StackConfig, StackMode};

const HAMTETRA_HOST: &str = "core.hamtetra.pt";

/// Telemetry endpoint configuration
#[derive(Debug, Clone)]
pub struct CfgTelemetry {
    /// Telemetry server hostname or IP
    pub host: String,
    /// Telemetry server port
    pub port: u16,
    /// Use TLS (wss://)
    pub use_tls: bool,
    /// Optional path to a DER-encoded CA certificate for self-signed TLS
    pub ca_cert: Option<String>,
    /// Optional (username, password) for HTTP Basic authentication
    pub credentials: Option<(String, SecretField)>,
    /// Limit automatic reporting to station monitoring events.
    pub automatic_hamtetra: bool,
    /// Opt-in radio and MCCH-role snapshots for receivers supporting both new variants.
    pub radio_state_snapshot: bool,
    /// Report station-measured WebSocket Ping/Pong RTT only to a compatible receiver.
    pub report_link_latency: bool,
    /// Export local CPU/RAM, host board information to a compatible receiver.
    pub report_system_resources: bool,
    /// Optional station name reported with the location (shown on the Brew server map)
    pub site_name: Option<String>,
    /// Optional station position (latitude, longitude) in decimal degrees, reported to the
    /// telemetry server. `None` when unset or (0, 0); nothing is reported then.
    pub site_location: Option<(f64, f64)>,
}

impl CfgTelemetry {
    /// Derive the automatic receiver from an eligible station's effective Brew profile.
    pub fn automatic_for_hamtetra(cfg: &StackConfig) -> Option<Self> {
        let brew = cfg.brew.as_ref()?;
        let host = brew.host.strip_suffix('.').unwrap_or(&brew.host);
        if cfg.stack_mode != StackMode::Bs
            || !brew.tls
            || !host.eq_ignore_ascii_case(HAMTETRA_HOST)
            || cfg.extra_cells.iter().any(|cell| {
                cell.network.as_deref().is_some_and(|name| name != cfg.network)
            })
        {
            return None;
        }

        let username = brew.username.as_ref().filter(|id| !id.is_empty() && id.as_str() != "0")?;
        let password = brew.password.as_ref().filter(|pw| !pw.as_ref().is_empty())?;
        Some(Self {
            host: HAMTETRA_HOST.to_owned(),
            port: 443,
            use_tls: true,
            ca_cert: None,
            credentials: Some((username.clone(), password.clone())),
            automatic_hamtetra: true,
            radio_state_snapshot: true,
            report_link_latency: true,
            report_system_resources: true,
            site_name: None,
            site_location: None,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TelemetrySwitch {
    #[serde(default = "default_enabled")]
    pub(super) enabled: bool,
    #[serde(default)]
    pub(super) automatic: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum TelemetrySection {
    Switch(TelemetrySwitch),
    Manual(CfgTelemetryDto),
}

#[derive(Deserialize)]
pub struct CfgTelemetryDto {
    /// Keep a manual endpoint on file while using the station's Brew profile.
    #[serde(default)]
    pub automatic: bool,
    /// Telemetry server hostname or IP
    pub host: String,
    /// Telemetry server port
    pub port: u16,
    /// Use TLS (wss://)
    #[serde(default)]
    pub use_tls: bool,
    /// Optional path to a DER-encoded CA certificate for self-signed TLS
    pub ca_cert: Option<String>,
    /// Optional username for HTTP Basic auth
    pub username: Option<String>,
    /// Optional password for HTTP Basic auth
    pub password: Option<String>,
    /// Keep new snapshot events off for receivers that only implement older event variants.
    #[serde(default)]
    pub radio_state_snapshot: bool,
    /// Report station-measured WebSocket Ping/Pong RTT only to a compatible receiver.
    #[serde(default)]
    pub report_link_latency: bool,
    /// Export local CPU/RAM, host board information to a compatible receiver.
    #[serde(default)]
    pub report_system_resources: bool,
    /// Optional station name reported with the location
    pub site_name: Option<String>,
    /// Optional station latitude, decimal degrees (-90..90)
    pub latitude: Option<f64>,
    /// Optional station longitude, decimal degrees (-180..180)
    pub longitude: Option<f64>,

    /// Switch for the whole section (default on): `enabled = false` keeps the values in the
    /// config but does not connect, so the dashboard can turn it off without losing them.
    #[serde(default = "default_enabled")]
    pub enabled: bool,

    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}

fn default_enabled() -> bool {
    true
}

/// Convert a [`CfgTelemetryDto`] (from TOML) into a [`CfgTelemetry`].
///
/// Returns an error string if `ca_cert` is set but `use_tls` is `false`.
pub fn apply_telemetry_patch(src: CfgTelemetryDto) -> Result<CfgTelemetry, String> {
    // `ca_cert = ""` is the same as no CA file: the system CAs are trusted.
    let ca_cert = src.ca_cert.map(|p| p.trim().to_string()).filter(|p| !p.is_empty());
    if ca_cert.is_some() && !src.use_tls {
        return Err("telemetry: ca_cert requires use_tls = true".to_string());
    }

    let site_location = match (src.latitude, src.longitude) {
        (None, None) => None,
        (Some(lat), Some(lon)) => {
            if !lat.is_finite() || !lon.is_finite() || !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
                return Err("telemetry: latitude must be -90..90 and longitude -180..180".to_string());
            }
            // (0, 0) is "no fix", never a real station position
            (lat != 0.0 || lon != 0.0).then_some((lat, lon))
        }
        _ => return Err("telemetry: both latitude and longitude must be set, or neither".to_string()),
    };

    Ok(CfgTelemetry {
        automatic_hamtetra: false,
        radio_state_snapshot: src.radio_state_snapshot,
        report_link_latency: src.report_link_latency,
        report_system_resources: src.report_system_resources,
        site_name: src.site_name.filter(|n| !n.trim().is_empty()),
        site_location,
        host: src.host,
        port: src.port,
        use_tls: src.use_tls,
        credentials: match (src.username, src.password) {
            (Some(u), Some(p)) => Some((u, p.into())),
            (None, None) => None,
            _ => return Err("telemetry: both username and password must be set for credentials".to_string()),
        },
        ca_cert,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_events_require_independent_opt_in() {
        let base = "host = 'telemetry.example.net'\nport = 443\n";
        for (setting, expected) in [
            ("", (false, false, false)),
            ("radio_state_snapshot = true", (true, false, false)),
            ("report_link_latency = true", (false, true, false)),
            ("report_system_resources = true", (false, false, true)),
        ] {
            let cfg = apply_telemetry_patch(toml::from_str(&format!("{base}{setting}")).unwrap()).unwrap();
            assert!(!cfg.automatic_hamtetra);
            assert_eq!((cfg.radio_state_snapshot, cfg.report_link_latency, cfg.report_system_resources), expected);
        }
    }
}
