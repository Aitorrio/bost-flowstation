//! A network link (telemetry, Fleet Control) that follows the configuration at run time. The
//! worker polls [`LiveLink::poll`] each loop; when its config section changed the link yields a
//! new transport (or `None` when the section was removed) and the worker reconnects.

use std::sync::Arc;
use tetra_config::bluestation::{SharedConfig, StackConfig};

/// Renders the settings a link depends on.
type Key = Box<dyn Fn(&StackConfig) -> String + Send>;
/// Makes the transport for the current settings, `None` when the link is not configured.
type Build<T> = Box<dyn Fn(&StackConfig) -> Option<T> + Send>;
/// A counter outside the configuration that the link also follows (see [`LiveLink::watching`]).
type Watch = Box<dyn Fn() -> u64 + Send>;

pub struct LiveLink<T> {
    cfg: SharedConfig,
    seen: u64,
    /// Hash of the last key: the key may hold passwords, so only its hash is kept.
    last: u64,
    key: Key,
    build: Build<T>,
    /// Counts changes of something the key reads besides the configuration (the address the Brew
    /// server gives an automatic link): the key is looked at again when it moves.
    watch: Option<Watch>,
    seen_watch: u64,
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
    pub fn new(cfg: SharedConfig, key: impl Fn(&StackConfig) -> String + Send + 'static, build: Build<T>) -> Self {
        Self::from_snapshot(cfg, Box::new(key), build, None).0
    }

    /// Build the first transport from the same configuration used to initialise the digest.
    pub fn with_initial(cfg: SharedConfig, key: impl Fn(&StackConfig) -> String + Send + 'static, build: Build<T>) -> (Self, Option<T>) {
        let (link, config) = Self::from_snapshot(cfg, Box::new(key), build, None);
        let initial = (link.build)(&config);
        (link, initial)
    }

    /// Like [`Self::with_initial`], for a link whose `key` and `build` also read something
    /// outside the configuration: `watch` counts its changes.
    pub fn watching(
        cfg: SharedConfig,
        key: impl Fn(&StackConfig) -> String + Send + 'static,
        build: Build<T>,
        watch: impl Fn() -> u64 + Send + 'static,
    ) -> (Self, Option<T>) {
        let (link, config) = Self::from_snapshot(cfg, Box::new(key), build, Some(Box::new(watch)));
        let initial = (link.build)(&config);
        (link, initial)
    }

    fn from_snapshot(cfg: SharedConfig, key: Key, build: Build<T>, watch: Option<Watch>) -> (Self, Arc<StackConfig>) {
        // The counters first: a change during the set-up is then seen by the next poll.
        let seen = cfg.config_generation();
        let seen_watch = watch.as_ref().map_or(0, |w| w());
        let config = cfg.config();
        let last = digest(&key(&config));
        (Self { cfg, seen, last, key, build, watch, seen_watch }, config)
    }

    fn watched(&self) -> u64 {
        self.watch.as_ref().map_or(0, |w| w())
    }

    /// A connect or receive can span a reload. Do not use the transport for a different peer.
    pub fn is_current(&self) -> bool {
        (self.cfg.config_generation() == self.seen && self.watched() == self.seen_watch) || digest(&(self.key)(&self.cfg.config())) == self.last
    }

    /// `Some(change)` when the link's settings changed since the last call: `Some(transport)` to
    /// switch to, `None` to switch the link off.
    pub fn poll(&mut self) -> Option<Option<T>> {
        let generation = self.cfg.config_generation();
        let watched = self.watched();
        if generation == self.seen && watched == self.seen_watch {
            return None;
        }
        self.seen = generation;
        self.seen_watch = watched;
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
    fn follows_a_counter_outside_the_configuration() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let shared = SharedConfig::from_parts(base(), None);
        let (counter, address) = (Arc::new(AtomicU64::new(0)), Arc::new(std::sync::Mutex::new(None::<String>)));
        let (c, a1, a2) = (counter.clone(), address.clone(), address.clone());
        let (mut link, initial) = LiveLink::watching(
            shared.clone(),
            move |_| format!("{:?}", a1.lock().unwrap()),
            Box::new(move |_| a2.lock().unwrap().clone()),
            move || c.load(Ordering::SeqCst),
        );
        assert!(initial.is_none() && link.poll().is_none() && link.is_current());
        // The address arrives: without a change of the configuration.
        *address.lock().unwrap() = Some("wss://a/".into());
        counter.fetch_add(1, Ordering::SeqCst);
        assert!(!link.is_current(), "the old transport is not used for the new address");
        assert_eq!(link.poll(), Some(Some("wss://a/".to_string())));
        assert!(link.is_current() && link.poll().is_none());
        // The counter moves, the address stays: no rebuild.
        counter.fetch_add(1, Ordering::SeqCst);
        assert!(link.is_current());
        assert!(link.poll().is_none());
        // The address is taken away.
        *address.lock().unwrap() = None;
        counter.fetch_add(1, Ordering::SeqCst);
        assert_eq!(link.poll(), Some(None));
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
