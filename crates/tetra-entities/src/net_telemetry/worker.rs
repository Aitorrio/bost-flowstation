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

use tetra_config::bluestation::SharedConfig;

use crate::{
    live_link::LiveLink,
    net_telemetry::{
        channel::{RecvEvent, TelemetrySource},
        codec::TelemetryCodecJson,
        events::{CellRfEvent, TelemetryEvent},
    },
    network::transports::NetworkTransport,
};

/// How long to block waiting for a telemetry event before running a
/// maintenance cycle (heartbeat, reconnect check, etc.).
const POLL_TIMEOUT: Duration = Duration::from_millis(500);
/// Shorter polls ensure read scheduling does not dominate a measured WebSocket RTT.
const RTT_POLL_TIMEOUT: Duration = Duration::from_millis(20);

/// How long to wait between reconnection attempts when the transport is down.
const RECONNECT_DELAY: Duration = Duration::from_secs(15);
const LINK_LATENCY_TIMEOUT: Duration = Duration::from_secs(3);

pub struct TelemetryWorker<T: NetworkTransport> {
    source: TelemetrySource,
    transport: T,
    connected: bool,
    last_connect_attempt: Option<Instant>,
    /// Follows the `[telemetry]` section at run time (see [`LiveLink`]).
    live: Option<LiveLink<T>>,
    /// False while no `[telemetry]` section is configured: events are dropped, nothing connects.
    enabled: bool,
    cfg: Option<SharedConfig>,
    snapshot_generation: u64,
    /// Once the link stops returning Pongs, report unknown once and wait for recovery.
    latency_observed_at: Option<Instant>,
}

impl<T: NetworkTransport> TelemetryWorker<T> {
    pub fn new(source: TelemetrySource, transport: T) -> Self {
        Self {
            source,
            transport,
            connected: false,
            last_connect_attempt: None,
            live: None,
            enabled: true,
            cfg: None,
            snapshot_generation: 0,
            latency_observed_at: None,
        }
    }

    /// Follow the configuration: reconnect with new settings, or stop sending when removed.
    /// `enabled` is whether the link is configured now.
    pub fn with_live(mut self, live: LiveLink<T>, enabled: bool) -> Self {
        self.live = Some(live);
        self.enabled = enabled;
        self
    }

    pub fn with_shared(mut self, cfg: SharedConfig) -> Self {
        self.cfg = Some(cfg);
        self
    }

    fn reports_link_latency(&self) -> bool {
        self.cfg
            .as_ref()
            .is_some_and(|cfg| cfg.config().telemetry.as_ref().is_some_and(|t| t.report_link_latency))
    }

    fn forwards_snapshot(&self, event: &TelemetryEvent) -> bool {
        let (generation, resources) = match event {
            TelemetryEvent::RadioStateSnapshot { generation, .. }
            | TelemetryEvent::CellControlSnapshot { generation, .. } => (*generation, false),
            TelemetryEvent::SysResourceSnapshot { generation, .. } => (*generation, true),
            _ => return true,
        };
        generation == self.snapshot_generation && self.cfg.as_ref().is_some_and(|cfg| {
            cfg.config().telemetry.as_ref().is_some_and(|t| {
                if resources { t.report_system_resources } else { t.radio_state_snapshot }
            })
        })
    }

    fn apply_live(&mut self) {
        let Some(change) = self.live.as_mut().and_then(|l| l.poll()) else { return };
        if self.connected {
            self.transport.disconnect();
        }
        self.connected = false;
        self.latency_observed_at = None;
        self.last_connect_attempt = None;
        match change {
            Some(transport) => {
                tracing::info!("Telemetry: configuration changed, reconnecting");
                self.transport = transport;
                self.enabled = true;
            }
            None => {
                tracing::info!("Telemetry: removed from the configuration, link closed");
                self.enabled = false;
            }
        }
    }

    pub fn run(&mut self) {
        tracing::debug!("Telemetry worker started");
        if self.enabled {
            self.try_connect();
        }

        loop {
            self.apply_live();
            let poll_timeout = if self.connected && self.reports_link_latency() {
                RTT_POLL_TIMEOUT
            } else {
                POLL_TIMEOUT
            };
            // On timeout we still run maintenance (heartbeat / reconnect).
            match self.source.recv_timeout(poll_timeout) {
                RecvEvent::Event(event) if is_local_only(&event) || !self.enabled => {}
                RecvEvent::Event(event) => {
                    tracing::debug!("telemetry event received: {:?}", event);
                    self.forward_event(&event);
                }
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
            // Drive transport heartbeat: receive_reliable() sends pings and checks timeouts
            self.drive_heartbeat();

            // Detect fresh disconnection
            if !self.transport.is_connected() && self.connected {
                tracing::warn!("Telemetry transport disconnected");
                self.connected = false;
            }

            // Periodically retry connection when disconnected
            if !self.connected {
                let should_retry = match self.last_connect_attempt {
                    Some(last) => last.elapsed() >= RECONNECT_DELAY,
                    None => true,
                };
                if should_retry {
                    self.try_connect();
                }
            }
        }

        self.transport.disconnect();
        tracing::info!("Telemetry worker exiting");
    }

    fn forward_event(&mut self, event: &TelemetryEvent) {
        if !self.connected {
            self.try_connect();
        }
        if !self.connected || !self.forwards_snapshot(event) {
            return;
        }

        let codec = TelemetryCodecJson;
        let payload = codec.encode(event);
        if let Err(e) = self.transport.send_reliable(&payload) {
            tracing::warn!("Telemetry transport send failed: {}, will reconnect", e);
            self.connected = false;
            self.try_connect();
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

        if self.reports_link_latency() {
            let now = Instant::now();
            let rtt = self.transport.take_heartbeat_rtt().filter(|rtt| *rtt <= LINK_LATENCY_TIMEOUT);
            let report_unknown = self.latency_observed_at.is_some_and(|observed| {
                now.duration_since(observed) >= LINK_LATENCY_TIMEOUT
            });
            if rtt.is_some() || report_unknown {
                self.latency_observed_at = rtt.map(|_| now);
                self.forward_event(&TelemetryEvent::TelemetryLinkLatency {
                    rtt_ms: rtt.map(|rtt| rtt.as_millis() as u32),
                    source: "station_websocket_ping_pong".to_string(),
                });
            }
        }
    }

    fn try_connect(&mut self) {
        self.last_connect_attempt = Some(Instant::now());
        match self.transport.connect() {
            Ok(()) => {
                tracing::info!("Telemetry transport connected");
                self.connected = true;
                // Announce the release first so the server can label this BTS. Sent directly, not
                // via forward_event, which reconnects on failure and would recurse.
                let payload = TelemetryCodecJson.encode(&TelemetryEvent::station_version());
                if let Err(e) = self.transport.send_reliable(&payload) {
                    tracing::warn!("Telemetry version announce failed: {}, will reconnect", e);
                    self.connected = false;
                    self.transport.disconnect();
                } else {
                    self.snapshot_generation = self.source.request_radio_snapshot();
                    self.latency_observed_at = self.reports_link_latency().then(Instant::now);
                }
            }
            Err(e) => {
                tracing::warn!("Telemetry transport connection failed: {}, will retry in {:?}", e, RECONNECT_DELAY);
                self.connected = false;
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
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::Duration;

    use tetra_core::debug::setup_logging_verbose;

    use super::*;
    use crate::net_telemetry::channel::telemetry_channel;
    use crate::network::transports::NetworkAddress;
    use crate::network::transports::mock::MockTransport;
    use crate::network::transports::quic::QuicTransport;
    use crate::network::transports::websocket::{WebSocketTransport, WebSocketTransportConfig};

    fn configured(extra: &str) -> SharedConfig {
        let example = include_str!("../../../../example_config/config.toml");
        let text = format!("{example}\n[telemetry]\nhost='telemetry.example.net'\nport=443\n{extra}");
        SharedConfig::from_parts(tetra_config::bluestation::parsing::from_toml_str(&text).unwrap(), None)
    }

    #[test]
    fn snapshot_opt_in_and_generation_gate_reports() {
        let (_, source) = telemetry_channel();
        let mut worker = TelemetryWorker::new(source, MockTransport::new())
            .with_shared(configured("radio_state_snapshot=true"));
        worker.try_connect();
        let snapshot = |generation| TelemetryEvent::CellControlSnapshot { cell: 0, generation, mcch_slots: vec![] };
        assert!(worker.forwards_snapshot(&snapshot(1)));
        worker.try_connect();
        assert!(!worker.forwards_snapshot(&snapshot(1)));
        assert!(worker.forwards_snapshot(&snapshot(2)));
        worker.cfg = Some(configured(""));
        assert!(!worker.forwards_snapshot(&snapshot(2)));
    }

    #[test]
    fn latency_timeout_reports_unknown_once() {
        let (_, source) = telemetry_channel();
        let mut worker = TelemetryWorker::new(source, MockTransport::new())
            .with_shared(configured("report_link_latency=true"));
        worker.try_connect();
        worker.latency_observed_at = Some(Instant::now() - LINK_LATENCY_TIMEOUT);
        worker.drive_heartbeat();
        worker.drive_heartbeat();
        assert_eq!(worker.transport.sent_payloads().len(), 2);
        assert!(matches!(
            TelemetryCodecJson.decode(&worker.transport.sent_payloads()[1]).unwrap(),
            TelemetryEvent::TelemetryLinkLatency { rtt_ms: None, .. }
        ));
    }

    #[test]
    fn websocket_loopback_reports_rtt_from_existing_heartbeat() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (report, reports) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            let tungstenite::Message::Binary(version) = socket.read().unwrap() else { panic!("expected station version") };
            assert!(matches!(TelemetryCodecJson.decode(&version).unwrap(), TelemetryEvent::StationVersion { .. }));
            let tungstenite::Message::Ping(nonce) = socket.read().unwrap() else { panic!("expected heartbeat") };
            assert_eq!(nonce.len(), 8);
            socket.send(tungstenite::Message::Pong(nonce)).unwrap();
            let tungstenite::Message::Binary(sample) = socket.read().unwrap() else { panic!("expected RTT report") };
            report.send(TelemetryCodecJson.decode(&sample).unwrap()).unwrap();
        });
        let transport = WebSocketTransport::new(WebSocketTransportConfig {
            host: "127.0.0.1".into(),
            port,
            use_tls: false,
            digest_auth_credentials: None,
            basic_auth_credentials: None,
            endpoint_path: "/".into(),
            subprotocol: None,
            user_agent: "telemetry-test".into(),
            heartbeat_interval: Duration::from_millis(100),
            heartbeat_timeout: Duration::from_secs(10),
            custom_root_certs: None,
        });
        let (_, source) = telemetry_channel();
        let mut worker = TelemetryWorker::new(source, transport)
            .with_shared(configured("report_link_latency=true"));
        worker.try_connect();
        let deadline = Instant::now() + Duration::from_secs(2);
        let sample = loop {
            if let Ok(sample) = reports.try_recv() {
                break sample;
            }
            assert!(Instant::now() < deadline, "no RTT sample on the loopback link");
            worker.drive_heartbeat();
            std::thread::sleep(Duration::from_millis(1));
        };
        assert!(matches!(sample, TelemetryEvent::TelemetryLinkLatency {rtt_ms: Some(0..=3000), source}
            if source == "station_websocket_ping_pong"));
        server.join().unwrap();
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
