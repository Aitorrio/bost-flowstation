//! Packet data as the dashboard shows it: totals since the start of the station and one row per
//! radio. Process-wide like [`crate::radio_directory`], because every cell runs its own stack. Nothing
//! of it leaves the station.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::sync::RwLock;
use std::time::Instant;

use serde_json::{Value, json};
use tetra_config::bluestation::SharedConfig;
use tetra_core::CellId;

use crate::cell_context;
use crate::llc::advanced_link::AlEvent;
use crate::sndcp::session::SessionView;
use crate::sndcp::sndcp_bs::packet_channel_timeslot;

/// Rows kept. The radio that was active longest ago makes room for a new one.
const MAX_RADIOS: usize = 100;
const MS_PER_TIMESLOT: f64 = 85.0 / 6.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    /// No PDP context
    Idle,
    Standby,
    /// On the packet data channel
    Ready,
}

struct Radio {
    /// Where it was last active
    cell: CellId,
    state: State,
    link_up: bool,
    addresses: Vec<Ipv4Addr>,
    last_active: Instant,
    octets_up: u64,
    octets_down: u64,
}

struct Transfer {
    issi: u32,
    octets: usize,
    timeslots: u32,
    at: Instant,
}

/// The last time a web page was loaded for a radio
struct WebPage {
    error: Option<String>,
    at: Instant,
}

struct Registry {
    radios: BTreeMap<u32, Radio>,
    answers: u64,
    segments_received: u64,
    segments_received_again: u64,
    segments_sent: u64,
    segments_sent_again: u64,
    transfers_received: u64,
    transfers_confirmed: u64,
    transfers_failed: u64,
    fcs_errors: u64,
    last_transfer: Option<Transfer>,
    last_web_page: Option<WebPage>,
}

static REGISTRY: RwLock<Registry> = RwLock::new(Registry::new());

fn write(f: impl FnOnce(&mut Registry)) {
    f(&mut REGISTRY.write().unwrap_or_else(|e| e.into_inner()));
}

/// Something happened on the advanced link of a radio
pub fn on_link_event(issi: u32, event: AlEvent) {
    write(|r| r.on_link_event(cell_context::current(), issi, event));
}

/// The SNDCP state of a radio has changed; `None` when it has no PDP context any more
pub fn on_session(issi: u32, session: Option<SessionView>) {
    write(|r| r.on_session(cell_context::current(), issi, session));
}

pub fn on_npdu_received(issi: u32, octets: usize) {
    write(|r| r.active(cell_context::current(), issi).octets_up += octets as u64);
}

/// An N-PDU has been handed to the lower layers. All of them are answers of the WAP gateway.
pub fn on_npdu_sent(issi: u32, octets: usize) {
    write(|r| {
        r.answers += 1;
        r.active(cell_context::current(), issi).octets_down += octets as u64;
    });
}

/// A web page for the browser of a radio has been loaded, or could not be loaded
pub fn on_web_page(error: Option<String>) {
    write(|r| r.last_web_page = Some(WebPage { error, at: Instant::now() }));
}

/// `radios` with the most recently active first, `totals` and `last_transfer`
pub fn snapshot() -> Value {
    REGISTRY.read().unwrap_or_else(|e| e.into_inner()).snapshot()
}

/// [`snapshot`] with the WAP gateway of every cell and the timeslot of the packet data channel, for
/// the dashboard
pub fn status_json(primary: &SharedConfig) -> Value {
    let gateway = |id: CellId, config: &SharedConfig| {
        let config = config.config();
        let wap = config.cell.wap_ip.filter(|_| config.cell.wap_enabled());
        json!({
            "id": id.0,
            "enabled": wap.is_some(),
            "address": wap.map(|wap| Ipv4Addr::from(wap.address)),
            "port": wap.map(|wap| wap.port),
        })
    };
    let mut cells = vec![gateway(CellId::PRIMARY, primary)];
    cells.extend(crate::net_site::extra_cells().iter().map(|(id, config)| gateway(*id, config)));
    let mut status = snapshot();
    status["cells"] = cells.into();
    status["timeslot"] = packet_channel_timeslot().into();
    // Radios whose channel has several timeslots at the moment
    let extra = crate::net_site::extra_cells();
    let configs: Vec<&SharedConfig> = std::iter::once(primary).chain(extra.iter().map(|(_, config)| config)).collect();
    for radio in status["radios"].as_array_mut().into_iter().flatten() {
        let issi = radio["issi"].as_u64().unwrap_or(0) as u32;
        let width = configs.iter().find_map(|config| config.state_read().packet_channel_widths.get(&issi).copied());
        radio["timeslots"] = width.unwrap_or(1).into();
    }
    // Most timeslots of a packet data channel, chosen on the page
    status["max_timeslots"] = primary.config().cell.wap_ip.unwrap_or_default().timeslots.into();
    let page = primary.effective_wap_page();
    status["page"] = json!({
        "brew": page.brew,
        "custom": page.custom,
        "url": page.url,
        "open": page.open,
        "brew_host": primary.config().brew.as_ref().filter(|b| b.username.is_some()).map(|b| b.host.clone()),
    });
    status
}

impl Registry {
    const fn new() -> Self {
        Registry {
            radios: BTreeMap::new(),
            answers: 0,
            segments_received: 0,
            segments_received_again: 0,
            segments_sent: 0,
            segments_sent_again: 0,
            transfers_received: 0,
            transfers_confirmed: 0,
            transfers_failed: 0,
            fcs_errors: 0,
            last_transfer: None,
            last_web_page: None,
        }
    }

    /// The row of a radio, which is on `cell` now
    fn row(&mut self, cell: CellId, issi: u32) -> &mut Radio {
        if !self.radios.contains_key(&issi)
            && self.radios.len() >= MAX_RADIOS
            && let Some(oldest) = self.radios.iter().min_by_key(|(_, radio)| radio.last_active).map(|(&issi, _)| issi)
        {
            self.radios.remove(&oldest);
        }
        let radio = self.radios.entry(issi).or_insert_with(|| Radio {
            cell,
            state: State::Idle,
            link_up: false,
            addresses: Vec::new(),
            last_active: Instant::now(),
            octets_up: 0,
            octets_down: 0,
        });
        radio.cell = cell;
        radio
    }

    fn active(&mut self, cell: CellId, issi: u32) -> &mut Radio {
        let radio = self.row(cell, issi);
        radio.last_active = Instant::now();
        radio
    }

    /// The radio has moved on to another cell, so what this one says about its end is old news
    fn has_left(&self, cell: CellId, issi: u32) -> bool {
        self.radios.get(&issi).is_some_and(|radio| radio.cell != cell)
    }

    fn on_link_event(&mut self, cell: CellId, issi: u32, event: AlEvent) {
        match event {
            AlEvent::LinkUp => self.active(cell, issi).link_up = true,
            AlEvent::LinkDown if self.has_left(cell, issi) => {}
            AlEvent::LinkDown => self.row(cell, issi).link_up = false,
            AlEvent::SegmentReceived { again } => {
                self.segments_received += 1;
                self.segments_received_again += again as u64;
                self.active(cell, issi);
            }
            AlEvent::SduReceived { .. } => self.transfers_received += 1,
            AlEvent::FcsError => self.fcs_errors += 1,
            AlEvent::SegmentSent { again } => {
                self.segments_sent += 1;
                self.segments_sent_again += again as u64;
            }
            AlEvent::SduConfirmed { octets, timeslots } => {
                self.transfers_confirmed += 1;
                self.active(cell, issi);
                self.last_transfer = Some(Transfer {
                    issi,
                    octets,
                    timeslots,
                    at: Instant::now(),
                });
            }
            AlEvent::SduFailed => self.transfers_failed += 1,
        }
    }

    fn on_session(&mut self, cell: CellId, issi: u32, session: Option<SessionView>) {
        let ready = session.as_ref().is_some_and(|session| session.ready);
        if !ready && self.has_left(cell, issi) {
            return;
        }
        let radio = self.row(cell, issi);
        let Some(session) = session else {
            radio.state = State::Idle;
            radio.addresses.clear();
            return;
        };
        radio.state = if ready { State::Ready } else { State::Standby };
        // A radio that has changed cell keeps the address it got on the other one
        if !session.addresses.is_empty() {
            radio.addresses = session.addresses.into_iter().map(Ipv4Addr::from).collect();
        }
    }

    fn snapshot(&self) -> Value {
        let mut radios: Vec<_> = self.radios.iter().collect();
        radios.sort_by_key(|(_, radio)| std::cmp::Reverse(radio.last_active));
        let radios: Vec<Value> = radios
            .into_iter()
            .map(|(issi, radio)| {
                json!({
                    "issi": issi,
                    "cell": radio.cell.0,
                    "state": match radio.state {
                        State::Idle => "idle",
                        State::Standby => "standby",
                        State::Ready => "ready",
                    },
                    "link": radio.link_up,
                    "addresses": radio.addresses,
                    "idle_secs": radio.last_active.elapsed().as_secs(),
                    "octets_up": radio.octets_up,
                    "octets_down": radio.octets_down,
                })
            })
            .collect();
        json!({
            "radios": radios,
            "totals": {
                "answers": self.answers,
                "segments_received": self.segments_received,
                "segments_received_again": self.segments_received_again,
                "segments_sent": self.segments_sent,
                "segments_sent_again": self.segments_sent_again,
                "transfers_received": self.transfers_received,
                "transfers_confirmed": self.transfers_confirmed,
                "transfers_failed": self.transfers_failed,
                "fcs_errors": self.fcs_errors,
            },
            "last_transfer": self.last_transfer.as_ref().map(|t| json!({
                "issi": t.issi,
                "octets": t.octets,
                "ms": (t.timeslots as f64 * MS_PER_TIMESLOT).round() as u64,
                "idle_secs": t.at.elapsed().as_secs(),
            })),
            "last_web_page": self.last_web_page.as_ref().map(|page| json!({
                "error": page.error,
                "idle_secs": page.at.elapsed().as_secs(),
            })),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ISSI: u32 = 2320972;
    const A: CellId = CellId(0);
    const B: CellId = CellId(1);

    fn session(ready: bool, address: Option<[u8; 4]>) -> Option<SessionView> {
        Some(SessionView {
            ready,
            addresses: address.into_iter().collect(),
        })
    }

    #[test]
    fn a_radio_that_changes_cell_is_not_reported_gone_by_the_old_one() {
        let mut registry = Registry::new();
        registry.on_session(A, ISSI, session(false, Some([192, 168, 1, 180])));
        assert_eq!(registry.snapshot()["radios"][0]["state"], "standby");
        registry.on_session(A, ISSI, session(true, Some([192, 168, 1, 180])));
        registry.on_link_event(A, ISSI, AlEvent::LinkUp);

        // Over to the other cell, which knows nothing of its context
        registry.on_session(B, ISSI, session(true, None));
        registry.on_session(A, ISSI, session(false, None));
        registry.on_link_event(A, ISSI, AlEvent::LinkDown);
        registry.on_session(A, ISSI, None);
        let row = registry.snapshot()["radios"][0].clone();
        assert_eq!(row["cell"], 1);
        assert_eq!(row["state"], "ready");
        assert_eq!(row["link"], true);
        assert_eq!(row["addresses"], json!(["192.168.1.180"]));

        registry.on_session(B, ISSI, session(false, None));
        assert_eq!(registry.snapshot()["radios"][0]["state"], "standby");
        registry.on_session(B, ISSI, None);
        assert_eq!(registry.snapshot()["radios"][0]["state"], "idle");
        assert_eq!(registry.snapshot()["radios"][0]["addresses"], json!([]));
    }

    #[test]
    fn status_names_the_gateway_only_while_it_is_switched_on() {
        let mut config = tetra_config::bluestation::from_toml_str(include_str!("../../../example_config/config.toml")).unwrap();
        for (enabled, address, port) in [(true, json!("10.0.0.5"), json!(9201)), (false, Value::Null, Value::Null)] {
            config.cell.wap_ip = Some(tetra_config::bluestation::CfgWapIp {
                enabled,
                address: [10, 0, 0, 5],
                port: 9201,
                response_ttl: 32,
                max_request_payload_bytes: 1024,
                timeslots: 1,
            });
            let status = status_json(&SharedConfig::from_parts(config.clone(), None));
            assert_eq!(status["cells"][0], json!({"id": 0, "enabled": enabled, "address": address, "port": port}));
            assert_eq!(status["timeslot"], 4);
            assert!(status["radios"].is_array() && status["totals"].is_object());
        }
    }

    #[test]
    fn link_events_are_counted() {
        let mut registry = Registry::new();
        for event in [
            AlEvent::SegmentReceived { again: false },
            AlEvent::SegmentReceived { again: true },
            AlEvent::SduReceived { octets: 60 },
            AlEvent::FcsError,
            AlEvent::SegmentSent { again: false },
            AlEvent::SegmentSent { again: false },
            AlEvent::SegmentSent { again: true },
            AlEvent::SduFailed,
            AlEvent::SduConfirmed {
                octets: 600,
                timeslots: 120,
            },
        ] {
            registry.on_link_event(A, ISSI, event);
        }
        let snapshot = registry.snapshot();
        assert_eq!(
            snapshot["totals"],
            json!({
                "answers": 0,
                "segments_received": 2, "segments_received_again": 1,
                "segments_sent": 3, "segments_sent_again": 1,
                "transfers_received": 1, "transfers_confirmed": 1, "transfers_failed": 1,
                "fcs_errors": 1,
            })
        );
        assert_eq!(snapshot["last_transfer"]["octets"], 600);
        assert_eq!(snapshot["last_transfer"]["ms"], 1700);
    }

    #[test]
    fn the_table_is_limited_and_sorted_by_activity() {
        let mut registry = Registry::new();
        for issi in 1..=MAX_RADIOS as u32 {
            registry.active(A, issi);
        }
        registry.active(A, 1);
        registry.active(A, 1000);
        let snapshot = registry.snapshot();
        let radios = snapshot["radios"].as_array().unwrap();
        assert_eq!(radios.len(), MAX_RADIOS);
        assert_eq!((&radios[0]["issi"], &radios[1]["issi"]), (&json!(1000), &json!(1)));
        assert!(radios.iter().all(|radio| radio["issi"] != 2));
    }
}
