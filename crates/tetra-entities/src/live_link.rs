//! A network link (telemetry, Fleet Control) that follows the configuration at run time. The
//! worker polls [`LiveLink::poll`] each loop; when its config section changed the link yields a
//! new transport (or `None` when the section was removed) and the worker reconnects.

use std::sync::Arc;
use tetra_config::bluestation::{SharedConfig, StackConfig};

pub struct LiveLink<T> {
    cfg: SharedConfig,
    seen: u64,
    /// Hash of the last key: the key may hold passwords, so only its hash is kept.
    last: u64,
    key: fn(&StackConfig) -> String,
    build: Box<dyn Fn(&StackConfig) -> Option<T> + Send>,
}

fn digest(key: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut h);
    h.finish()
}

impl<T> LiveLink<T> {
    /// `key` renders the settings the link depends on (it is rebuilt only when this changes);
    /// `build` makes the transport for them, `None` when the link is not configured.
    pub fn new(cfg: SharedConfig, key: fn(&StackConfig) -> String, build: Box<dyn Fn(&StackConfig) -> Option<T> + Send>) -> Self {
        Self::from_snapshot(cfg, key, build).0
    }

    /// Build the first transport from the same configuration used to initialise the digest.
    pub fn with_initial(
        cfg: SharedConfig,
        key: fn(&StackConfig) -> String,
        build: Box<dyn Fn(&StackConfig) -> Option<T> + Send>,
    ) -> (Self, Option<T>) {
        let (link, config) = Self::from_snapshot(cfg, key, build);
        let initial = (link.build)(&config);
        (link, initial)
    }

    fn from_snapshot(
        cfg: SharedConfig,
        key: fn(&StackConfig) -> String,
        build: Box<dyn Fn(&StackConfig) -> Option<T> + Send>,
    ) -> (Self, Arc<StackConfig>) {
        let seen = cfg.config_generation();
        let config = cfg.config();
        let last = digest(&key(&config));
        (Self { cfg, seen, last, key, build }, config)
    }

    /// A connect or receive can span a reload. Do not use the transport for a different peer.
    pub fn is_current(&self) -> bool {
        self.cfg.config_generation() == self.seen || digest(&(self.key)(&self.cfg.config())) == self.last
    }

    /// `Some(change)` when the link's settings changed since the last call: `Some(transport)` to
    /// switch to, `None` to switch the link off.
    pub fn poll(&mut self) -> Option<Option<T>> {
        let generation = self.cfg.config_generation();
        if generation == self.seen {
            return None;
        }
        self.seen = generation;
        let config = self.cfg.config();
        let key = digest(&(self.key)(&config));
        if key == self.last {
            return None;
        }
        self.last = key;
        Some((self.build)(&config))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tetra_config::bluestation::parsing;

    fn base() -> StackConfig {
        parsing::from_toml_str(include_str!("../../../example_config/config.toml")).unwrap()
    }

    #[test]
    fn rebuilds_only_when_its_section_changes() {
        let shared = SharedConfig::from_parts(base(), None);
        let mut link = LiveLink::new(shared.clone(), |c| format!("{:?}", c.service_name), Box::new(|c| Some(c.service_name.clone())));
        assert!(link.poll().is_none());
        let mut other = base();
        other.cell.location_area ^= 1;
        shared.replace_config(other).unwrap();
        assert!(link.poll().is_none(), "unrelated change: no rebuild");
        let mut named = base();
        named.service_name = Some("x".into());
        shared.replace_config(named).unwrap();
        assert_eq!(link.poll(), Some(Some(Some("x".to_string()))));
        assert!(link.poll().is_none());
    }

    #[test]
    fn a_changed_password_rebuilds_the_link() {
        let shared = SharedConfig::from_parts(base(), None);
        let mut link = LiveLink::new(
            shared.clone(),
            |c| tetra_config::bluestation::debug_with_secrets(&c.asterisk),
            Box::new(|c| Some(c.asterisk.password.val.clone())),
        );
        let mut other = base();
        other.asterisk.password = tetra_config::bluestation::SecretField::from("new-secret".to_string());
        shared.replace_config(other).unwrap();
        assert_eq!(link.poll(), Some(Some("new-secret".to_string())));
    }

    #[test]
    fn initial_transport_and_digest_use_the_same_revision() {
        let shared = SharedConfig::from_parts(base(), None);
        let during_build = shared.clone();
        let (mut link, initial) = LiveLink::with_initial(
            shared,
            |c| format!("{:?}", c.service_name),
            Box::new(move |c| {
                if c.service_name.is_none() {
                    let mut next = base();
                    next.service_name = Some("updated".to_string());
                    during_build.replace_config(next).unwrap();
                }
                c.service_name.clone()
            }),
        );
        assert!(initial.is_none());
        assert!(!link.is_current());
        assert_eq!(link.poll(), Some(Some("updated".to_string())));
        assert!(link.is_current());
        assert!(link.poll().is_none());
    }
}
