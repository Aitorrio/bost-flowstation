//! A radio for packet data tests: the MS side of TS 100 392-2 from random access up to a WAP browser,
//! written from the text of the standard and not from the code of the station. Where the standard
//! leaves a choice every radio takes its own, among them what a radio did in a field log of
//! 2026-12-23. Messages are strings of '0' and '1'.

mod browser;
mod llc;
mod mac;

use std::collections::VecDeque;

use tetra_core::{BitBuffer, PhyBlockNum, TdmaTime};
use tetra_saps::tmv::TmvUnitdataReqSlot;

pub use browser::{Browser, Segments, read_deck};
use llc::{AdvancedLink, BasicLink};
use mac::Mac;

pub const MCCH: u8 = 1;

/// Small generator of random numbers, so that a failing run can be repeated with its seed
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        rng.below(2);
        rng
    }

    pub fn below(&mut self, n: u32) -> u32 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 33) as u32 % n
    }

    pub fn percent(&mut self, chance: u32) -> bool {
        self.below(100) < chance
    }
}

/// What the standard leaves to the radio
#[derive(Debug, Clone)]
pub struct Habits {
    /// Acknowledges an order to change channel in the subslot it was granted on the old one. The
    /// radio in the field log went at once and acknowledged on the new channel.
    pub acknowledges_before_moving: bool,
    /// Asks for a slot before it sends even a short message of the advanced link, as in the field log
    pub asks_for_a_slot_first: bool,
    /// Puts several messages into one slot (PDU association)
    pub associates: bool,
    /// Bits of a TL-SDU in one segment of the advanced link
    pub segment_len: usize,
    /// Sends SN-END OF DATA when the browser has what it wanted, instead of waiting for the station
    pub ends_data: bool,
    /// Tries to take its advanced link along to another cell (clause 28.3.4.4)
    pub roams_with_link: bool,
    /// N.271 in its AL-SETUP: 6 stands for TL-SDUs of 2 048 octets, 5 for 1 024
    pub max_tl_sdu_len: u8,
    /// Timeslots per frame it is able to work with. It does not receive while it sends.
    pub timeslots: u8,
}

impl Habits {
    /// As in the field log
    pub fn field() -> Self {
        Habits {
            acknowledges_before_moving: false,
            asks_for_a_slot_first: true,
            associates: false,
            segment_len: 214,
            ends_data: false,
            roams_with_link: false,
            max_tl_sdu_len: 6,
            timeslots: 1,
        }
    }

    /// As in the log of a radio with multi-slot packet data
    pub fn multi_slot() -> Self {
        Habits {
            timeslots: 4,
            ..Habits::field()
        }
    }

    pub fn random(rng: &mut Rng) -> Self {
        Habits {
            acknowledges_before_moving: rng.percent(50),
            asks_for_a_slot_first: rng.percent(50),
            associates: rng.percent(50),
            segment_len: 100 + rng.below(115) as usize,
            ends_data: rng.percent(50),
            roams_with_link: rng.percent(50),
            max_tl_sdu_len: 6,
            timeslots: 1,
        }
    }
}

/// An uplink burst
pub struct Burst {
    /// Half slot, or both for a full slot
    pub block: PhyBlockNum,
    pub bits: String,
    /// In a slot the station has granted
    pub reserved: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sndcp {
    /// No PDP context yet
    Idle,
    /// Waits for the SN-ACTIVATE PDP CONTEXT ACCEPT
    Activating,
    /// The station has rejected the PDP context, and the radio has told its user
    Refused,
    Standby,
    /// Waits for the SN-DATA TRANSMIT RESPONSE
    Requesting,
    /// On the packet data channel, or on the way there
    Ready,
    /// Waits for the SN-END OF DATA of the station
    Ending,
}

pub struct Radio {
    pub issi: u32,
    pub habits: Habits,
    pub browser: Browser,
    rng: Rng,
    mac: Mac,
    basic: BasicLink,
    advanced: AdvancedLink,
    sndcp: Sndcp,
    /// Start of the RESPONSE_WAIT or READY timer
    since: TdmaTime,
    /// N-PDUs that wait for the packet data channel
    n_pdus: VecDeque<Vec<u8>>,
    /// How often it was sent to the packet data channel
    pub times_on_channel: u32,
    /// How often it left the channel because it did not hear the station on it any more
    pub times_lost: u32,
    /// Most timeslots its channel had
    pub widest: usize,
    /// How often the station had no channel for it
    pub rejections: u32,
    /// The address it asks for; without one the station chooses
    static_address: Option<[u8; 4]>,
    /// Why the station has rejected its PDP context (activation reject cause)
    pub refused: Option<u8>,
    /// Frames for which the radio neither listens nor sends
    away: u32,
    /// Timeslot of the group call it takes part in
    pub in_call: Option<u8>,
}

/// About 10 seconds, as the station sends it with the PDP context
const READY_TIMER: i32 = 706;
const RESPONSE_WAIT_TIMER: i32 = 706;

const MLE_SNDCP: &str = "100";
/// NSAPI 1
const NSAPI: &str = "0001";

impl Radio {
    pub fn new(issi: u32, habits: Habits, pages: usize, seed: u64) -> Self {
        let mut advanced = AdvancedLink::new(habits.segment_len, habits.max_tl_sdu_len);
        if habits.timeslots > 1 {
            advanced = advanced.with_timeslots(habits.timeslots);
        }
        Radio {
            issi,
            browser: Browser::new(pages),
            mac: Mac::new(issi, habits.clone()),
            basic: BasicLink::default(),
            advanced,
            habits,
            rng: Rng::new(seed),
            sndcp: Sndcp::Idle,
            since: TdmaTime::default(),
            n_pdus: VecDeque::new(),
            times_on_channel: 0,
            times_lost: 0,
            widest: 1,
            rejections: 0,
            static_address: None,
            refused: None,
            away: 0,
            in_call: None,
        }
    }

    /// It is set up with an address of its own, as with the CPS
    pub fn with_address(mut self, address: [u8; 4]) -> Self {
        self.static_address = Some(address);
        self
    }

    /// It has a group attached, and goes to every call of that group
    pub fn with_group(mut self, gssi: u32) -> Self {
        self.mac.group = Some(gssi);
        self
    }

    pub fn group(&self) -> Option<u32> {
        self.mac.group
    }

    /// The group call is over. The radio returns to its packet data (clause 28.3.4.2 e).
    pub fn leave_call(&mut self, now: TdmaTime) {
        self.in_call.take().expect("a call");
        self.mac.go_to(MCCH);
        self.lost_channel(now);
    }

    /// Its user opens the browser after so many frames
    pub fn later(mut self, frames: u32) -> Self {
        self.away = frames;
        self
    }

    /// Timeslot of the channel the radio is on
    pub fn timeslot(&self) -> u8 {
        self.mac.ts
    }

    /// How many timeslots that channel has
    pub fn width(&self) -> usize {
        self.mac.width()
    }

    /// The radio leaves its station without a word and is on the MCCH of another one after so many
    /// frames
    pub fn change_cell(&mut self, now: TdmaTime, frames: u32) {
        self.mac.go_to(MCCH);
        self.basic = BasicLink::default();
        self.lost_channel(now);
        self.advanced.change_cell(self.habits.roams_with_link);
        self.away = frames;
    }

    /// The downlink slot `at`; `None` if the radio could not decode it
    pub fn downlink(&mut self, at: TdmaTime, slot: Option<&TmvUnitdataReqSlot>) {
        let is_last = at.t == self.mac.ts;
        if self.in_call.is_some() || !self.mac.is_on(at.t) {
            return;
        }
        if self.away > 0 {
            self.away -= 1;
            return;
        }
        let received = self.mac.downlink(at, slot);
        for tm_sdu in &received.tm_sdus {
            self.tm_sdu(at, tm_sdu);
        }
        if received.group_call.is_some() {
            self.in_call = received.group_call;
            return;
        }
        if received.lost_channel {
            self.times_lost += 1;
            self.lost_channel(at);
        }
        self.widest = self.widest.max(self.mac.width());
        if is_last {
            self.upper_layers(at);
        }
    }

    /// What the radio sends in the uplink slot `at`
    pub fn uplink(&mut self, at: TdmaTime) -> Option<Burst> {
        if self.away > 0 || self.in_call.is_some() {
            return None;
        }
        self.mac.uplink(at, &mut self.rng)
    }

    fn tm_sdu(&mut self, at: TdmaTime, tm_sdu: &str) {
        let tl_sdu = if tm_sdu.starts_with('0') {
            self.basic.receive(tm_sdu, &mut self.mac).into_iter().collect::<Vec<_>>()
        } else {
            self.advanced.receive(tm_sdu, &mut self.mac)
        };
        for sdu in tl_sdu {
            if let Some(sn_pdu) = sdu.strip_prefix(MLE_SNDCP) {
                self.sn_pdu(at, sn_pdu);
            }
        }
    }

    /// SN-PDUs of the station (clause 28.4.4)
    fn sn_pdu(&mut self, at: TdmaTime, pdu: &str) {
        match &pdu[..4] {
            // SN-ACTIVATE PDP CONTEXT ACCEPT (table 28.23): NSAPI, PDU priority max, three timers, type
            // identifier in accept (IPv4 static or dynamic), then the address
            "0000" if self.sndcp == Sndcp::Activating => {
                assert_eq!(&pdu[4..8], NSAPI);
                assert_eq!(&pdu[23..26], if self.static_address.is_some() { "001" } else { "010" });
                self.browser.address = to_bytes(&pdu[26..58]).try_into().unwrap();
                self.sndcp = Sndcp::Standby;
            }
            // SN-ACTIVATE PDP CONTEXT REJECT (table 28.25): NSAPI, activation reject cause
            "0011" if self.sndcp == Sndcp::Activating => {
                assert_eq!(&pdu[4..8], NSAPI);
                self.refused = Some(u8::from_str_radix(&pdu[8..16], 2).unwrap());
                self.sndcp = Sndcp::Refused;
            }
            // SN-DATA TRANSMIT RESPONSE: NSAPI, accepted or rejected, and in the second case why
            "0111" => {
                assert_eq!(&pdu[4..8], NSAPI);
                match &pdu[8..] {
                    "10" if self.sndcp == Sndcp::Requesting => {
                        self.sndcp = Sndcp::Ready;
                        self.since = at;
                        self.times_on_channel += 1;
                    }
                    "0000000100" if self.sndcp == Sndcp::Requesting => {
                        self.rejections += 1;
                        self.request_failed();
                    }
                    "10" | "0000000100" => {}
                    other => panic!("unexpected answer {other}"),
                }
            }
            // SN-DATA: NSAPI, no compression, then the N-PDU
            "0101" => {
                assert_eq!(&pdu[4..16], format!("{NSAPI}00000000"));
                self.since = at;
                self.browser.receive(&to_bytes(&pdu[16..]));
            }
            // SN-END OF DATA
            "1000" => {
                if matches!(self.sndcp, Sndcp::Ready | Sndcp::Ending) {
                    self.sndcp = Sndcp::Standby;
                }
            }
            _ => {}
        }
    }

    /// "Loss of radio resources" (clause 28.3.4.7)
    fn lost_channel(&mut self, now: TdmaTime) {
        if self.sndcp == Sndcp::Ready {
            let data_to_send = !self.n_pdus.is_empty() || self.advanced.is_busy();
            if data_to_send {
                self.basic.send(&format!("{MLE_SNDCP}10011{NSAPI}000"));
                self.sndcp = Sndcp::Requesting;
                self.since = now;
            } else {
                self.basic.send(&format!("{MLE_SNDCP}1001000"));
                self.sndcp = Sndcp::Standby;
            }
        } else if self.sndcp == Sndcp::Ending {
            self.sndcp = Sndcp::Standby;
        }
    }

    /// The request was rejected or not answered (clauses 28.3.4.3 and 28.3.5.1): what was to be sent is
    /// lost and the advanced link is disconnected locally
    fn request_failed(&mut self) {
        self.sndcp = Sndcp::Standby;
        self.n_pdus.clear();
        self.advanced.disconnect();
    }

    /// Timers and new data, once per frame
    fn upper_layers(&mut self, now: TdmaTime) {
        let waited = now.diff(self.since);
        match self.sndcp {
            Sndcp::Idle => {
                self.basic.send(&activate_demand(self.static_address));
                self.sndcp = Sndcp::Activating;
                self.since = now;
            }
            Sndcp::Activating if waited > RESPONSE_WAIT_TIMER => self.sndcp = Sndcp::Idle,
            Sndcp::Requesting if waited > RESPONSE_WAIT_TIMER => self.request_failed(),
            Sndcp::Ending if waited > RESPONSE_WAIT_TIMER => {
                self.sndcp = Sndcp::Standby;
                self.mac.go_to(MCCH);
            }
            _ => {}
        }
        if !matches!(self.sndcp, Sndcp::Idle | Sndcp::Activating | Sndcp::Refused) {
            self.packet_data(now);
        }
        self.basic.frame(&mut self.mac);
    }

    /// With a PDP context
    fn packet_data(&mut self, now: TdmaTime) {
        if let Some(datagram) = self.browser.poll(now) {
            self.n_pdus.push_back(datagram);
        }

        if self.sndcp == Sndcp::Standby && !self.n_pdus.is_empty() {
            // SN-DATA TRANSMIT REQUEST: NSAPI, link status, no enhanced service, then the resource
            // request of a radio that works with several timeslots, or no optional elements
            let link = self.advanced.is_open() as u8;
            self.basic.send(&match self.habits.timeslots {
                1 => format!("{MLE_SNDCP}0110{NSAPI}{link}00"),
                able => {
                    let resources = resource_request(self.advanced.timeslots(), able);
                    format!("{MLE_SNDCP}0110{NSAPI}{link}1{resources}0")
                }
            });
            self.sndcp = Sndcp::Requesting;
            self.since = now;
        }
        if self.sndcp == Sndcp::Ready && self.mac.ts != MCCH {
            while let Some(datagram) = self.n_pdus.pop_front() {
                self.advanced.send(&format!("{MLE_SNDCP}0101{NSAPI}00000000{}", to_bits(&datagram)));
                self.since = now;
            }
            if self.advanced.gave_up() {
                // The link could not be set up or was reset: back to the MCCH, the browser repeats
                self.sndcp = Sndcp::Standby;
                self.mac.go_to(MCCH);
            } else if self.advanced.is_busy() {
                self.since = now;
            } else if now.diff(self.since) > READY_TIMER || (self.habits.ends_data && self.browser.is_done()) {
                // SN-END OF DATA without immediate service change
                self.basic.send(&format!("{MLE_SNDCP}100000"));
                self.sndcp = Sndcp::Ending;
                self.since = now;
            }
            self.advanced.frame(&mut self.mac);
        }
    }
}

/// SN-ACTIVATE PDP CONTEXT DEMAND for the given IPv4 address or, without one, for a dynamic address,
/// as long as that of a radio that logs in with CHAP. What follows the address is not looked at.
fn activate_demand(static_address: Option<[u8; 4]>) -> String {
    let address = match static_address {
        Some(address) => format!("000{}", to_bits(&address)),
        None => "001".to_string(),
    };
    let start = format!("{MLE_SNDCP}00000001{NSAPI}{address}");
    let rest: String = (0..427).map(|i| if i % 3 == 0 { '1' } else { '0' }).collect();
    start + &rest
}

/// Resource request (clause 28.4.5.34) as in the field log: symmetric, the most throughput, timeslots
/// it wants and timeslots it is able to work with
fn resource_request(timeslots: u8, able: u8) -> String {
    format!("0111{:02b}{:02b}11", timeslots - 1, able - 1)
}

/// The bits that `write` puts into a buffer
fn bits(write: impl FnOnce(&mut BitBuffer)) -> String {
    let mut buf = BitBuffer::new_autoexpand(64);
    write(&mut buf);
    buf.to_bitstr()
}

fn to_bits(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:08b}")).collect()
}

fn to_bytes(bits: &str) -> Vec<u8> {
    assert_eq!(bits.len() % 8, 0, "an N-PDU is made of octets");
    (0..bits.len())
        .step_by(8)
        .map(|i| u8::from_str_radix(&bits[i..i + 8], 2).unwrap())
        .collect()
}
