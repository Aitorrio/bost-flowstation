//! Telemetry and control addresses given by the Brew server (`link-announce`).
//!
//! A Brew server that offers `link-announce` can put the address of its telemetry and of its
//! control listener into the answer to the station's Brew login (`X-Brew-Telemetry`,
//! `X-Brew-Control`): `wss://host[:port]/`, or `denied` when this login may not use that link.
//! A link set to *Automatic* connects to that address with the Brew login and to nothing else.
//! Every Brew login replaces what the one before said.

/// Brew extension name the server offers (`X-Brew-Extensions`).
pub const LINK_ANNOUNCE_EXT: &str = "link-announce";
/// Header with the telemetry address in the answer to the Brew login.
pub const X_BREW_TELEMETRY: &str = "x-brew-telemetry";
/// Header with the control address in the answer to the Brew login.
pub const X_BREW_CONTROL: &str = "x-brew-control";

/// What the Brew server said about one link at the last login.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum AnnouncedLink {
    /// Nothing: the server does not know the feature or has not switched it on for this link.
    #[default]
    None,
    /// This login may not use the link. Do not try until the next Brew login.
    Denied,
    /// Connect here, always with TLS.
    Url { host: String, port: u16 },
}

impl AnnouncedLink {
    /// Read a header value. Only `denied` and `wss://host[:port]/` are taken: no user info, no
    /// path beyond `/`, no query, no fragment. Anything else counts as not announced.
    pub fn parse(value: Option<&str>) -> Self {
        let Some(v) = value.map(str::trim).filter(|v| !v.is_empty() && v.len() <= 300) else { return Self::None };
        if v.eq_ignore_ascii_case("denied") {
            return Self::Denied;
        }
        let Some(rest) = v.get(..6).filter(|p| p.eq_ignore_ascii_case("wss://")).map(|_| &v[6..]) else { return Self::None };
        let authority = rest.strip_suffix('/').unwrap_or(rest);
        if authority.is_empty() || authority.contains(|c: char| c.is_whitespace() || c.is_control() || "/@?#\\".contains(c)) {
            return Self::None;
        }
        match split_authority(authority) {
            Some((host, port)) => Self::Url { host: host.to_ascii_lowercase(), port },
            None => Self::None,
        }
    }

    /// `wss://host:port/` for the dashboard, `None` unless an address was given.
    pub fn url(&self) -> Option<String> {
        match self {
            Self::Url { host, port } if host.contains(':') => Some(format!("wss://[{host}]:{port}/")),
            Self::Url { host, port } => Some(format!("wss://{host}:{port}/")),
            _ => None,
        }
    }
}

/// `[v6]:port`, `[v6]`, `host:port` or a bare host (port 443).
fn split_authority(authority: &str) -> Option<(&str, u16)> {
    let port_of = |p: &str| p.parse::<u16>().ok().filter(|p| *p != 0);
    if let Some(v6) = authority.strip_prefix('[') {
        let (addr, after) = v6.split_once(']')?;
        addr.parse::<std::net::Ipv6Addr>().ok()?;
        return match after {
            "" => Some((addr, 443)),
            _ => Some((addr, port_of(after.strip_prefix(':')?)?)),
        };
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, port_of(port)?),
        None => (authority, 443),
    };
    // An IPv6 address without brackets cannot be told from host:port.
    (!host.is_empty() && !host.contains(':')).then_some((host, port))
}

/// Which of the two links.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoLink {
    Telemetry,
    Control,
}

/// The answer of the last Brew login, kept in the station state by the Brew worker.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LinkAnnounce {
    /// Counts the Brew logins: a link that was refused may try again when this changes.
    pub generation: u64,
    /// Host, port and user of the Brew login that got this answer. `None` before the first
    /// login, and for a login without TLS or without a user: nothing is taken from those.
    pub peer: Option<(String, u16, String)>,
    /// The server offered `link-announce` at that login.
    pub offered: bool,
    pub telemetry: AnnouncedLink,
    pub control: AnnouncedLink,
}

/// What an automatic link does right now, for the worker and for the dashboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoLinkState {
    /// No Brew login of this profile has answered yet.
    Waiting,
    /// The server said nothing about this link: it has to be set up by hand.
    NotOffered,
    /// The server said this login may not use the link.
    Denied,
    /// Connect to this address.
    Address { host: String, port: u16 },
}

impl LinkAnnounce {
    /// A new Brew login answered. `peer` is `None` for a login nothing may be taken from.
    pub fn replace(&mut self, peer: Option<(String, u16, String)>, offered: bool, telemetry: Option<&str>, control: Option<&str>) {
        let usable = peer.is_some() && offered;
        *self = Self {
            generation: self.generation.wrapping_add(1),
            peer,
            offered,
            telemetry: if usable { AnnouncedLink::parse(telemetry) } else { AnnouncedLink::None },
            control: if usable { AnnouncedLink::parse(control) } else { AnnouncedLink::None },
        };
    }

    /// What the automatic `link` of the Brew login `(host, port, user)` may do. An answer to
    /// another login (another server, port or user) says nothing about this one.
    pub fn state(&self, brew: (&str, u16, &str), link: AutoLink) -> AutoLinkState {
        let same = self.peer.as_ref().is_some_and(|(h, p, u)| h == brew.0 && *p == brew.1 && u == brew.2);
        if !same {
            return AutoLinkState::Waiting;
        }
        match if link == AutoLink::Telemetry { &self.telemetry } else { &self.control } {
            AnnouncedLink::None => AutoLinkState::NotOffered,
            AnnouncedLink::Denied => AutoLinkState::Denied,
            AnnouncedLink::Url { host, port } => AutoLinkState::Address { host: host.clone(), port: *port },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(host: &str, port: u16) -> AnnouncedLink {
        AnnouncedLink::Url { host: host.into(), port }
    }

    #[test]
    fn only_wss_addresses_and_denied_are_taken() {
        assert_eq!(AnnouncedLink::parse(Some("wss://brew.example.org:9001/")), url("brew.example.org", 9001));
        assert_eq!(AnnouncedLink::parse(Some("wss://Brew.Example.org:9001")), url("brew.example.org", 9001));
        assert_eq!(AnnouncedLink::parse(Some(" WSS://brew.example.org/ ")), url("brew.example.org", 443));
        assert_eq!(AnnouncedLink::parse(Some("wss://203.0.113.7:9002/")), url("203.0.113.7", 9002));
        assert_eq!(AnnouncedLink::parse(Some("wss://[2001:db8::1]:9002/")), url("2001:db8::1", 9002));
        assert_eq!(AnnouncedLink::parse(Some("wss://[2001:db8::1]/")), url("2001:db8::1", 443));
        assert_eq!(AnnouncedLink::parse(Some("denied")), AnnouncedLink::Denied);
        assert_eq!(AnnouncedLink::parse(Some("Denied")), AnnouncedLink::Denied);
        for bad in [
            "", " ", "ws://brew.example.org:9001/", "http://brew.example.org/", "https://brew.example.org/", "brew.example.org:9001",
            "wss://", "wss:///", "wss://user:pw@brew.example.org:9001/", "wss://brew.example.org:9001/path", "wss://brew.example.org:9001/?a=1",
            "wss://brew.example.org:9001/#x", "wss://brew.example.org:0/", "wss://brew.example.org:70000/", "wss://brew.example.org:abc/",
            "wss://brew example.org/", "wss://[2001:db8::1/", "wss://2001:db8::1/", "wss://[not-v6]:1/", "wss://brew.example.org:/", "yes",
        ] {
            assert_eq!(AnnouncedLink::parse(Some(bad)), AnnouncedLink::None, "{bad:?}");
        }
        assert_eq!(AnnouncedLink::parse(None), AnnouncedLink::None);
        assert_eq!(AnnouncedLink::parse(Some(&format!("wss://{}/", "a".repeat(400)))), AnnouncedLink::None);
        assert_eq!(url("brew.example.org", 9001).url().as_deref(), Some("wss://brew.example.org:9001/"));
        assert_eq!(url("2001:db8::1", 9002).url().as_deref(), Some("wss://[2001:db8::1]:9002/"));
        assert_eq!(AnnouncedLink::Denied.url(), None);
    }

    #[test]
    fn an_answer_counts_only_for_the_login_that_got_it() {
        let mut a = LinkAnnounce::default();
        let me = ("brew.example.org", 443, "1000001");
        assert_eq!(a.state(me, AutoLink::Control), AutoLinkState::Waiting, "no Brew login yet");
        a.replace(Some(("brew.example.org".into(), 443, "1000001".into())), true, Some("wss://brew.example.org:9002/"), Some("denied"));
        assert_eq!(a.generation, 1);
        assert_eq!(a.state(me, AutoLink::Telemetry), AutoLinkState::Address { host: "brew.example.org".into(), port: 9002 });
        assert_eq!(a.state(me, AutoLink::Control), AutoLinkState::Denied);
        // Another server, port or user: that answer says nothing.
        for other in [("other.example.org", 443, "1000001"), ("brew.example.org", 8443, "1000001"), ("brew.example.org", 443, "1000002")] {
            assert_eq!(a.state(other, AutoLink::Telemetry), AutoLinkState::Waiting, "{other:?}");
        }
        // The next login replaces everything, also with nothing.
        a.replace(Some(("brew.example.org".into(), 443, "1000001".into())), true, None, Some("wss://brew.example.org:9001/"));
        assert_eq!(a.generation, 2);
        assert_eq!(a.state(me, AutoLink::Telemetry), AutoLinkState::NotOffered);
        assert_eq!(a.state(me, AutoLink::Control), AutoLinkState::Address { host: "brew.example.org".into(), port: 9001 });
        // A server that does not offer the feature: headers it might send anyway are not taken.
        a.replace(Some(("brew.example.org".into(), 443, "1000001".into())), false, Some("wss://evil.example/"), Some("wss://evil.example/"));
        assert_eq!((a.state(me, AutoLink::Telemetry), a.state(me, AutoLink::Control)), (AutoLinkState::NotOffered, AutoLinkState::NotOffered));
        // A Brew login without TLS or without a user: nothing is taken from it.
        a.replace(None, true, Some("wss://brew.example.org:9002/"), Some("wss://brew.example.org:9001/"));
        assert_eq!(a.state(me, AutoLink::Telemetry), AutoLinkState::Waiting);
        assert_eq!((a.telemetry.clone(), a.control.clone()), (AnnouncedLink::None, AnnouncedLink::None));
    }
}
