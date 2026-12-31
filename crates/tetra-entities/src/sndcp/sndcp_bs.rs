use super::session::Sessions;
use super::web_gateway::{self, Source, WebGateway};
use super::wap_ip::Markup;
use super::{ip, wap_ip, wap_status};
use crate::{MessageQueue, TetraEntityTrait, packet_data};
use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use tetra_config::bluestation::SharedConfig;
use tetra_core::tetra_entities::TetraEntity;
use tetra_core::{BitBuffer, EndpointId, LinkId, Sap, TdmaTime, TetraAddress, TxReporter, TxState, multiframes};
use tetra_saps::lcmc::enums::alloc_type::ChanAllocType;
use tetra_saps::lcmc::enums::ul_dl_assignment::UlDlAssignment;
use tetra_saps::lcmc::fields::chan_alloc_req::CmceChanAllocReq;
use tetra_saps::ltpd::LtpdMleUnitdataInd;
use tetra_saps::tla::{TlaTlCancelReqAl, TlaTlDataReqAl, TlaTlDataReqBl};
use tetra_saps::{SapMsg, SapMsgInner};

// TETRA packet data (SNDCP). Air interface: ETSI EN 300 392-2 clause 28; PDU contents tables 28.23
// (SN-ACTIVATE PDP CONTEXT ACCEPT), 28.24 (SN-ACTIVATE PDP CONTEXT DEMAND) and 28.25
// (SN-ACTIVATE PDP CONTEXT REJECT).

/// MLE protocol discriminator value for SNDCP (3 bits, 0b100). The MS's MLE routes the downlink SDU
/// to its SNDCP entity, mirroring the uplink (mle_bs.rs).
const MLE_DISCRIMINATOR_SNDCP: u64 = 0b100;
/// SN-PDU type for SN-ACTIVATE PDP CONTEXT (4 bits, 0x0). DEMAND on uplink, ACCEPT on downlink.
const SN_PDU_ACTIVATE_PDP_CONTEXT: u64 = 0x0;
// Remaining SN-PDU types handled by the WAP data path (clause 28.4.5, "SN PDU type").
const SN_PDU_DEACTIVATE_ACCEPT: u8 = 1;
const SN_PDU_DEACTIVATE_DEMAND: u8 = 2;
const SN_PDU_ACTIVATE_PDP_CONTEXT_REJECT: u64 = 3;
const SN_PDU_UNITDATA: u8 = 4;
const SN_PDU_DATA: u8 = 5;
const SN_PDU_DATA_TRANSMIT_REQUEST: u8 = 6;
const SN_PDU_DATA_TRANSMIT_RESPONSE: u64 = 7;
const SN_PDU_END_OF_DATA: u8 = 8;
const SN_PDU_RECONNECT: u8 = 9;

// WAP gateway endpoint defaults (spec §3). Overridable from `[cell_info.wap_ip]` once configured.
const WAP_DEFAULT_ADDRESS: [u8; 4] = [10, 0, 0, 1];
const WAP_DEFAULT_PORT: u16 = 9200;
const WAP_DEFAULT_RESPONSE_TTL: u8 = 32;
/// Status pages fetched over WSP are budgeted to the 545-octet SDU less the 4-byte WSP Reply
/// header; `serve_wsp_path` clamps further to the Openwave browser caps.
const WAP_WSP_STATUS_MAX_BYTES: usize = 541;
/// The text of a page in an answer that goes out in several packets
const SEGMENTED_PART_OCTETS: usize = 4000;
/// Packets for a page that the Brew server builds for the radio, where the browser takes several. Its
/// menu has room for an entry on each number key in them, and is still there after a few seconds.
const BUILT_PAGE_PACKETS: usize = 2;
/// How long the browser has for the acknowledgement of a packet of such an answer, once the link has
/// carried the packet, before the station sends it again, and how often it does. WAP-224-WTP
/// appendix A has no values for TETRA: those for bearers with IP (3 s for a packet group, 8 times)
/// assume a round trip of 3 s. The MS has to get the channel for its acknowledgement first, and it
/// leaves the channel when the READY timer of 8 multiframes runs out, so the station waits for less
/// than that. Not verified with a radio.
const SEGMENT_RETRY: u32 = multiframes!(5);
const SEGMENT_REPEATS: u8 = 2;
/// A packet that the link has not carried after this time is given up
const SEGMENT_PENDING: u32 = multiframes!(60);

// PDCH timeslot policy (spec §5.3): a single SCCH/PDCH, releasing clears every slot. TS1 (the MCCH)
// is never assigned. The PDCH sits on TS4 because voice circuits are handed out first-fit from TS2
// upwards and always win a slot from packet data: on the last slot the two only meet once the cell
// is full. The MS follows whichever slot the allocation names.
const SNDCP_PDCH_SINGLE_ASSIGNED_SCCH_TIMESLOT: [bool; 4] = [false, false, false, true];
const SNDCP_PDCH_RELEASE_TIMESLOTS: [bool; 4] = [false, false, false, false];

/// How many timeslots an MS gets that reports multi-slot channels in its "class of MS": what it asks
/// for in the "resource request" (TS 100 392-2 clause 28.4.5.34), never more than its "full phase
/// modulation capability" (note 6 there). An MS that asks for nothing gets two, the least that such
/// an MS supports (clause 16.10.5 note 7, clause 28.3.5.2a). `at` is where the flag "enhanced
/// π/4-DQPSK service" is in the PDU, which the resource request follows if it is set.
fn requested_timeslots(pdu: &str, at: usize) -> u8 {
    if bits_at(pdu, at, 1) != Some(1) {
        return 2;
    }
    let asymmetric = bits_at(pdu, at + 1, 1) == Some(1);
    let unspecified = bits_at(pdu, at + 2, 3) == Some(0b110);
    let both = bits_at(pdu, at + 5, 2);
    let downlink = if asymmetric { bits_at(pdu, at + 7, 2) } else { None };
    let capability = bits_at(pdu, at + if asymmetric { 9 } else { 7 }, 2);
    let (Some(both), Some(capability)) = (both, capability) else {
        return 1;
    };
    let wanted = if unspecified { capability } else { both.max(downlink.unwrap_or(0)) };
    wanted.min(capability) as u8 + 1
}

/// The timeslots of a packet data channel with up to `width` of them: from TS4 downwards, so that
/// the first calls do not meet the others either.
fn pdch_timeslots(width: u8, is_free: impl Fn(u8) -> bool) -> [bool; 4] {
    let mut timeslots = SNDCP_PDCH_SINGLE_ASSIGNED_SCCH_TIMESLOT;
    for ts in (2..=3).rev().take(width.saturating_sub(1).into()).take_while(|&ts| is_free(ts)) {
        timeslots[ts as usize - 1] = true;
    }
    timeslots
}

/// The timeslot that is assigned as the packet data channel.
pub fn packet_channel_timeslot() -> Option<usize> {
    (1..=4)
        .zip(assigned_scch_pdch_timeslots_for_resource_request())
        .find_map(|(ts, assigned)| assigned.then_some(ts))
}

// SN-ACTIVATE PDP CONTEXT ACCEPT mandatory field values (clause 28.4.5.*).
const PDU_PRIORITY_MAX: u64 = 4; // 0..7, mid (28.103)
const READY_TIMER: u64 = 8; // 8 = 10 s (28.112)
const STANDBY_TIMER: u64 = 5; // 5 = 10 min (28.122)
const RESPONSE_WAIT_TIMER: u64 = 8; // 8 = 10 s (28.116)
const TIA_IPV4_STATIC: u64 = 1; // Type identifier in accept: 1 = IPv4 Static Address (28.126)
const TIA_IPV4_DYNAMIC: u64 = 2; // 2 = IPv4 Dynamic Address
const MTU_1500: u64 = 4; // 4 = 1500 octets (28.79)
/// The largest N-PDU, as assigned with [`MTU_1500`] (28.4.2)
const MTU_OCTETS: usize = 1500;
/// In front of the N-PDU in the TL-SDU of an SN-DATA PDU: MLE protocol discriminator and SN-DATA
/// header, 19 bits
const SN_DATA_HEADER_OCTETS: usize = 3;
// Activation reject causes (clause 28.4.5.3, table 28.46).
const REJECT_DYNAMIC_ADDRESS_POOL_EMPTY: u64 = 7;
const REJECT_STATIC_ADDRESS_IN_USE: u64 = 9;

/// The address of an MS that requests a dynamic IPv4 address (ATID != 0): its SSI, 24 bits, in
/// 10.0.0.0/8. So every MS has an address of its own, the same on every cell and station and after a
/// restart, and no pool has to be kept. A static request gets the address the MS asks for.
fn dynamic_ipv4(ssi: u32) -> [u8; 4] {
    let ssi = ssi.to_be_bytes();
    [10, ssi[1], ssi[2], ssi[3]]
}

// CHAP authentication carried in the Protocol configuration options (PCO) type-3 element.
// Motorola/Dimetra radios run PPP CHAP (RFC 1994) inside PDP context activation: the DEMAND's PCO
// carries the MS's CHAP Response (username + MD5 hash). The SwMI must reply with a CHAP Success in
// the ACCEPT's PCO or the MS aborts the data session ("data server not responding").
const PCO_TYPE34_ID: u64 = 1; // Table 28.127: type-3/4 element identifier for PCO
const PPP_PROTO_CHAP: u64 = 0xC223; // RFC 3232 configuration protocol identifier for CHAP
const PPP_CONFIG_PROTOCOL_PPP: u64 = 0; // Table 28.105: configuration protocol 0000 = PPP
const CHAP_CODE_SUCCESS: u64 = 3; // RFC 1994 CHAP code: 3 = Success
/// PCO content length, in bits, for a bare CHAP Success: configuration protocol(4) +
/// protocol identity(16) + length-of-contents(8) + CHAP Success packet(4 octets = 32) = 60.
const PCO_CHAP_SUCCESS_BITS: u64 = 60;

/// Where a PDU on the basic link goes: back the way the MS was heard, or with link 0 to wherever the
/// MAC knows it to be.
#[derive(Clone, Copy)]
struct Route {
    addr: TetraAddress,
    link_id: LinkId,
    endpoint_id: EndpointId,
}

impl From<&LtpdMleUnitdataInd> for Route {
    fn from(ind: &LtpdMleUnitdataInd) -> Self {
        Route {
            addr: ind.received_tetra_address,
            link_id: ind.link_id,
            endpoint_id: ind.endpoint_id,
        }
    }
}

/// The way back to the browser that has asked for a web page
struct WebRequest {
    route: Route,
    advanced_link: bool,
    nsapi: u64,
    /// Address, port and IP identification of the request
    src: [u8; 4],
    src_port: u16,
    ip_id: u16,
    /// WTP transaction
    tid: u16,
    uri: String,
    /// What the browser has asked for, in this request or else at its WSP Connect
    markup: Option<Markup>,
    /// What a form sends to the page with a WSP Post
    sent: Option<Vec<u8>>,
}

/// What the station knows of the WSP session of a browser
struct WspSession {
    /// The largest WSP SDU that goes to the browser in one packet
    client_sdu: usize,
    /// The largest WSP SDU the station has said at the Connect that it sends to the browser. More
    /// than `client_sdu` for a browser that takes its answers in segments.
    message_sdu: usize,
    /// An answer in segments has arrived
    segments_proven: bool,
    /// The markup the browser has asked for in the headers of the session
    markup: Option<Markup>,
}

/// An answer that goes to the browser in several packets (WAP-224-WTP 7.14): the station sends the
/// next one when the browser has acknowledged the one before
struct Transfer {
    route: Route,
    nsapi: u64,
    src: [u8; 4],
    src_port: u16,
    /// IP identification of the last datagram
    ip_id: u16,
    /// WTP transaction
    tid: u16,
    packets: Vec<Vec<u8>>,
    /// The packet that the browser has to acknowledge
    psn: usize,
    /// Tells when the MS has that packet
    receipt: Option<TxReporter>,
    sent: TdmaTime,
    /// Since when the MS has it, as far as the station has seen
    carried: Option<TdmaTime>,
    /// How often it has been sent again
    repeats: u8,
}

struct Waiting {
    request: WebRequest,
    /// As set when it was requested
    source: Source,
    target: web_gateway::Target,
}

pub struct Sndcp {
    config: SharedConfig,
    dltime: TdmaTime,
    sessions: Sessions,
    web: WebGateway,
    waiting: Vec<Waiting>,
    /// The WSP sessions, by ISSI. A session outlasts the PDP context: the browser resumes it.
    wsp_sessions: BTreeMap<u32, WspSession>,
    /// The answers that are going out in several packets, one for a radio at most
    transfers: Vec<Transfer>,
    /// The radios whose browser says that it takes answers in segments and does not
    no_segments: BTreeSet<u32>,
}

impl Sndcp {
    pub fn new(config: SharedConfig) -> Self {
        Self {
            config,
            dltime: TdmaTime::default(),
            sessions: Sessions::default(),
            web: WebGateway::default(),
            waiting: Vec::new(),
            wsp_sessions: BTreeMap::new(),
            transfers: Vec::new(),
            no_segments: BTreeSet::new(),
        }
    }

    /// A radio waits for a web page that is being loaded
    pub fn is_loading(&self) -> bool {
        !self.waiting.is_empty()
    }

    /// Reply to an SN-ACTIVATE PDP CONTEXT DEMAND with a spec-conformant SN-ACTIVATE PDP CONTEXT
    /// ACCEPT (table 28.23): echo the requested NSAPI and grant the IPv4 the MS asked for (or its own
    /// for a dynamic request), with mandatory timers/MTU and no optional elements. An address that
    /// another PDP context has is not accepted (clause 28.3.3.0): then the answer is an
    /// SN-ACTIVATE PDP CONTEXT REJECT. `demand` is the SNDCP PDU bit-string (after the 3-bit MLE
    /// discriminator).
    fn send_pdp_accept(&mut self, queue: &mut MessageQueue, ind: &LtpdMleUnitdataInd, demand: &str) {
        // Decode the DEMAND mandatory header (table 28.24): type(4) version(4) NSAPI(4) ATID(3)
        // [IPv4(32) when ATID==0].
        let bits = |off: usize, n: usize| -> Option<u64> { demand.get(off..off + n).and_then(|s| u64::from_str_radix(s, 2).ok()) };
        let nsapi = bits(8, 4).unwrap_or(1);
        let atid = bits(12, 3).unwrap_or(0);
        let ssi = ind.received_tetra_address.ssi;
        let own = u64::from(u32::from_be_bytes(dynamic_ipv4(ssi)));
        let (tia, ipv4, taken) = if atid == 0 {
            // Static: the MS asked for a specific IPv4 (bits 15..47) — grant it.
            (TIA_IPV4_STATIC, bits(15, 32).unwrap_or(own), REJECT_STATIC_ADDRESS_IN_USE)
        } else {
            // Dynamic (or other): the address of this MS.
            (TIA_IPV4_DYNAMIC, own, REJECT_DYNAMIC_ADDRESS_POOL_EMPTY)
        };
        let address = (ipv4 as u32).to_be_bytes();
        // Clause 28.3.3.0: a request that names an address which another PDP context has is not
        // accepted. An MS that leaves the choice to the station has this one address, and the address
        // of the gateway is none for an MS: if it is taken, there is none for it (table 28.46).
        if self.sessions.in_use(address, ssi, nsapi as u8) || (atid != 0 && address == self.wap_endpoint().address) {
            tracing::info!(
                "SNDCP: -> SN-ACTIVATE PDP CONTEXT REJECT to {:?}: NSAPI={} cause={} ({}.{}.{}.{} is in use)",
                ind.received_tetra_address,
                nsapi,
                taken,
                address[0],
                address[1],
                address[2],
                address[3],
            );
            self.send_sndcp_downlink(queue, ind.into(), build_activate_reject_sdu(nsapi, taken), None, None);
            return;
        }

        // Build the ACCEPT (table 28.23), prefixed with the 3-bit MLE SNDCP discriminator.
        let mut sdu = BitBuffer::new_autoexpand(16);
        sdu.write_bits(MLE_DISCRIMINATOR_SNDCP, 3);
        sdu.write_bits(SN_PDU_ACTIVATE_PDP_CONTEXT, 4); // SN PDU type = ACCEPT
        sdu.write_bits(nsapi, 4); // NSAPI (echo)
        sdu.write_bits(PDU_PRIORITY_MAX, 3);
        sdu.write_bits(READY_TIMER, 4);
        sdu.write_bits(STANDBY_TIMER, 4);
        sdu.write_bits(RESPONSE_WAIT_TIMER, 4);
        sdu.write_bits(tia, 3); // Type identifier in accept (IPv4 present)
        sdu.write_bits(ipv4, 32); // IP Address IPv4 (conditional on TIA = 1/2)
        sdu.write_bits(0, 8); // PCOMP negotiation = 0 (no header compression → no conditional fields)
        sdu.write_bits(MTU_1500, 3); // Maximum transmission unit

        // Optional elements (annex E.1). If the DEMAND carried PPP CHAP authentication the MS is
        // waiting for a CHAP Success — without it the data session never opens ("data server not
        // responding"). Append a PCO type-3 element carrying the Success; otherwise close the PDU
        // with an o-bit of 0.
        let chap_id = find_chap_response_id(demand);
        if let Some(id) = chap_id {
            for bit in chap_success_optional_section(id).bytes() {
                sdu.write_bits(u64::from(bit - b'0'), 1);
            }
        } else {
            sdu.write_bits(0, 1); // o-bit = 0: no optional elements → PDU ends
        }
        let len = sdu.get_pos();
        sdu.seek(0);

        tracing::info!(
            "SNDCP: -> SN-ACTIVATE PDP CONTEXT ACCEPT to {:?}: NSAPI={} TIA={} IPv4={}.{}.{}.{} CHAP-Success={} ({} bits)",
            ind.received_tetra_address,
            nsapi,
            tia,
            (ipv4 >> 24) & 0xff,
            (ipv4 >> 16) & 0xff,
            (ipv4 >> 8) & 0xff,
            ipv4 & 0xff,
            chap_id.map(|id| format!("id={id}")).unwrap_or_else(|| "none".into()),
            len
        );

        // Acknowledged basic link (the DEMAND arrived acknowledged), addressed to the requesting MS.
        self.send_sndcp_downlink(queue, ind.into(), sdu, None, None);
        self.sessions
            .activate(self.dltime, ind.received_tetra_address, nsapi as u8, (ipv4 as u32).to_be_bytes());
    }

    /// The WAP gateway is active only when the cell advertises SNDCP packet-data service *and* the
    /// WAP-IP profile is enabled. Config validation keeps these two in lock-step (spec §6.1), so
    /// this single predicate is authoritative.
    fn wap_enabled(&self) -> bool {
        // Single source of truth: the `[cell_info.wap_ip].enabled` master switch.
        self.config.config().cell.wap_enabled()
    }

    /// The BS WAP endpoint responses originate from (source address/port and the TTL to send with),
    /// read from `[cell_info.wap_ip]` or falling back to the spec defaults.
    fn wap_endpoint(&self) -> wap_ip::WapEndpoint {
        match self.config.config().cell.wap_ip {
            Some(w) => wap_ip::WapEndpoint { address: w.address, port: w.port, response_ttl: w.response_ttl },
            None => wap_ip::WapEndpoint {
                address: WAP_DEFAULT_ADDRESS,
                port: WAP_DEFAULT_PORT,
                response_ttl: WAP_DEFAULT_RESPONSE_TTL,
            },
        }
    }

    /// Build the WAP status snapshot from process health counters and the attached-radio directory.
    /// Both are fed by telemetry even when no dashboard or telemetry server is configured.
    fn build_snapshot(&self) -> wap_status::WapStatusSnapshot {
        let reg = crate::health::registry();
        let health = match reg.overall_level() {
            crate::health::HealthLevel::Ok => "OK",
            crate::health::HealthLevel::Degraded => "DEGRADED",
            crate::health::HealthLevel::Critical => "CRITICAL",
        };
        let last_activity = match reg.last_radio_activity_age_secs() {
            Some(age) => format!("{} ago", wap_status::compact_tiny_uptime(age)),
            None => "none".to_string(),
        };
        // Per-radio detail and the group/private split come from the always-on radio directory
        // (fed by the telemetry fan-out, independent of the dashboard). Capped so the lines never
        // blow the WAP page budget; the renderer's size ladder trims further if needed.
        let radio_lines = crate::radio_directory::lines(16).iter().map(Self::format_radio_line).collect();
        wap_status::WapStatusSnapshot {
            title: "FlowStation".to_string(),
            version: tetra_core::PRODUCT_VERSION.to_string(),
            state: "ON AIR".to_string(),
            registered_ms: reg.registered_radios() as u32,
            group_count: crate::radio_directory::group_affiliation_count() as u32,
            private_count: crate::radio_directory::private_count() as u32,
            sds_count: reg.sds_seen().min(u32::MAX as u64) as u32,
            radio_lines,
            uptime_secs: reg.uptime_secs(),
            last_activity,
            health: health.to_string(),
        }
    }

    /// Format one radio-directory row as a compact status line for the WAP page, e.g.
    /// `1001 -85dBFS 0d0h0m3s` (idle time), or `1002 -- 0d0h1m0s` when no signal reading is held.
    fn format_radio_line(r: &crate::radio_directory::RadioLine) -> String {
        let rssi = match r.rssi_dbfs {
            Some(v) => format!("{}dBFS", v.round() as i32),
            None => "--".to_string(),
        };
        format!("{} {} {}", r.issi, rssi, wap_status::compact_tiny_uptime(r.idle_secs))
    }

    /// Handle an uplink SN-UNITDATA (type 4) or SN-DATA (type 5) carrying an IPv4/UDP N-PDU: parse it,
    /// classify the WAP request, render the response, and send it back the way the request came: as
    /// SN-DATA over the advanced link of the MS (table 28.16), or as SN-UNITDATA over the basic link.
    /// `pdu` is the SN-PDU bit-string (after the 3-bit MLE discriminator).
    fn handle_wap_data(&mut self, queue: &mut MessageQueue, ind: &LtpdMleUnitdataInd, pdu: &str) {
        let addr = ind.received_tetra_address;
        self.sessions.received(self.dltime, addr);

        // SN-UNITDATA/SN-DATA header (16 bits): type(4) NSAPI(4) PCOMP(4) DCOMP(4).
        let nsapi = bits_at(pdu, 4, 4).unwrap_or(1);
        let (pcomp, dcomp) = (bits_at(pdu, 8, 4).unwrap_or(0), bits_at(pdu, 12, 4).unwrap_or(0));
        if pcomp != 0 || dcomp != 0 {
            tracing::info!("SNDCP: unsupported N-PDU compression (pcomp={pcomp} dcomp={dcomp}); dropping");
            return;
        }
        let Some(npdu) = pdu.get(16..).and_then(npdu_bits_to_bytes) else {
            tracing::info!("SNDCP: N-PDU empty or not octet-aligned; dropping");
            return;
        };
        packet_data::on_npdu_received(addr.ssi, npdu.len());

        let endpoint = self.wap_endpoint();
        if let Some(event) = transfer_event(&endpoint, &npdu) {
            self.on_transfer_event(queue, addr.ssi, event);
            return;
        }
        let client_max = client_sdu_max(ind);
        match session_event(&endpoint, &npdu, self.wsp_sessions.contains_key(&addr.ssi)) {
            // A browser that goes on with a session the station does not have, as after a restart of
            // the station or on another cell: it is told so and connects again.
            Some(SessionEvent::Unknown(datagram)) => {
                tracing::info!("SNDCP: WSP: no session of {:?}; -> abort (DISCONNECT)", addr);
                self.send_datagram(queue, ind.into(), ind.advanced_link, nsapi, &datagram);
                return;
            }
            // The link may carry less than it did when the session began
            Some(SessionEvent::Resumed) => {
                if let Some(session) = self.wsp_sessions.get_mut(&addr.ssi) {
                    session.client_sdu = session.client_sdu.min(client_max as usize);
                }
            }
            Some(SessionEvent::Ended) => {
                tracing::info!("SNDCP: WSP session of {:?} ended by the browser", addr);
                self.wsp_sessions.remove(&addr.ssi);
                self.transfers.retain(|transfer| transfer.route.addr.ssi != addr.ssi);
                return;
            }
            None => {}
        }
        let session_markup = self.wsp_sessions.get(&addr.ssi).and_then(|session| session.markup);
        if let Some(mut request) = web_request(&endpoint, &npdu, ind, nsapi)
            && let Some(source) = self.page_source(addr.ssi, &mut request)
        {
            request.markup = request.markup.or(session_markup);
            self.handle_web_request(queue, source, request);
            return;
        }
        let mut session_markup = session_markup;
        // What the Connect-Reply names as the largest SDU that the station sends
        let mut message_max = client_max;
        if let Some(offer) = connect_offer(&endpoint, &npdu) {
            let agreed = wap_ip::agreed_client_sdu(offer.client_sdu, client_max) as usize;
            // A browser whose WTP takes segments, and that takes more than a packet carries, gets its
            // larger answers in several packets (WAP-224-WTP 7.14, WAP-230-WSP 8.3.2.1)
            if offer.segments && ind.advanced_link && !self.no_segments.contains(&addr.ssi) {
                message_max = message_max.max(wap_ip::WSP_CLIENT_SDU_SEGMENTED);
            }
            let message = (wap_ip::agreed_client_sdu(offer.client_sdu, message_max) as usize).max(agreed);
            let pages = match offer.markup {
                Some(Markup::Xhtml) => "XHTML",
                Some(Markup::Wmlc) => "WML in its binary form",
                Some(Markup::Wml) => "WML as text",
                None => "XHTML, the browser names no markup",
            };
            let segments = if message > agreed { format!(", in several packets up to {message}") } else { String::new() };
            tracing::info!("SNDCP: WSP session of {:?}: answers of up to {} octets{}, pages as {}", addr, agreed, segments, pages);
            self.transfers.retain(|transfer| transfer.route.addr.ssi != addr.ssi);
            self.wsp_sessions.insert(
                addr.ssi,
                WspSession {
                    client_sdu: agreed,
                    message_sdu: message,
                    segments_proven: false,
                    markup: offer.markup,
                },
            );
            session_markup = offer.markup;
        }
        let snapshot = self.build_snapshot();
        let web = &self.web;
        let markup_of = |asked: Option<Markup>| web.markup(asked.or(session_markup));
        let Some(datagram) = build_wap_response(&endpoint, &npdu, &snapshot, message_max, markup_of) else {
            return; // not UDP, not for the gateway port, a WTP control PDU, or unsupported
        };
        self.send_datagram(queue, ind.into(), ind.advanced_link, nsapi, &datagram);
    }

    /// Where the page that the radio `issi` asks for comes from. `None` for the status page of the
    /// station. An address that was typed in on the radio becomes the first page of its own source.
    fn page_source(&self, issi: u32, request: &mut WebRequest) -> Option<Source> {
        let is_open = self.config.effective_wap_page().open;
        self.source_of(issi, request).map(|source| source.open_web(is_open))
    }

    fn source_of(&self, issi: u32, request: &mut WebRequest) -> Option<Source> {
        let page = self.config.effective_wap_page();
        if page.open {
            let gateway = self.config.config().cell.wap_ip.map_or(Ipv4Addr::UNSPECIFIED, |wap| Ipv4Addr::from(wap.address));
            if let Some(url) = web_gateway::typed_address(&request.uri, gateway) {
                tracing::info!("SNDCP: {issi} asks for the web address {url}");
                request.uri = "/".to_string();
                return Some(Source::typed(url));
            }
            if let Some(start) = self.web.typed_start(&request.uri) {
                return Some(Source::typed(start));
            }
        }
        if web_gateway::is_status_page(&request.uri) {
            return None;
        }
        if page.brew {
            let config = self.config.config();
            return config.brew.as_ref().and_then(|brew| Source::brew(brew, issi));
        }
        page.active_url().and_then(|url| reqwest::Url::parse(url).ok()).map(Source::web)
    }

    /// A page of the operator or of the Brew server, or one that it links to
    fn handle_web_request(&mut self, queue: &mut MessageQueue, source: Source, request: WebRequest) {
        let is_repeated = |waiting: &Waiting| {
            let other = &waiting.request;
            (other.route.addr.ssi, other.src_port, other.tid) == (request.route.addr.ssi, request.src_port, request.tid)
        };
        if self.waiting.iter().any(is_repeated) {
            return;
        }
        let ssi = request.route.addr.ssi;
        let is_same = |transfer: &Transfer| (transfer.route.addr.ssi, transfer.src_port, transfer.tid) == (ssi, request.src_port, request.tid);
        if let Some(index) = self.transfers.iter().position(is_same) {
            let transfer = &self.transfers[index];
            let is_proven = self.wsp_sessions.get(&ssi).is_some_and(|session| session.segments_proven);
            if transfer.psn > 0 || transfer.repeats == 0 || is_proven {
                // The request comes again while its answer is on the way: the answer goes on
                return;
            }
            // The browser has been sent the first packet more than once and still asks
            self.transfers.remove(index);
            self.refuse_segments(ssi);
        }
        // With a new request the browser has given up the one before
        self.transfers.retain(|transfer| transfer.route.addr.ssi != ssi);
        let room = self.room(ssi, request.advanced_link);
        match self.web.request(&source, &request.uri, request.sent.as_deref(), room, request.markup) {
            web_gateway::Answer::Page(page) => self.send_web_page(queue, &request, &page),
            web_gateway::Answer::Loading(target) => self.waiting.push(Waiting { request, source, target }),
        }
    }

    /// What an answer for the browser of the MS `issi` may have. Text and pictures fill one answer.
    /// For a browser that takes its answers in segments they may be larger, also a page that the Brew
    /// server builds for the radio.
    fn room(&self, issi: u32, advanced_link: bool) -> web_gateway::Room {
        let one = self.page_octets(issi);
        let session = self.wsp_sessions.get(&issi).filter(|_| advanced_link);
        let message = session.map_or(0, |session| session.message_sdu).saturating_sub(wap_ip::WSP_REPLY_OCTETS);
        web_gateway::Room {
            text: if message > one { SEGMENTED_PART_OCTETS.min(message) } else { one },
            built: (BUILT_PAGE_PACKETS * one).min(message).max(one),
            picture: message.max(one),
        }
    }

    /// What a page for the browser of the MS `issi` may have, when it is built to fill one answer: the
    /// SDU agreed at its WSP Connect without the Reply header. Without a Connect the 545 of old.
    fn page_octets(&self, issi: u32) -> usize {
        let sdu = self.wsp_sessions.get(&issi).map_or(wap_ip::WSP_CONNECT_REPLY_SDU_MAX as usize, |session| session.client_sdu);
        sdu.saturating_sub(wap_ip::WSP_REPLY_OCTETS).max(WAP_WSP_STATUS_MAX_BYTES)
    }

    fn send_web_page(&mut self, queue: &mut MessageQueue, request: &WebRequest, page: &web_gateway::Reply) {
        let endpoint = self.wap_endpoint();
        let reply = if page.is_live { wap_ip::wsp_live_reply } else { wap_ip::wsp_reply };
        let wsp = reply(page.content_type, &page.body);
        let ssi = request.route.addr.ssi;
        // More than one packet carries: in segments, for a browser that takes them. A Segmented
        // Result has one octet more in front than a Result.
        let session = self.wsp_sessions.get(&ssi).filter(|session| request.advanced_link && session.message_sdu > session.client_sdu);
        let packets = session.filter(|session| wsp.len() > session.client_sdu).and_then(|session| wap_ip::wtp_result_packets(request.tid, &wsp, session.client_sdu - 1));
        if let Some(packets) = packets {
            tracing::info!("SNDCP: -> WAP response to {:?} of {} octets in {} packets", request.route.addr, wsp.len(), packets.len());
            let mut transfer = Transfer {
                route: request.route,
                nsapi: request.nsapi,
                src: request.src,
                src_port: request.src_port,
                ip_id: request.ip_id,
                tid: request.tid,
                packets,
                psn: 0,
                receipt: None,
                sent: self.dltime,
                carried: None,
                repeats: 0,
            };
            self.send_packet(queue, &mut transfer, false);
            self.transfers.retain(|other| other.route.addr.ssi != ssi);
            self.transfers.push(transfer);
            return;
        }
        let datagram = ip::build_ipv4_udp(
            endpoint.address,
            request.src,
            endpoint.port,
            request.src_port,
            request.ip_id.wrapping_add(1),
            endpoint.response_ttl,
            &wap_ip::wtp_result(request.tid, &wsp),
        );
        self.send_datagram(queue, request.route, request.advanced_link, request.nsapi, &datagram);
    }

    /// Sends the packet of `transfer` that the browser has to acknowledge next, `again` with the
    /// re-transmission indicator
    fn send_packet(&mut self, queue: &mut MessageQueue, transfer: &mut Transfer, again: bool) {
        let endpoint = self.wap_endpoint();
        let packet = &transfer.packets[transfer.psn];
        let packet = if again { wap_ip::wtp_retransmitted(packet) } else { packet.clone() };
        transfer.ip_id = transfer.ip_id.wrapping_add(1);
        let datagram = ip::build_ipv4_udp(endpoint.address, transfer.src, endpoint.port, transfer.src_port, transfer.ip_id, endpoint.response_ttl, &packet);
        transfer.receipt = self.send_datagram(queue, transfer.route, true, transfer.nsapi, &datagram);
        transfer.sent = self.dltime;
        transfer.carried = None;
    }

    /// What the browser says to an answer in several packets (WAP-224-WTP 7.14.3 and 7.14.4)
    fn on_transfer_event(&mut self, queue: &mut MessageQueue, ssi: u32, event: wap_ip::WapRequest) {
        let (wap_ip::WapRequest::WtpAck { tid, .. } | wap_ip::WapRequest::WtpNack { tid, .. } | wap_ip::WapRequest::WtpAbort { tid, .. }) = event else {
            return;
        };
        let Some(index) = self.transfers.iter().position(|transfer| transfer.route.addr.ssi == ssi && transfer.tid == tid) else {
            return; // the acknowledgement of an answer in one packet
        };
        let mut transfer = self.transfers.remove(index);
        match event {
            // An Ack that names another packet has come twice. One that names none stands for the
            // packet that is awaited.
            wap_ip::WapRequest::WtpAck { psn, .. } if psn.is_none_or(|psn| usize::from(psn) == transfer.psn) => {
                transfer.psn += 1;
                transfer.repeats = 0;
                if transfer.psn < transfer.packets.len() {
                    self.send_packet(queue, &mut transfer, false);
                    self.transfers.push(transfer);
                } else {
                    tracing::info!("SNDCP: the browser of {ssi} has the answer in {} packets", transfer.packets.len());
                    if let Some(session) = self.wsp_sessions.get_mut(&ssi) {
                        session.segments_proven = true;
                    }
                }
            }
            wap_ip::WapRequest::WtpAck { .. } => self.transfers.push(transfer),
            // Every packet is a group of its own, so it is the packet that is awaited
            wap_ip::WapRequest::WtpNack { missing, .. } => {
                if missing.is_empty() || missing.iter().any(|&psn| usize::from(psn) == transfer.psn) {
                    self.send_packet(queue, &mut transfer, true);
                }
                self.transfers.push(transfer);
            }
            wap_ip::WapRequest::WtpAbort { refuses_segments, .. } => {
                tracing::info!("SNDCP: the browser of {ssi} has aborted the answer at packet {} of {}", transfer.psn, transfer.packets.len());
                if refuses_segments {
                    self.refuse_segments(ssi);
                }
            }
            _ => {}
        }
    }

    /// The browser of this radio gets its answers in one packet from now on
    fn refuse_segments(&mut self, ssi: u32) {
        tracing::info!("SNDCP: the browser of {ssi} takes no answer in several packets, its pages come in parts of one packet");
        self.no_segments.insert(ssi);
        if let Some(session) = self.wsp_sessions.get_mut(&ssi) {
            session.message_sdu = session.client_sdu;
        }
        // The Brew server has cut its pictures for answers of several packets
        self.web.forget(ssi);
    }

    /// Sends the packets again that the browsers have not acknowledged in time, and gives up those
    /// that the link has not carried or that stay without an answer
    fn tick_transfers(&mut self, queue: &mut MessageQueue) {
        let now = self.dltime;
        for mut transfer in std::mem::take(&mut self.transfers) {
            let ssi = transfer.route.addr.ssi;
            match transfer.receipt.as_ref().map(TxReporter::get_state) {
                Some(TxState::Discarded | TxState::Lost) => {
                    tracing::info!("SNDCP: the link to {ssi} has lost packet {} of an answer in {}", transfer.psn, transfer.packets.len());
                    continue;
                }
                // On its way: the MS has it when the link has got its acknowledgement
                Some(TxState::Pending | TxState::Transmitted) => {
                    if (now.diff(transfer.sent) as u32) < SEGMENT_PENDING {
                        self.transfers.push(transfer);
                    }
                    continue;
                }
                _ => {}
            }
            let carried = *transfer.carried.get_or_insert(now);
            if (now.diff(carried) as u32) < SEGMENT_RETRY {
                self.transfers.push(transfer);
            } else if transfer.repeats < SEGMENT_REPEATS && self.sessions.is_ready(ssi) {
                transfer.repeats += 1;
                tracing::info!("SNDCP: no acknowledgement of {ssi} for packet {} of {}, sending it again", transfer.psn, transfer.packets.len());
                self.send_packet(queue, &mut transfer, true);
                self.transfers.push(transfer);
            } else {
                tracing::info!("SNDCP: {ssi} has not acknowledged packet {} of {}, giving up the answer", transfer.psn, transfer.packets.len());
                // A browser that has never acknowledged a packet of an answer in segments takes none
                if !self.wsp_sessions.get(&ssi).is_some_and(|session| session.segments_proven) && transfer.repeats >= SEGMENT_REPEATS {
                    self.refuse_segments(ssi);
                }
            }
        }
    }

    /// Answers the radios whose web page has arrived
    fn answer_waiting(&mut self, queue: &mut MessageQueue) {
        self.web.collect();
        for waiting in std::mem::take(&mut self.waiting) {
            let room = self.room(waiting.request.route.addr.ssi, waiting.request.advanced_link);
            let asked = waiting.request.markup;
            let Some(page) = self.web.page(&waiting.source, &waiting.target, room, asked) else {
                self.waiting.push(waiting);
                continue;
            };
            let addr = waiting.request.route.addr;
            if self.sessions.is_ready(addr.ssi) {
                self.send_web_page(queue, &waiting.request, &page);
            } else {
                tracing::info!("SNDCP: {addr:?} has left the packet data channel before its web page was there");
            }
        }
    }

    /// Sends a datagram to the MS the way its request came: as SN-DATA over its advanced link, or as
    /// SN-UNITDATA over the basic link. Over the advanced link the receipt tells when it has arrived.
    fn send_datagram(&mut self, queue: &mut MessageQueue, route: Route, advanced_link: bool, nsapi: u64, datagram: &[u8]) -> Option<TxReporter> {
        let addr = route.addr;
        packet_data::on_npdu_sent(addr.ssi, datagram.len());
        tracing::info!(
            "SNDCP: -> WAP response to {:?}: NSAPI={} {} datagram bytes over the {} link",
            addr,
            nsapi,
            datagram.len(),
            if advanced_link { "advanced" } else { "basic" },
        );
        if advanced_link {
            let receipt = TxReporter::new();
            self.sessions.sending(self.dltime, addr, Some(receipt.clone()));
            queue.push_back(SapMsg {
                sap: Sap::TlaSap,
                src: TetraEntity::Sndcp,
                dest: TetraEntity::Llc,
                msg: SapMsgInner::TlaTlDataReqAl(TlaTlDataReqAl {
                    main_address: addr,
                    tl_sdu: build_downlink_data_sdu(SN_PDU_DATA, nsapi, datagram),
                    air_interface_encryption: None,
                    tx_reporter: Some(receipt.clone()),
                }),
            });
            Some(receipt)
        } else {
            self.sessions.sending(self.dltime, addr, None);
            let sdu = build_downlink_data_sdu(SN_PDU_UNITDATA, nsapi, datagram);
            self.send_sndcp_downlink(queue, route, sdu, None, None);
            None
        }
    }

    /// Answer an SN-DATA TRANSMIT REQUEST, or an SN-RECONNECT with data to send: accept it and assign
    /// the packet data channel (spec §5.3), or reject it while a call has that timeslot. `requested`:
    /// how many timeslots the MS asks for.
    fn answer_transmit_request(&mut self, queue: &mut MessageQueue, ind: &LtpdMleUnitdataInd, nsapi: u64, requested: u8, request: &str) {
        let mut alloc = pdch_allocation_for_data_transmit_response();
        let offered = self.config.config().cell.wap_ip.map_or(1, |wap| wap.timeslots);
        let in_call = {
            let state = self.config.state_read();
            let in_call = (1..=4).zip(alloc.timeslots).any(|(ts, assigned)| assigned && !state.timeslot_alloc.is_free(ts));
            let class = state.radio_classes.get(&ind.received_tetra_address.ssi);
            let width = if class.is_some_and(|class| class.multislot) { requested.min(offered) } else { 1 };
            alloc.timeslots = pdch_timeslots(width, |ts| state.timeslot_alloc.is_free(ts));
            in_call
        };
        if in_call {
            let addr = ind.received_tetra_address;
            tracing::info!("SNDCP: -> SN-DATA TRANSMIT RESPONSE ({request}, NSAPI={nsapi} rejected, a call has the timeslot) to {addr:?}");
            self.sessions.standby(self.dltime, addr.ssi);
            self.send_sndcp_downlink(queue, ind.into(), build_transmit_response_reject_sdu(nsapi), None, None);
            return;
        }
        let receipt = TxReporter::new();
        self.sessions.accept(self.dltime, ind.received_tetra_address, receipt.clone());
        self.send_with_allocation(
            queue,
            ind.into(),
            build_transmit_response_accept_sdu(nsapi),
            alloc,
            Some(receipt),
            &format!("SN-DATA TRANSMIT RESPONSE ({request}, NSAPI={nsapi} accepted, assign PDCH)"),
        );
    }

    /// Release the packet data channel: SN-END OF DATA with the allocation back to common control
    /// (spec §5.3).
    fn send_end_of_data(&self, queue: &mut MessageQueue, to: Route) {
        self.send_with_allocation(
            queue,
            to,
            build_end_of_data_sdu(),
            pdch_allocation_for_end_of_data(),
            None,
            "SN-END OF DATA (release PDCH)",
        );
    }

    fn send_with_allocation(
        &self,
        queue: &mut MessageQueue,
        to: Route,
        sdu: BitBuffer,
        alloc: CmceChanAllocReq,
        tx_reporter: Option<TxReporter>,
        label: &str,
    ) {
        tracing::info!(
            "SNDCP: -> {label} to {:?}: timeslots={:?} {:?}/{:?}",
            to.addr,
            alloc.timeslots,
            alloc.alloc_type,
            alloc.ul_dl_assigned,
        );
        self.send_sndcp_downlink(queue, to, sdu, Some(alloc), tx_reporter);
    }

    /// Push a downlink SNDCP PDU (3-bit discriminator already prepended) to LLC over the acknowledged
    /// basic link, optionally carrying a PDCH channel allocation.
    fn send_sndcp_downlink(
        &self,
        queue: &mut MessageQueue,
        to: Route,
        sdu: BitBuffer,
        chan_alloc: Option<CmceChanAllocReq>,
        tx_reporter: Option<TxReporter>,
    ) {
        queue.push_back(SapMsg {
            sap: Sap::TlaSap,
            src: TetraEntity::Sndcp,
            dest: TetraEntity::Llc,
            msg: SapMsgInner::TlaTlDataReqBl(TlaTlDataReqBl {
                main_address: to.addr,
                link_id: to.link_id,
                endpoint_id: to.endpoint_id,
                tl_sdu: sdu,
                stealing_permission: false,
                subscriber_class: 0,
                fcs_flag: false,
                air_interface_encryption: None,
                stealing_repeats_flag: None,
                data_class_info: None,
                req_handle: 0,
                graceful_degradation: None,
                chan_alloc,
                stealing_slot: None,
                tx_reporter,
            }),
        });
    }
}

/// The largest WSP SDU the station can send to the MS this came from. Over its advanced link that is
/// what an N-PDU of the assigned MTU carries (28.4.2), if a TL-SDU of the link holds it with the
/// SN-DATA header (N.271), up to the default of WSP; at least, and over the basic link, the 545 of old.
fn client_sdu_max(ind: &LtpdMleUnitdataInd) -> u32 {
    let Some(tl_sdu) = ind.max_tl_sdu_octets else {
        return wap_ip::WSP_CONNECT_REPLY_SDU_MAX;
    };
    let npdu = MTU_OCTETS.min(tl_sdu.saturating_sub(SN_DATA_HEADER_OCTETS));
    let sdu = npdu.saturating_sub(wap_ip::WSP_SDU_FRAME_OCTETS) as u32;
    sdu.clamp(wap_ip::WSP_CONNECT_REPLY_SDU_MAX, wap_ip::WSP_CLIENT_SDU_LARGE)
}

/// What a browser offers in its WSP Connect
struct ConnectOffer {
    client_sdu: u32,
    markup: Option<Markup>,
    /// Its WTP takes messages in segments
    segments: bool,
}

/// The offer of a browser, when `npdu` is a WSP Connect for the gateway
fn connect_offer(endpoint: &wap_ip::WapEndpoint, npdu: &[u8]) -> Option<ConnectOffer> {
    let ipv4 = ip::parse_ipv4(npdu).ok().filter(|ipv4| ipv4.protocol == ip::IPV4_PROTOCOL_UDP)?;
    let udp = ip::parse_udp(ipv4.payload).ok().filter(|udp| udp.dst_port == endpoint.port)?;
    match wap_ip::classify(udp.payload) {
        wap_ip::WapRequest::WtpWspConnect {
            client_sdu, markup, segments, ..
        } => Some(ConnectOffer { client_sdu, markup, segments }),
        _ => None,
    }
}

/// The WTP Ack, Negative Ack or Abort of a browser, when `npdu` is one for the gateway
fn transfer_event(endpoint: &wap_ip::WapEndpoint, npdu: &[u8]) -> Option<wap_ip::WapRequest> {
    let ipv4 = ip::parse_ipv4(npdu).ok().filter(|ipv4| ipv4.protocol == ip::IPV4_PROTOCOL_UDP)?;
    let udp = ip::parse_udp(ipv4.payload).ok().filter(|udp| udp.dst_port == endpoint.port)?;
    let event = wap_ip::classify(udp.payload);
    matches!(event, wap_ip::WapRequest::WtpAck { .. } | wap_ip::WapRequest::WtpNack { .. } | wap_ip::WapRequest::WtpAbort { .. }).then_some(event)
}

/// What a request of a browser means for its WSP session
enum SessionEvent {
    /// There is no such session: the datagram that tells the browser so
    Unknown(Vec<u8>),
    /// The browser goes on with its session after a change of the bearer
    Resumed,
    /// The browser has ended its session
    Ended,
}

/// WAP-230-WSP clause 7.1.5: the invoke of a method without a session for its peer, and a Resume for
/// a session that does not exist, is aborted with the reason DISCONNECT. The browser then has no
/// session any more (client state tables: "Disconnect the session") and has to connect again.
/// `has_session`: the browser of this MS has connected since the station started.
fn session_event(endpoint: &wap_ip::WapEndpoint, npdu: &[u8], has_session: bool) -> Option<SessionEvent> {
    let ipv4 = ip::parse_ipv4(npdu).ok().filter(|ipv4| ipv4.protocol == ip::IPV4_PROTOCOL_UDP)?;
    let udp = ip::parse_udp(ipv4.payload).ok().filter(|udp| udp.dst_port == endpoint.port)?;
    let is_ours = |id: Option<u32>| has_session && id == Some(u32::from(wap_ip::WSP_SERVER_SESSION_ID));
    let tid = match wap_ip::classify(udp.payload) {
        wap_ip::WapRequest::WtpWspGet { tid, .. } if !has_session => tid,
        wap_ip::WapRequest::WtpWspResume { tid, session_id, .. } if !is_ours(session_id) => tid,
        wap_ip::WapRequest::WtpWspResume { .. } => return Some(SessionEvent::Resumed),
        wap_ip::WapRequest::WtpWspDisconnect { session_id } if is_ours(session_id) => return Some(SessionEvent::Ended),
        _ => return None,
    };
    let abort = wap_ip::wtp_abort(tid, wap_ip::WSP_ABORT_DISCONNECT);
    Some(SessionEvent::Unknown(wap_ip::build_response_datagram(endpoint, &ipv4, udp.src_port, ipv4.id, &abort)))
}

/// The request of a browser for a page
fn web_request(endpoint: &wap_ip::WapEndpoint, npdu: &[u8], ind: &LtpdMleUnitdataInd, nsapi: u64) -> Option<WebRequest> {
    let ipv4 = ip::parse_ipv4(npdu).ok().filter(|ipv4| ipv4.protocol == ip::IPV4_PROTOCOL_UDP)?;
    let udp = ip::parse_udp(ipv4.payload).ok().filter(|udp| udp.dst_port == endpoint.port)?;
    let wap_ip::WapRequest::WtpWspGet { tid, path, markup, sent, .. } = wap_ip::classify(udp.payload) else {
        return None;
    };
    Some(WebRequest {
        route: ind.into(),
        advanced_link: ind.advanced_link,
        nsapi,
        src: ipv4.src,
        src_port: udp.src_port,
        ip_id: ipv4.id,
        tid,
        uri: path,
        markup,
        sent,
    })
}

/// The WAP gateway core: validate and parse an uplink N-PDU, classify the WAP request, render the
/// response, and return the downlink IPv4/UDP datagram — or `None` when the request must be dropped
/// (not UDP, not addressed to the gateway port, a WTP control PDU, or unsupported). Pure and
/// side-effect-free so the conformance vectors can exercise it directly. `markup_of` gives the markup
/// of a page for a browser that asks for this in the headers of its request.
fn build_wap_response(
    endpoint: &wap_ip::WapEndpoint,
    npdu: &[u8],
    snapshot: &wap_status::WapStatusSnapshot,
    client_sdu_max: u32,
    markup_of: impl Fn(Option<Markup>) -> Markup,
) -> Option<Vec<u8>> {
    let ipv4 = ip::parse_ipv4(npdu).ok()?;
    if ipv4.protocol != ip::IPV4_PROTOCOL_UDP {
        return None;
    }
    let udp = ip::parse_udp(ipv4.payload).ok()?;
    if udp.dst_port != endpoint.port {
        return None;
    }
    let udp_payload = match wap_ip::classify(udp.payload) {
        wap_ip::WapRequest::WtpWspConnect { tid, client_sdu, server_sdu, .. } => {
            wap_ip::wtp_result(tid, &wap_ip::wsp_connect_reply(client_sdu, server_sdu, client_sdu_max))
        }
        wap_ip::WapRequest::WtpWspGet { tid, path, markup, .. } => {
            let (content_type, body) = wap_status::serve_wsp_path(&path, snapshot, WAP_WSP_STATUS_MAX_BYTES, markup_of(markup));
            wap_ip::wtp_result(tid, &wap_ip::wsp_reply(content_type, &body))
        }
        wap_ip::WapRequest::WtpWspResume { tid, .. } => wap_ip::wtp_result(tid, &wap_ip::wsp_resume_ok()),
        wap_ip::WapRequest::TextGet { .. } => {
            // Raw-UDP path: the rendered page is the UDP payload directly (no WTP/WSP framing).
            wap_status::render_wml2_status(snapshot, wap_status::DEFAULT_WAP_STATUS_MAX_BYTES).ok()?
        }
        wap_ip::WapRequest::WtpAck { .. }
        | wap_ip::WapRequest::WtpNack { .. }
        | wap_ip::WapRequest::WtpAbort { .. }
        | wap_ip::WapRequest::WtpWspDisconnect { .. }
        | wap_ip::WapRequest::Unsupported { .. } => return None,
    };
    Some(wap_ip::build_response_datagram(endpoint, &ipv4, udp.src_port, ipv4.id, &udp_payload))
}

/// Convert a bit-string of an N-PDU to octets. Returns `None` for an empty or non-octet-aligned
/// N-PDU (an IP datagram is always a whole number of bytes).
fn npdu_bits_to_bytes(bits: &str) -> Option<Vec<u8>> {
    if bits.is_empty() || bits.len() % 8 != 0 {
        return None;
    }
    (0..bits.len()).step_by(8).map(|i| u8::from_str_radix(&bits[i..i + 8], 2).ok()).collect()
}

/// Encapsulate a downlink IPv4/UDP datagram in an SN-UNITDATA or SN-DATA PDU, prefixed with the 3-bit
/// MLE SNDCP discriminator. Header: type(4) NSAPI(4) PCOMP(4)=0 DCOMP(4)=0, then the datagram copied
/// bit-for-bit (spec §5.1). No O-bit follows the N-PDU.
fn build_downlink_data_sdu(sn_type: u8, nsapi: u64, datagram: &[u8]) -> BitBuffer {
    let mut sdu = BitBuffer::new_autoexpand(3 + datagram.len());
    sdu.write_bits(MLE_DISCRIMINATOR_SNDCP, 3);
    sdu.write_bits(u64::from(sn_type), 4);
    sdu.write_bits(nsapi, 4);
    sdu.write_bits(0, 4); // PCOMP = 0
    sdu.write_bits(0, 4); // DCOMP = 0
    for &byte in datagram {
        sdu.write_bits(u64::from(byte), 8);
    }
    sdu.seek(0);
    sdu
}

/// SN-DATA TRANSMIT RESPONSE accepting the request (ETSI TS 100 392-2 clause 28.4.4.6, table 28.31),
/// prefixed with the 3-bit MLE SNDCP discriminator: SN PDU type (4), NSAPI (4), Accept/Reject (1) = 1
/// (accepted, clause 28.3.5.1), no reject cause (conditional on Accept/Reject = 0), then the O-bit = 0
/// because neither optional element (SNDCP network endpoint identifier, NSAPI additional) is sent.
fn build_transmit_response_accept_sdu(nsapi: u64) -> BitBuffer {
    let mut sdu = BitBuffer::new_autoexpand(13);
    sdu.write_bits(MLE_DISCRIMINATOR_SNDCP, 3);
    sdu.write_bits(SN_PDU_DATA_TRANSMIT_RESPONSE, 4);
    sdu.write_bits(nsapi & 0xF, 4);
    sdu.write_bits(1, 1); // Accept/Reject = 1: request accepted
    sdu.write_bits(0, 1); // O-bit: no optional elements
    sdu.seek(0);
    sdu
}

/// SN-DATA TRANSMIT RESPONSE rejecting the request (table 28.31): as above with Accept/Reject = 0, then
/// the transmit response reject cause (8), here 2, "System resources not available" (table 28.125,
/// clause 28.3.5.1).
fn build_transmit_response_reject_sdu(nsapi: u64) -> BitBuffer {
    let mut sdu = BitBuffer::new_autoexpand(21);
    sdu.write_bits(MLE_DISCRIMINATOR_SNDCP, 3);
    sdu.write_bits(SN_PDU_DATA_TRANSMIT_RESPONSE, 4);
    sdu.write_bits(nsapi & 0xF, 4);
    sdu.write_bits(0, 1); // Accept/Reject = 0: request rejected
    sdu.write_bits(2, 8);
    sdu.write_bits(0, 1); // O-bit: no optional elements
    sdu.seek(0);
    sdu
}

/// SN-END OF DATA from the SwMI (clause 28.4.4.9, table 28.34), prefixed with the 3-bit MLE SNDCP
/// discriminator: SN PDU type (4), Immediate service change (1) = 0, then the O-bit = 0 (the only
/// optional element is reserved).
fn build_end_of_data_sdu() -> BitBuffer {
    let mut sdu = BitBuffer::new_autoexpand(9);
    sdu.write_bits(MLE_DISCRIMINATOR_SNDCP, 3);
    sdu.write_bits(u64::from(SN_PDU_END_OF_DATA), 4);
    sdu.write_bits(0, 1); // Immediate service change = 0
    sdu.write_bits(0, 1); // O-bit: no optional elements
    sdu.seek(0);
    sdu
}

/// SN-ACTIVATE PDP CONTEXT REJECT (clause 28.4.4.3, table 28.25), prefixed with the 3-bit MLE SNDCP
/// discriminator: SN PDU type (4), NSAPI (4), Activation reject cause (8, table 28.46), then the
/// O-bit = 0 (no protocol configuration options).
fn build_activate_reject_sdu(nsapi: u64, cause: u64) -> BitBuffer {
    let mut sdu = BitBuffer::new_autoexpand(20);
    sdu.write_bits(MLE_DISCRIMINATOR_SNDCP, 3);
    sdu.write_bits(SN_PDU_ACTIVATE_PDP_CONTEXT_REJECT, 4);
    sdu.write_bits(nsapi & 0xF, 4);
    sdu.write_bits(cause, 8);
    sdu.write_bits(0, 1); // O-bit: no optional elements
    sdu.seek(0);
    sdu
}

/// SN-DEACTIVATE PDP CONTEXT ACCEPT (clause 28.4.4.8, table 28.33), prefixed with the 3-bit MLE SNDCP
/// discriminator: SN PDU type (4), Deactivation type (8; table 28.68: 0 = all NSAPIs, 1 = the one
/// given), the NSAPI (4) in the second case, then the O-bit = 0.
fn build_deactivate_accept_sdu(nsapi: Option<u64>) -> BitBuffer {
    let mut sdu = BitBuffer::new_autoexpand(20);
    sdu.write_bits(MLE_DISCRIMINATOR_SNDCP, 3);
    sdu.write_bits(u64::from(SN_PDU_DEACTIVATE_ACCEPT), 4);
    sdu.write_bits(u64::from(nsapi.is_some()), 8);
    if let Some(nsapi) = nsapi {
        sdu.write_bits(nsapi & 0xF, 4);
    }
    sdu.write_bits(0, 1); // O-bit: no optional elements
    sdu.seek(0);
    sdu
}

/// Read `len` bits at bit offset `at` of an SN-PDU bit-string, or `None` when it is too short.
fn bits_at(pdu: &str, at: usize, len: usize) -> Option<u64> {
    pdu.get(at..at + len).and_then(|s| u64::from_str_radix(s, 2).ok())
}

/// Collapse any multi-slot timeslot policy to a single slot, preferring the first set slot beyond
/// TS1 (the MCCH is never assigned to a PDCH) and only then falling back to TS1 (spec §5.3).
fn normalize_pdch_timeslots_to_single(ts: [bool; 4]) -> [bool; 4] {
    let mut out = [false; 4];
    if let Some(i) = (1..4).find(|&i| ts[i]).or_else(|| (0..4).find(|&i| ts[i])) {
        out[i] = true;
    }
    out
}

/// The timeslot every packet data channel has. [`pdch_timeslots`] adds others to it.
fn assigned_scch_pdch_timeslots_for_resource_request() -> [bool; 4] {
    SNDCP_PDCH_SINGLE_ASSIGNED_SCCH_TIMESLOT
}

/// Channel allocation for an SN-DATA TRANSMIT RESPONSE: assign the PDCH slot, replacing any
/// existing allocation, bidirectional (spec §5.3).
fn pdch_allocation_for_data_transmit_response() -> CmceChanAllocReq {
    CmceChanAllocReq {
        usage: None,
        carrier: None,
        timeslots: normalize_pdch_timeslots_to_single(assigned_scch_pdch_timeslots_for_resource_request()),
        alloc_type: ChanAllocType::Replace,
        ul_dl_assigned: UlDlAssignment::Both,
        cell_change: false,
    }
}

/// Channel allocation for SN-END OF DATA: release the PDCH and return the MS to common control
/// (QuitAndGo, no timeslots) (spec §5.3).
fn pdch_allocation_for_end_of_data() -> CmceChanAllocReq {
    CmceChanAllocReq {
        usage: None,
        carrier: None,
        timeslots: SNDCP_PDCH_RELEASE_TIMESLOTS,
        alloc_type: ChanAllocType::QuitAndGo,
        ul_dl_assigned: UlDlAssignment::Both,
        cell_change: false,
    }
}

/// Build the optional-element section (annex E.1) of an ACCEPT that grants a CHAP Success with the
/// given identifier: the o-bit, the three absent type-2 presence bits (SNDCP network endpoint id,
/// SwMI IPv6 information, SwMI Mobile IPv4 information — table 28.23), the PCO type-3 element, and
/// the closing m-bit. Returned MSB-first as a bit string for direct append to the PDU. Kept as the
/// single source of truth so the wire encoding and its unit test cannot drift apart.
fn chap_success_optional_section(chap_id: u8) -> String {
    let mut s = String::with_capacity(81);
    s.push('1'); // o-bit = 1: optional elements follow
    s.push_str("000"); // type-2 presence bits, in table order, all absent
    s.push('1'); // M-bit = 1: a type-3/4 element follows
    s.push_str(&format!("{PCO_TYPE34_ID:04b}")); // type-3/4 element identifier (PCO = 1)
    s.push_str(&format!("{PCO_CHAP_SUCCESS_BITS:011b}")); // length indicator (bits)
    // PCO content (table 28.105): PPP / CHAP / one Success packet.
    s.push_str(&format!("{PPP_CONFIG_PROTOCOL_PPP:04b}")); // configuration protocol = PPP
    s.push_str(&format!("{PPP_PROTO_CHAP:016b}")); // protocol identity = CHAP (C223H)
    s.push_str(&format!("{:08b}", 4)); // length of protocol identity contents = 4 octets
    // CHAP Success packet (RFC 1994): code=3, identifier echoed from the MS Response, length=4
    // (header only, no message).
    s.push_str(&format!("{CHAP_CODE_SUCCESS:08b}"));
    s.push_str(&format!("{chap_id:08b}"));
    s.push_str(&format!("{:016b}", 4));
    s.push('0'); // M-bit = 0: no more type-3/4 elements (last bit in the PDU)
    s
}

/// Scan an SN-ACTIVATE PDP CONTEXT DEMAND bit-string for a PPP CHAP packet carried in its Protocol
/// configuration options element and return the identifier of the MS's CHAP Response (RFC 1994 code
/// 2), to be echoed in the Success we send back. Falls back to a Challenge's (code 1) identifier if
/// no Response is present, or `None` if the DEMAND carries no CHAP at all (e.g. PAP or no auth → we
/// leave the ACCEPT without a PCO).
///
/// The scan locates the 16-bit CHAP configuration-protocol identifier (C223H) at any bit offset —
/// the PCO is bit-packed, not byte-aligned — then reads the CHAP packet's code/identifier from the
/// fixed offsets that follow (8-bit length-of-contents, then code, then identifier). The CHAP code
/// is validated to reject a coincidental C223H bit pattern inside a hash value.
fn find_chap_response_id(demand: &str) -> Option<u8> {
    const CHAP_PROTO_ID: &str = "1100001000100011"; // C223H, MSB first
    let read = |off: usize| -> Option<u8> { demand.get(off..off + 8).and_then(|s| u8::from_str_radix(s, 2).ok()) };
    let mut fallback = None;
    let mut from = 0;
    while let Some(rel) = demand.get(from..).and_then(|s| s.find(CHAP_PROTO_ID)) {
        let marker = from + rel;
        // After C223H: length-of-contents (8 bits), then the CHAP packet (code, identifier, ...).
        match (read(marker + 16 + 8), read(marker + 16 + 16)) {
            (Some(2), Some(id)) => return Some(id),                           // Response — echo this identifier
            (Some(1), Some(id)) if fallback.is_none() => fallback = Some(id), // Challenge
            _ => {}
        }
        from = marker + CHAP_PROTO_ID.len();
    }
    fallback
}

impl TetraEntityTrait for Sndcp {
    fn entity(&self) -> TetraEntity {
        TetraEntity::Sndcp
    }

    fn rx_prim(&mut self, queue: &mut MessageQueue, message: SapMsg) {
        // Decode the SN-PDU type and, for an SN-ACTIVATE PDP CONTEXT DEMAND, return an ACCEPT.
        // Never panics: a garbled PDU must not take down the stack.
        let ind = match &message.msg {
            SapMsgInner::LtpdMleUnitdataInd(ind) => ind,
            SapMsgInner::LtpdMleReceiveInd(ind) => {
                // A part of an SN-DATA: no SN-END OF DATA in the middle of it (clause 28.2.4.7)
                self.sessions.received(self.dltime, ind.received_tetra_address);
                return;
            }
            SapMsgInner::MsLeftPacketChannel { issi } => {
                self.sessions.standby(self.dltime, *issi);
                return;
            }
            _ => {
                tracing::debug!("SNDCP: unhandled prim (sap={:?}): {:?}", message.sap, message.msg);
                return;
            }
        };

        // The SDU still carries the leading 3-bit MLE protocol discriminator (0b100 = SNDCP); the
        // SNDCP PDU proper — which begins with a 4-bit SN-PDU type — starts after it.
        let raw = ind.sdu.dump_bin_unformatted();
        let pdu = raw.get(3..).unwrap_or("");
        let sn_type = pdu.get(0..4).and_then(|s| u8::from_str_radix(s, 2).ok());
        // SN-PDU type table (ETSI EN 300 392-2 clause 28.4.5, "SN PDU type").
        let name = match sn_type {
            Some(0) => "SN-ACTIVATE PDP CONTEXT (DEMAND/ACCEPT)",
            Some(1) => "SN-DEACTIVATE PDP CONTEXT ACCEPT",
            Some(2) => "SN-DEACTIVATE PDP CONTEXT DEMAND",
            Some(3) => "SN-ACTIVATE PDP CONTEXT REJECT",
            Some(4) => "SN-UNITDATA",
            Some(5) => "SN-DATA",
            Some(6) => "SN-DATA TRANSMIT REQUEST",
            Some(7) => "SN-DATA TRANSMIT RESPONSE",
            Some(8) => "SN-END OF DATA",
            Some(9) => "SN-RECONNECT",
            Some(10) => "SN-PAGE REQUEST/RESPONSE",
            Some(11) => "SN-NOT SUPPORTED",
            Some(12) => "SN-DATA PRIORITY",
            Some(13) => "SN-MODIFY",
            _ => "reserved/unknown",
        };
        tracing::info!(
            "SNDCP: <- packet-data PDU from {:?} — SN-PDU type 0x{} ({}), {} bits",
            ind.received_tetra_address,
            sn_type.map(|n| format!("{n:x}")).unwrap_or_else(|| "?".into()),
            name,
            pdu.len(),
        );

        if !self.wap_enabled() && !matches!(sn_type, Some(t) if t == SN_PDU_ACTIVATE_PDP_CONTEXT as u8 || t == SN_PDU_DEACTIVATE_DEMAND) {
            tracing::debug!("SNDCP: WAP-IP profile disabled; dropping {name}");
            return;
        }
        let addr = ind.received_tetra_address;

        match sn_type {
            Some(t) if t == SN_PDU_ACTIVATE_PDP_CONTEXT as u8 => self.send_pdp_accept(queue, ind, pdu),
            Some(SN_PDU_DATA_TRANSMIT_REQUEST) => {
                // Table 28.30: the NSAPI follows the SN PDU type.
                self.answer_transmit_request(queue, ind, bits_at(pdu, 4, 4).unwrap_or(0), requested_timeslots(pdu, 9), "request");
            }
            Some(SN_PDU_RECONNECT) => {
                // The MS changed cell or lost its channel and asks to carry on (clause 28.3.4). That
                // puts it in STANDBY state (table 28.13). Table 28.42: "Data to send" follows the SN PDU
                // type, the NSAPI is present only when it is 1. With no data to send no response is
                // expected ("Response expected: No response, ..."). With data, contexts are not tied to
                // a cell, so the answer is the same as for a fresh transmit request.
                self.sessions.standby(self.dltime, addr.ssi);
                match bits_at(pdu, 4, 1) {
                    Some(1) => self.answer_transmit_request(queue, ind, bits_at(pdu, 5, 4).unwrap_or(0), requested_timeslots(pdu, 9), "reconnect"),
                    _ => tracing::info!("SNDCP: <- SN-RECONNECT from {addr:?} with no data to send; no response"),
                }
            }
            Some(SN_PDU_END_OF_DATA) => {
                // Clause 28.2.4.7: the SwMI answers an SN-END OF DATA with an SN-END OF DATA, carrying
                // the channel allocation back to common control, once nothing is on its way to the MS
                // any more. If the MS indicated "immediate service change" (table 28.34, first bit after
                // the SN PDU type) it has left already: no answer, and what was on its way is cancelled.
                match bits_at(pdu, 4, 1) {
                    Some(1) => {
                        tracing::info!("SNDCP: <- SN-END OF DATA from {addr:?} with immediate service change; no response");
                        self.sessions.standby(self.dltime, addr.ssi);
                        queue.push_back(SapMsg {
                            sap: Sap::TlaSap,
                            src: TetraEntity::Sndcp,
                            dest: TetraEntity::Llc,
                            msg: SapMsgInner::TlaTlCancelReqAl(TlaTlCancelReqAl { main_address: addr }),
                        });
                    }
                    _ => {
                        if self.sessions.end_of_data(self.dltime, addr.ssi) {
                            self.send_end_of_data(queue, ind.into());
                        }
                    }
                }
            }
            Some(SN_PDU_UNITDATA | SN_PDU_DATA) => self.handle_wap_data(queue, ind, pdu),
            Some(SN_PDU_DEACTIVATE_DEMAND) => {
                // Clause 28.3.3.6.1, table 28.32: the NSAPI is only there if not all are deactivated.
                let nsapi = match (bits_at(pdu, 4, 8), bits_at(pdu, 12, 4)) {
                    (Some(0), _) => None,
                    (Some(1), Some(nsapi)) => Some(nsapi),
                    _ => {
                        tracing::info!("SNDCP: <- malformed SN-DEACTIVATE PDP CONTEXT DEMAND from {addr:?}; dropping");
                        return;
                    }
                };
                tracing::info!("SNDCP: -> SN-DEACTIVATE PDP CONTEXT ACCEPT to {addr:?}: NSAPI={nsapi:?}");
                self.sessions.deactivate(addr.ssi, nsapi.map(|n| n as u8));
                self.send_sndcp_downlink(queue, ind.into(), build_deactivate_accept_sdu(nsapi), None, None);
            }
            _ => {}
        }
    }

    fn tick_start(&mut self, queue: &mut MessageQueue, ts: TdmaTime) {
        self.dltime = ts;
        if self.is_loading() {
            self.answer_waiting(queue);
        }
        if !self.transfers.is_empty() {
            self.tick_transfers(queue);
        }
        let ended = if self.sessions.is_empty() {
            Vec::new()
        } else {
            let state = self.config.state_read();
            self.sessions.tick(ts, |issi| state.subscribers.is_registered(issi))
        };
        for addr in ended {
            self.send_end_of_data(queue, Route { addr, link_id: 0, endpoint_id: 0 });
        }
        for (issi, session) in self.sessions.take_changes() {
            packet_data::on_session(issi, session);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_request_names_the_timeslots() {
        // Two requests of a radio in the field: four timeslots, then one because its link had one. It is
        // able to work with four.
        assert_eq!(requested_timeslots("011000010101111111110", 9), 4);
        assert_eq!(requested_timeslots("011000011101110011110", 9), 1);
        // Without a resource request
        assert_eq!(requested_timeslots("01100001000", 9), 2);
        // Never more than it is able to: throughput 010, then 4 timeslots of 2
        assert_eq!(requested_timeslots("0110000101001011011100", 9), 2);
        // No throughput given (110): what it is able to
        assert_eq!(requested_timeslots("0110000101011000101100", 9), 3);
        // Asymmetric: uplink 1, downlink 3
        assert_eq!(requested_timeslots("01100001011010001011110", 9), 3);
        // Cut off
        assert_eq!(requested_timeslots("0110000101", 9), 1);
    }

    #[test]
    fn packet_channel_grows_downwards_as_far_as_timeslots_are_free() {
        let of = |width, busy: &[u8]| pdch_timeslots(width, |ts| !busy.contains(&ts));
        assert_eq!(of(1, &[]), [false, false, false, true]);
        assert_eq!(of(2, &[]), [false, false, true, true]);
        assert_eq!(of(4, &[]), [false, true, true, true]);
        assert_eq!(of(3, &[2]), [false, false, true, true]);
        // The timeslots of a channel follow each other
        assert_eq!(of(3, &[3]), [false, false, false, true]);
    }

    /// Table 28.31: type 7, the NSAPI of the request, Accept/Reject = 1 (table 28.44), no reject
    /// cause, O-bit 0. Before, the response carried no NSAPI and a 0 where Accept/Reject sits, so the
    /// radio read a rejected request and kept asking.
    #[test]
    fn transmit_response_accepts_and_names_the_nsapi() {
        let mut sdu = build_transmit_response_accept_sdu(1);
        assert_eq!(sdu.dump_bin_unformatted(), "100" /* SNDCP */.to_string() + "0111" + "0001" + "1" + "0");
        sdu = build_transmit_response_accept_sdu(0xB);
        assert_eq!(&sdu.dump_bin_unformatted()[7..11], "1011");
    }

    /// Table 28.31: type 7, the NSAPI, Accept/Reject = 0, the reject cause of table 28.125, O-bit 0.
    #[test]
    fn transmit_response_can_reject_for_lack_of_resources() {
        let sdu = build_transmit_response_reject_sdu(1);
        assert_eq!(sdu.dump_bin_unformatted(), "100".to_string() + "0111" + "0001" + "0" + "00000010" + "0");
    }

    /// Table 28.34: type 8, Immediate service change 0, O-bit 0.
    #[test]
    fn end_of_data_from_the_swmi() {
        assert_eq!(build_end_of_data_sdu().dump_bin_unformatted(), "100100000");
    }

    fn hex_to_bits(hex: &str) -> String {
        hex.chars().map(|c| format!("{:04b}", c.to_digit(16).unwrap())).collect()
    }

    #[test]
    fn finds_chap_response_identifier_in_real_demand_pco() {
        // Captured SN-ACTIVATE PDP CONTEXT DEMAND PCO content from a Motorola radio: a CHAP
        // Challenge (id 5, name "DIMETRA…") followed by a CHAP Response (id 5, username "admin").
        let pco = hex_to_bits(
            "0c22318010500180aac20e0caf974bc75e02f44494d455452415f50\
             c2231a0205001a10db3b2df8c57cce0db8712b16aa9cb5a361646d696",
        );
        assert_eq!(find_chap_response_id(&pco), Some(5));
    }

    #[test]
    fn prefers_response_over_challenge_and_skips_non_chap_bits() {
        let mut s = String::from("101"); // leading bits that are not part of any C223H marker
        s.push_str("1100001000100011"); // C223H
        s.push_str("00000110"); // length-of-contents (ignored by the scan)
        s.push_str("00000001"); // CHAP code = 1 (Challenge)
        s.push_str("00001001"); // identifier = 9
        s.push_str("1100001000100011"); // C223H
        s.push_str("00000110"); // length-of-contents
        s.push_str("00000010"); // CHAP code = 2 (Response)
        s.push_str("00000111"); // identifier = 7
        assert_eq!(find_chap_response_id(&s), Some(7));
    }

    #[test]
    fn no_chap_in_demand_returns_none() {
        assert_eq!(find_chap_response_id(&"0".repeat(256)), None);
    }

    #[test]
    fn radio_line_preserves_the_measurement_unit() {
        let row = crate::radio_directory::RadioLine { issi: 1001, rssi_dbfs: Some(-23.4), idle_secs: 3, group_count: 1 };
        assert_eq!(Sndcp::format_radio_line(&row), "1001 -23dBFS 0d0h0m3s");
        let unknown = crate::radio_directory::RadioLine { issi: 1002, rssi_dbfs: None, idle_secs: 3, group_count: 0 };
        assert_eq!(Sndcp::format_radio_line(&unknown), "1002 -- 0d0h0m3s");
    }

    fn test_endpoint() -> wap_ip::WapEndpoint {
        wap_ip::WapEndpoint { address: WAP_DEFAULT_ADDRESS, port: WAP_DEFAULT_PORT, response_ttl: WAP_DEFAULT_RESPONSE_TTL }
    }

    fn test_snapshot() -> wap_status::WapStatusSnapshot {
        wap_status::WapStatusSnapshot { title: "FlowStation".into(), version: "v0.5.4".into(), state: "ON AIR".into(), health: "OK".into(), ..Default::default() }
    }

    // ---- §5.3 PDCH channel allocation ----

    #[test]
    fn pdch_grant_assigns_single_slot_clear_of_voice() {
        let a = pdch_allocation_for_data_transmit_response();
        assert_eq!(a.timeslots, [false, false, false, true]); // TS4 only: the last slot voice takes
        assert_eq!(a.alloc_type, ChanAllocType::Replace);
        assert_eq!(a.ul_dl_assigned, UlDlAssignment::Both);
        assert!(a.usage.is_none() && a.carrier.is_none());
    }

    #[test]
    fn pdch_release_quits_and_clears_slots() {
        let a = pdch_allocation_for_end_of_data();
        assert_eq!(a.timeslots, [false, false, false, false]);
        assert_eq!(a.alloc_type, ChanAllocType::QuitAndGo);
        assert_eq!(a.ul_dl_assigned, UlDlAssignment::Both);
    }

    #[test]
    fn normalize_collapses_multislot_preferring_beyond_ts1() {
        assert_eq!(normalize_pdch_timeslots_to_single([true, true, false, true]), [false, true, false, false]);
        assert_eq!(normalize_pdch_timeslots_to_single([false, false, true, true]), [false, false, true, false]);
        assert_eq!(normalize_pdch_timeslots_to_single([true, false, false, false]), [true, false, false, false]); // only TS1 set
        assert_eq!(normalize_pdch_timeslots_to_single([false, false, false, false]), [false, false, false, false]);
    }

    // ---- N-PDU octet conversion ----

    #[test]
    fn npdu_bits_to_bytes_vectors() {
        assert_eq!(npdu_bits_to_bytes("0100010100000000"), Some(vec![0x45, 0x00]));
        assert_eq!(npdu_bits_to_bytes("010"), None); // not octet-aligned
        assert_eq!(npdu_bits_to_bytes(""), None); // empty
    }

    // ---- downlink SN-UNITDATA framing (§5.1) ----

    #[test]
    fn downlink_unitdata_sdu_frames_type4_with_discriminator() {
        let sdu = build_downlink_data_sdu(SN_PDU_UNITDATA, 2, &[0x45, 0x00]);
        let bits = sdu.dump_bin_unformatted();
        assert!(bits.starts_with("100"), "3-bit MLE SNDCP discriminator"); // 0b100
        assert_eq!(&bits[3..7], "0100", "SN-PDU type = 4 (UNITDATA)");
        assert_eq!(&bits[7..11], "0010", "NSAPI echoed = 2");
        assert_eq!(&bits[11..15], "0000", "PCOMP = 0");
        assert_eq!(&bits[15..19], "0000", "DCOMP = 0");
        assert_eq!(&bits[19..27], "01000101", "first N-PDU octet 0x45");
        assert_eq!(bits.len(), 19 + 16, "no O-bit after the N-PDU");
        let sdu = build_downlink_data_sdu(SN_PDU_DATA, 2, &[0x45, 0x00]);
        assert_eq!(&sdu.dump_bin_unformatted()[3..7], "0101", "SN-PDU type = 5 (DATA)");
    }

    /// Table 28.25: type 3, NSAPI, activation reject cause of 8 bits (table 28.46), O-bit 0.
    #[test]
    fn activation_reject_names_the_nsapi_and_the_cause() {
        assert_eq!(build_activate_reject_sdu(1, REJECT_STATIC_ADDRESS_IN_USE).dump_bin_unformatted(), "100".to_string() + "0011" + "0001" + "00001001" + "0");
        assert_eq!(build_activate_reject_sdu(2, REJECT_DYNAMIC_ADDRESS_POOL_EMPTY).dump_bin_unformatted(), "100".to_string() + "0011" + "0010" + "00000111" + "0");
    }

    /// Every SSI has its own address in 10.0.0.0/8.
    #[test]
    fn dynamic_address_is_the_ssi_of_the_ms() {
        assert_eq!(dynamic_ipv4(2320972), [10, 35, 106, 76]);
        assert_eq!(dynamic_ipv4(2320973), [10, 35, 106, 77]);
        assert_eq!(dynamic_ipv4(1), [10, 0, 0, 1]);
        assert_eq!(dynamic_ipv4(0xFF_FFFE), [10, 255, 255, 254]);
        let addresses: std::collections::BTreeSet<_> = (0..70_000).map(dynamic_ipv4).collect();
        assert_eq!(addresses.len(), 70_000);
    }

    /// Table 28.33: type 1, deactivation type of 8 bits, the NSAPI only if one was given, O-bit 0.
    #[test]
    fn deactivation_accept_names_the_nsapi_unless_all_are_deactivated() {
        assert_eq!(build_deactivate_accept_sdu(None).dump_bin_unformatted(), "100".to_string() + "0001" + "00000000" + "0");
        assert_eq!(build_deactivate_accept_sdu(Some(1)).dump_bin_unformatted(), "100".to_string() + "0001" + "00000001" + "0001" + "0");
    }

    // ---- WAP gateway core (§5) ----

    #[test]
    fn wap_response_renders_text_get_and_swaps_endpoints() {
        // Uplink IPv4/UDP from the MS (10.0.0.226:49152) to the gateway (10.0.0.1:9200).
        let npdu = ip::build_ipv4_udp([10, 0, 0, 226], [10, 0, 0, 1], 49152, 9200, 7, 32, b"GET /status.xhtml");
        let datagram = build_wap_response(&test_endpoint(), &npdu, &test_snapshot(), wap_ip::WSP_CONNECT_REPLY_SDU_MAX, Option::unwrap_or_default).expect("rendered");

        let resp = ip::parse_ipv4(&datagram).unwrap();
        assert_eq!(resp.src, [10, 0, 0, 1], "response source = gateway");
        assert_eq!(resp.dst, [10, 0, 0, 226], "response destination = MS");
        assert_eq!(resp.id, 8, "IP id = request id + 1");
        let udp = ip::parse_udp(resp.payload).unwrap();
        assert_eq!(udp.src_port, 9200);
        assert_eq!(udp.dst_port, 49152, "ports swapped");
        let body = String::from_utf8_lossy(udp.payload);
        assert!(body.contains("FlowStation"), "rendered status page");
    }

    #[test]
    fn wap_response_drops_wrong_port() {
        let npdu = ip::build_ipv4_udp([10, 0, 0, 226], [10, 0, 0, 1], 49152, 8080, 7, 32, b"GET /");
        assert!(build_wap_response(&test_endpoint(), &npdu, &test_snapshot(), wap_ip::WSP_CONNECT_REPLY_SDU_MAX, Option::unwrap_or_default).is_none());
    }

    #[test]
    fn wap_response_drops_non_udp() {
        let npdu = ip::build_ipv4_tcp([10, 0, 0, 226], [10, 0, 0, 1], 49152, 9200, 0, 0, 0x002, 0x1000, 7, 32, b"");
        assert!(build_wap_response(&test_endpoint(), &npdu, &test_snapshot(), wap_ip::WSP_CONNECT_REPLY_SDU_MAX, Option::unwrap_or_default).is_none());
    }

    #[test]
    fn wap_response_drops_garbage_npdu() {
        assert!(build_wap_response(&test_endpoint(), &[0xff; 4], &test_snapshot(), wap_ip::WSP_CONNECT_REPLY_SDU_MAX, Option::unwrap_or_default).is_none());
    }

    #[test]
    fn optional_section_layout_matches_spec() {
        let sec = chap_success_optional_section(5);
        // o-bit(1) + type-2 P-bits(3) + M-bit(1) + id(4) + length(11) + PCO(60) + M-bit(1) = 81.
        assert_eq!(sec.len(), 81);
        assert_eq!(&sec[0..4], "1000"); // o-bit=1, three absent type-2 presence bits
        assert_eq!(&sec[4..5], "1"); // M-bit = 1
        assert_eq!(&sec[5..9], "0001"); // type-3/4 element identifier = 1 (PCO)
        assert_eq!(&sec[9..20], &format!("{PCO_CHAP_SUCCESS_BITS:011b}")); // length indicator
        assert_eq!(&sec[20..24], "0000"); // configuration protocol = PPP
        assert_eq!(&sec[24..40], "1100001000100011"); // protocol identity = CHAP
        assert_eq!(&sec[40..48], "00000100"); // length of contents = 4 octets
        assert_eq!(&sec[48..56], "00000011"); // CHAP code = 3 (Success)
        assert_eq!(&sec[56..64], "00000101"); // identifier echoed = 5
        assert_eq!(&sec[64..80], "0000000000000100"); // CHAP length = 4
        assert_eq!(&sec[80..81], "0"); // closing M-bit = 0
    }
}
