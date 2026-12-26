//! Where the telemetry and the control link connect.
//!
//! In manual mode: the receiver from the configuration. In automatic mode: the address the
//! primary Brew server gave at the station's Brew login (`link-announce`, see
//! [`tetra_config::bluestation::LinkAnnounce`]), with that Brew login, always over TLS and
//! checked against the system's certificates. Nothing is built in: without that answer an
//! automatic link has no target and stays down.

use tetra_config::bluestation::{AutoLink, AutoLinkState, LinkAnnounce, SharedConfig, StackConfig, debug_with_secrets};

use crate::live_link::LiveLink;

/// One endpoint to connect to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkTarget {
    pub host: String,
    pub port: u16,
    pub use_tls: bool,
    /// User and password for HTTP Basic authentication.
    pub credentials: Option<(String, String)>,
    /// CA certificate file (manual mode only).
    pub ca_cert: Option<String>,
}

impl LinkTarget {
    /// Rendered with the password, for the digest a [`crate::live_link::LiveLink`] keeps.
    pub fn key(target: Option<&Self>) -> String {
        format!("{target:?}")
    }
}

/// The Brew login `(host, port, user)` an automatic `link` belongs to. `None` in manual mode
/// and when the link is off.
pub fn brew_login(cfg: &StackConfig, link: AutoLink) -> Option<(&str, u16, &str)> {
    match link {
        AutoLink::Telemetry => cfg.telemetry.as_ref()?.brew_login(),
        AutoLink::Control => cfg.control.as_ref()?.brew_login(),
    }
}

/// What an automatic `link` may do with the last answer of the Brew server. `None` in manual
/// mode and when the link is off.
pub fn auto_state(cfg: &StackConfig, announce: &LinkAnnounce, link: AutoLink) -> Option<AutoLinkState> {
    Some(announce.state(brew_login(cfg, link)?, link))
}

/// Where `link` connects now, or `None` when it is off or (automatic mode) has no address.
pub fn target(cfg: &StackConfig, announce: &LinkAnnounce, link: AutoLink) -> Option<LinkTarget> {
    let (host, port, use_tls, ca_cert, credentials, automatic) = match link {
        AutoLink::Telemetry => {
            let t = cfg.telemetry.as_ref()?;
            (&t.host, t.port, t.use_tls, &t.ca_cert, &t.credentials, t.automatic)
        }
        AutoLink::Control => {
            let c = cfg.control.as_ref()?;
            (&c.host, c.port, c.use_tls, &c.ca_cert, &c.credentials, c.automatic)
        }
    };
    let credentials = credentials.as_ref().map(|(user, password)| (user.clone(), password.val.clone()));
    if !automatic {
        return Some(LinkTarget { host: host.clone(), port, use_tls, credentials, ca_cert: ca_cert.clone() });
    }
    // Automatic: only the address given to this very Brew login, with that login, over TLS.
    match auto_state(cfg, announce, link)? {
        AutoLinkState::Address { host, port } => Some(LinkTarget { host, port, use_tls: true, credentials: Some(credentials?), ca_cert: None }),
        AutoLinkState::Waiting | AutoLinkState::NotOffered | AutoLinkState::Denied => None,
    }
}

/// [`target`] with the station's current state.
pub fn current_target(shared: &SharedConfig, cfg: &StackConfig, link: AutoLink) -> Option<LinkTarget> {
    target(cfg, &shared.state_read().link_announce, link)
}

/// How often the Brew server has answered a login.
pub fn generation(shared: &SharedConfig) -> u64 {
    shared.state_read().link_announce.generation
}

/// The automatic links as the dashboard shows them. `brew_up`: the Brew link is connected (the
/// setup wizard waits for it). `possible`: the station has a primary Brew
/// login over TLS with a user and a password, the only login an automatic link may use; `login`
/// is its user. Per link `selected` (the file says automatic and on), `state` and, with an
/// address, `url`:
///
/// - `no_brew`: no such Brew login
/// - `waiting`: no answer from the Brew server to that login yet
/// - `not_offered`: the server did not say anything about the link (manual set-up needed)
/// - `denied`: the server said this login is not released for the link
/// - `refused`: the address the server gave refused the login with HTTP 401
/// - `address`: `url` is where the link connects
///
/// `denied` and `refused` hold until the next Brew login. No password is in here.
pub fn status_json(table: &toml::Table, cfg: &StackConfig, shared: Option<&SharedConfig>) -> serde_json::Value {
    use serde_json::json;
    let login = tetra_config::bluestation::primary_brew_login(cfg);
    let announce = shared.map(|s| s.state_read().link_announce.clone()).unwrap_or_default();
    let one = |link: AutoLink, key: &str| {
        let section = table.get(key).and_then(|v| v.as_table());
        let flag = |k: &str, default: bool| section.and_then(|t| t.get(k)).and_then(|v| v.as_bool()).unwrap_or(default);
        let report = shared.map(|s| {
            let state = s.state_read();
            match link {
                AutoLink::Telemetry => state.telemetry_link,
                AutoLink::Control => state.control_link,
            }
        });
        let (state, url) = match &login {
            None => ("no_brew", None),
            Some((host, port, user, _)) => match announce.state((host, *port, user), link) {
                AutoLinkState::Waiting => ("waiting", None),
                AutoLinkState::NotOffered => ("not_offered", None),
                AutoLinkState::Denied => ("denied", None),
                AutoLinkState::Address { host, port } => {
                    let url = tetra_config::bluestation::AnnouncedLink::Url { host, port }.url();
                    (if report.is_some_and(|r| r.refused) { "refused" } else { "address" }, url)
                }
            },
        };
        json!({
            "selected": section.is_some() && flag("automatic", false) && flag("enabled", true),
            "state": state,
            "url": url,
            "connected": report.is_some_and(|r| r.connected),
        })
    };
    json!({
        "brew_up": shared.is_some_and(|s| s.state_read().brew_link_up),
        "possible": login.is_some(),
        "login": login.as_ref().map(|l| l.2.clone()),
        "telemetry": one(AutoLink::Telemetry, "telemetry"),
        "control": one(AutoLink::Control, "command"),
    })
}

/// The [`LiveLink`] of the telemetry or the control link, with its first transport. `build`
/// makes the transport for a target. The link is rebuilt when its section changes and when it
/// connects somewhere else: in automatic mode the address comes with a Brew login, not with the
/// configuration, so the link also looks again after every Brew login. A login that gives the
/// same address again leaves the connection alone.
pub fn live_link<T>(
    shared: &SharedConfig,
    link: AutoLink,
    build: impl Fn(&StackConfig, LinkTarget) -> Option<T> + Send + 'static,
) -> (LiveLink<T>, Option<T>) {
    let (for_key, for_build, for_watch) = (shared.clone(), shared.clone(), shared.clone());
    LiveLink::watching(
        shared.clone(),
        move |c| {
            let section = match link {
                AutoLink::Telemetry => debug_with_secrets(&c.telemetry),
                AutoLink::Control => debug_with_secrets(&c.control),
            };
            format!("{section} -> {}", LinkTarget::key(current_target(&for_key, c, link).as_ref()))
        },
        Box::new(move |c| build(c, current_target(&for_build, c, link)?)),
        move || generation(&for_watch),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tetra_config::bluestation::parsing;

    const BREW: &str = "\n[brew]\nhost = \"brew.example.org\"\nport = 443\ntls = true\nusername = 1000001\npassword = \"brew-secret\"\n";

    fn config(extra: &str) -> StackConfig {
        let base = include_str!("../../../example_config/config.toml");
        // The example config has its own (commented or active) sections: drop what the tests set.
        let mut table: toml::Table = toml::from_str(base).unwrap();
        for key in ["brew", "telemetry", "command", "networks"] {
            table.remove(key);
        }
        parsing::from_toml_str(&format!("{}\n{extra}", toml::to_string(&table).unwrap())).unwrap()
    }

    fn announced(host: &str, port: u16, user: &str, telemetry: Option<&str>, control: Option<&str>) -> LinkAnnounce {
        let mut a = LinkAnnounce::default();
        a.replace(Some((host.into(), port, user.into())), true, telemetry, control);
        a
    }

    #[test]
    fn manual_links_use_their_own_receiver_whatever_the_server_says() {
        let cfg = config(&format!(
            "{BREW}\n[telemetry]\nhost = \"t.example\"\nport = 8443\nuse_tls = true\nusername = \"tu\"\npassword = \"tp\"\n\n[command]\nhost = \"c.example\"\nport = 9001\n"
        ));
        let a = announced("brew.example.org", 443, "1000001", Some("wss://other.example:1/"), Some("denied"));
        for announce in [&LinkAnnounce::default(), &a] {
            let t = target(&cfg, announce, AutoLink::Telemetry).unwrap();
            assert_eq!((t.host.as_str(), t.port, t.use_tls, t.credentials.clone()), ("t.example", 8443, true, Some(("tu".into(), "tp".into()))));
            let c = target(&cfg, announce, AutoLink::Control).unwrap();
            assert_eq!((c.host.as_str(), c.port, c.use_tls, c.credentials.clone()), ("c.example", 9001, false, None));
            assert_eq!(auto_state(&cfg, announce, AutoLink::Control), None);
        }
    }

    #[test]
    fn automatic_links_connect_only_where_the_brew_server_says() {
        let cfg = config(&format!("{BREW}\n[telemetry]\nautomatic = true\n\n[command]\nautomatic = true\n"));
        assert!(cfg.telemetry.as_ref().unwrap().automatic && cfg.control.as_ref().unwrap().automatic);
        // Nothing is built in: no answer, no target. Not the Brew server itself either.
        let none = LinkAnnounce::default();
        assert_eq!(target(&cfg, &none, AutoLink::Telemetry), None);
        assert_eq!(target(&cfg, &none, AutoLink::Control), None);
        assert_eq!(auto_state(&cfg, &none, AutoLink::Telemetry), Some(AutoLinkState::Waiting));
        // The answer to this login: its addresses, the Brew login, TLS, no CA file.
        let a = announced("brew.example.org", 443, "1000001", Some("wss://tel.example.org:9002/"), Some("wss://ctl.example.org:9001/"));
        let want = |host: &str, port| LinkTarget { host: host.into(), port, use_tls: true, credentials: Some(("1000001".into(), "brew-secret".into())), ca_cert: None };
        assert_eq!(target(&cfg, &a, AutoLink::Telemetry), Some(want("tel.example.org", 9002)));
        assert_eq!(target(&cfg, &a, AutoLink::Control), Some(want("ctl.example.org", 9001)));
        // Not released, or nothing said about the link.
        let a = announced("brew.example.org", 443, "1000001", Some("denied"), None);
        assert_eq!((target(&cfg, &a, AutoLink::Telemetry), target(&cfg, &a, AutoLink::Control)), (None, None));
        assert_eq!(auto_state(&cfg, &a, AutoLink::Telemetry), Some(AutoLinkState::Denied));
        assert_eq!(auto_state(&cfg, &a, AutoLink::Control), Some(AutoLinkState::NotOffered));
        // The answer to another login (the Brew profile was changed meanwhile) is not used.
        for (host, port, user) in [("old.example.org", 443, "1000001"), ("brew.example.org", 9000, "1000001"), ("brew.example.org", 443, "2000002")] {
            let a = announced(host, port, user, Some("wss://tel.example.org:9002/"), Some("wss://ctl.example.org:9001/"));
            assert_eq!((target(&cfg, &a, AutoLink::Telemetry), target(&cfg, &a, AutoLink::Control)), (None, None), "{host}:{port} {user}");
        }
    }

    #[test]
    fn no_receiver_is_built_in_for_any_brew_server() {
        // Whatever Brew server the station logs in to (the last one is the host an upstream build
        // once had wired in): an automatic link without the server's answer connects nowhere.
        for host in ["brew.example.org", "core.tetrapack.online", "core.hamtetra.pt"] {
            let brew = BREW.replace("brew.example.org", host);
            let cfg = config(&format!("{brew}\n[telemetry]\nautomatic = true\n\n[command]\nautomatic = true\n"));
            for link in [AutoLink::Telemetry, AutoLink::Control] {
                assert_eq!(target(&cfg, &LinkAnnounce::default(), link), None, "{host}");
                // A server without the feature that answered the login: still nothing.
                let mut a = LinkAnnounce::default();
                a.replace(Some((host.into(), 443, "1000001".into())), false, None, None);
                assert_eq!(target(&cfg, &a, link), None, "{host}");
            }
        }
    }
}
