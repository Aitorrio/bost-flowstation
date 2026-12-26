//! Command worker thread — receives commands from a remote server via a
//! pluggable network transport, dispatches them to the appropriate entity
//! through per-entity [`CommandDispatcher`] links, collects
//! [`CommandResponse`]s, and sends them back over the network.
//!
//! - decodes inbound messages as [`Command`]s, interprets how command must be handled, dispatches via per-entity links
//! - collects [`CommandResponse`]s from entities and sends them back

use std::collections::HashMap;
use std::time::{Duration, Instant};

use tetra_config::bluestation::{AutoLink, AutoLinkState, SharedConfig};
use tetra_core::tetra_entities::TetraEntity;

use crate::{
    net_control::{
        channel::CommandDispatcher,
        codec::ControlCodecJson,
        commands::{ControlCommand, ControlResponse},
        dgna_report, fleet, fleet_config, metrics,
    },
    network::transports::{NetworkError, NetworkTransport},
};

/// How long to block on transport receive before running a maintenance cycle.
const POLL_TIMEOUT: Duration = Duration::from_millis(500);

/// How long to wait between reconnection attempts when the transport is down.
const RECONNECT_DELAY: Duration = Duration::from_secs(15);

enum ControlLink<'a> {
    Connected,
    Disconnected,
    Failed(&'a NetworkError),
}

pub struct ControlWorker<T: NetworkTransport> {
    dispatchers: HashMap<TetraEntity, CommandDispatcher>,
    transport: T,
    connected: bool,
    last_connect_attempt: Option<Instant>,
    /// Station config and state for Fleet Control (`None` in plain tests: no hello is sent).
    shared: Option<SharedConfig>,
    /// The server offered `fleet-control` on this connection.
    fleet_offered: bool,
    /// The switch value the last hello on this connection announced (`None`: none sent yet).
    hello_announced: Option<bool>,
    /// The server asked for the DGNA reports on this connection (`dgna-report`).
    dgna_offered: bool,
    /// The DGNA registry went to the server on this connection.
    dgna_snapshot_sent: bool,
    /// Whether that hello listed `update-v1` (an OTA was available).
    hello_ota: bool,
    /// Standby (suspended radio stack) the last hello said, to send a new one when it changes.
    hello_standby: bool,
    /// Answers produced off the loop (update checks), sent by the loop.
    async_tx: std::sync::mpsc::Sender<ControlResponse>,
    async_rx: std::sync::mpsc::Receiver<ControlResponse>,
    /// Stage and percent of the last `UpdateProgress` sent on this connection, with the time.
    last_progress: Option<(String, u8, Instant)>,
    /// Config hash and "waits for confirmation" as told in the last hello (`config-v1`).
    hello_config: (Option<String>, bool),
    last_config_check: Option<Instant>,
    /// CPU load between two metrics reports (`metrics-v1`).
    cpu: metrics::CpuSampler,
    /// When the next metrics report is due (`None`: not reporting, the switch is off or the server
    /// does not offer Fleet Control).
    next_metrics: Option<Instant>,
    /// Source of the reports (replaced in tests).
    metrics_source: fn(&mut metrics::CpuSampler) -> ControlResponse,
    /// Seconds between two metrics reports on this connection: a minute, until the server asks
    /// for another interval (`metrics-interval-v1`).
    metrics_interval: Duration,
    /// Follows the `[control]` section at run time (see [`LiveLink`]).
    live: Option<crate::live_link::LiveLink<T>>,
    /// False while no `[control]` section is configured: the worker idles.
    enabled: bool,
    /// Automatic mode: the Brew login (its count in `LinkAnnounce`) whose control address
    /// refused the login with HTTP 401. Not tried again until the next Brew login.
    refused_at: Option<u64>,
}

impl<T: NetworkTransport> ControlWorker<T> {
    pub fn new(dispatchers: HashMap<TetraEntity, CommandDispatcher>, transport: T) -> Self {
        let (async_tx, async_rx) = std::sync::mpsc::channel();
        Self {
            dispatchers,
            transport,
            connected: false,
            last_connect_attempt: None,
            shared: None,
            fleet_offered: false,
            hello_announced: None,
            dgna_offered: false,
            dgna_snapshot_sent: false,
            hello_ota: false,
            hello_standby: false,
            async_tx,
            async_rx,
            last_progress: None,
            hello_config: (None, false),
            last_config_check: None,
            cpu: metrics::CpuSampler::default(),
            next_metrics: None,
            metrics_source: metrics::collect,
            metrics_interval: metrics::METRICS_INTERVAL,
            live: None,
            enabled: true,
            refused_at: None,
        }
    }

    /// Follow the configuration: reconnect with new settings, or idle when removed. `enabled` is
    /// whether the link is configured now.
    pub fn with_live(mut self, live: crate::live_link::LiveLink<T>, enabled: bool) -> Self {
        self.live = Some(live);
        self.enabled = enabled;
        self
    }

    fn apply_live(&mut self) {
        let Some(change) = self.live.as_mut().and_then(|l| l.poll()) else { return };
        // A delayed update check from the old Core must never be delivered to the new one.
        (self.async_tx, self.async_rx) = std::sync::mpsc::channel();
        if self.connected {
            self.transport.disconnect();
        }
        // A rejected login also belongs to the old profile, even without an open socket.
        self.set_refused(None);
        self.set_fleet_link(ControlLink::Disconnected);
        self.last_connect_attempt = None;
        match change {
            Some(transport) => {
                tracing::info!("Control: settings or address changed, reconnecting");
                self.transport = transport;
                self.enabled = true;
            }
            None => {
                tracing::info!("Control: switched off or no address to connect to, link closed");
                self.enabled = false;
            }
        }
    }

    /// Give the worker the station's config and state, for Fleet Control (hello, switch).
    pub fn with_shared(mut self, shared: SharedConfig) -> Self {
        self.shared = Some(shared);
        self
    }

    pub fn run(&mut self) {
        tracing::debug!("Control worker started");
        if self.enabled {
            self.try_connect();
        }

        loop {
            self.apply_live();
            self.forget_old_refusal();
            if !self.enabled || !self.control_allowed() {
                if self.connected {
                    self.transport.disconnect();
                }
                if self.last_connect_attempt.take().is_some() || self.connected {
                    self.set_fleet_link(ControlLink::Disconnected);
                }
                std::thread::sleep(POLL_TIMEOUT);
                continue;
            }
            if self.connected {
                self.poll_commands();
                self.send_dgna_snapshot();
                self.collect_responses();
                self.announce_switch_change();
                self.send_async_answers();
                self.report_update_progress();
                self.report_metrics(Instant::now());
            } else {
                // Not connected — sleep briefly to avoid busy-spinning
                std::thread::sleep(POLL_TIMEOUT);
            }

            // Detect fresh disconnection
            if !self.transport.is_connected() && self.connected {
                tracing::warn!("Control transport disconnected");
                self.set_fleet_link(ControlLink::Disconnected);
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
    }

    /// Poll the transport for inbound commands, decode them, and dispatch
    /// to the appropriate entity through its [`CommandDispatcher`] link.
    fn poll_commands(&mut self) {
        let msgs = self.transport.receive_reliable();

        for msg in msgs {
            if !self.control_allowed() {
                return;
            }
            let codec = ControlCodecJson;
            match codec.decode_command(&msg.payload) {
                Ok(command) => {
                    tracing::debug!("command received: {:?}", command);
                    self.dispatch_command(command);
                }
                Err(e) => {
                    tracing::warn!("Command: failed to decode inbound message ({} bytes): {}", msg.payload.len(), e);
                }
            }
        }
    }

    /// Route a command to the correct entity's dispatcher.
    /// Override this mapping as real command variants are added.
    fn dispatch_command(&mut self, command: ControlCommand) {
        // Fleet Control commands are answered here, with the local switch; everything else goes to
        // the stack as before (independent of the switch).
        if let Some(response) = fleet::answer(&command, self.fleet_enabled()) {
            self.send_response(&response);
            return;
        }
        if let Some((response, interval)) = fleet::metrics_interval_command(&command, self.fleet_enabled()) {
            self.send_response(&response);
            if let Some(interval) = interval {
                self.set_metrics_interval(interval, Instant::now());
            }
            return;
        }
        let updating = crate::net_dashboard::ota_remote::progress().is_some_and(|p| p.running);
        let now = fleet_config::StationNow { enabled: self.fleet_enabled(), calls: crate::net_dashboard::ota_remote::active_calls(), updating };
        if let Some(response) = fleet_config::config_command(&command, now, self.shared.as_ref()) {
            let confirmed = matches!(command, ControlCommand::ConfirmConfig { .. });
            self.send_response(&response);
            if confirmed {
                // The next hello says that nothing waits any more.
                self.last_config_check = None;
            }
            return;
        }
        if let Some(response) =
            fleet::restart_command(&command, self.fleet_enabled(), crate::net_dashboard::ota_remote::active_calls(), updating, fleet::schedule_restart)
        {
            self.send_response(&response);
            return;
        }
        if let Some(response) = fleet::rf_standby_command(
            &command,
            self.fleet_enabled(),
            crate::net_dashboard::ota_remote::active_calls(),
            updating,
            crate::service_control::is_standby(),
            fleet::set_rf_standby,
        ) {
            self.send_response(&response);
            return;
        }
        let ota = crate::net_dashboard::ota_remote::available();
        match fleet::update_command(&command, self.fleet_enabled(), ota, crate::net_dashboard::ota_remote::start) {
            Some(fleet::UpdateAction::Reply(response)) => {
                self.send_response(&response);
                return;
            }
            Some(fleet::UpdateAction::Check { handle, auth }) => {
                // The check asks GitHub (seconds): run it off the loop, the loop sends the answer.
                let tx = self.async_tx.clone();
                let _ = std::thread::Builder::new().name("fleet-update-check".into()).spawn(move || {
                    let _auth = crate::net_dashboard::source_auth::scope(auth.as_ref());
                    let _ = tx.send(fleet::update_info(handle, crate::net_dashboard::ota_remote::check()));
                });
                return;
            }
            None => {}
        }
        let target = Self::route_control_command(&command);
        match self.dispatchers.get(&target) {
            Some(dispatcher) => {
                tracing::debug!("dispatching command to {:?}", target);
                dispatcher.send(command);
            }
            None => {
                tracing::warn!("no dispatcher registered for {:?}, dropping command", target);
            }
        }
    }

    /// Determine which entity should handle a given command. The mapping lives on
    /// `ControlCommand` so every command ingress (remote worker, dashboard, etc.) uses
    /// the same routing policy.
    fn route_control_command(command: &ControlCommand) -> TetraEntity {
        command.target_entity()
    }

    /// Drain pending responses from all entity dispatchers and send them
    /// back to the command server.
    fn collect_responses(&mut self) {
        let responses: Vec<ControlResponse> = self.dispatchers.values().flat_map(|d| d.try_recv_responses()).collect();

        for response in &responses {
            // DGNA reports only to a server that asked for them (an older one would log each).
            if matches!(response, ControlResponse::DgnaChanged { .. }) && !self.dgna_offered {
                continue;
            }
            tracing::debug!("response collected: {:?}", response);
            self.send_response(response);
        }
    }

    fn send_response(&mut self, response: &ControlResponse) {
        if !self.connected || !self.control_allowed() {
            return;
        }

        let codec = ControlCodecJson;
        let payload = codec.encode_response(response);
        if let Err(e) = self.transport.send_reliable(&payload) {
            tracing::warn!("Control transport send failed: {}, will reconnect", e);
            self.set_fleet_link(ControlLink::Disconnected);
            self.try_connect();
        }
    }

    /// The local Fleet Control switch (off without station state).
    fn fleet_enabled(&self) -> bool {
        self.shared.as_ref().is_some_and(|s| s.state_read().fleet_control.enabled)
    }

    /// Record the control link for the dashboard (sidebar field, Server features list).
    fn set_fleet_link(&mut self, link: ControlLink<'_>) {
        let connected = matches!(link, ControlLink::Connected);
        // A handshake can finish after a live reload or a change of the active Brew peer.
        // An automatic link that was refused keeps saying so until the next Brew login.
        let auth_failed =
            !connected && (self.refused_at.is_some() || (matches!(link, ControlLink::Failed(NetworkError::WebSocketUnauthorized)) && self.control_allowed()));
        self.connected = connected;
        if !connected {
            self.fleet_offered = false;
            self.hello_announced = None;
            self.last_progress = None;
            self.next_metrics = None;
            // The interval the server asked for held for that connection only.
            self.metrics_interval = metrics::METRICS_INTERVAL;
        }
        if let Some(shared) = &self.shared {
            let mut state = shared.state_write();
            state.fleet_control.connected = connected;
            state.fleet_control.offered = connected && self.fleet_offered;
            state.fleet_control.auth_failed = auth_failed;
            state.control_link.connected = connected;
        }
    }

    /// Send a hello when the server offers Fleet Control and the switch differs from what the
    /// last hello on this connection said (first hello after connecting, or the switch changed on
    /// the dashboard).
    fn announce_switch_change(&mut self) {
        if !self.connected || !self.fleet_offered {
            return;
        }
        let Some(shared) = self.shared.clone() else { return };
        let enabled = shared.state_read().fleet_control.enabled;
        // The capabilities change too when the dashboard (and with it the OTA) comes up later.
        let ota = crate::net_dashboard::ota_remote::available();
        // The config hash changes with a save on the station; "waits for confirmation" ends with
        // the confirmation. Looked at every 5 s (it reads the file).
        let config_changed = enabled && self.hello_announced == Some(true) && {
            let due = self.last_config_check.is_none_or(|t| t.elapsed() >= Duration::from_secs(5));
            due && {
                self.last_config_check = Some(Instant::now());
                (fleet_config::current_hash(), fleet_config::pending_secs().is_some()) != self.hello_config
            }
        };
        // Suspend on the dashboard or the RF kill switch: the server shows the station as standby.
        let standby = crate::service_control::is_standby();
        if self.hello_announced == Some(enabled) && (!enabled || (self.hello_ota == ota && self.hello_standby == standby)) && !config_changed {
            return;
        }
        let hello = fleet::station_hello(&shared);
        if self.hello_announced.is_some_and(|was| was != enabled) {
            tracing::info!("Fleet Control switched {} on this station, telling the server", if enabled { "on" } else { "off" });
        }
        self.hello_announced = Some(enabled);
        self.hello_ota = ota;
        self.hello_standby = standby;
        if let ControlResponse::StationHello { config_hash, config_pending, .. } = &hello {
            self.hello_config = (config_hash.clone(), config_pending.is_some());
        }
        self.last_config_check = Some(Instant::now());
        self.send_response(&hello);
    }

    /// Send every DGNA group the station remembers once after the connect, to a server that asked
    /// for the DGNA reports (`dgna-report`), so it learns groups given while the channel was down.
    fn send_dgna_snapshot(&mut self) {
        if !self.connected || !self.dgna_offered || self.dgna_snapshot_sent {
            return;
        }
        let Some(shared) = self.shared.clone() else { return };
        self.dgna_snapshot_sent = true;
        let snapshot = dgna_report::snapshot(&shared);
        if let ControlResponse::DgnaGroups { groups } = &snapshot {
            tracing::info!("Control server asks for DGNA reports, sending the {} DGNA group(s) this station knows", groups.len());
        }
        self.send_response(&snapshot);
    }

    /// Send the answers of finished update checks.
    fn send_async_answers(&mut self) {
        while let Ok(response) = self.async_rx.try_recv() {
            self.send_response(&response);
        }
    }

    /// Send the metrics report every minute to a server offering Fleet Control while the switch is
    /// on (`metrics-v1`). The first one comes a few seconds after the connect or the switch-on.
    /// A delayed worker sends one current report and schedules the next from now.
    fn report_metrics(&mut self, now: Instant) {
        if !self.connected || !self.fleet_offered || !self.fleet_enabled() {
            self.next_metrics = None;
            return;
        }
        let Some(due) = self.next_metrics else {
            // Start the CPU sample now, so the first report already has a load value.
            self.cpu.sample();
            self.next_metrics = Some(now + metrics::FIRST_METRICS_DELAY);
            return;
        };
        if now < due {
            return;
        }
        self.next_metrics = Some(now + self.metrics_interval);
        let mut report = (self.metrics_source)(&mut self.cpu);
        if let ControlResponse::FleetMetrics { interval_secs, .. } = &mut report {
            *interval_secs = self.metrics_interval.as_secs() as u32;
        }
        self.send_response(&report);
    }

    /// The server set the report interval for this connection. A report that was due later than
    /// the new interval allows is pulled forward; one that is due sooner stays where it is.
    fn set_metrics_interval(&mut self, interval: Duration, now: Instant) {
        if interval != self.metrics_interval {
            tracing::info!("Fleet Control: the server set the report interval to {} s", interval.as_secs());
        }
        self.metrics_interval = interval;
        if let Some(due) = self.next_metrics {
            self.next_metrics = Some(due.min(now + interval));
        }
    }

    /// Report the OTA progress to a server offering Fleet Control while the switch is on.
    fn report_update_progress(&mut self) {
        if !self.connected || !self.fleet_offered || !self.fleet_enabled() {
            return;
        }
        let Some(p) = crate::net_dashboard::ota_remote::progress() else { return };
        let now = Instant::now();
        if !fleet::progress_due(&p, self.last_progress.as_ref(), now) {
            return;
        }
        self.last_progress = Some((p.stage.as_str().to_string(), p.percent, now));
        self.send_response(&fleet::update_progress(&p));
    }

    /// The Brew login count an automatic link goes by, `None` in manual mode.
    fn automatic_generation(&self) -> Option<u64> {
        let shared = self.shared.as_ref()?;
        shared.config().control.as_ref().filter(|c| c.automatic)?;
        Some(shared.state_read().link_announce.generation)
    }

    /// Remember (or forget) that the address the Brew server gave refused the login, and tell
    /// the dashboard.
    fn set_refused(&mut self, at: Option<u64>) {
        self.refused_at = at;
        if let Some(shared) = &self.shared {
            let mut state = shared.state_write();
            state.control_link.refused = at.is_some();
            if at.is_none() {
                state.fleet_control.auth_failed = false;
            }
        }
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
    /// During a live network change Brew may still be finishing a call on the previous Core:
    /// its answer does not count for the new profile.
    fn control_allowed(&self) -> bool {
        if self.live.as_ref().is_some_and(|link| !link.is_current()) {
            return false;
        }
        let Some(shared) = &self.shared else { return true };
        let cfg = shared.config();
        if !cfg.control.as_ref().is_some_and(|c| c.automatic) {
            return true;
        }
        let state = shared.state_read();
        let announce = &state.link_announce;
        self.refused_at != Some(announce.generation)
            && matches!(crate::auto_link::auto_state(&cfg, announce, AutoLink::Control), Some(AutoLinkState::Address { .. }))
    }

    fn try_connect(&mut self) {
        if !self.control_allowed() {
            return;
        }
        self.last_connect_attempt = Some(Instant::now());
        // The Brew login this attempt belongs to, read before the handshake.
        let generation = self.automatic_generation();
        match self.transport.connect() {
            Ok(()) => {
                tracing::info!("Control transport connected");
                self.fleet_offered = fleet::offered(self.transport.server_brew_extensions());
                if !self.control_allowed() {
                    self.transport.disconnect();
                    self.set_fleet_link(ControlLink::Disconnected);
                    tracing::warn!("Control suspended: the link changed during the connect");
                    return;
                }
                self.dgna_offered = dgna_report::offered(self.transport.server_brew_extensions());
                self.dgna_snapshot_sent = false;
                if self.fleet_offered {
                    tracing::info!("Control server offers Fleet Control");
                }
                self.hello_announced = None;
                // The hello goes out from the run loop (`announce_switch_change`), not from here:
                // a failed send reconnects through this function.
                self.set_fleet_link(ControlLink::Connected);
            }
            Err(e) => {
                if let (Some(generation), NetworkError::WebSocketUnauthorized) = (generation, &e)
                    && self.control_allowed()
                {
                    // The server gave this address but does not take the Brew login there: the
                    // login is not released for control. Asking again every few seconds helps
                    // nobody; the next Brew login says whether that changed.
                    tracing::warn!("Control: the address given by the Brew server refused the Brew login (HTTP 401), not trying again until the next Brew login");
                    self.set_refused(Some(generation));
                    self.set_fleet_link(ControlLink::Failed(&e));
                    return;
                }
                tracing::warn!("Control transport connection failed: {}, will retry in {:?}", e, RECONNECT_DELAY);
                self.set_fleet_link(ControlLink::Failed(&e));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use tetra_core::debug::setup_logging_verbose;

    use super::*;
    use crate::net_control::channel::make_control_link;
    use crate::network::transports::mock::MockTransport;

    #[test]
    fn test_route_command_a_to_mm() {
        let target = ControlWorker::<MockTransport>::route_control_command(&ControlCommand::CommandA { handle: 1, parameter: 1 });
        assert_eq!(target, TetraEntity::Mm);
    }

    #[test]
    fn test_route_otar_sck_to_mm() {
        let target =
            ControlWorker::<MockTransport>::route_control_command(&ControlCommand::OtarSck { issi: 200 });
        assert_eq!(target, TetraEntity::Mm);
    }

    #[test]
    fn test_route_dgna_to_mm() {
        let target = ControlWorker::<MockTransport>::route_control_command(&ControlCommand::Dgna {
            issi: 200,
            gssi: 1001,
            mnemonic: None,
            attachment_mode: 0,
            attach: true,
        });
        assert_eq!(target, TetraEntity::Mm);
    }

    #[test]
    fn test_route_command_b_to_cmce() {
        let target = ControlWorker::<MockTransport>::route_control_command(&ControlCommand::TestCmdB {
            handle: 2,
            source_ssi: 12345,
            is_group: false,
            payload: vec![],
        });
        assert_eq!(target, TetraEntity::Cmce);
    }

    #[test]
    fn test_route_ambience_listen_to_cmce() {
        let target = ControlWorker::<MockTransport>::route_control_command(&ControlCommand::AmbienceListen { issi: 2001, enable: true });
        assert_eq!(target, TetraEntity::Cmce);
    }

    #[test]
    fn test_route_raw_sds_type4_to_cmce() {
        let target = ControlWorker::<MockTransport>::route_control_command(&ControlCommand::SendRawSdsType4 {
            handle: 3,
            source_ssi: 9999,
            dest_ssi: 2260571,
            dest_is_group: false,
            len_bits: 16,
            payload: vec![0xC3, 0x00],
        });
        assert_eq!(target, TetraEntity::Cmce);
    }

    #[test]
    fn test_worker_dispatches_command_and_collects_response() {
        setup_logging_verbose();

        // Set up per-entity links
        let (mm_dispatcher, mm_endpoint) = make_control_link();
        let mut dispatchers = HashMap::new();
        dispatchers.insert(TetraEntity::Mm, mm_dispatcher);

        // Pre-load a CommandA (routed to Mm) into the mock transport
        let codec = ControlCodecJson;
        let cmd = ControlCommand::CommandA { handle: 1, parameter: 99 };
        let payload = codec.encode_command(&cmd);

        let mut mock = MockTransport::new();
        mock.push_inbound(payload);

        let handle = std::thread::spawn(move || {
            let mut worker = ControlWorker::new(dispatchers, mock);
            worker.try_connect();
            worker.poll_commands();

            // Simulate entity processing: endpoint receives command, sends response
            let received = mm_endpoint.try_recv().expect("Mm should receive CommandA");
            assert!(matches!(received, ControlCommand::CommandA { handle: 1, parameter: 99 }));
            mm_endpoint.respond(ControlResponse::CommandAResponse { handle: 1, result: 99 });

            // Worker collects responses and sends them back over the transport
            worker.collect_responses();

            // Verify the response was sent through the transport
            assert_eq!(worker.transport.sent_payloads().len(), 1);
            let sent = &worker.transport.sent_payloads()[0];
            let decoded = codec.decode_response(sent).unwrap();
            assert!(matches!(decoded, ControlResponse::CommandAResponse { handle: 1, result: 99 }));
        });

        handle.join().expect("command worker panicked");
    }

    #[test]
    fn test_worker_drops_command_without_dispatcher() {
        setup_logging_verbose();

        // No dispatchers registered — command should be dropped with a warning
        let dispatchers = HashMap::new();

        let codec = ControlCodecJson;
        let cmd = ControlCommand::CommandA { handle: 1, parameter: 1 };
        let payload = codec.encode_command(&cmd);

        let mut mock = MockTransport::new();
        mock.push_inbound(payload);

        let handle = std::thread::spawn(move || {
            let mut worker = ControlWorker::new(dispatchers, mock);
            worker.try_connect();
            worker.poll_commands(); // should log warning and not panic
        });

        handle.join().expect("command worker panicked");
    }

    fn station(fleet_control: bool) -> SharedConfig {
        let cfg = tetra_config::bluestation::from_toml_str(include_str!("../../../../example_config/config.toml")).unwrap();
        let shared = SharedConfig::from_parts(cfg, None);
        shared.state_write().fleet_control.enabled = fleet_control;
        shared
    }

    fn sent(worker: &ControlWorker<MockTransport>) -> Vec<ControlResponse> {
        worker.transport.sent_payloads().iter().map(|p| ControlCodecJson.decode_response(p).unwrap()).collect()
    }

    #[test]
    fn control_authentication_failure_is_scoped_to_the_current_attempt_and_profile() {
        let base = include_str!("../../../../example_config/config.toml");
        let text = format!("{base}\n[command]\nhost = \"one.example\"\nport = 443\nuse_tls = true\nfleet_control = true\n");
        let cfg = tetra_config::bluestation::from_toml_str(&text).unwrap();
        let shared = SharedConfig::from_parts(cfg, None);
        let live = crate::live_link::LiveLink::new(
            shared.clone(),
            |c| tetra_config::bluestation::debug_with_secrets(&c.control),
            Box::new(|c| c.control.as_ref().map(|_| MockTransport::new())),
        );
        let mut worker = ControlWorker::new(HashMap::new(), MockTransport::new().with_brew_extensions(&[fleet::EXT_FLEET_CONTROL]))
            .with_shared(shared.clone())
            .with_live(live, true);
        let unauthorized = NetworkError::WebSocketUnauthorized;
        let rejected = || ControlLink::Failed(&unauthorized);
        worker.set_fleet_link(rejected());
        let fc = shared.state_read().fleet_control.clone();
        assert!(fc.auth_failed && !fc.connected && !fc.offered && fc.enabled);
        worker.set_fleet_link(ControlLink::Failed(&NetworkError::ConnectionFailed("HTTP 401 in unrelated text".into())));
        assert!(!shared.state_read().fleet_control.auth_failed);
        worker.set_fleet_link(rejected());
        worker.try_connect();
        let fc = shared.state_read().fleet_control.clone();
        assert!(fc.connected && fc.offered && !fc.auth_failed);

        worker.transport.disconnect();
        worker.set_fleet_link(rejected());
        assert!(shared.state_read().fleet_control.auth_failed);
        let mut next = (*shared.config()).clone();
        next.control.as_mut().unwrap().host = "two.example".into();
        shared.replace_config(next).unwrap();
        worker.apply_live();
        assert!(!shared.state_read().fleet_control.auth_failed, "changing a disconnected profile clears its rejection");
        let mut removed = (*shared.config()).clone();
        removed.control = None;
        shared.replace_config(removed).unwrap();
        worker.set_fleet_link(rejected());
        assert!(!shared.state_read().fleet_control.auth_failed, "a late response from the old profile is ignored");
    }

    /// A station whose control link is automatic (Brew login 1000001 on one.example:8443), and
    /// its worker. The mock transport of a target carries the target's host as an "extension",
    /// so a test can see where the worker would connect.
    fn automatic_station() -> (SharedConfig, ControlWorker<MockTransport>) {
        let base = include_str!("../../../../example_config/config.toml");
        let text = format!("{base}\n[brew]\nhost = \"one.example\"\nport = 8443\ntls = true\nusername = 1000001\npassword = \"test\"\n[command]\nautomatic = true\nfleet_control = true\n");
        let shared = SharedConfig::from_parts(tetra_config::bluestation::from_toml_str(&text).unwrap(), None);
        let (live, first) = crate::auto_link::live_link(&shared, AutoLink::Control, |_, target| {
            assert!(target.use_tls && target.ca_cert.is_none());
            assert_eq!(target.credentials, Some(("1000001".to_string(), "test".to_string())), "the Brew login, nothing else");
            Some(MockTransport::new().with_brew_extensions(&[fleet::EXT_FLEET_CONTROL, &format!("{}:{}", target.host, target.port)]))
        });
        assert!(first.is_none(), "nothing is built in: no answer from the Brew server, no transport");
        let worker = ControlWorker::new(HashMap::new(), MockTransport::new()).with_shared(shared.clone()).with_live(live, false);
        (shared, worker)
    }

    /// What the Brew server answered to the login `(host, port, user)`.
    fn brew_answer(shared: &SharedConfig, login: (&str, u16, &str), control: Option<&str>) {
        shared.state_write().link_announce.replace(Some((login.0.into(), login.1, login.2.into())), true, None, control);
    }

    /// One turn of the worker's loop, without the sleeping.
    fn turn(worker: &mut ControlWorker<MockTransport>) {
        worker.apply_live();
        worker.forget_old_refusal();
        if worker.enabled && worker.control_allowed() && !worker.connected {
            worker.try_connect();
        }
    }

    fn target_of(worker: &ControlWorker<MockTransport>) -> Option<&str> {
        worker.transport.server_brew_extensions().get(1).map(String::as_str)
    }

    #[test]
    fn automatic_control_connects_only_where_the_brew_login_was_told() {
        const ME: (&str, u16, &str) = ("one.example", 8443, "1000001");
        let (shared, mut worker) = automatic_station();
        // No Brew login yet: nowhere to connect to, and certainly not the Brew server itself.
        turn(&mut worker);
        worker.try_connect();
        assert!(!worker.enabled && !worker.connected && worker.transport.connects() == 0);
        // The answer to another login (the profile was changed, the old link still ends a call).
        brew_answer(&shared, ("previous.example", 8443, "1000001"), Some("wss://ctl.previous.example:9001/"));
        turn(&mut worker);
        assert!(!worker.enabled && !worker.connected);
        // A server that does not release this login for control, or says nothing about it.
        for answer in [Some("denied"), None] {
            brew_answer(&shared, ME, answer);
            turn(&mut worker);
            assert!(!worker.enabled && !worker.connected && worker.transport.connects() == 0, "{answer:?}");
        }
        // The address for this login.
        brew_answer(&shared, ME, Some("wss://ctl.one.example:9001/"));
        turn(&mut worker);
        assert!(worker.connected && worker.fleet_enabled());
        assert_eq!(target_of(&worker), Some("ctl.one.example:9001"));
        assert!(shared.state_read().control_link.connected && shared.state_read().fleet_control.offered);
        // Brew goes down: the control link stays (it is its own connection). And the next Brew
        // login gives the same address: the connection is left alone.
        shared.state_write().brew_link_up = false;
        turn(&mut worker);
        brew_answer(&shared, ME, Some("wss://ctl.one.example:9001/"));
        turn(&mut worker);
        assert!(worker.connected && worker.transport.connects() == 1, "same address: no reconnect");
        // Another address: the link moves.
        brew_answer(&shared, ME, Some("wss://ctl2.one.example/"));
        turn(&mut worker);
        assert!(worker.connected);
        assert_eq!(target_of(&worker), Some("ctl2.one.example:443"));
        // The release was taken away: the next Brew login says so, the link closes and stays quiet.
        brew_answer(&shared, ME, Some("denied"));
        turn(&mut worker);
        turn(&mut worker);
        assert!(!worker.enabled && !worker.connected && !shared.state_read().control_link.connected);
    }

    #[test]
    fn a_refused_automatic_login_waits_for_the_next_brew_login() {
        const ME: (&str, u16, &str) = ("one.example", 8443, "1000001");
        let (shared, mut worker) = automatic_station();
        brew_answer(&shared, ME, Some("wss://ctl.one.example:9001/"));
        worker.apply_live();
        worker.transport.fail_next_connect(NetworkError::WebSocketUnauthorized);
        turn(&mut worker);
        assert!(!worker.connected && worker.transport.connects() == 1);
        {
            let state = shared.state_read();
            assert!(state.control_link.refused && state.fleet_control.auth_failed && !state.fleet_control.connected);
        }
        // However long it waits: no second knock at that address.
        for _ in 0..5 {
            worker.last_connect_attempt = None;
            turn(&mut worker);
            worker.try_connect();
        }
        assert!(!worker.connected && worker.transport.connects() == 1, "not asked again");
        assert!(shared.state_read().fleet_control.auth_failed, "the dashboard keeps saying why");
        // The next Brew login (a station restart, or Brew reconnected) lets it ask once more.
        brew_answer(&shared, ME, Some("wss://ctl.one.example:9001/"));
        turn(&mut worker);
        assert!(worker.connected && worker.transport.connects() == 2);
        {
            let state = shared.state_read();
            assert!(!state.control_link.refused && !state.fleet_control.auth_failed && state.control_link.connected);
        }

        // Any other failure is retried as before (the worker's loop waits RECONNECT_DELAY).
        worker.transport.disconnect();
        worker.set_fleet_link(ControlLink::Disconnected);
        worker.transport.fail_next_connect(NetworkError::ConnectionFailed("down".into()));
        turn(&mut worker);
        assert!(!worker.connected && !shared.state_read().control_link.refused);
        turn(&mut worker);
        assert!(worker.connected && worker.transport.connects() == 4);
    }

    #[test]
    fn a_refused_manual_login_is_retried_as_before() {
        let base = include_str!("../../../../example_config/config.toml");
        let text = format!("{base}\n[command]\nhost = \"one.example\"\nport = 443\nuse_tls = true\nfleet_control = true\n");
        let shared = SharedConfig::from_parts(tetra_config::bluestation::from_toml_str(&text).unwrap(), None);
        // Whatever a Brew server said: a manual link does not listen to it.
        brew_answer(&shared, ("one.example", 443, "1000001"), Some("denied"));
        let (live, first) = crate::auto_link::live_link(&shared, AutoLink::Control, |_, target| {
            Some(MockTransport::new().with_brew_extensions(&[fleet::EXT_FLEET_CONTROL, &format!("{}:{}", target.host, target.port)]))
        });
        let mut worker = ControlWorker::new(HashMap::new(), first.expect("manual: a transport at once")).with_shared(shared.clone()).with_live(live, true);
        assert_eq!(target_of(&worker), Some("one.example:443"));
        for n in 1..=3 {
            worker.transport.fail_next_connect(NetworkError::WebSocketUnauthorized);
            turn(&mut worker);
            assert!(!worker.connected && worker.transport.connects() == n);
            assert!(shared.state_read().fleet_control.auth_failed && !shared.state_read().control_link.refused);
        }
        turn(&mut worker);
        assert!(worker.connected && !shared.state_read().fleet_control.auth_failed);
    }

    #[test]
    fn the_server_sets_the_report_interval_for_one_connection() {
        let shared = station(true);
        let mut worker = ControlWorker::new(HashMap::new(), MockTransport::new().with_brew_extensions(&[fleet::EXT_FLEET_CONTROL])).with_shared(shared.clone());
        worker.metrics_source = fake_metrics;
        worker.try_connect();
        let results = |worker: &ControlWorker<MockTransport>| -> Vec<(u32, bool, String)> {
            sent(worker).into_iter().filter_map(|r| match r {
                ControlResponse::CommandResult { handle, ok, code, .. } => Some((handle, ok, code)),
                _ => None,
            }).collect()
        };
        let intervals = |worker: &ControlWorker<MockTransport>| -> Vec<u32> {
            sent(worker).into_iter().filter_map(|r| match r {
                ControlResponse::FleetMetrics { interval_secs, .. } => Some(interval_secs),
                _ => None,
            }).collect()
        };
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        // Never told: a minute, as always.
        for s in [0, 5, 30, 64, 65] {
            worker.report_metrics(at(s));
        }
        assert_eq!(intervals(&worker), vec![60, 60]);
        // Out of range: refused, nothing changes.
        for (handle, secs) in [(1, 4), (2, 61), (3, 0), (4, 3600)] {
            worker.dispatch_command(ControlCommand::SetMetricsInterval { handle, secs });
        }
        assert_eq!(results(&worker), (1..=4).map(|h| (h, false, "bad_value".to_string())).collect::<Vec<_>>());
        assert_eq!(worker.metrics_interval, Duration::from_secs(60));
        // The command as the server sends it. The report that was due at 125 s comes earlier.
        worker.transport.push_inbound(br#"{"SetMetricsInterval":{"handle":5,"secs":10}}"#.to_vec());
        worker.poll_commands();
        assert_eq!(results(&worker).last(), Some(&(5, true, "ok".to_string())));
        let told = Instant::now();
        let after = |s| told + Duration::from_secs(s);
        worker.report_metrics(after(9));
        assert_eq!(intervals(&worker).len(), 2, "not before the interval is over");
        for s in [10, 15, 20, 30, 31, 40] {
            worker.report_metrics(after(s));
        }
        assert_eq!(intervals(&worker), vec![60, 60, 10, 10, 10, 10], "every 10 s, and the report says so");
        // Each of the seven values the server's setting offers, and back to a minute.
        for secs in [5, 10, 15, 20, 30, 45, 60] {
            worker.dispatch_command(ControlCommand::SetMetricsInterval { handle: 9, secs });
            assert_eq!(worker.metrics_interval, Duration::from_secs(u64::from(secs)));
            let before = intervals(&worker).len();
            let now = Instant::now() + Duration::from_secs(1000);
            worker.next_metrics = Some(now);
            worker.report_metrics(now);
            worker.report_metrics(now + Duration::from_secs(u64::from(secs) - 1));
            worker.report_metrics(now + Duration::from_secs(u64::from(secs)));
            assert_eq!(intervals(&worker)[before..], [secs, secs], "{secs} s");
        }
        // The switch is off: refused, and the interval stays.
        worker.dispatch_command(ControlCommand::SetMetricsInterval { handle: 10, secs: 5 });
        shared.state_write().fleet_control.enabled = false;
        worker.dispatch_command(ControlCommand::SetMetricsInterval { handle: 11, secs: 30 });
        assert_eq!(results(&worker).last(), Some(&(11, false, "fleet_control_off".to_string())));
        assert_eq!(worker.metrics_interval, Duration::from_secs(5));
        // A new connection starts at a minute again: only a server that asks gets it faster.
        shared.state_write().fleet_control.enabled = true;
        worker.transport.disconnect();
        worker.set_fleet_link(ControlLink::Disconnected);
        worker.try_connect();
        assert_eq!(worker.metrics_interval, Duration::from_secs(60));
        let before = intervals(&worker).len();
        let again = Instant::now() + Duration::from_secs(5000);
        for s in [0, 5, 30, 64, 65] {
            worker.report_metrics(again + Duration::from_secs(s));
        }
        assert_eq!(intervals(&worker)[before..], [60, 60]);
    }

    #[test]
    fn no_hello_to_a_server_without_fleet_control() {
        // Older servers never see the new messages: nothing is sent unless `fleet-control` is offered.
        let shared = station(true);
        let mut worker = ControlWorker::new(HashMap::new(), MockTransport::new().with_brew_extensions(&["bts-info"])).with_shared(shared.clone());
        worker.try_connect();
        worker.announce_switch_change();
        assert!(worker.transport.sent_payloads().is_empty());
        let fc = shared.state_read().fleet_control.clone();
        assert!(fc.connected && !fc.offered && fc.enabled);
    }

    #[test]
    fn disconnect_clears_the_control_offer_but_preserves_consent() {
        let shared = station(true);
        let mut worker = ControlWorker::new(HashMap::new(), MockTransport::new().with_brew_extensions(&[fleet::EXT_FLEET_CONTROL])).with_shared(shared.clone());
        worker.try_connect();
        assert!(shared.state_read().fleet_control.offered);
        worker.transport.disconnect();
        worker.set_fleet_link(ControlLink::Disconnected);
        let state = shared.state_read();
        assert!(!state.fleet_control.connected);
        assert!(!state.fleet_control.offered);
        assert!(state.fleet_control.enabled);
    }

    #[test]
    fn hello_after_connect_and_on_every_switch_change() {
        let shared = station(false);
        let mut worker =
            ControlWorker::new(HashMap::new(), MockTransport::new().with_brew_extensions(&[fleet::EXT_FLEET_CONTROL])).with_shared(shared.clone());
        worker.try_connect();
        assert!(shared.state_read().fleet_control.offered);
        worker.announce_switch_change();
        worker.announce_switch_change(); // unchanged: no second hello
        shared.state_write().fleet_control.enabled = true;
        worker.announce_switch_change();
        shared.state_write().fleet_control.enabled = false;
        worker.announce_switch_change();
        let hellos: Vec<(bool, Vec<String>)> = sent(&worker)
            .into_iter()
            .map(|r| match r {
                ControlResponse::StationHello { fleet_control, capabilities, protocol, version, .. } => {
                    assert_eq!(protocol, fleet::FLEET_PROTOCOL);
                    assert_eq!(version, tetra_core::STACK_VERSION);
                    (fleet_control, capabilities)
                }
                other => panic!("expected a hello, got {other:?}"),
            })
            .collect();
        assert_eq!(hellos, vec![(false, vec![]), (true, vec!["fleet-v1".to_string(), "maintenance-v1".to_string(), "restart-v1".to_string(), "rf-standby-v1".to_string(), "metrics-v1".to_string(), "metrics-interval-v1".to_string()]), (false, vec![])]);
    }

    #[test]
    fn dgna_reports_only_to_a_server_that_asks() {
        let (dispatcher, endpoint) = make_control_link();
        let mut dispatchers = HashMap::new();
        dispatchers.insert(TetraEntity::Mm, dispatcher);
        let shared = station(false);
        shared.state_write().subscribers.remember_dgna_group(2001, 91, Some("Ops".into()), 0);

        // An older server: neither the registry nor the changes.
        let mut old = ControlWorker::new(dispatchers.clone(), MockTransport::new().with_brew_extensions(&[fleet::EXT_FLEET_CONTROL]))
            .with_shared(shared.clone());
        old.try_connect();
        old.send_dgna_snapshot();
        endpoint.respond(dgna_report::changed(2001, 92, None, 0, true));
        old.collect_responses();
        assert!(old.transport.sent_payloads().is_empty());

        // A server with `dgna-report`: the registry once after the connect, then every change.
        let mut worker = ControlWorker::new(
            dispatchers,
            MockTransport::new().with_brew_extensions(&[fleet::EXT_FLEET_CONTROL, dgna_report::EXT_DGNA_REPORT]),
        )
        .with_shared(shared.clone());
        worker.try_connect();
        worker.send_dgna_snapshot();
        worker.send_dgna_snapshot();
        endpoint.respond(dgna_report::changed(2001, 91, None, 0, false));
        worker.collect_responses();
        let got = sent(&worker);
        assert_eq!(got.len(), 2, "{got:?}");
        match &got[0] {
            ControlResponse::DgnaGroups { groups } => {
                assert_eq!(groups.iter().map(|g| (g.issi, g.gssi)).collect::<Vec<_>>(), vec![(2001, 91)])
            }
            other => panic!("expected the registry, got {other:?}"),
        }
        assert!(matches!(got[1], ControlResponse::DgnaChanged { issi: 2001, gssi: 91, assigned: false, .. }));

        // A new connection sends the registry again.
        worker.try_connect();
        worker.send_dgna_snapshot();
        assert_eq!(sent(&worker).len(), 3);
    }

    fn fake_metrics(_: &mut metrics::CpuSampler) -> ControlResponse {
        metrics::report(Some(7.5), Some(50.0), vec![], 2, 0, "ok")
    }

    fn metrics_sent(worker: &ControlWorker<MockTransport>) -> usize {
        sent(worker).into_iter().filter(|r| matches!(r, ControlResponse::FleetMetrics { .. })).count()
    }

    #[test]
    fn metrics_every_minute_only_with_the_switch_and_a_fleet_server() {
        // A server without Fleet Control never gets metrics.
        let mut old = ControlWorker::new(HashMap::new(), MockTransport::new().with_brew_extensions(&["bts-info"])).with_shared(station(true));
        old.metrics_source = fake_metrics;
        old.try_connect();
        let t0 = Instant::now();
        for s in [0, 10, 70, 200] {
            old.report_metrics(t0 + Duration::from_secs(s));
        }
        assert_eq!(metrics_sent(&old), 0);

        let shared = station(false);
        let mut worker =
            ControlWorker::new(HashMap::new(), MockTransport::new().with_brew_extensions(&[fleet::EXT_FLEET_CONTROL])).with_shared(shared.clone());
        worker.metrics_source = fake_metrics;
        worker.try_connect();
        worker.report_metrics(t0);
        worker.report_metrics(t0 + Duration::from_secs(10));
        assert_eq!(metrics_sent(&worker), 0, "switch off: no metrics");
        shared.state_write().fleet_control.enabled = true;
        worker.report_metrics(t0 + Duration::from_secs(20)); // starts the clock
        worker.report_metrics(t0 + Duration::from_secs(24));
        assert_eq!(metrics_sent(&worker), 0);
        worker.report_metrics(t0 + Duration::from_secs(25)); // first report 5 s after the switch-on
        assert_eq!(metrics_sent(&worker), 1);
        worker.report_metrics(t0 + Duration::from_secs(60));
        assert_eq!(metrics_sent(&worker), 1);
        worker.report_metrics(t0 + Duration::from_secs(84));
        assert_eq!(metrics_sent(&worker), 1);
        worker.report_metrics(t0 + Duration::from_secs(85)); // then every 60 s
        assert_eq!(metrics_sent(&worker), 2);
        let last = sent(&worker).into_iter().rev().find(|r| matches!(r, ControlResponse::FleetMetrics { .. })).unwrap();
        assert!(matches!(last, ControlResponse::FleetMetrics { interval_secs: 60, radios: 2, .. }));
        shared.state_write().fleet_control.enabled = false;
        worker.report_metrics(t0 + Duration::from_secs(200));
        assert_eq!(metrics_sent(&worker), 2, "switch off again: no more metrics");
    }

    #[test]
    fn metrics_skip_missed_reports_and_start_a_new_window_on_reconnect() {
        let mut worker = ControlWorker::new(
            HashMap::new(),
            MockTransport::new().with_brew_extensions(&[fleet::EXT_FLEET_CONTROL]),
        )
        .with_shared(station(true));
        worker.metrics_source = fake_metrics;
        worker.try_connect();
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        for s in [0, 5, 68, 68, 69, 72] {
            worker.report_metrics(at(s));
        }
        assert_eq!(metrics_sent(&worker), 2);
        worker.transport.disconnect();
        worker.set_fleet_link(ControlLink::Disconnected);
        worker.try_connect();
        worker.report_metrics(at(73));
        worker.report_metrics(at(77));
        assert_eq!(metrics_sent(&worker), 2);
        worker.report_metrics(at(78));
        assert_eq!(metrics_sent(&worker), 3);
    }

    #[test]
    fn fleet_ping_answered_by_the_worker_with_the_switch() {
        let shared = station(false);
        let (mm_dispatcher, mm_endpoint) = make_control_link();
        let mut dispatchers = HashMap::new();
        dispatchers.insert(TetraEntity::Cmce, mm_dispatcher);
        let mut mock = MockTransport::new().with_brew_extensions(&[fleet::EXT_FLEET_CONTROL]);
        mock.push_inbound(br#"{"FleetPing":{"handle":11}}"#.to_vec());
        let mut worker = ControlWorker::new(dispatchers, mock).with_shared(shared.clone());
        worker.try_connect();
        worker.poll_commands();
        shared.state_write().fleet_control.enabled = true;
        worker.transport.push_inbound(br#"{"FleetPing":{"handle":12}}"#.to_vec());
        worker.poll_commands();
        assert!(mm_endpoint.try_recv().is_none(), "Fleet Control commands never reach the stack");
        let results: Vec<(u32, bool, String)> = sent(&worker)
            .into_iter()
            .map(|r| match r {
                ControlResponse::CommandResult { handle, ok, code, .. } => (handle, ok, code),
                other => panic!("expected a result, got {other:?}"),
            })
            .collect();
        assert_eq!(results, vec![(11, false, "fleet_control_off".to_string()), (12, true, "ok".to_string())]);
    }

    #[test]
    fn existing_commands_do_not_need_the_switch() {
        let shared = station(false);
        let (dispatcher, endpoint) = make_control_link();
        let mut dispatchers = HashMap::new();
        dispatchers.insert(TetraEntity::Cmce, dispatcher);
        let mut mock = MockTransport::new().with_brew_extensions(&[fleet::EXT_FLEET_CONTROL]);
        mock.push_inbound(ControlCodecJson.encode_command(&ControlCommand::KickMs { issi: 2001 }));
        let mut worker = ControlWorker::new(dispatchers, mock).with_shared(shared);
        worker.try_connect();
        worker.poll_commands();
        assert!(matches!(endpoint.try_recv(), Some(ControlCommand::KickMs { issi: 2001 })));
    }

    #[test]
    fn config_commands_are_answered_by_the_worker_with_the_switch() {
        let shared = station(false);
        let (dispatcher, endpoint) = make_control_link();
        let mut dispatchers = HashMap::new();
        dispatchers.insert(TetraEntity::Cmce, dispatcher);
        let mut mock = MockTransport::new().with_brew_extensions(&[fleet::EXT_FLEET_CONTROL]);
        mock.push_inbound(br#"{"GetConfig":{"handle":21}}"#.to_vec());
        mock.push_inbound(br#"{"ConfirmConfig":{"handle":22}}"#.to_vec());
        let mut worker = ControlWorker::new(dispatchers, mock).with_shared(shared);
        worker.try_connect();
        worker.poll_commands();
        assert!(endpoint.try_recv().is_none(), "config commands never reach the stack");
        let got: Vec<(u32, bool, String)> = sent(&worker)
            .into_iter()
            .map(|r| match r {
                ControlResponse::ConfigInfo { handle, ok, code, .. } | ControlResponse::CommandResult { handle, ok, code, .. } => (handle, ok, code),
                other => panic!("expected an answer, got {other:?}"),
            })
            .collect();
        assert_eq!(got, vec![(21, false, "fleet_control_off".to_string()), (22, false, "fleet_control_off".to_string())]);
    }
}
