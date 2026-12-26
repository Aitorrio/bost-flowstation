//! Telemetry worker thread — receives events from the core and forwards them
//! over a pluggable network transport.
//!
//! Follows the same pattern as [`crate::brew::worker::BrewWorker`]:
//! - generic over any [`NetworkTransport`] implementation
//! - owns the transport
//! - reconnects on failure
//! - drives the transport's heartbeat via periodic `receive_reliable()` calls
//! - processes items from a channel in a loop

use std::time::{Duration, Instant};

use tetra_config::bluestation::{AutoLink, AutoLinkState, SharedConfig};

use crate::{
    live_link::LiveLink,
    net_telemetry::{
        channel::{RecvEvent, TELEMETRY_QUEUE_CAP, TelemetrySource},
        codec::TelemetryCodecJson,
        events::{CellRfEvent, TelemetryEvent},
    },
    network::transports::{NetworkError, NetworkTransport},
};

/// How long to block waiting for a telemetry event before running a
/// maintenance cycle (heartbeat, reconnect check, etc.).
const POLL_TIMEOUT: Duration = Duration::from_millis(500);
/// Shorter polls ensure read scheduling does not dominate a measured WebSocket RTT.
const RTT_POLL_TIMEOUT: Duration = Duration::from_millis(20);

/// How long to wait between reconnection attempts when the transport is down.
const RECONNECT_DELAY: Duration = Duration::from_secs(15);
const LINK_LATENCY_TIMEOUT: Duration = Duration::from_secs(3);
const LINK_LATENCY_SOURCE: &str = "station_websocket_ping_pong";

/// Settings applied together with the transport from the same configuration revision.
#[derive(Clone, Copy, Default)]
pub struct TelemetryOptions {
    pub report_link_latency: bool,
    pub radio_state_snapshot: bool,
    pub report_system_resources: bool,
}

pub struct TelemetryWorker<T: NetworkTransport> {
    source: TelemetrySource,
    transport: T,
    connected: bool,
    last_connect_attempt: Option<Instant>,
    options: TelemetryOptions,
    snapshot_generation: u64,
    /// Once the link stops returning Pongs, report unknown once and wait for recovery.
    latency_observed_at: Option<Instant>,
    /// Follows the `[telemetry]` section at run time (see [`LiveLink`]).
    live: Option<LiveLink<(T, TelemetryOptions)>>,
    /// False while no `[telemetry]` section is configured: events are dropped, nothing connects.
    enabled: bool,
    /// The station's config and state: the automatic mode reads the address the Brew server
    /// gave, and the dashboard reads the state of the link.
    shared: Option<SharedConfig>,
    /// Automatic mode: the Brew login (its count in `LinkAnnounce`) whose telemetry address
    /// refused the login with HTTP 401. Not tried again until the next Brew login.
    refused_at: Option<u64>,
}

impl<T: NetworkTransport> TelemetryWorker<T> {
    pub fn new(source: TelemetrySource, transport: T) -> Self {
        Self {
            source,
            transport,
            connected: false,
            last_connect_attempt: None,
            options: TelemetryOptions::default(),
            snapshot_generation: 0,
            latency_observed_at: None,
            live: None,
            enabled: true,
            shared: None,
            refused_at: None,
        }
    }

    /// Give the worker the station's config and state (automatic mode, link state).
    pub fn with_shared(mut self, shared: SharedConfig) -> Self {
        self.shared = Some(shared);
        self
    }

    fn set_connected(&mut self, connected: bool) {
        self.connected = connected;
        if let Some(shared) = &self.shared {
            let mut state = shared.state_write();
            state.telemetry_link.connected = connected;
        }
    }

    /// Remember (or forget) that the address the Brew server gave refused the login, and tell
    /// the dashboard.
    fn set_refused(&mut self, at: Option<u64>) {
        self.refused_at = at;
        if let Some(shared) = &self.shared {
            let mut state = shared.state_write();
            state.telemetry_link.refused = at.is_some();
        }
    }

    /// The Brew login count an automatic link goes by, `None` in manual mode.
    fn automatic_generation(&self) -> Option<u64> {
        let shared = self.shared.as_ref()?;
        shared.config().telemetry.as_ref().filter(|t| t.automatic)?;
        Some(shared.state_read().link_announce.generation)
    }

    /// A new Brew login lets a refused automatic link try once more.
    fn forget_old_refusal(&mut self) {
        if self.refused_at.is_some() && self.automatic_generation() != self.refused_at {
            self.set_refused(None);
        }
    }

    /// Manual mode: always. Automatic mode: only to the address the Brew server gave the
    /// current Brew login (`link-announce`), and not again after that address refused the login,
    /// until the next Brew login. The link stays up while Brew is down.
    fn connect_allowed(&self) -> bool {
        if self.live.as_ref().is_some_and(|link| !link.is_current()) {
            return false;
        }
        let Some(shared) = &self.shared else { return true };
        let cfg = shared.config();
        if !cfg.telemetry.as_ref().is_some_and(|t| t.automatic) {
            return true;
        }
        let state = shared.state_read();
        let announce = &state.link_announce;
        self.refused_at != Some(announce.generation)
            && matches!(crate::auto_link::auto_state(&cfg, announce, AutoLink::Telemetry), Some(AutoLinkState::Address { .. }))
    }

    /// Follow the configuration: reconnect with new settings, or stop sending when removed.
    /// `enabled` is whether the link is configured now.
    pub fn with_live(mut self, live: LiveLink<(T, TelemetryOptions)>, enabled: bool) -> Self {
        self.live = Some(live);
        self.enabled = enabled;
        self
    }

    pub fn with_options(mut self, options: TelemetryOptions) -> Self {
        self.options = options;
        self
    }

    /// Reject state queued before reconnect and reports disabled for this receiver.
    fn forwards_snapshot(&self, event: &TelemetryEvent) -> bool {
        let (generation, enabled) = match event {
            TelemetryEvent::RadioStateSnapshot { generation, .. } | TelemetryEvent::CellControlSnapshot { generation, .. } => {
                (*generation, self.options.radio_state_snapshot)
            }
            TelemetryEvent::SysResourceSnapshot { generation, .. } => {
                (*generation, self.options.report_system_resources)
            }
            _ => return true,
        };
        enabled && generation == self.snapshot_generation
    }

    fn apply_live(&mut self) -> bool {
        let Some(change) = self.live.as_mut().and_then(LiveLink::poll) else {
            return false;
        };
        self.transport.disconnect();
        // Drain events queued for the previous profile. Bound the work even with active producers.
        for _ in 0..TELEMETRY_QUEUE_CAP {
            if self.source.try_recv().is_none() {
                break;
            }
        }
        self.set_connected(false);
        self.set_refused(None);
        self.latency_observed_at = None;
        self.last_connect_attempt = None;
        match change {
            Some((transport, options)) => {
                tracing::info!("Telemetry: settings or address changed, reconnecting");
                self.transport = transport;
                self.options = options;
                self.enabled = true;
            }
            None => {
                tracing::info!("Telemetry: switched off or no address to connect to, link closed");
                self.enabled = false;
                self.options = TelemetryOptions::default();
            }
        }
        true
    }

    pub fn run(&mut self) {
        tracing::debug!("Telemetry worker started");
        self.apply_live();
        if self.enabled {
            self.try_connect();
        }

        loop {
            // Block for up to POLL_TIMEOUT waiting for an event.
            // On timeout we still run maintenance (heartbeat / reconnect).
            let poll_timeout = if self.connected && self.options.report_link_latency {
                RTT_POLL_TIMEOUT
            } else {
                POLL_TIMEOUT
            };
            let received = self.source.recv_timeout(poll_timeout);
            let changed = self.apply_live();
            self.forget_old_refusal();
            match received {
                RecvEvent::Event(event) if !changed => self.forward_queued_event(event),
                RecvEvent::Event(_) => {}
                RecvEvent::Timeout => {
                    // No event — fall through to heartbeat maintenance
                }
                RecvEvent::Closed => {
                    tracing::debug!("Telemetry worker: all sinks dropped, shutting down");
                    break;
                }
            }

            if !self.enabled {
                continue;
            }
            if self.connected && !self.connect_allowed() {
                // The Brew profile changed under an automatic link: it belongs to the old login.
                self.transport.disconnect();
                self.set_connected(false);
                continue;
            }
            // Drive transport heartbeat: receive_reliable() sends pings and checks timeouts
            self.drive_heartbeat();

            // Detect fresh disconnection
            if !self.transport.is_connected() && self.connected {
                tracing::warn!("Telemetry transport disconnected");
                self.set_connected(false);
            }

            // Periodically retry connection when disconnected
            if !self.connected && self.reconnect_due() {
                self.try_connect();
            }
        }

        self.transport.disconnect();
        tracing::info!("Telemetry worker exiting");
    }

    fn reconnect_due(&self) -> bool {
        self.last_connect_attempt.is_none_or(|last| last.elapsed() >= RECONNECT_DELAY)
    }

    fn forward_queued_event(&mut self, event: TelemetryEvent) {
        if !self.enabled || is_local_only(&event) || matches!(event, TelemetryEvent::TelemetryLinkLatency { .. }) {
            return;
        }
        tracing::debug!("telemetry event received: {:?}", event);
        self.forward_event(&event);
    }

    fn forward_event(&mut self, event: &TelemetryEvent) {
        if !self.connected {
            // Events keep arriving during an outage. They must not bypass reconnect backoff.
            if !self.reconnect_due() {
                return;
            }
            self.try_connect();
        }
        if !self.connected || !self.forwards_snapshot(event) {
            return;
        }

        let codec = TelemetryCodecJson;
        let payload = codec.encode(event);
        if let Err(e) = self.transport.send_reliable(&payload) {
            tracing::warn!("Telemetry transport send failed: {}, will reconnect", e);
            self.transport.disconnect();
            self.set_connected(false);
        }
    }

    /// Call `receive_reliable()` on the transport to drive its internal
    /// heartbeat machinery (ping/pong, timeout detection).
    /// Any unexpected inbound messages are logged and discarded.
    fn drive_heartbeat(&mut self) {
        if !self.connected {
            return;
        }

        let msgs = self.transport.receive_reliable();
        for msg in msgs {
            tracing::trace!(
                "Telemetry: unexpected inbound message ({} bytes) from {:?}",
                msg.payload.len(),
                msg.source
            );
        }

        // After receive_reliable, transport may have detected a timeout.
        // Note: we only log here; the run() loop handles the state transition
        // and reconnection to avoid conflicting with its own detection logic.
        if !self.transport.is_connected() {
            tracing::warn!("Telemetry transport heartbeat timeout detected");
            return;
        }

        if self.options.report_link_latency {
            let now = Instant::now();
            let rtt = self.transport.take_heartbeat_rtt().filter(|rtt| *rtt <= LINK_LATENCY_TIMEOUT);
            let report_unknown = self
                .latency_observed_at
                .is_some_and(|observed| now.duration_since(observed) >= LINK_LATENCY_TIMEOUT);
            if rtt.is_some() || report_unknown {
                self.latency_observed_at = rtt.map(|_| now);
                self.forward_event(&TelemetryEvent::TelemetryLinkLatency {
                    rtt_ms: rtt.map(|rtt| rtt.as_millis() as u32),
                    source: LINK_LATENCY_SOURCE.into(),
                });
            }
        }
    }

    fn try_connect(&mut self) {
        if !self.connect_allowed() {
            return;
        }
        self.last_connect_attempt = Some(Instant::now());
        // The Brew login this attempt belongs to, read before the handshake.
        let generation = self.automatic_generation();
        match self.transport.connect() {
            Ok(()) => {
                if !self.connect_allowed() {
                    self.transport.disconnect();
                    self.set_connected(false);
                    tracing::warn!("Telemetry suspended: the link changed during the connect");
                    return;
                }
                tracing::info!("Telemetry transport connected");
                self.set_connected(true);
                // Announce the release first so the server can label this BTS. Sent directly, not
                // via forward_event, which reconnects on failure and would recurse.
                let payload = TelemetryCodecJson.encode(&TelemetryEvent::station_version());
                if let Err(e) = self.transport.send_reliable(&payload) {
                    tracing::warn!("Telemetry version announce failed: {}, will reconnect", e);
                    self.set_connected(false);
                    self.transport.disconnect();
                } else {
                    self.snapshot_generation = self.source.request_radio_snapshot();
                    self.latency_observed_at = self.options.report_link_latency.then(Instant::now);
                }
            }
            Err(e) => {
                self.set_connected(false);
                if let (Some(generation), NetworkError::WebSocketUnauthorized) = (generation, &e)
                    && self.connect_allowed()
                {
                    // The server gave this address but does not take the Brew login there: the
                    // login is not released for telemetry. The next Brew login says whether that
                    // changed.
                    tracing::warn!("Telemetry: the address given by the Brew server refused the Brew login (HTTP 401), not trying again until the next Brew login");
                    self.set_refused(Some(generation));
                    return;
                }
                tracing::warn!("Telemetry transport connection failed: {}, will retry in {:?}", e, RECONNECT_DELAY);
            }
        }
    }
}

/// Spectrum + constellation snapshots (`TxVisual`, ~5 KB five times a second per cell) only feed
/// the local RF page; the telemetry server has no use for them, so they stay off the backhaul.
/// The slow RF metrics (`TxQuality`, `SdrHealth`) are still sent.
fn is_local_only(event: &TelemetryEvent) -> bool {
    matches!(
        event,
        TelemetryEvent::TxVisual { .. }
            | TelemetryEvent::BrewServerNotice { .. }
            | TelemetryEvent::CellRf {
                event: CellRfEvent::TxVisual { .. },
                ..
            }
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tetra_core::debug::setup_logging_verbose;

    use super::*;
    use crate::net_telemetry::channel::telemetry_channel;
    use crate::network::transports::NetworkAddress;
    use crate::network::transports::mock::MockTransport;
    use crate::network::transports::quic::QuicTransport;
    use crate::network::transports::websocket::{WebSocketTransport, WebSocketTransportConfig};

    #[test]
    fn local_only_events_stay_off_the_wire_and_everything_else_is_sent_unchanged() {
        let fixture = include_str!("fixtures/native-station-monitoring.json");
        let mut events: Vec<TelemetryEvent> = serde_json::from_str(fixture).unwrap();
        events.push(TelemetryEvent::SdsLog {
            direction: "rx".into(),
            source_issi: 2680001,
            dest_issi: 2680002,
            is_group: false,
            protocol_id: 130,
            text: "TESTE-SDS-PRIVADO".into(),
            message_ref: None,
        });
        events.push(TelemetryEvent::SiteLocation {
            name: None,
            lat: 38.8,
            lon: -9.1,
        });

        events.push(TelemetryEvent::BrewServerNotice {
            seq: 1,
            started_ms: 100,
            update: true,
            phase: 1,
            from: "before".into(),
            to: "after".into(),
        });

        {
            let (_, source) = telemetry_channel();
            let mut worker = TelemetryWorker::new(source, MockTransport::new()).with_options(TelemetryOptions {
                report_link_latency: true,
                radio_state_snapshot: true,
                report_system_resources: true,
            });
            worker.try_connect();
            worker.snapshot_generation = 7; // Fixture generation.
            for event in events.iter().cloned() {
                worker.forward_queued_event(event);
            }
            let wire: Vec<serde_json::Value> = worker
                .transport
                .sent_payloads()
                .iter()
                .map(|bytes| serde_json::from_slice(bytes).unwrap())
                .collect();
            for name in [
                "SysResourceSnapshot",
                "GroupCallStarted",
                "CellControlSnapshot",
            ] {
                assert!(wire.iter().any(|event| event.get(name).is_some()), "{name}");
            }
            assert!(!wire.iter().any(|event| event.get("BrewServerNotice").is_some()));
            assert!(!wire.iter().any(|event| event.get("TelemetryLinkLatency").is_some()));
            for name in ["SdsLog", "SiteLocation", "IndividualCallStarted", "IndividualCallEnded"] {
                assert!(wire.iter().any(|event| event.get(name).is_some()), "{name}");
            }
            let group_floor = |event: &serde_json::Value| event["CallSpeakerChanged"]["is_group"].as_bool();
            assert!(wire.iter().any(|event| group_floor(event) == Some(true)));
            assert!(wire.iter().any(|event| group_floor(event) == Some(false)));
            let voice = wire.iter().filter_map(|event| event.get("TsVoiceActivity"));
            assert!(voice.clone().any(|event| !event["speaker_issi"].is_null()));
            assert!(voice.count() > 0);
            let cells = wire.iter().find_map(|event| event.get("CellsSnapshot")).unwrap();
            let cell = &cells["cells"][0];
            assert_eq!(cell["main_carrier"], 1527);
            assert!(!cell["device"].is_null());
            assert!(!cell["rf_detail"].is_null());
            let system = wire.iter().find_map(|event| event.get("SysHealth")).unwrap();
            let sensors = system["sensors"].as_array().unwrap();
            assert!(sensors.iter().any(|s| s["name"] == "cpu_thermal temp1"));
            assert!(sensors.iter().any(|s| s["name"] == "rp1_adc temp1"));
            assert!(sensors.iter().any(|s| s["name"] == "SYNTHETIC-PRIVATE-SENSOR"));
        }
    }

    #[test]
    fn live_link_replaces_endpoint_and_options_together() {
        use tetra_config::bluestation::{SharedConfig, debug_with_secrets, parsing};

        let config = |telemetry: &str| {
            parsing::from_toml_str(&format!(
                "{}\n[brew]\nhost='brew.example'\ntls=true\nusername=1000001\npassword='test'\n{}",
                include_str!("../../../../example_config/config.toml"),
                telemetry
            ))
            .unwrap()
        };
        let manual = "[telemetry]\nhost='manual.example'\nport=443\nuse_tls=true\n";
        let other = "[telemetry]\nhost='other.example'\nport=443\nuse_tls=true\nradio_state_snapshot=true\n";
        let shared = SharedConfig::from_parts(config(manual), None);
        let live = LiveLink::new(
            shared.clone(),
            |cfg| debug_with_secrets(&cfg.telemetry),
            Box::new(|cfg| {
                let t = cfg.telemetry.as_ref()?;
                let transport = MockTransport::new().with_brew_extensions(&[t.host.as_str()]);
                Some((
                    transport,
                    TelemetryOptions {
                        report_link_latency: t.report_link_latency,
                        radio_state_snapshot: t.radio_state_snapshot,
                        report_system_resources: t.report_system_resources,
                    },
                ))
            }),
        );
        let (sink, source) = telemetry_channel();
        let mut worker = TelemetryWorker::new(source, MockTransport::new().with_brew_extensions(&["manual.example"])).with_live(live, true);
        let site = || TelemetryEvent::SiteLocation {
            name: None,
            lat: 38.8,
            lon: -9.1,
        };
        worker.forward_queued_event(site());
        assert_eq!(worker.transport.sent_payloads().len(), 2);
        sink.send(site());

        shared.replace_config(config(other)).unwrap();
        assert!(worker.apply_live());
        assert!(worker.options.radio_state_snapshot);
        assert_eq!(worker.transport.server_brew_extensions(), ["other.example"]);
        assert!(
            worker.source.try_recv().is_none(),
            "the former endpoint's queue must not cross to the new one"
        );
        assert!(worker.transport.sent_payloads().is_empty());
        worker.forward_queued_event(TelemetryEvent::MsRegistration { issi: 2680001 });
        assert_eq!(worker.transport.sent_payloads().len(), 2); // Version then registration.

        // Off closes the link.
        shared.replace_config(config("[telemetry]\nenabled=false\n")).unwrap();
        assert!(worker.apply_live());
        let snapshot = sink.radio_snapshot_generation();
        worker.forward_queued_event(TelemetryEvent::MsRegistration { issi: 2680002 });
        assert!(!worker.enabled && !worker.connected && !worker.transport.is_connected());
        assert_eq!(sink.radio_snapshot_generation(), snapshot);
        assert!(!worker.options.radio_state_snapshot);

        shared.replace_config(config(manual)).unwrap();
        assert!(worker.apply_live());
        assert_eq!(worker.transport.server_brew_extensions(), ["manual.example"]);
        worker.forward_queued_event(site());
        assert_eq!(worker.transport.sent_payloads().len(), 2);
    }

    /// A station (Brew login 1000001 on brew.example:443) with the given `[telemetry]` section
    /// and its worker, wired as the service does it. The mock transport of a target carries the
    /// target as an "extension", so a test can see where the worker would connect.
    fn station(telemetry: &str) -> (tetra_config::bluestation::SharedConfig, TelemetryWorker<MockTransport>, crate::net_telemetry::channel::TelemetrySink) {
        use tetra_config::bluestation::{SharedConfig, parsing};
        let cfg = parsing::from_toml_str(&format!(
            "{}\n[brew]\nhost='brew.example'\nport=443\ntls=true\nusername=1000001\npassword='test'\n{telemetry}",
            include_str!("../../../../example_config/config.toml"),
        ))
        .unwrap();
        let shared = SharedConfig::from_parts(cfg, None);
        let (live, first) = crate::auto_link::live_link(&shared, AutoLink::Telemetry, |cfg, target| {
            let t = cfg.telemetry.as_ref()?;
            if t.automatic {
                assert!(target.use_tls && target.ca_cert.is_none());
                assert_eq!(target.credentials, Some(("1000001".to_string(), "test".to_string())), "the Brew login, nothing else");
            }
            let options = TelemetryOptions { radio_state_snapshot: t.radio_state_snapshot, ..Default::default() };
            Some((MockTransport::new().with_brew_extensions(&[&format!("{}:{}", target.host, target.port)]), options))
        });
        let enabled = first.is_some();
        let (transport, options) = first.unwrap_or_else(|| (MockTransport::new(), TelemetryOptions::default()));
        let (sink, source) = telemetry_channel();
        let worker = TelemetryWorker::new(source, transport).with_options(options).with_shared(shared.clone()).with_live(live, enabled);
        (shared, worker, sink)
    }

    const ME: (&str, u16, &str) = ("brew.example", 443, "1000001");

    /// What the Brew server answered to the login `(host, port, user)`.
    fn brew_answer(shared: &tetra_config::bluestation::SharedConfig, login: (&str, u16, &str), telemetry: Option<&str>) {
        shared.state_write().link_announce.replace(Some((login.0.into(), login.1, login.2.into())), true, telemetry, None);
    }

    /// One turn of the worker's loop without the waiting: an event arrives.
    fn turn(worker: &mut TelemetryWorker<MockTransport>) {
        worker.apply_live();
        worker.forget_old_refusal();
        worker.forward_queued_event(TelemetryEvent::MsRegistration { issi: 2680001 });
    }

    fn target_of(worker: &TelemetryWorker<MockTransport>) -> Option<&str> {
        worker.transport.server_brew_extensions().first().map(String::as_str)
    }

    #[test]
    fn automatic_telemetry_connects_only_where_the_brew_login_was_told() {
        let (shared, mut worker, _sink) = station("[telemetry]\nautomatic=true\nradio_state_snapshot=true\n");
        // No Brew login yet: nothing is built in, nothing connects, events are dropped.
        turn(&mut worker);
        worker.try_connect();
        assert!(!worker.enabled && !worker.connected && worker.transport.connects() == 0);
        // The answer to another login, a login that is not released, a server that says nothing.
        for (login, answer) in [(("old.example", 443, "1000001"), Some("wss://tel.old.example:9002/")), (ME, Some("denied")), (ME, None), (ME, Some("ws://tel.example:9002/"))] {
            brew_answer(&shared, login, answer);
            turn(&mut worker);
            assert!(!worker.enabled && !worker.connected && worker.transport.connects() == 0, "{login:?} {answer:?}");
        }
        // The address for this login.
        brew_answer(&shared, ME, Some("wss://tel.example:9002/"));
        turn(&mut worker);
        assert!(worker.connected && worker.options.radio_state_snapshot);
        assert_eq!(target_of(&worker), Some("tel.example:9002"));
        assert_eq!(worker.transport.sent_payloads().len(), 2, "version, then the event");
        assert!(shared.state_read().telemetry_link.connected);
        // The next Brew login gives the same address: the connection is left alone.
        brew_answer(&shared, ME, Some("wss://tel.example:9002/"));
        turn(&mut worker);
        assert!(worker.connected && worker.transport.connects() == 1 && worker.transport.sent_payloads().len() == 3);
        // Another address: the link moves. Not released any more: it closes and stays quiet.
        brew_answer(&shared, ME, Some("wss://tel2.example/"));
        turn(&mut worker);
        assert_eq!((worker.connected, target_of(&worker)), (true, Some("tel2.example:443")));
        brew_answer(&shared, ME, Some("denied"));
        turn(&mut worker);
        turn(&mut worker);
        assert!(!worker.enabled && !worker.connected && !shared.state_read().telemetry_link.connected);
    }

    #[test]
    fn a_refused_automatic_telemetry_login_waits_for_the_next_brew_login() {
        let (shared, mut worker, _sink) = station("[telemetry]\nautomatic=true\n");
        brew_answer(&shared, ME, Some("wss://tel.example:9002/"));
        worker.apply_live();
        worker.transport.fail_next_connect(NetworkError::WebSocketUnauthorized);
        turn(&mut worker);
        assert!(!worker.connected && worker.transport.connects() == 1 && shared.state_read().telemetry_link.refused);
        // However many events arrive and however long it waits: no second knock.
        for _ in 0..5 {
            worker.last_connect_attempt = None;
            turn(&mut worker);
            worker.try_connect();
        }
        assert!(!worker.connected && worker.transport.connects() == 1, "not asked again");
        // The next Brew login lets it ask once more.
        brew_answer(&shared, ME, Some("wss://tel.example:9002/"));
        turn(&mut worker);
        assert!(worker.connected && worker.transport.connects() == 2);
        assert!(!shared.state_read().telemetry_link.refused && shared.state_read().telemetry_link.connected);
        // Any other failure is retried as before.
        worker.transport.disconnect();
        worker.set_connected(false);
        worker.transport.fail_next_connect(NetworkError::ConnectionFailed("down".into()));
        worker.last_connect_attempt = None;
        turn(&mut worker);
        assert!(!worker.connected && !shared.state_read().telemetry_link.refused);
        worker.last_connect_attempt = None;
        turn(&mut worker);
        assert!(worker.connected && worker.transport.connects() == 4);
    }

    #[test]
    fn manual_telemetry_ignores_the_brew_server_and_retries_a_refused_login() {
        let (shared, mut worker, _sink) = station("[telemetry]\nhost='manual.example'\nport=8443\nuse_tls=true\n");
        assert!(worker.enabled);
        assert_eq!(target_of(&worker), Some("manual.example:8443"));
        // Whatever the Brew server says, before and after a connect.
        brew_answer(&shared, ME, Some("denied"));
        for n in 1..=3 {
            worker.transport.fail_next_connect(NetworkError::WebSocketUnauthorized);
            worker.last_connect_attempt = None;
            turn(&mut worker);
            assert!(!worker.connected && worker.transport.connects() == n && !shared.state_read().telemetry_link.refused);
        }
        worker.last_connect_attempt = None;
        turn(&mut worker);
        assert!(worker.connected);
        brew_answer(&shared, ME, Some("wss://tel.example:9002/"));
        turn(&mut worker);
        assert_eq!((worker.connected, target_of(&worker), worker.transport.connects()), (true, Some("manual.example:8443"), 4));
    }

    #[test]
    fn queued_events_cannot_bypass_reconnect_backoff() {
        let (_, source) = telemetry_channel();
        let mut worker = TelemetryWorker::new(source, MockTransport::new());
        worker.last_connect_attempt = Some(Instant::now());
        for _ in 0..4096 {
            worker.forward_event(&TelemetryEvent::MsRegistration { issi: 1234 });
        }
        assert!(!worker.connected);
        assert!(worker.transport.sent_payloads().is_empty());
        worker.last_connect_attempt = Some(Instant::now() - RECONNECT_DELAY);
        worker.forward_event(&TelemetryEvent::MsRegistration { issi: 1234 });
        assert!(worker.connected);
        assert_eq!(worker.transport.sent_payloads().len(), 2); // Version then the current event.
    }

    #[test]
    fn radio_snapshot_is_requested_after_each_successful_connect() {
        let (sink, source) = telemetry_channel();
        let mut worker = TelemetryWorker::new(source, MockTransport::new());
        worker.try_connect();
        assert_eq!(sink.radio_snapshot_generation(), 1);
        worker.transport.disconnect();
        worker.try_connect();
        assert_eq!(sink.radio_snapshot_generation(), 2);
        assert_eq!(worker.transport.sent_payloads().len(), 2);
        for payload in worker.transport.sent_payloads() {
            assert!(matches!(
                TelemetryCodecJson.decode(payload).unwrap(),
                TelemetryEvent::StationVersion { .. }
            ));
        }
    }

    #[test]
    fn snapshot_opt_in_and_generation_gate_reports() {
        let (_, source) = telemetry_channel();
        let mut worker = TelemetryWorker::new(source, MockTransport::new());
        worker.try_connect();
        let control = TelemetryEvent::CellControlSnapshot {
            cell: 0,
            generation: 1,
            mcch_slots: vec![],
        };
        let resources = |generation| TelemetryEvent::SysResourceSnapshot {
            generation, cpu_logical_cores: None, cpu_busy_percent: None, memory_total_bytes: None,
            memory_available_bytes: None, board_model: None, memory_installed_bytes: None,
        };
        assert!(!worker.forwards_snapshot(&control));
        assert!(!worker.forwards_snapshot(&resources(1)));
        worker.options.radio_state_snapshot = true;
        assert!(worker.forwards_snapshot(&control));
        assert!(!worker.forwards_snapshot(&resources(1)));
        worker.options.report_system_resources = true;
        assert!(worker.forwards_snapshot(&resources(1)));
        worker.try_connect();
        assert!(!worker.forwards_snapshot(&control));
        assert!(!worker.forwards_snapshot(&resources(1)));
        assert!(worker.forwards_snapshot(&resources(2)));
    }

    #[test]
    fn radio_snapshot_queued_before_reconnect_is_not_forwarded_as_fresh() {
        let (_, source) = telemetry_channel();
        let mut worker = TelemetryWorker::new(source, MockTransport::new()).with_options(TelemetryOptions {
            radio_state_snapshot: true,
            ..Default::default()
        });
        let snapshot = |generation| TelemetryEvent::RadioStateSnapshot {
            cell: 0,
            generation,
            radios: vec![],
        };
        worker.try_connect();
        worker.forward_event(&snapshot(0));
        assert_eq!(worker.transport.sent_payloads().len(), 1); // StationVersion only.
        worker.forward_event(&snapshot(1));
        assert_eq!(worker.transport.sent_payloads().len(), 2);
        worker.transport.disconnect();
        worker.connected = false;
        worker.last_connect_attempt = Some(Instant::now() - RECONNECT_DELAY);
        worker.forward_event(&snapshot(1)); // Held old event itself triggers reconnect.
        assert_eq!(worker.snapshot_generation, 2);
        assert_eq!(worker.transport.sent_payloads().len(), 3); // New StationVersion, no old snapshot.
        worker.forward_event(&snapshot(2));
        assert_eq!(worker.transport.sent_payloads().len(), 4);
        let last = TelemetryCodecJson.decode(worker.transport.sent_payloads().last().unwrap()).unwrap();
        assert!(matches!(last, TelemetryEvent::RadioStateSnapshot { generation: 2, .. }));
    }

    #[test]
    fn control_snapshot_queued_before_reconnect_is_not_forwarded_as_fresh() {
        let (_, source) = telemetry_channel();
        let mut worker = TelemetryWorker::new(source, MockTransport::new()).with_options(TelemetryOptions {
            radio_state_snapshot: true,
            ..Default::default()
        });
        let snapshot = |generation| TelemetryEvent::CellControlSnapshot {
            cell: 1,
            generation,
            mcch_slots: vec![],
        };
        worker.try_connect();
        worker.forward_event(&snapshot(0));
        assert_eq!(worker.transport.sent_payloads().len(), 1);
        worker.forward_event(&snapshot(1));
        assert_eq!(worker.transport.sent_payloads().len(), 2);
        worker.transport.disconnect();
        worker.connected = false;
        worker.last_connect_attempt = Some(Instant::now() - RECONNECT_DELAY);
        worker.forward_event(&snapshot(1));
        assert_eq!(worker.snapshot_generation, 2);
        assert_eq!(worker.transport.sent_payloads().len(), 3); // New version, no stale role report.
        worker.forward_event(&snapshot(2));
        let last = TelemetryCodecJson.decode(worker.transport.sent_payloads().last().unwrap()).unwrap();
        assert!(matches!(
            last,
            TelemetryEvent::CellControlSnapshot {
                cell: 1,
                generation: 2,
                ..
            }
        ));
    }

    #[test]
    fn system_resource_snapshot_queued_before_reconnect_is_not_forwarded_as_fresh() {
        let (_, source) = telemetry_channel();
        let mut worker = TelemetryWorker::new(source, MockTransport::new()).with_options(TelemetryOptions {
            report_system_resources: true,
            ..Default::default()
        });
        let snapshot = |generation| TelemetryEvent::SysResourceSnapshot {
            generation,
            cpu_logical_cores: Some(4),
            cpu_busy_percent: Some(25.0),
            memory_total_bytes: Some(8192),
            memory_available_bytes: Some(4096),
            board_model: None,
            memory_installed_bytes: None,
        };
        worker.try_connect();
        worker.forward_event(&snapshot(1));
        assert_eq!(worker.transport.sent_payloads().len(), 2);
        worker.transport.disconnect();
        worker.connected = false;
        worker.last_connect_attempt = Some(Instant::now() - RECONNECT_DELAY);
        worker.forward_event(&snapshot(1));
        assert_eq!(worker.snapshot_generation, 2);
        assert_eq!(worker.transport.sent_payloads().len(), 3); // Version only; no stale resources.
        worker.forward_event(&snapshot(2));
        assert_eq!(worker.transport.sent_payloads().len(), 4);
    }

    #[test]
    fn test_worker_forwards_events_and_exits() {
        setup_logging_verbose();
        let (sink, source) = telemetry_channel();

        let handle = std::thread::spawn(move || {
            let mut worker = TelemetryWorker::new(source, MockTransport::new());
            worker.run();
        });

        sink.send(TelemetryEvent::MsRegistration { issi: 1234 });

        sink.send(TelemetryEvent::MsDeregistration { issi: 1234 });

        drop(sink);
        handle.join().expect("telemetry worker panicked");
    }

    /// Integration test: spins up a TelemetryWorker with a real WebSocketTransport
    /// connected to a locally running `bluestation-telemetry` on `ws://127.0.0.1:9001`.
    /// Mirrors `test_worker_forwards_events_and_exits` but goes over the network.
    ///
    /// Run with: `cargo test -p tetra-entities -- --ignored test_websocket_to_telemetry_endpoint`
    #[test]
    #[ignore] // Not run by default as it requires a running local listener
    fn test_websocket_to_telemetry_endpoint() {
        setup_logging_verbose();

        let config = WebSocketTransportConfig {
            host: "127.0.0.1".to_string(),
            port: 9001,
            use_tls: false,
            digest_auth_credentials: None,
            basic_auth_credentials: None,
            endpoint_path: "/".to_string(),
            subprotocol: None,
            user_agent: "bluestation-test".to_string(),
            heartbeat_interval: Duration::from_secs(10),
            heartbeat_timeout: Duration::from_secs(30),
            custom_root_certs: None,
        };

        let (sink, source) = telemetry_channel();

        let handle = std::thread::spawn(move || {
            let transport = WebSocketTransport::new(config);
            let mut worker = TelemetryWorker::new(source, transport);
            worker.run();
            // The queue can close normally after a failed handshake or write.
            // Check the last send status before accepting this integration run.
            assert!(worker.connected, "telemetry handshake or send failed");
        });

        sink.send(TelemetryEvent::MsRegistration { issi: 1234 });

        sink.send(TelemetryEvent::MsDeregistration { issi: 1234 });

        drop(sink);
        handle.join().expect("telemetry worker panicked");
    }

    /// Integration test: spins up a TelemetryWorker with a real QuicTransport
    /// connected to a locally running `bluestation-telemetry-quic` on `127.0.0.1:4434`.
    /// Mirrors `test_worker_forwards_events_and_exits` but goes over QUIC.
    ///
    /// Run with: `cargo test -p tetra-entities -- --ignored test_quic_to_telemetry_endpoint`
    #[test]
    #[ignore] // Not run by default as it requires a running local QUIC listener
    fn test_quic_to_telemetry_endpoint() {
        setup_logging_verbose();

        let runtime = tokio::runtime::Runtime::new().expect("failed to create tokio runtime");

        let server_addr = NetworkAddress::Udp {
            host: "127.0.0.1".to_string(),
            port: 4434,
        };

        let transport = QuicTransport::new(
            server_addr,
            Duration::from_secs(5),
            true, // skip cert verification for self-signed test cert
            runtime,
        )
        .expect("failed to create QUIC transport");

        let (sink, source) = telemetry_channel();

        let handle = std::thread::spawn(move || {
            let mut worker = TelemetryWorker::new(source, transport);
            worker.run();
            // The queue can close normally after a failed handshake or write.
            // Check the last send status before accepting this integration run.
            assert!(worker.connected, "telemetry handshake or send failed");
        });

        sink.send(TelemetryEvent::MsRegistration { issi: 1234 });

        sink.send(TelemetryEvent::MsDeregistration { issi: 1234 });

        drop(sink);
        handle.join().expect("telemetry worker panicked");
    }

    /// Integration test: connect to localhost:19001 with correct Basic Auth credentials.
    ///
    /// Requires a running telemetry service:
    /// ```sh
    /// printf 'testuser:testpass\n' > /tmp/test_authfile.txt
    /// ./target/debug/bluestation-telemetry-service --listen 127.0.0.1:19001 --auth-file /tmp/test_authfile.txt
    /// ```
    ///
    /// Run: `cargo test -p tetra-entities -- --ignored test_basic_auth_accepted`
    #[test]
    #[ignore]
    fn test_basic_auth_accepted() {
        setup_logging_verbose();

        let config = WebSocketTransportConfig {
            host: "127.0.0.1".to_string(),
            port: 19001,
            use_tls: false,
            digest_auth_credentials: None,
            basic_auth_credentials: Some(("testuser".to_string(), "testpass".to_string())),
            endpoint_path: "/".to_string(),
            subprotocol: Some(crate::net_telemetry::TELEMETRY_PROTOCOL_VERSION.to_string()),
            user_agent: "bluestation-test".to_string(),
            heartbeat_interval: Duration::from_secs(10),
            heartbeat_timeout: Duration::from_secs(30),
            custom_root_certs: None,
        };

        let mut transport = WebSocketTransport::new(config);
        let result = transport.connect();
        assert!(result.is_ok(), "connect with valid Basic Auth should succeed: {:?}", result);
        assert!(transport.is_connected());
    }

    /// Integration test: connect to localhost:19001 with wrong credentials (should be rejected).
    ///
    /// Run: `cargo test -p tetra-entities -- --ignored test_basic_auth_rejected`
    #[test]
    #[ignore]
    fn test_basic_auth_rejected() {
        setup_logging_verbose();

        let config = WebSocketTransportConfig {
            host: "127.0.0.1".to_string(),
            port: 19001,
            use_tls: false,
            digest_auth_credentials: None,
            basic_auth_credentials: Some(("wrong".to_string(), "creds".to_string())),
            endpoint_path: "/".to_string(),
            subprotocol: Some(crate::net_telemetry::TELEMETRY_PROTOCOL_VERSION.to_string()),
            user_agent: "bluestation-test".to_string(),
            heartbeat_interval: Duration::from_secs(10),
            heartbeat_timeout: Duration::from_secs(30),
            custom_root_certs: None,
        };

        let mut transport = WebSocketTransport::new(config);
        let result = transport.connect();
        assert!(result.is_err(), "connect with wrong credentials should fail");
    }

    /// Integration test: connect without credentials to an auth-required endpoint (should fail).
    ///
    /// Run: `cargo test -p tetra-entities -- --ignored test_basic_auth_missing`
    #[test]
    #[ignore]
    fn test_basic_auth_missing() {
        setup_logging_verbose();

        let config = WebSocketTransportConfig {
            host: "127.0.0.1".to_string(),
            port: 19001,
            use_tls: false,
            digest_auth_credentials: None,
            basic_auth_credentials: None,
            endpoint_path: "/".to_string(),
            subprotocol: Some(crate::net_telemetry::TELEMETRY_PROTOCOL_VERSION.to_string()),
            user_agent: "bluestation-test".to_string(),
            heartbeat_interval: Duration::from_secs(10),
            heartbeat_timeout: Duration::from_secs(30),
            custom_root_certs: None,
        };

        let mut transport = WebSocketTransport::new(config);
        let result = transport.connect();
        assert!(result.is_err(), "connect without credentials to auth endpoint should fail");
    }
}

#[cfg(test)]
#[path = "worker_latency_tests.rs"]
mod latency_tests;
