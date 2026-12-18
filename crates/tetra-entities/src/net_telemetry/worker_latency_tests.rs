//! Local tests only: no external listener, RF device or production credentials.
use super::*;
use crate::net_telemetry::channel::telemetry_channel;
use crate::network::transports::mock::MockTransport;
use crate::network::transports::websocket::{WebSocketTransport, WebSocketTransportConfig};
use crate::network::transports::{NetworkError, NetworkMessage};
use std::{net::TcpListener, sync::mpsc, thread};

struct ProbeTransport {
    inner: MockTransport,
    heartbeat_rtt: Option<Duration>,
}
impl ProbeTransport {
    fn new() -> Self {
        Self {
            inner: MockTransport::new(),
            heartbeat_rtt: None,
        }
    }
}
impl NetworkTransport for ProbeTransport {
    fn connect(&mut self) -> Result<(), NetworkError> {
        self.heartbeat_rtt = None;
        self.inner.connect()
    }
    fn send_reliable(&mut self, p: &[u8]) -> Result<(), NetworkError> {
        self.inner.send_reliable(p)
    }
    fn send_unreliable(&mut self, p: &[u8]) -> Result<(), NetworkError> {
        self.inner.send_unreliable(p)
    }
    fn receive_reliable(&mut self) -> Vec<NetworkMessage> {
        self.inner.receive_reliable()
    }
    fn receive_unreliable(&mut self) -> Vec<NetworkMessage> {
        vec![]
    }
    fn wait_for_response_reliable(&mut self) -> Result<NetworkMessage, NetworkError> {
        Err(NetworkError::Timeout)
    }
    fn disconnect(&mut self) {
        self.inner.disconnect();
        self.heartbeat_rtt = None;
    }
    fn is_connected(&self) -> bool {
        self.inner.is_connected()
    }
    fn take_heartbeat_rtt(&mut self) -> Option<Duration> {
        self.heartbeat_rtt.take()
    }
}

fn latency_options() -> TelemetryOptions {
    TelemetryOptions {
        report_link_latency: true,
        ..Default::default()
    }
}

#[test]
fn latency_requires_opt_in() {
    let (_, source) = telemetry_channel();
    let mut disabled = TelemetryWorker::new(source, ProbeTransport::new());
    disabled.try_connect();
    disabled.transport.heartbeat_rtt = Some(Duration::from_millis(17));
    disabled.drive_heartbeat();
    assert!(disabled.latency_observed_at.is_none());
    assert_eq!(disabled.transport.inner.sent_payloads().len(), 1); // Version only.
}

#[test]
fn latency_timeout_reports_unknown_once_and_recovers_on_a_fresh_heartbeat() {
    let (_, source) = telemetry_channel();
    let mut worker = TelemetryWorker::new(source, ProbeTransport::new()).with_options(latency_options());
    worker.try_connect();
    worker.latency_observed_at = Some(Instant::now() - LINK_LATENCY_TIMEOUT);
    worker.drive_heartbeat();
    worker.transport.heartbeat_rtt = Some(LINK_LATENCY_TIMEOUT + Duration::from_millis(1));
    worker.drive_heartbeat();
    let payloads = worker.transport.inner.sent_payloads();
    assert_eq!(payloads.len(), 2);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&payloads[1]).unwrap(),
        serde_json::json!({
            "TelemetryLinkLatency": { "rtt_ms": null, "source": "station_websocket_ping_pong" }
        })
    );

    worker.transport.heartbeat_rtt = Some(Duration::from_millis(8));
    worker.drive_heartbeat();
    worker.drive_heartbeat();
    let payloads = worker.transport.inner.sent_payloads();
    assert_eq!(payloads.len(), 3); // One sample per heartbeat.
    assert!(matches!(
        TelemetryCodecJson.decode(&payloads[2]).unwrap(),
        TelemetryEvent::TelemetryLinkLatency { rtt_ms: Some(8), .. }
    ));
}

#[test]
fn worker_reconnect_discards_old_measurement() {
    let (_, source) = telemetry_channel();
    let mut worker = TelemetryWorker::new(source, ProbeTransport::new()).with_options(latency_options());
    worker.try_connect();
    worker.latency_observed_at = Some(Instant::now() - LINK_LATENCY_TIMEOUT);
    worker.transport.heartbeat_rtt = Some(Duration::from_millis(71));
    worker.transport.disconnect();
    worker.try_connect();
    worker.drive_heartbeat();
    assert_eq!(worker.transport.inner.sent_payloads().len(), 2); // Two version announcements only.
}

fn config(port: u16) -> WebSocketTransportConfig {
    WebSocketTransportConfig {
        host: "127.0.0.1".into(),
        port,
        use_tls: false,
        custom_root_certs: None,
        basic_auth_credentials: None,
        digest_auth_credentials: None,
        endpoint_path: "/".into(),
        subprotocol: None,
        user_agent: "station-local-test".into(),
        heartbeat_interval: Duration::from_millis(100),
        heartbeat_timeout: Duration::from_secs(30),
    }
}

#[test]
fn latency_worker_loopback_websocket_measures_station_initiated_ping_and_reports_it() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (sender, receiver) = mpsc::channel();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut ws = tungstenite::accept(stream).unwrap();
        let tungstenite::Message::Binary(version) = ws.read().unwrap() else {
            panic!("expected station version")
        };
        assert!(matches!(
            TelemetryCodecJson.decode(&version).unwrap(),
            TelemetryEvent::StationVersion { .. }
        ));
        let tungstenite::Message::Ping(nonce) = ws.read().unwrap() else {
            panic!("expected station Ping");
        };
        assert_eq!(nonce.len(), 8);
        ws.send(tungstenite::Message::Pong(nonce)).unwrap();
        let tungstenite::Message::Binary(body) = ws.read().unwrap() else {
            panic!("expected RTT report");
        };
        let sample = TelemetryCodecJson.decode(&body).unwrap();
        assert!(
            matches!(&sample, TelemetryEvent::TelemetryLinkLatency { rtt_ms: Some(0..=3000), source } if source == LINK_LATENCY_SOURCE)
        );
        sender.send(sample).unwrap();
    });
    let (_, source) = telemetry_channel();
    let mut worker = TelemetryWorker::new(source, WebSocketTransport::new(config(port))).with_options(latency_options());
    worker.try_connect();
    let deadline = Instant::now() + Duration::from_secs(2);
    while receiver.try_recv().is_err() {
        assert!(Instant::now() < deadline, "loopback RTT report did not arrive");
        worker.drive_heartbeat();
        thread::sleep(Duration::from_millis(1));
    }
    server.join().unwrap();
}

#[test]
fn latency_websocket_drops_buffered_pong_observations_on_reconnect() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut first = tungstenite::accept(stream).unwrap();
        let tungstenite::Message::Ping(nonce) = first.read().unwrap() else {
            panic!("expected heartbeat")
        };
        first.send(tungstenite::Message::Pong(nonce)).unwrap();
        first.send(tungstenite::Message::Binary(vec![1])).unwrap();
        let (stream, _) = listener.accept().unwrap();
        let _second = tungstenite::accept(stream).unwrap();
    });
    let mut transport = WebSocketTransport::new(config(port));
    transport.connect().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut observed = false;
    while !observed {
        assert!(Instant::now() < deadline);
        // The binary marker follows the Pong, leaving its observation buffered.
        observed = !transport.receive_reliable().is_empty();
        thread::sleep(Duration::from_millis(1));
    }
    transport.connect().unwrap();
    assert_eq!(transport.take_heartbeat_rtt(), None);
    server.join().unwrap();
}
