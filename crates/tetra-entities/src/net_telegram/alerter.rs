//! The alerter worker thread.
//!
//! Consumes [`TelegramAlertMsg`]s, decides what is worth notifying about, and sends formatted
//! messages via [`TelegramClient`]. All policy lives here: which events map to which category,
//! de-duplication, and rate-limiting so a busy or flapping station never spams the owner.
//!
//! Settings are read live through [`SharedConfig::effective_telegram`], so toggling alerts on/off
//! or editing recipients from the dashboard takes effect without a restart.
//!
//! Loop-safety: the dashboard log thread forwards WARN/ERROR lines here as the "critical status"
//! catch-all. To avoid an infinite loop, this module logs its own send failures at `debug!`
//! level (the log thread only forwards WARN/ERROR), so a failing send never re-enters as an alert.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use crossbeam_channel::RecvTimeoutError;
use tetra_config::bluestation::{CfgTelegram, SharedConfig};

use super::client::TelegramClient;
use super::format::{self, StationInfo};
use super::server_notice::{Action as NoticeAction, NoticeTracker, Stage as NoticeStage, View as NoticeView};
use super::{TelegramAlertMsg, TelegramAlertSource};
use crate::net_brew::protocol::ServerNoticePhase;
use crate::net_snom::SnomNotifySink;
use crate::net_telemetry::TelemetryEvent;

/// SDS protocol identifier for the Location Information Protocol (LIP / APRS-style beacons).
const LIP_PROTOCOL_ID: u8 = 10;

/// How long to wait on the channel before running the maintenance cycle.
const POLL: Duration = Duration::from_millis(500);
/// Hold a generic disconnect briefly so an accompanying T351 drop can suppress it.
const DISCONNECT_COALESCE: Duration = Duration::from_secs(2);
/// A disconnect arriving within this window of a T351 drop for the same ISSI is the same event.
const T351_WINDOW: Duration = Duration::from_secs(5);
/// Minimum spacing between LIP beacon alerts from the same radio (beacons can be frequent).
const LIP_DEBOUNCE: Duration = Duration::from_secs(60);
/// Coalescing window for critical-log alerts: collect lines for this long, then send one message.
const LOG_COALESCE: Duration = Duration::from_secs(5);
/// Maximum log lines shown per coalesced message; the rest are summarised as "+N more".
const LOG_MAX_LINES: usize = 5;
/// At most one LLC retransmission warning per radio in this time: an unreachable radio (switched
/// off, out of coverage, being programmed) misses every presence check, which is one warning a
/// minute with `presence_check_secs = 30`. The log keeps them all.
const RADIO_RETRANSMIT_SPACING: Duration = Duration::from_secs(600);

/// The radio of an LLC "schedule_retransmissions: SSI <ssi> ..." warning (exhausted
/// retransmissions, repeated UMAC discards, unexpected reporter state).
fn retransmit_warning_ssi(message: &str) -> Option<u32> {
    let rest = message.strip_prefix("schedule_retransmissions: SSI ")?;
    let digits: &str = &rest[..rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len())];
    digits.parse().ok()
}

/// Hard cap on buffered log lines between flushes (excess is counted, not stored).
const LOG_BUFFER_CAP: usize = 50;

pub struct TelegramAlerter {
    cfg: SharedConfig,
    source: TelegramAlertSource,
    client: TelegramClient,
    station: StationInfo,

    /// ISSIs currently considered attached — used to alert only on the unknown→known transition
    /// (so periodic re-registrations don't fire a "connected" alert).
    known_issis: HashSet<u32>,
    /// ISSI → time a T351 drop fired, so the accompanying generic deregistration is suppressed.
    recent_t351: HashMap<u32, Instant>,
    /// ISSI → time a deregistration arrived, held briefly so a T351 drop can upgrade it.
    pending_disconnect: HashMap<u32, Instant>,
    /// ISSI → time of the last LIP beacon alert (debounce).
    last_lip_alert: HashMap<u32, Instant>,
    /// Last observed backhaul state; `None` until the first observation (which is not alerted,
    /// to avoid a "connected" alert on every restart — only genuine up/down changes alert).
    last_brew: Option<bool>,
    /// A planned update or restart the Brew server announced: one message, edited as it goes
    /// on, instead of the ordinary "disconnected" / "connected" pair.
    notice: NoticeTracker,
    /// Chat → id of that message.
    notice_msgs: HashMap<i64, i64>,

    /// ISSI → when its last LLC retransmission warning went out (one per radio per 10 minutes).
    retransmit_told: HashMap<u32, Instant>,
    /// Buffered critical-log lines awaiting a coalesced flush.
    log_buffer: Vec<(String, String)>,
    /// Count of log lines dropped because the buffer was full since the last flush.
    log_dropped: usize,
    /// When the current (non-empty) log buffer started accumulating.
    log_window_start: Option<Instant>,

    /// Last observed overall health level; `None` until the first snapshot. Used to alert only on
    /// level transitions (the monitor samples every few seconds, but most samples don't change).
    last_health: Option<crate::health::HealthLevel>,

    /// ISSIs currently in active emergency — alert only on the idle→emergency transition so the
    /// radio's periodic emergency re-sends don't re-fire the alert.
    emergency_issis: HashSet<u32>,
    /// Optional Snom display fanout. Receives the same already-formatted alert once per alert.
    snom_sink: Option<SnomNotifySink>,
}

impl TelegramAlerter {
    pub fn new(cfg: SharedConfig, source: TelegramAlertSource) -> Self {
        let station = StationInfo::from_config(&cfg);
        Self {
            cfg,
            source,
            client: TelegramClient::new(),
            station,
            known_issis: HashSet::new(),
            recent_t351: HashMap::new(),
            pending_disconnect: HashMap::new(),
            last_lip_alert: HashMap::new(),
            last_brew: None,
            notice: NoticeTracker::default(),
            notice_msgs: HashMap::new(),
            retransmit_told: HashMap::new(),
            log_buffer: Vec::new(),
            log_dropped: 0,
            log_window_start: None,
            last_health: None,
            emergency_issis: HashSet::new(),
            snom_sink: None,
        }
    }

    pub fn with_snom_sink(mut self, sink: Option<SnomNotifySink>) -> Self {
        self.snom_sink = sink;
        self
    }

    pub fn run(&mut self) {
        tracing::info!("Telegram alerter started");
        loop {
            match self.source.recv_timeout(POLL) {
                Ok(TelegramAlertMsg::Event(event)) => self.handle_event(event),
                Ok(TelegramAlertMsg::CriticalLog { level, message }) => self.handle_log(level, message),
                Ok(TelegramAlertMsg::Dapnet { prefix, callsign, text }) => self.handle_dapnet(prefix, callsign, text),
                Ok(TelegramAlertMsg::Meshcom { prefix, src, text }) => self.handle_dapnet(prefix, src, text),
                Ok(TelegramAlertMsg::Geoalarm { prefix, source, text }) => self.handle_dapnet(prefix, source, text),
                Ok(TelegramAlertMsg::SystemIp { info, changed }) => self.handle_system_ip(&info, changed),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            self.maintenance();
        }
        tracing::info!("Telegram alerter exiting");
    }

    fn handle_event(&mut self, event: TelemetryEvent) {
        let tg = self.cfg.effective_telegram();
        match event {
            TelemetryEvent::MsRegistration { issi } => {
                self.recent_t351.remove(&issi);
                // A registration that arrives while a disconnect is pending is a flap / immediate
                // re-registration: cancel the pending disconnect and emit nothing.
                if self.pending_disconnect.remove(&issi).is_some() {
                    self.known_issis.insert(issi);
                    return;
                }
                let is_new = self.known_issis.insert(issi);
                if is_new && tg.alert_connect && tg.is_deliverable() {
                    let html = format::connect(&self.station, issi);
                    self.send_all(&tg, &html);
                }
            }
            TelemetryEvent::MsDeregistration { issi } => {
                // Defer: a T351 drop (emitted right after) should replace the generic disconnect.
                self.pending_disconnect.entry(issi).or_insert_with(Instant::now);
            }
            TelemetryEvent::MsTimeoutDrop { issi } => {
                self.recent_t351.insert(issi, Instant::now());
                self.pending_disconnect.remove(&issi);
                // Only alert on the transition from known→dropped. A radio that stays gone can
                // re-trigger T351 first-expiry on later intervals; once we've dropped it from
                // known_issis it won't re-alert until it reconnects (MsRegistration) and drops
                // again. (On a fresh boot an unseen radio's drop is silent — intended.)
                let was_known = self.known_issis.remove(&issi);
                if was_known && tg.alert_t351 && tg.is_deliverable() {
                    let html = format::t351_drop(&self.station, issi);
                    self.send_all(&tg, &html);
                }
            }
            TelemetryEvent::BrewConnected { connected, server_version } => {
                let changed = self.last_brew.is_some_and(|prev| prev != connected);
                self.last_brew = Some(connected);
                // During an announced update or restart the link going away and coming back is
                // part of that message, not an outage.
                let verdict = self.notice.on_link(connected, Instant::now(), chrono::Local::now());
                if let Some(action) = verdict.action {
                    self.notice_apply(&tg, action);
                }
                if changed && !verdict.suppress && tg.alert_backhaul && tg.is_deliverable() {
                    let html = format::backhaul(&self.station, connected, server_version);
                    self.send_all(&tg, &html);
                }
            }
            TelemetryEvent::BrewServerNotice { seq, started_ms, update, phase, from, to } => {
                let Some(phase) = ServerNoticePhase::from_u8(phase) else { return };
                let action = self
                    .notice
                    .on_notice(seq, started_ms, update, phase, &from, &to, Instant::now(), chrono::Local::now());
                if let Some(action) = action {
                    self.notice_apply(&tg, action);
                }
            }
            // LIP/APRS position beacons: SDS protocol id 10, received over the air from a radio.
            TelemetryEvent::SdsLog {
                direction,
                source_issi,
                dest_issi,
                protocol_id,
                text,
                ..
            } if protocol_id == LIP_PROTOCOL_ID && direction == "rx" => {
                let debounced = self.last_lip_alert.get(&source_issi).is_some_and(|t| t.elapsed() < LIP_DEBOUNCE);
                if !debounced {
                    self.last_lip_alert.insert(source_issi, Instant::now());
                    if tg.alert_lip && tg.is_deliverable() {
                        let html = format::lip_beacon(&self.station, source_issi, dest_issi, &text);
                        self.send_all(&tg, &html);
                    }
                }
            }
            // Station-health level change. Alert only on transitions; the first observation is
            // silent unless it's already not-Ok (so a healthy boot doesn't spam an alert).
            TelemetryEvent::HealthSnapshot(snap) => {
                let first = self.last_health.is_none();
                let changed = self.last_health != Some(snap.overall);
                self.last_health = Some(snap.overall);
                let healthy = matches!(snap.overall, crate::health::HealthLevel::Ok);
                if changed && (!first || !healthy) && tg.alert_health && tg.is_deliverable() {
                    let html = format::health(&self.station, &snap);
                    self.send_all(&tg, &html);
                }
            }
            // Emergency raised by a radio (emergency status PDU or emergency-priority call).
            // Alert only on the idle→emergency transition; gated by the [emergency] telegram_alert
            // toggle (read live), so the radio's periodic re-sends don't spam.
            TelemetryEvent::EmergencyAlarm { source_issi, dest_ssi } => {
                let is_new = self.emergency_issis.insert(source_issi);
                if is_new && self.cfg.config().emergency.telegram_alert && tg.is_deliverable() {
                    let html = format::emergency(&self.station, source_issi, dest_ssi);
                    self.send_all(&tg, &html);
                }
            }
            TelemetryEvent::EmergencyCancel { source_issi } => {
                self.emergency_issis.remove(&source_issi);
            }
            _ => {}
        }
    }

    fn handle_log(&mut self, level: String, message: String) {
        // The link's own complaints during an announced restart are part of that message.
        if self.notice.current().is_some_and(|v| v.stage == NoticeStage::Restarting)
            && (message.starts_with("BrewWorker: connection error") || message.starts_with("BrewEntity: Brew backhaul disconnected"))
        {
            return;
        }
        if let Some(ssi) = retransmit_warning_ssi(&message) {
            let now = Instant::now();
            self.retransmit_told.retain(|_, at| now.duration_since(*at) < RADIO_RETRANSMIT_SPACING);
            if self.retransmit_told.contains_key(&ssi) {
                return;
            }
            self.retransmit_told.insert(ssi, now);
        }
        if self.log_buffer.is_empty() {
            self.log_window_start = Some(Instant::now());
        }
        if self.log_buffer.len() < LOG_BUFFER_CAP {
            self.log_buffer.push((level, message));
        } else {
            self.log_dropped += 1;
        }
    }

    fn handle_dapnet(&self, prefix: String, callsign: String, text: String) {
        let tg = self.cfg.effective_telegram();
        if tg.is_deliverable() {
            let html = format::dapnet(&self.station, &prefix, &callsign, &text);
            self.send_all(&tg, &html);
        }
    }

    fn handle_system_ip(&self, info: &crate::system_ip::SystemIpInfo, changed: bool) {
        let tg = self.cfg.effective_telegram();
        if tg.alert_system_ip && tg.is_deliverable() {
            let html = format::system_ip(&self.station, info, changed);
            self.send_all(&tg, &html);
        }
    }

    /// Per-tick maintenance: emit deferred disconnects and flush the coalesced log buffer.
    fn maintenance(&mut self) {
        let tg = self.cfg.effective_telegram();

        // Deferred disconnects whose coalesce window elapsed.
        let due: Vec<u32> = self
            .pending_disconnect
            .iter()
            .filter(|(_, t)| t.elapsed() >= DISCONNECT_COALESCE)
            .map(|(issi, _)| *issi)
            .collect();
        for issi in due {
            self.pending_disconnect.remove(&issi);
            self.known_issis.remove(&issi);
            let suppressed = self.recent_t351.get(&issi).is_some_and(|t| t.elapsed() < T351_WINDOW);
            if !suppressed && tg.alert_disconnect && tg.is_deliverable() {
                let html = format::disconnect(&self.station, issi);
                self.send_all(&tg, &html);
            }
        }

        if let Some(action) = self.notice.tick(Instant::now()) {
            self.notice_apply(&tg, action);
        }

        // Prune stale T351 markers.
        self.recent_t351.retain(|_, t| t.elapsed() < T351_WINDOW);

        // Flush the coalesced log buffer once its window elapses.
        if let Some(start) = self.log_window_start
            && start.elapsed() >= LOG_COALESCE
        {
            self.flush_logs(&tg);
        }
    }

    fn flush_logs(&mut self, tg: &CfgTelegram) {
        let buffer = std::mem::take(&mut self.log_buffer);
        let dropped = std::mem::take(&mut self.log_dropped);
        self.log_window_start = None;
        if buffer.is_empty() {
            return;
        }
        if tg.alert_critical_logs && tg.is_deliverable() {
            let shown = buffer.len().min(LOG_MAX_LINES);
            let extra = (buffer.len() - shown) + dropped;
            let html = format::critical_logs(&self.station, &buffer[..shown], extra);
            self.send_all(tg, &html);
        }
    }

    /// Post or edit the message of an announced server update or restart. It belongs to the
    /// backhaul alerts, so their switch covers it. An edit notifies nobody, so a server that
    /// stays away is also told as the ordinary outage.
    fn notice_apply(&mut self, tg: &CfgTelegram, action: NoticeAction) {
        if !(tg.alert_backhaul && tg.is_deliverable()) {
            return;
        }
        let (view, fresh): (NoticeView, bool) = match action {
            NoticeAction::Post(v) => (v, true),
            NoticeAction::Edit(v) => (v, false),
        };
        if fresh {
            self.notice_msgs.clear();
        }
        let lang = self.cfg.config().dashboard.as_ref().and_then(|d| d.language.clone()).unwrap_or_default();
        let html = format::server_notice(&self.station, &view, &lang);
        if fresh && let Some(sink) = &self.snom_sink {
            sink.send_telegram_html(html.clone());
        }
        let token = tg.bot_token.as_ref();
        for &chat_id in &tg.chat_ids {
            if let Some(&id) = self.notice_msgs.get(&chat_id) {
                match self.client.edit_message_html(token, chat_id, id, &html) {
                    Ok(()) => continue,
                    Err(e) => tracing::debug!("Telegram: edit in chat {} failed: {}", chat_id, e),
                }
            }
            match self.client.send_message_html_id(token, chat_id, &html) {
                Ok(id) => {
                    self.notice_msgs.insert(chat_id, id);
                }
                Err(e) => tracing::debug!("Telegram: send to chat {} failed: {}", chat_id, e),
            }
        }
        if view.stage == NoticeStage::Overdue {
            let html = format::backhaul(&self.station, false, 0);
            self.send_all(tg, &html);
        }
    }

    /// Deliver one HTML message to every configured chat. Failures are logged at `debug!` (never
    /// WARN/ERROR) so the critical-log catch-all cannot re-feed them as alerts.
    fn send_all(&self, tg: &CfgTelegram, html: &str) {
        if let Some(sink) = &self.snom_sink {
            sink.send_telegram_html(html.to_string());
        }
        let token = tg.bot_token.as_ref();
        for &chat_id in &tg.chat_ids {
            if let Err(e) = self.client.send_message_html(token, chat_id, html) {
                tracing::debug!("Telegram: send to chat {} failed: {}", chat_id, e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tetra_config::bluestation::SharedConfig;

    /// A SharedConfig with no `[telegram_alerts]` section → `effective_telegram()` is not
    /// deliverable, so `handle_event` exercises the dedup/coalescing state machine without ever
    /// touching the network.
    fn test_cfg() -> SharedConfig {
        let toml = r#"
config_version = "0.6"
stack_mode = "Bs"
[phy_io]
backend = "None"
[net_info]
mcc = 901
mnc = 9999
[cell_info]
main_carrier = 1584
freq_band = 4
freq_offset = 0
duplex_spacing = 4
reverse_operation = false
location_area = 1
"#;
        let cfg = tetra_config::bluestation::parsing::from_toml_str(toml).unwrap();
        SharedConfig::from_parts(cfg, None)
    }

    fn alerter() -> TelegramAlerter {
        let (_sink, source) = super::super::telegram_alert_channel();
        // Keep the sink alive for the alerter's lifetime is unnecessary here — we call
        // handle_event directly and never run the recv loop.
        TelegramAlerter::new(test_cfg(), source)
    }

    #[test]
    fn connect_is_transition_only() {
        let mut a = alerter();
        a.handle_event(TelemetryEvent::MsRegistration { issi: 100 });
        assert!(a.known_issis.contains(&100));
        // A periodic re-registration of a known ISSI must not grow the set (i.e. no re-alert).
        a.handle_event(TelemetryEvent::MsRegistration { issi: 100 });
        assert_eq!(a.known_issis.len(), 1);
    }

    #[test]
    fn disconnect_is_deferred_then_t351_suppresses_it() {
        let mut a = alerter();
        a.handle_event(TelemetryEvent::MsRegistration { issi: 100 });
        // Deregistration is held (not applied) so a T351 drop can upgrade it.
        a.handle_event(TelemetryEvent::MsDeregistration { issi: 100 });
        assert!(a.pending_disconnect.contains_key(&100));
        assert!(a.known_issis.contains(&100));
        // The T351 drop fires its own alert, clears the pending generic disconnect, and forgets
        // the ISSI.
        a.handle_event(TelemetryEvent::MsTimeoutDrop { issi: 100 });
        assert!(a.recent_t351.contains_key(&100));
        assert!(!a.pending_disconnect.contains_key(&100));
        assert!(!a.known_issis.contains(&100));
    }

    #[test]
    fn reregister_cancels_pending_disconnect() {
        let mut a = alerter();
        a.handle_event(TelemetryEvent::MsRegistration { issi: 7 });
        a.handle_event(TelemetryEvent::MsDeregistration { issi: 7 });
        assert!(a.pending_disconnect.contains_key(&7));
        // A flap (re-registration within the coalesce window) cancels the pending disconnect.
        a.handle_event(TelemetryEvent::MsRegistration { issi: 7 });
        assert!(!a.pending_disconnect.contains_key(&7));
        assert!(a.known_issis.contains(&7));
    }

    #[test]
    fn t351_drop_for_unknown_issi_is_a_noop() {
        // A T351 drop for a radio we never saw connect must not be tracked as a known drop
        // (so it can't later masquerade as a transition). known_issis stays empty.
        let mut a = alerter();
        a.handle_event(TelemetryEvent::MsTimeoutDrop { issi: 555 });
        assert!(!a.known_issis.contains(&555));
        assert!(a.known_issis.is_empty());
        // It is still recorded as a recent T351 so a trailing generic disconnect is coalesced.
        assert!(a.recent_t351.contains_key(&555));
    }

    #[test]
    fn backhaul_first_observation_is_not_an_event() {
        let mut a = alerter();
        // First observation only records state (no spurious "connected" alert on every restart).
        a.handle_event(TelemetryEvent::BrewConnected {
            connected: true,
            server_version: 1,
        });
        assert_eq!(a.last_brew, Some(true));
    }

    #[test]
    fn critical_log_buffers_until_flush_window() {
        let mut a = alerter();
        a.handle_log("WARN".to_string(), "something".to_string());
        assert_eq!(a.log_buffer.len(), 1);
        assert!(a.log_window_start.is_some());
    }

    /// An unreachable radio misses every presence check (one warning a minute for 21 minutes in
    /// a field log): one station warning per radio per 10 minutes, other radios still alert.
    #[test]
    fn retransmission_warnings_are_one_per_radio_per_ten_minutes() {
        let mut a = alerter();
        let line = |ssi: u32, ns: u8| format!("schedule_retransmissions: SSI {ssi} carrier 1528 N(S) {ns} exhausted retransmissions and ACK grace window");
        assert_eq!(retransmit_warning_ssi(&line(2320972, 0)), Some(2320972));
        assert_eq!(retransmit_warning_ssi("schedule_retransmissions: SSI 7 carrier 1 N(S) 0 expired after repeated UMAC discards; leaving reporter discarded"), Some(7));
        assert_eq!(retransmit_warning_ssi("something else"), None);
        for n in 0..21 {
            a.handle_log("WARN".to_string(), line(2320972, n % 2));
        }
        assert_eq!(a.log_buffer.len(), 1, "one warning for the radio");
        a.handle_log("WARN".to_string(), line(2320973, 0));
        assert_eq!(a.log_buffer.len(), 2, "another radio still alerts");
        a.handle_log("WARN".to_string(), "something else".to_string());
        assert_eq!(a.log_buffer.len(), 3, "other warnings are not limited");
        // Ten minutes later the radio alerts again.
        let past = Instant::now() - RADIO_RETRANSMIT_SPACING;
        a.retransmit_told.insert(2320972, past);
        a.handle_log("WARN".to_string(), line(2320972, 1));
        assert_eq!(a.log_buffer.len(), 4);
    }
    /// A stand-in for the Bot API on localhost: answers `sendMessage` with rising message ids
    /// and `editMessageText` with ok, and records `(method, body)` of every call.
    fn fake_bot_api() -> (String, std::sync::Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = calls.clone();
        std::thread::spawn(move || {
            let mut next_id = 500;
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let (head_end, len) = loop {
                    let n = stream.read(&mut chunk).unwrap_or(0);
                    if n == 0 {
                        break (0, 0);
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..pos]).to_ascii_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        break (pos + 4, len);
                    }
                };
                while buf.len() < head_end + len {
                    let n = stream.read(&mut chunk).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                let method = head.split_whitespace().nth(1).unwrap_or("").rsplit('/').next().unwrap_or("").to_string();
                let body: serde_json::Value = serde_json::from_slice(&buf[head_end..]).unwrap_or_default();
                let answer = if method == "sendMessage" {
                    next_id += 1;
                    format!(r#"{{"ok":true,"result":{{"message_id":{next_id}}}}}"#)
                } else {
                    r#"{"ok":true,"result":true}"#.to_string()
                };
                seen.lock().unwrap().push((method, body));
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    answer.len(),
                    answer
                );
            }
        });
        (base, calls)
    }

    fn notice(seq: u64, phase: ServerNoticePhase) -> TelemetryEvent {
        TelemetryEvent::BrewServerNotice {
            seq,
            started_ms: 1_797_171_700_000,
            update: true,
            phase: phase as u8,
            from: "2.0.4".to_string(),
            to: "2.0.5".to_string(),
        }
    }

    /// An announced server update is one message per chat: posted when the build starts, edited
    /// at the restart and when the link is back, in the station's language, and the ordinary
    /// "Brew backhaul disconnected / connected" pair stays away.
    #[test]
    fn an_announced_server_update_is_one_edited_message() {
        let (base, calls) = fake_bot_api();
        let toml = r#"
config_version = "0.6"
stack_mode = "Bs"
[phy_io]
backend = "None"
[net_info]
mcc = 901
mnc = 9999
[cell_info]
main_carrier = 1584
freq_band = 4
freq_offset = 0
duplex_spacing = 4
reverse_operation = false
location_area = 1
[dashboard]
language = "de"
[telegram_alerts]
enabled = true
bot_token = "123:ABC"
chat_ids = [42]
"#;
        let cfg = tetra_config::bluestation::parsing::from_toml_str(toml).unwrap();
        let (_sink, source) = super::super::telegram_alert_channel();
        let mut a = TelegramAlerter::new(SharedConfig::from_parts(cfg, None), source);
        a.client = TelegramClient::with_base(&base);
        let link = |connected| TelemetryEvent::BrewConnected { connected, server_version: 1 };

        a.handle_event(link(true));
        a.handle_event(notice(1, ServerNoticePhase::Building));
        a.handle_event(notice(2, ServerNoticePhase::Restarting));
        // What the link logs about the announced restart is not a "Station error" on top.
        a.handle_log("ERROR".into(), "BrewWorker: connection error: transport disconnected, reconnecting in 15s".into());
        a.handle_log("WARN".into(), "BrewEntity: Brew backhaul disconnected: transport disconnected — releasing all active calls".into());
        assert!(a.log_buffer.is_empty());
        a.handle_log("ERROR".into(), "something else broke".into());
        assert_eq!(a.log_buffer.len(), 1);
        a.log_buffer.clear();
        a.handle_event(link(false));
        a.handle_event(link(true));
        a.handle_event(notice(3, ServerNoticePhase::Done));

        let calls = calls.lock().unwrap();
        let methods: Vec<&str> = calls.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(methods, ["sendMessage", "editMessageText", "editMessageText"], "{calls:#?}");
        let text = |i: usize| calls[i].1["text"].as_str().unwrap().to_string();
        assert!(text(0).contains("<b>Brew-Server-Update läuft</b>"), "{}", text(0));
        assert!(text(0).contains("<code>2.0.4</code> → <code>2.0.5</code>"));
        assert!(text(1).contains("Der Server startet jetzt neu."), "{}", text(1));
        assert!(text(2).contains("<b>Brew-Server-Update abgeschlossen</b>"), "{}", text(2));
        assert!(text(2).contains("Beginn: ") && text(2).contains("Ende: ") && text(2).contains("Ausfallzeit: <b>0 s</b>"), "{}", text(2));
        for (_, body) in &calls[1..] {
            assert_eq!(body["chat_id"], 42);
            assert_eq!(body["message_id"], 501, "the posted message is the one edited");
        }
    }

    /// Without an announcement a lost link is the ordinary alert, as before.
    #[test]
    fn an_unannounced_outage_is_still_the_ordinary_alert() {
        let (base, calls) = fake_bot_api();
        let toml = "config_version = \"0.6\"\nstack_mode = \"Bs\"\n[phy_io]\nbackend = \"None\"\n[net_info]\nmcc = 901\nmnc = 9999\n[cell_info]\nmain_carrier = 1584\nfreq_band = 4\nfreq_offset = 0\nduplex_spacing = 4\nreverse_operation = false\nlocation_area = 1\n[telegram_alerts]\nenabled = true\nbot_token = \"123:ABC\"\nchat_ids = [42]\n";
        let cfg = tetra_config::bluestation::parsing::from_toml_str(toml).unwrap();
        let (_sink, source) = super::super::telegram_alert_channel();
        let mut a = TelegramAlerter::new(SharedConfig::from_parts(cfg, None), source);
        a.client = TelegramClient::with_base(&base);
        for connected in [true, false, true] {
            a.handle_event(TelemetryEvent::BrewConnected { connected, server_version: 1 });
        }
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2, "{calls:#?}");
        assert!(calls[0].1["text"].as_str().unwrap().contains("Brew backhaul disconnected"));
        assert!(calls[1].1["text"].as_str().unwrap().contains("Brew backhaul connected"));
    }

}
