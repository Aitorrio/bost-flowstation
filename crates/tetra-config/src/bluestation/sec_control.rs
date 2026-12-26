use std::collections::HashMap;

use serde::Deserialize;
use toml::Value;

use super::{SecretField, StackConfig, StackMode};

/// Control endpoint configuration
#[derive(Debug, Clone)]
pub struct CfgControl {
    /// Control server hostname or IP
    pub host: String,
    /// Control server port
    pub port: u16,
    /// Use TLS (wss://)
    pub use_tls: bool,
    /// Optional path to a DER-encoded CA certificate for self-signed TLS
    pub ca_cert: Option<String>,
    /// Optional (username, password) for HTTP Basic authentication
    pub credentials: Option<(String, SecretField)>,
    /// Automatic mode: `host`, `port` and the login are those of the selected primary Brew
    /// network. The control channel connects to the address that Brew server gives at the login
    /// (`link-announce`, see [`super::LinkAnnounce`]), never to these values themselves.
    pub automatic: bool,
    /// Fleet Control: the server may manage this station (`fleet_control = true`). Off by
    /// default; switched on the Infrastructure page. See `Docs/fleet-control.md`.
    pub fleet_control: bool,
}

#[derive(Deserialize)]
pub struct CfgControlDto {
    #[serde(default)]
    pub automatic: bool,
    /// Control server hostname or IP
    pub host: Option<String>,
    /// Control server port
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

    /// Switch for the whole section (default on): `enabled = false` keeps the values in the
    /// config but does not connect, so the dashboard can turn it off without losing them.
    #[serde(default = "default_enabled")]
    pub enabled: bool,

    /// Fleet Control switch (default off): the Brew server may manage this station over the
    /// control channel once it offers `fleet-control`.
    #[serde(default)]
    pub fleet_control: bool,

    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}

fn default_enabled() -> bool {
    true
}

/// The login of the selected primary Brew network, when an automatic link may follow it: a
/// base station, Brew over TLS, with a user and a password. Host, port, user, password.
pub fn primary_brew_login(cfg: &StackConfig) -> Option<(String, u16, String, SecretField)> {
    let b = cfg.brew.as_ref()?;
    if cfg.stack_mode != StackMode::Bs
        || !b.tls
        || b.port == 0
        || b.host.is_empty()
        || b.host
            .contains(|c: char| c.is_whitespace() || c.is_control() || "/@?#\\".contains(c))
        || (b.host.contains(':') && b.host.parse::<std::net::Ipv6Addr>().is_err())
    {
        return None;
    }
    let user = b.username.as_ref().filter(|s| !s.is_empty() && *s != "0")?;
    let password = b.password.as_ref().filter(|s| !s.as_ref().is_empty())?;
    Some((b.host.clone(), b.port, user.clone(), password.clone()))
}

impl CfgControl {
    /// Network selection has already resolved [brew] or [networks.<primary>.brew].
    /// Never mix the selected login with a saved manual address, CA or TLS preference.
    pub fn from_primary_brew(cfg: &StackConfig, fleet_control: bool) -> Option<Self> {
        let (host, port, user, password) = primary_brew_login(cfg)?;
        Some(Self {
            automatic: true,
            host,
            port,
            use_tls: true,
            ca_cert: None,
            credentials: Some((user, password)),
            fleet_control,
        })
    }

    /// The Brew login an automatic link belongs to: host, port and user.
    pub fn brew_login(&self) -> Option<(&str, u16, &str)> {
        self.automatic.then_some(())?;
        Some((self.host.as_str(), self.port, self.credentials.as_ref()?.0.as_str()))
    }
}

/// Check retained manual settings even in automatic mode. A missing or unsuitable
/// primary profile suspends the link instead of silently falling back to another server.
pub fn apply_control_patch(src: CfgControlDto, cfg: &StackConfig) -> Result<Option<CfgControl>, String> {
    if src.automatic && !src.extra.is_empty() {
        return Err("command: unrecognized setting".into());
    }
    // `ca_cert = ""` is the same as no CA file: the system CAs are trusted.
    let ca_cert = src.ca_cert.map(|p| p.trim().to_string()).filter(|p| !p.is_empty());
    if ca_cert.is_some() && !src.use_tls {
        return Err("control: ca_cert requires use_tls = true".to_string());
    }

    let credentials = match (src.username, src.password) {
        (Some(u), Some(p)) => Some((u, SecretField::from(p))),
        (None, None) => None,
        _ => return Err("control: both username and password must be set for credentials".to_string()),
    };
    if src.host.is_none() && src.port.is_none() && (src.automatic || !src.enabled) {
        if credentials.is_some() || ca_cert.is_some() || src.use_tls {
            return Err("command: incomplete manual settings".into());
        }
    } else {
        let host = src.host.ok_or("command.host is required")?;
        let port = src.port.ok_or("command.port is required")?;
        if !src.automatic {
            return Ok(src.enabled.then_some(CfgControl {
                automatic: false,
                host,
                port,
                use_tls: src.use_tls,
                credentials,
                ca_cert,
                fleet_control: src.fleet_control,
            }));
        }
    }
    Ok(if src.enabled && src.automatic {
        CfgControl::from_primary_brew(cfg, src.fleet_control)
    } else {
        None
    })
}
