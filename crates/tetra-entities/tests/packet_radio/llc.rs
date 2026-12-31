//! LLC of the radio: acknowledged basic link (clause 22.3.2) and acknowledged advanced link (22.3.3)

use std::collections::{BTreeMap, VecDeque};

use tetra_core::BitBuffer;
use tetra_pdus::llc::enums::al_reconnect_report::AlReconnectReport;
use tetra_pdus::llc::enums::al_setup_report::AlSetupReport;
use tetra_pdus::llc::pdus::al_ack::{AckBlock, AckStatus, AlAck, SR_REST_RECEIVED};
use tetra_pdus::llc::pdus::al_data::AlData;
use tetra_pdus::llc::pdus::al_reconnect::AlReconnect;
use tetra_pdus::llc::pdus::al_setup::AlSetup;

use super::bits;
use super::mac::Mac;

/// Annex A, in frames: sender retry timer and repetitions of the basic link
const T_251: u32 = 4;
const N_252: u32 = 3;
/// Acknowledgement waiting timer and set-up waiting timer of the advanced link, and repetitions
const T_252: u32 = 9;
const T_261: u32 = 4;
const N_262: u32 = 4;

#[derive(Default)]
pub struct BasicLink {
    waiting: VecDeque<String>,
    ns: u8,
    /// TL-SDU without an acknowledgement, frames since it was sent, repetitions
    unacknowledged: Option<(String, u32, u32)>,
}

impl BasicLink {
    pub fn send(&mut self, tl_sdu: &str) {
        self.waiting.push_back(tl_sdu.to_owned());
    }

    /// Returns the TL-SDU in a received PDU
    pub fn receive(&mut self, pdu: &str, mac: &mut Mac) -> Option<String> {
        let bit = |i: usize| pdu.as_bytes()[i] - b'0';
        let (acknowledged, ns, sdu) = match &pdu[..4] {
            "0000" => (Some(bit(4)), Some(bit(5)), &pdu[6..]), // BL-ADATA
            "0001" => (None, Some(bit(4)), &pdu[5..]),         // BL-DATA
            "0010" => (None, None, &pdu[4..]),                 // BL-UDATA
            "0011" => (Some(bit(4)), None, &pdu[5..]),         // BL-ACK
            _ => panic!("basic link PDU with FCS"),
        };
        if acknowledged.is_some() && acknowledged == self.unacknowledged.as_ref().map(|_| self.ns) {
            self.unacknowledged = None;
            self.ns ^= 1;
        }
        if let Some(ns) = ns {
            mac.send(format!("0011{ns}"), false, true);
        }
        (!sdu.is_empty()).then(|| sdu.to_owned())
    }

    /// Once per frame
    pub fn frame(&mut self, mac: &mut Mac) {
        if let Some((sdu, frames, repeats)) = &mut self.unacknowledged {
            if mac.is_sending() {
                *frames = 0;
                return;
            }
            *frames += 1;
            if *frames <= T_251 {
                return;
            }
            if *repeats < N_252 {
                *frames = 0;
                *repeats += 1;
                mac.send(format!("0001{}{sdu}", self.ns), false, false);
                return;
            }
            self.unacknowledged = None;
            self.ns ^= 1;
        }
        if let Some(sdu) = self.waiting.pop_front() {
            mac.send(format!("0001{}{sdu}", self.ns), false, false);
            self.unacknowledged = Some((sdu, 0, 0));
        }
    }
}

enum State {
    Closed,
    /// AL-SETUP sent: frames since then, repetitions
    Opening(u32, u32),
    Open,
    /// Open on the previous cell, AL-RECONNECT to be sent or sent: frames since then, repetitions
    Reconnecting(u32, u32),
}

struct Sending {
    segments: Vec<String>,
    /// To be sent in this order
    due: VecDeque<u8>,
    /// Frames since the last segment has gone out, and repetitions
    frames: u32,
    repeats: u32,
}

pub struct AdvancedLink {
    state: State,
    segment_len: usize,
    /// AL-SETUP of the radio in the field log: acknowledged, link 1, 2 048 octets, one timeslot,
    /// window 3, N.273 = 0, N.274 = 3
    setup: AlSetup,
    waiting: VecDeque<String>,
    ns: u8,
    sending: Option<Sending>,
    /// N(S) of the next TL-SDU to deliver, and segments of that and later ones
    nr: u8,
    received: BTreeMap<u8, BTreeMap<u8, (String, bool)>>,
    gave_up: bool,
    pub resets: u32,
}

impl AdvancedLink {
    /// `max_tl_sdu_len`: N.271, 6 as in the field log
    pub fn new(segment_len: usize, max_tl_sdu_len: u8) -> Self {
        let mut setup = AlSetup::from_bitbuf(&mut BitBuffer::from_bitstr("100010011000111110000011001")).unwrap();
        setup.max_tl_sdu_len = max_tl_sdu_len;
        AdvancedLink {
            state: State::Closed,
            segment_len,
            setup,
            waiting: VecDeque::new(),
            ns: 0,
            sending: None,
            nr: 0,
            received: BTreeMap::new(),
            gave_up: false,
            resets: 0,
        }
    }

    /// The radio works with so many timeslots and asks for them
    pub fn with_timeslots(mut self, timeslots: u8) -> Self {
        self.setup.throughput = 7;
        self.setup.timeslots = Some(timeslots - 1);
        self
    }

    /// Timeslots agreed on, or asked for as long as there is no link
    pub fn timeslots(&self) -> u8 {
        self.setup.timeslots.unwrap_or(0) + 1
    }

    pub fn is_open(&self) -> bool {
        matches!(self.state, State::Open)
    }

    pub fn is_busy(&self) -> bool {
        self.sending.is_some()
            || !self.waiting.is_empty()
            || !self.received.is_empty()
            || matches!(self.state, State::Opening(..) | State::Reconnecting(..))
    }

    /// The link could not be opened, or was not able to transfer a TL-SDU
    pub fn gave_up(&mut self) -> bool {
        std::mem::take(&mut self.gave_up)
    }

    pub fn send(&mut self, tl_sdu: &str) {
        self.waiting.push_back(tl_sdu.to_owned());
    }

    fn send_setup(&mut self, mac: &mut Mac, report: AlSetupReport) {
        self.setup.report = report;
        mac.send(bits(|buf| self.setup.to_bitbuf(buf)), true, false);
    }

    /// The radio has changed cell. It tries to keep the link, or sets up a new one.
    pub fn change_cell(&mut self, keeps_link: bool) {
        if keeps_link && self.is_open() {
            self.state = State::Reconnecting(T_261, 0);
        } else {
            self.disconnect();
        }
    }

    /// Without telling the station
    pub fn disconnect(&mut self) {
        self.close();
        self.gave_up = false;
    }

    fn reset(&mut self) {
        self.ns = 0;
        self.nr = 0;
        self.received.clear();
        if self.sending.take().is_some() {
            self.gave_up = true;
        }
    }

    fn close(&mut self) {
        self.reset();
        self.waiting.clear();
        self.state = State::Closed;
        self.gave_up = true;
    }

    /// Returns the TL-SDUs that are complete
    pub fn receive(&mut self, pdu: &str, mac: &mut Mac) -> Vec<String> {
        let mut buf = BitBuffer::from_bitstr(pdu);
        match &pdu[..4] {
            "1000" => {
                let answer = AlSetup::from_bitbuf(&mut buf).expect("a valid AL-SETUP");
                match (&self.state, answer.report) {
                    (State::Opening(..), AlSetupReport::Success) => {
                        self.reset();
                        self.gave_up = false;
                        self.state = State::Open;
                    }
                    (_, AlSetupReport::ServiceDefinition | AlSetupReport::ServiceChange | AlSetupReport::Reset) => {
                        // The station sets the link up again
                        self.resets += 1;
                        self.reset();
                        self.setup = answer;
                        self.send_setup(mac, AlSetupReport::Success);
                        self.state = State::Open;
                    }
                    _ => {}
                }
                Vec::new()
            }
            "1001" => {
                let header = AlData::from_bitbuf(&mut buf).expect("a valid AL-DATA");
                self.segment(header, &pdu[AlData::HEADER_LEN..], mac)
            }
            "1011" => {
                let ack = AlAck::from_bitbuf(&mut buf).expect("a valid AL-ACK");
                self.acknowledged(ack);
                Vec::new()
            }
            "1100" => {
                let answer = AlReconnect::from_bitbuf(&mut buf).expect("a valid AL-RECONNECT");
                assert_eq!(
                    answer.report,
                    AlReconnectReport::Reject,
                    "the stations know nothing of each other's links"
                );
                if matches!(self.state, State::Reconnecting(..)) {
                    self.reset();
                    self.gave_up = false;
                    self.send_setup(mac, AlSetupReport::ServiceDefinition);
                    self.state = State::Opening(0, 0);
                }
                Vec::new()
            }
            // AL-DISC: the station does not know the link
            "1111" => {
                self.close();
                Vec::new()
            }
            other => panic!("unexpected PDU type {other}"),
        }
    }

    fn segment(&mut self, header: AlData, segment: &str, mac: &mut Mac) -> Vec<String> {
        let mut complete = Vec::new();
        if !self.is_open() {
            return complete;
        }
        let ahead = (header.ns + 8 - self.nr) % 8;
        if ahead < 3 {
            self.received
                .entry(header.ns)
                .or_default()
                .insert(header.ss, (segment.to_owned(), header.is_final));
        }
        let mut damaged = None;
        let mut blocks = Vec::new();
        while let Some(segments) = self.received.get(&self.nr).filter(|segments| is_complete(segments)) {
            let sdu: String = segments.values().map(|(bits, _)| bits.as_str()).collect();
            self.received.remove(&self.nr);
            let (sdu, fcs) = sdu.split_at(sdu.len() - 32);
            if fcs != frame_check_sequence(sdu) {
                damaged = Some(self.nr);
                break;
            }
            complete.push(sdu.to_owned());
            blocks.push(AckBlock {
                nr: self.nr,
                status: AckStatus::SduReceived,
            });
            self.nr = (self.nr + 1) % 8;
        }
        if !header.ack_requested {
            return complete;
        }
        if let Some(nr) = damaged {
            blocks.push(AckBlock {
                nr,
                status: AckStatus::RepeatSdu,
            });
        } else if ahead >= 3 {
            // An old one again: its acknowledgement was lost
            blocks = vec![AckBlock {
                nr: header.ns,
                status: AckStatus::SduReceived,
            }];
        } else if let Some(segments) = self.received.get(&self.nr) {
            let highest = *segments.keys().next_back().unwrap();
            let sr = (0..).find(|ss| !segments.contains_key(ss)).unwrap();
            blocks.push(AckBlock {
                nr: self.nr,
                status: AckStatus::Segments {
                    sr,
                    bitmap: (sr + 1..=highest).map(|ss| segments.contains_key(&ss)).collect(),
                },
            });
        }
        if blocks.is_empty() {
            // The TL-SDU before the one of this segment is missing altogether
            blocks.push(AckBlock {
                nr: self.nr,
                status: AckStatus::Segments { sr: 0, bitmap: vec![] },
            });
        }
        let ack = AlAck {
            receiver_ready: true,
            blocks,
        };
        mac.send(bits(|buf| ack.to_bitbuf(buf)), true, true);
        complete
    }

    fn acknowledged(&mut self, ack: AlAck) {
        for block in ack.blocks {
            let Some(sending) = self.sending.as_mut().filter(|_| block.nr == self.ns) else {
                continue;
            };
            let last = sending.segments.len() as u8 - 1;
            sending.due.clear();
            match block.status {
                AckStatus::SduReceived => {
                    self.sending = None;
                    self.ns = (self.ns + 1) % 8;
                }
                AckStatus::RepeatSdu => sending.due.extend(0..=last),
                AckStatus::Segments { sr, bitmap } => {
                    assert!(sr <= last || sr == SR_REST_RECEIVED, "S(R) {sr} of {last}");
                    sending.due.push_back(sr.min(last));
                    let missing = bitmap.iter().enumerate().filter(|(_, received)| !**received);
                    sending.due.extend(missing.map(|(i, _)| sr + 1 + i as u8));
                    // What the bit map does not reach has not arrived either
                    sending.due.extend(sr + 1 + bitmap.len() as u8..=last);
                }
            }
        }
    }

    /// Once per frame on the packet data channel
    pub fn frame(&mut self, mac: &mut Mac) {
        match &mut self.state {
            State::Closed if !self.waiting.is_empty() => {
                self.send_setup(mac, AlSetupReport::ServiceDefinition);
                self.state = State::Opening(0, 0);
            }
            State::Closed => {}
            State::Opening(frames, repeats) => {
                *frames = if mac.is_sending() { 0 } else { *frames + 1 };
                if *frames > T_261 {
                    *frames = 0;
                    *repeats += 1;
                    if *repeats >= N_262 {
                        self.close();
                    } else {
                        self.send_setup(mac, AlSetupReport::ServiceDefinition);
                    }
                }
            }
            State::Open => self.transfer(mac),
            State::Reconnecting(frames, repeats) => {
                *frames = if mac.is_sending() { 0 } else { *frames + 1 };
                if *frames > T_261 {
                    *frames = 0;
                    *repeats += 1;
                    if *repeats > N_262 {
                        self.close();
                    } else {
                        let proposal = AlReconnect {
                            acknowledged: true,
                            link_number: self.setup.link_number,
                            report: AlReconnectReport::Propose,
                        };
                        mac.send(bits(|buf| proposal.to_bitbuf(buf)), true, false);
                    }
                }
            }
        }
    }

    fn transfer(&mut self, mac: &mut Mac) {
        if self.sending.is_none()
            && let Some(sdu) = self.waiting.pop_front()
        {
            let sdu = sdu.clone() + &frame_check_sequence(&sdu);
            let segments: Vec<_> = (0..sdu.len())
                .step_by(self.segment_len)
                .map(|start| sdu[start..sdu.len().min(start + self.segment_len)].to_owned())
                .collect();
            self.sending = Some(Sending {
                due: (0..segments.len() as u8).collect(),
                segments,
                frames: 0,
                repeats: 0,
            });
        }
        let Some(sending) = &mut self.sending else {
            return;
        };
        if sending.due.is_empty() {
            sending.frames = if mac.is_sending() { 0 } else { sending.frames + 1 };
            if sending.frames <= T_252 {
                return;
            }
            sending.repeats += 1;
            if sending.repeats > self.setup.max_segment_retransmissions as u32 * 3 {
                self.close();
                return;
            }
            sending.due.push_back(sending.segments.len() as u8 - 1);
        }
        sending.frames = 0;
        while let Some(ss) = sending.due.pop_front() {
            let last = ss as usize + 1 == sending.segments.len();
            let header = AlData {
                is_final: last,
                ack_requested: sending.due.is_empty(),
                ns: self.ns,
                ss,
            };
            mac.send(bits(|buf| header.to_bitbuf(buf)) + &sending.segments[ss as usize], true, false);
        }
    }
}

fn is_complete(segments: &BTreeMap<u8, (String, bool)>) -> bool {
    let (highest, (_, is_final)) = segments.last_key_value().unwrap();
    *is_final && segments.len() == *highest as usize + 1
}

/// Annex C: the complement of the remainder for a generator polynomial of degree 32, with all bits set at
/// the start
fn frame_check_sequence(sdu: &str) -> String {
    let remainder = sdu.bytes().fold(u32::MAX, |register, bit| {
        let feedback = (register >> 31) ^ (bit - b'0') as u32;
        (register << 1) ^ (feedback * 0x04c1_1db7)
    });
    format!("{:032b}", !remainder)
}
