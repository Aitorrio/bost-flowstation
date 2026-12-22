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

use crate::{
    live_link::LiveLink,
    net_telemetry::{
        channel::{RecvEvent, TELEMETRY_QUEUE_CAP, TelemetrySource},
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
const LINK_LATENCY_SOURCE: &str = "station_websocket_ping_pong";

/// Settings applied together with the transport from the same configuration revision.
#[derive(Clone, Copy, Default)]
pub struct TelemetryOptions {
    pub report_link_latency: bool,
    pub automatic_hamtetra: bool,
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
        }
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
        self.connected = false;
        self.latency_observed_at = None;
        self.last_connect_attempt = None;
        match change {
            Some((transport, options)) => {
                tracing::info!("Telemetry: configuration changed, reconnecting");
                self.transport = transport;
                self.options = options;
                self.enabled = true;
            }
            None => {
                tracing::info!("Telemetry: removed from the configuration, link closed");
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
            // Drive transport heartbeat: receive_reliable() sends pings and checks timeouts
            self.drive_heartbeat();

            // Detect fresh disconnection
            if !self.transport.is_connected() && self.connected {
                tracing::warn!("Telemetry transport disconnected");
                self.connected = false;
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

    fn forward_queued_event(&mut self, mut event: TelemetryEvent) {
        if !self.enabled
            || is_local_only(&event)
            || matches!(event, TelemetryEvent::TelemetryLinkLatency { .. })
            || (self.options.automatic_hamtetra && !prepare_hamtetra_event(&mut event))
        {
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
            self.connected = false;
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
                    self.latency_observed_at = self.options.report_link_latency.then(Instant::now);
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

/// Allow only reviewed monitoring events on the automatic station link.
fn prepare_hamtetra_event(event: &mut TelemetryEvent) -> bool {
    match event {
        TelemetryEvent::SysHealth { sensors, .. } => {
            use crate::net_telemetry::events::SysSensorKind::*;
            // Hardware labels can be arbitrary strings. Only forward the sensor
            // names and kinds consumed by the HamTetra station dashboard.
            sensors.retain(|sensor| match sensor.kind {
                Temperature => matches!(sensor.name.as_str(), "cpu_thermal temp1" | "rp1_adc temp1"),
                Voltage | Current | Power => matches!(
                    sensor.name.as_str(),
                    "VDD_CORE"
                        | "EXT5V"
                        | "1V8_SYS"
                        | "3V3_SYS"
                        | "1V1_SYS"
                        | "0V8_SW"
                        | "0V8_AON"
                        | "DDR_VDD2"
                        | "DDR_VDDQ"
                        | "3V7_WL_SW"
                        | "3V3_DAC"
                        | "3V3_ADC"
                        | "HDMI"
                        | "BATT"
                ),
            });
            true
        }
        TelemetryEvent::CellsSnapshot { cells, .. } => {
            for cell in cells {
                // SDR arguments and driver messages may include addresses or serial numbers.
                cell.device = None;
                cell.rf_detail = None;
                cell.network.clear();
            }
            true
        }
        TelemetryEvent::HealthSnapshot(health) => {
            health.last_action = None;
            for domain in &mut health.domains {
                domain.detail.clear();
            }
            true
        }
        TelemetryEvent::MsGroupCatalogSnapshot { groups, .. } => {
            groups.retain(|group| group.is_attached);
            for group in groups {
                group.mnemonic = None;
                group.attachment_mode = None;
            }
            true
        }
        TelemetryEvent::TsVoiceActivity { speaker_issi, .. } => {
            // This event does not distinguish group and individual calls.
            *speaker_issi = None;
            true
        }
        TelemetryEvent::StationVersion { .. }
        | TelemetryEvent::MsRegistration { .. }
        | TelemetryEvent::MsDeregistration { .. }
        | TelemetryEvent::MsTimeoutDrop { .. }
        | TelemetryEvent::MsGroupAttach { .. }
        | TelemetryEvent::MsGroupsSnapshot { .. }
        | TelemetryEvent::MsGroupDetach { .. }
        | TelemetryEvent::MsRssi { .. }
        | TelemetryEvent::MsCell { .. }
        | TelemetryEvent::MsEnergySaving { .. }
        | TelemetryEvent::MsSecurity { .. }
        | TelemetryEvent::GroupCallStarted { .. }
        | TelemetryEvent::GroupCallEnded { .. }
        | TelemetryEvent::CallSpeakerChanged { is_group: true, .. }
        | TelemetryEvent::RadioStateSnapshot { .. }
        | TelemetryEvent::CellControlSnapshot { .. }
        | TelemetryEvent::SysResourceSnapshot { .. }
        | TelemetryEvent::SdrHealth { .. }
        | TelemetryEvent::TxQuality { .. }
        | TelemetryEvent::CellRf {
            event: CellRfEvent::SdrHealth { .. } | CellRfEvent::TxQuality { .. },
            ..
        } => true,
        _ => false,
    }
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
    fn hamtetra_monitoring_filters_the_wire_stream_without_changing_manual_telemetry() {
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

        for automatic in [false, true] {
            let (_, source) = telemetry_channel();
            let mut worker = TelemetryWorker::new(source, MockTransport::new()).with_options(TelemetryOptions {
                automatic_hamtetra: automatic,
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
                assert_eq!(wire.iter().any(|event| event.get(name).is_some()), !automatic, "{name}");
            }
            let group_floor = |event: &serde_json::Value| event["CallSpeakerChanged"]["is_group"].as_bool();
            assert!(wire.iter().any(|event| group_floor(event) == Some(true)));
            assert_eq!(wire.iter().any(|event| group_floor(event) == Some(false)), !automatic);
            let voice = wire.iter().filter_map(|event| event.get("TsVoiceActivity"));
            assert_eq!(voice.clone().any(|event| !event["speaker_issi"].is_null()), !automatic);
            assert!(voice.count() > 0);
            let cells = wire.iter().find_map(|event| event.get("CellsSnapshot")).unwrap();
            let cell = &cells["cells"][0];
            assert_eq!(cell["main_carrier"], 1527);
            assert_eq!(cell["device"].is_null(), automatic);
            assert_eq!(cell["rf_detail"].is_null(), automatic);
            let system = wire.iter().find_map(|event| event.get("SysHealth")).unwrap();
            let sensors = system["sensors"].as_array().unwrap();
            assert!(sensors.iter().any(|s| s["name"] == "cpu_thermal temp1"));
            assert!(sensors.iter().any(|s| s["name"] == "rp1_adc temp1"));
            assert_eq!(sensors.iter().any(|s| s["name"] == "SYNTHETIC-PRIVATE-SENSOR"), !automatic);
        }
    }

    #[test]
    fn hamtetra_system_sensors_are_filtered_by_name_and_kind() {
        use crate::net_telemetry::events::{SysSensor, SysSensorKind::*};
        let sensor = |name: &str, kind| SysSensor {
            name: name.into(),
            kind,
            value: 1.0,
        };
        let mut event = TelemetryEvent::SysHealth {
            total_power_w: Some(3.0),
            sensors: vec![
                sensor("VDD_CORE", Voltage),
                sensor("VDD_CORE", Current),
                sensor("VDD_CORE", Power),
                sensor("VDD_CORE", Temperature),
                sensor("VDD_CORE private", Voltage),
                sensor("cpu_thermal temp1", Power),
            ],
        };
        assert!(prepare_hamtetra_event(&mut event));
        let TelemetryEvent::SysHealth { total_power_w, sensors } = event else {
            unreachable!()
        };
        assert_eq!(total_power_w, Some(3.0));
        assert_eq!(sensors.iter().map(|s| s.kind).collect::<Vec<_>>(), [Voltage, Current, Power]);
        assert!(sensors.iter().all(|s| s.name == "VDD_CORE"));
    }

    #[test]
    fn live_link_replaces_endpoint_and_privacy_policy_together() {
        use tetra_config::bluestation::{SharedConfig, debug_with_secrets, parsing};

        let config = |telemetry: &str| {
            parsing::from_toml_str(&format!(
                "{}\n[brew]\nhost='core.hamtetra.pt'\ntls=true\nusername=1000001\npassword='test'\n{}",
                include_str!("../../../../example_config/config.toml"),
                telemetry
            ))
            .unwrap()
        };
        let manual = "[telemetry]\nhost='manual.example'\nport=443\nuse_tls=true\n";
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
                        automatic_hamtetra: t.automatic_hamtetra,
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

        shared.replace_config(config("[telemetry]\nautomatic=true\n")).unwrap();
        assert!(worker.apply_live());
        assert!(worker.options.automatic_hamtetra);
        assert_eq!(worker.transport.server_brew_extensions(), ["core.hamtetra.pt"]);
        assert!(
            worker.source.try_recv().is_none(),
            "the former endpoint's queue must not cross to the new one"
        );
        worker.forward_queued_event(site());
        assert!(
            worker.transport.sent_payloads().is_empty(),
            "the automatic receiver must not receive the site location"
        );
        worker.forward_queued_event(TelemetryEvent::MsRegistration { issi: 2680001 });
        assert_eq!(worker.transport.sent_payloads().len(), 2); // Version then registration.

        shared.replace_config(config("[telemetry]\nenabled=false\n")).unwrap();
        assert!(worker.apply_live());
        let snapshot = sink.radio_snapshot_generation();
        worker.forward_queued_event(TelemetryEvent::MsRegistration { issi: 2680002 });
        assert!(!worker.enabled && !worker.connected && !worker.transport.is_connected());
        assert_eq!(sink.radio_snapshot_generation(), snapshot);

        shared.replace_config(config(manual)).unwrap();
        assert!(worker.apply_live());
        assert!(!worker.options.automatic_hamtetra);
        assert_eq!(worker.transport.server_brew_extensions(), ["manual.example"]);
        worker.forward_queued_event(site());
        assert_eq!(worker.transport.sent_payloads().len(), 2);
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
