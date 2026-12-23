use std::collections::HashMap;

use serde::Deserialize;
use toml::Value;

use super::config::SecretField;
use super::StackConfig;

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
    /// Automatic mode: `host`, `port` and the login are those of the selected primary Brew
    /// network. The link connects to the address that Brew server gives at the login
    /// (`link-announce`, see [`super::LinkAnnounce`]), never to these values themselves.
    pub automatic: bool,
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TelemetrySwitch {
    #[serde(default = "default_enabled")]
    pub(super) enabled: bool,
    /// See [`CfgTelemetryDto::automatic`].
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
    /// Automatic mode: the receiver is not taken from this section but from the answer of the
    /// primary Brew server to the station's login (`link-announce`). No receiver is built in:
    /// without that answer the link stays down. The manual values stay on file.
    #[serde(default)]
    pub automatic: bool,
    /// Telemetry server hostname or IP (manual mode; may be left out in automatic mode)
    pub host: Option<String>,
    /// Telemetry server port (manual mode; may be left out in automatic mode)
    pub port: Option<u16>,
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

impl CfgTelemetry {
    /// Automatic mode: the link of the selected primary Brew network. `saved` is the checked
    /// `[telemetry]` section: what the station reports (site, opt-in events) is taken from it,
    /// its manual receiver, login and CA never.
    pub fn from_primary_brew(cfg: &StackConfig, saved: Option<&CfgTelemetry>) -> Option<Self> {
        let (host, port, user, password) = super::primary_brew_login(cfg)?;
        Some(Self {
            host,
            port,
            use_tls: true,
            ca_cert: None,
            credentials: Some((user, password)),
            automatic: true,
            radio_state_snapshot: saved.is_some_and(|s| s.radio_state_snapshot),
            report_link_latency: saved.is_some_and(|s| s.report_link_latency),
            report_system_resources: saved.is_some_and(|s| s.report_system_resources),
            site_name: saved.and_then(|s| s.site_name.clone()),
            site_location: saved.and_then(|s| s.site_location),
        })
    }

    /// The Brew login an automatic link belongs to: host, port and user.
    pub fn brew_login(&self) -> Option<(&str, u16, &str)> {
        self.automatic.then_some(())?;
        Some((self.host.as_str(), self.port, self.credentials.as_ref()?.0.as_str()))
    }

    /// A manual receiver of its own (`host` and `port`). Never in automatic mode.
    pub fn has_receiver(&self) -> bool {
        !self.automatic && !self.host.is_empty()
    }
}

/// Convert a [`CfgTelemetryDto`] (from TOML) into a [`CfgTelemetry`] in manual mode. Without
/// `host` and `port` the result has no receiver (see [`CfgTelemetry::has_receiver`]): only what
/// the station reports about itself is on file.
///
/// Returns an error string if `ca_cert` is set but `use_tls` is `false`.
pub fn apply_telemetry_patch(src: CfgTelemetryDto) -> Result<CfgTelemetry, String> {
    let (host, port) = match (src.host, src.port) {
        (Some(host), Some(port)) => (host, port),
        (None, None) => {
            if src.use_tls || src.ca_cert.is_some() || src.username.is_some() || src.password.is_some() {
                return Err("telemetry: a receiver needs a host and a port".to_string());
            }
            (String::new(), 0)
        }
        _ => return Err("telemetry: both host and port must be set, or neither".to_string()),
    };
    if host.is_empty() && port != 0 {
        return Err("telemetry: host must not be empty".to_string());
    }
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
        radio_state_snapshot: src.radio_state_snapshot,
        report_link_latency: src.report_link_latency,
        report_system_resources: src.report_system_resources,
        site_name: src.site_name.filter(|n| !n.trim().is_empty()),
        site_location,
        host,
        port,
        automatic: false,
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
            assert_eq!((cfg.radio_state_snapshot, cfg.report_link_latency, cfg.report_system_resources), expected);
        }
    }
}
