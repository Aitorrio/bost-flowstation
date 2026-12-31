//! Acknowledged service of the original advanced link on the station side
//! (TS 100 392-2 clause 22.3.3; clause numbers below are from that document).
//!
//! Packet data needs it: an MS sets the link up when it arrives on the packet data channel and only
//! then sends its first SN-DATA (clause 28.3.4.2). This module holds the protocol and no I/O. The LLC
//! hands it the received PDUs and calls [`AdvancedLinks::tick`] in every timeslot; what has to go to
//! the MAC or to the service user is collected with [`AdvancedLinks::take_output`].
//!
//! One link per MS: the station offers neither extended links nor the unacknowledged service, and
//! answers a request for more timeslots than it offers with "service change".

use std::collections::{BTreeMap, HashMap, VecDeque};

use tetra_core::{BitBuffer, TdmaTime, TetraAddress, TxReporter, TxState, multiframes};
use tetra_pdus::llc::consts::consts::N262_AL_MAX_CONNECTION_SETUP_RETRIES;
use tetra_pdus::llc::consts::timers::{T252_ACK_WAITING_TIMER, T261_SETUP_WAITING_TIMER, T271_RECEIVER_NOT_READY_FOR_TX_TIMER};
use tetra_pdus::llc::enums::al_disc_report::AlDiscReport;
use tetra_pdus::llc::enums::al_reconnect_report::AlReconnectReport;
use tetra_pdus::llc::enums::al_setup_report::AlSetupReport;
use tetra_pdus::llc::enums::llc_pdu_type::LlcPduType;
use tetra_pdus::llc::pdus::al_ack::{AckBlock, AckStatus, AlAck, SR_REST_RECEIVED};
use tetra_pdus::llc::pdus::al_data::AlData;
use tetra_pdus::llc::pdus::al_disc::AlDisc;
use tetra_pdus::llc::pdus::al_reconnect::AlReconnect;
use tetra_pdus::llc::pdus::al_setup::{AL_THROUGHPUT_UNSPECIFIED, AlSetup, AlWindow};

use crate::llc::components::fcs;

/// Room for an advanced link PDU in one SCH/F block: 33 whole octets, less the MAC-RESOURCE header
/// with an individual address (43 bits) and a slot granting element for the answer (8 bits).
const PDU_MAX_BITS: usize = 264 - 43 - 8;
/// TL-SDU bits in one AL-DATA or AL-FINAL, so that the MAC never has to fragment a segment.
const SEGMENT_BITS: usize = PDU_MAX_BITS - AlData::HEADER_LEN;
/// Frame check sequence at the end of every TL-SDU (clause 22.3.3.2.6 a)
const FCS_BITS: usize = 32;

/// N(S) is a three bit number (clause 22.3.3.2.0)
const NUM_NS: u8 = 8;

/// Links kept at a time. The one unused for longest makes room for a new one; if its MS sends on it
/// again it is told to set up a new link.
const MAX_LINKS: usize = 64;
/// TL-SDUs waiting to be sent on one link
const MAX_QUEUED_SDUS: usize = 8;
/// How long an unused link is kept, about 15 minutes. It outlasts the SNDCP STANDBY timer
/// (10 minutes), after which both sides may drop it without signalling (clause 28.3.4.3 note 2).
const IDLE_TIMEOUT: u32 = multiframes!(900);
/// How often the MAC may refuse a segment in a row, `T252_ACK_WAITING_TIMER` apart, because the MS is
/// not on a packet data channel. Then the transfer has failed.
const MAX_REFUSALS: u8 = 3;

/// An MS, and where and how it was last heard. Answers take the same way back.
#[derive(Debug, Clone, Copy)]
pub struct AlPeer {
    pub addr: TetraAddress,
    pub carrier_num: u16,
    pub ts: u8,
    pub encrypted: bool,
}

/// What happened on a link, for the packet data page of the dashboard
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlEvent {
    LinkUp,
    LinkDown,
    /// `again`: the segment was there already
    SegmentReceived {
        again: bool,
    },
    SduReceived {
        octets: usize,
    },
    FcsError,
    /// `again`: a retransmission
    SegmentSent {
        again: bool,
    },
    /// Acknowledged, `timeslots` after its first segment was handed to the MAC
    SduConfirmed {
        octets: usize,
        timeslots: u32,
    },
    SduFailed,
}

#[derive(Debug)]
pub enum AlOutput {
    /// TMA-UNITDATA request
    Pdu {
        to: AlPeer,
        pdu: BitBuffer,
        receipt: TxReporter,
    },
    /// TL-DATA indication: a complete TL-SDU without its FCS
    Data {
        from: AlPeer,
        sdu: BitBuffer,
        /// What a TL-SDU to this MS may hold without its FCS (N.271 of the link)
        max_octets: usize,
    },
    /// TL-RECEIVE indication: a segment of a TL-SDU has arrived
    Receiving {
        from: AlPeer,
    },
    Event {
        ssi: u32,
        event: AlEvent,
    },
}

/// All advanced links of the station
#[derive(Default)]
pub struct AdvancedLinks {
    links: BTreeMap<u32, Link>,
    /// Last answer outside a link (AL-DISC, AL-RECONNECT) to each MS, while it waits in the MAC
    answers: HashMap<u32, (String, TxReporter)>,
    out: Vec<AlOutput>,
    /// Most timeslots a link may ask for, see [`Self::offer_timeslots`]
    max_timeslots: u8,
}

impl AdvancedLinks {
    /// The most timeslots per TDMA frame (N.264) that this station agrees to when a link is set up.
    /// The channel an MS then gets can have fewer.
    pub fn offer_timeslots(&mut self, timeslots: u8) {
        self.max_timeslots = timeslots;
    }

    pub fn take_output(&mut self) -> Vec<AlOutput> {
        std::mem::take(&mut self.out)
    }

    /// A received advanced link PDU. `enabled`: the cell offers packet data.
    pub fn rx_pdu(&mut self, now: TdmaTime, from: AlPeer, mut pdu: BitBuffer, enabled: bool) {
        let ssi = from.addr.ssi;
        if !enabled {
            self.drop_link(ssi, "packet data is off");
        }
        if let Some(link) = self.links.get_mut(&ssi) {
            link.heard(now, from);
            // The answer to a set-up may have gone out since the last tick
            link.poll_answer(&mut self.out);
            if link.closed {
                self.drop_link(ssi, "set-up not transmitted");
            }
        }

        let bits = pdu.dump_bin();
        let parsed = match pdu.peek_bits(4).map(LlcPduType::try_from) {
            Some(Ok(LlcPduType::AlSetup)) => AlSetup::from_bitbuf(&mut pdu).map(|setup| {
                tracing::debug!("<- {} from {}", setup, from.addr);
                self.rx_setup(now, from, setup, enabled);
            }),
            Some(Ok(LlcPduType::AlDataAlFinal)) => AlData::from_bitbuf(&mut pdu).map(|header| {
                tracing::debug!("<- {} from {} segment {} bits", header, from.addr, pdu.get_len_remaining());
                self.rx_data(from, header, BitBuffer::from_bitbuffer_pos(&pdu));
            }),
            Some(Ok(LlcPduType::AlAckAlRnr)) => AlAck::from_bitbuf(&mut pdu).map(|ack| {
                tracing::debug!("<- {} from {}", ack, from.addr);
                self.rx_ack(now, from, ack);
            }),
            Some(Ok(LlcPduType::AlDisc)) => AlDisc::from_bitbuf(&mut pdu).map(|disc| {
                tracing::debug!("<- {} from {}", disc, from.addr);
                self.rx_disc(from, disc);
            }),
            Some(Ok(LlcPduType::AlReconnect)) => AlReconnect::from_bitbuf(&mut pdu).map(|reconnect| {
                tracing::debug!("<- {} from {}", reconnect, from.addr);
                self.rx_reconnect(from, reconnect);
            }),
            _ => {
                // AL-UDATA: no link of the unacknowledged service is ever accepted
                tracing::debug!("LLC: advanced link PDU from {} not supported, ignored: {}", from.addr, bits);
                return;
            }
        };
        if let Err(e) = parsed {
            tracing::warn!("LLC: malformed advanced link PDU from {}: {:?} {}", from.addr, e, bits);
        }
    }

    /// TL-DATA request. Without a link in data transfer state the TL-SDU is refused: the MS sets the
    /// link up (clause 28.3.4.2).
    pub fn send(&mut self, addr: TetraAddress, sdu: &BitBuffer, encrypted: bool, receipt: Option<TxReporter>) {
        let refusal = match self.links.get_mut(&addr.ssi) {
            Some(link) => {
                link.poll_answer(&mut self.out);
                link.queue_sdu(sdu, encrypted, &receipt)
            }
            None => Err("no advanced link"),
        };
        if let Err(reason) = refusal {
            tracing::warn!("LLC: TL-SDU of {} bits for {} not sent: {}", sdu.get_len(), addr, reason);
            report_failure(&receipt);
        }
    }

    /// TL-CANCEL request for everything on its way to an MS. A TL-SDU that has been sent in part can
    /// only be stopped together with its link (clause 22.3.1.4). The link is given up on this side;
    /// the MS learns that when it sends on it again.
    pub fn cancel(&mut self, ssi: u32) {
        if let Some(link) = self.links.get_mut(&ssi)
            && link.sender.cancel(ssi, &mut self.out).is_err()
        {
            self.drop_link(ssi, "transfer cancelled");
        }
    }

    /// Timers, and whatever is ready to be sent. Called once per timeslot. The link of an MS that was
    /// registered on the cell and is not any more is closed without signalling, as with TL-RELEASE
    /// (clause 22.3.3.4 a).
    /// `width`: how many timeslots the packet data channel of an MS has.
    pub fn tick(&mut self, now: TdmaTime, is_registered: impl Fn(u32) -> bool, width: impl Fn(u32) -> u8) {
        self.answers.retain(|_, (_, receipt)| receipt.get_state() == TxState::Pending);
        let mut closed = Vec::new();
        for (&ssi, link) in self.links.iter_mut() {
            let was_registered = std::mem::replace(&mut link.registered, is_registered(ssi));
            link.tick(now, width(ssi), &mut self.out);
            if link.closed {
                closed.push((ssi, "no answer"));
            } else if was_registered && !link.registered {
                closed.push((ssi, "the MS has left"));
            } else if now.diff(link.last_heard) as u32 >= IDLE_TIMEOUT {
                closed.push((ssi, "unused"));
            }
        }
        for (ssi, reason) in closed {
            self.drop_link(ssi, reason);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.links.is_empty() && self.answers.is_empty()
    }

    fn drop_link(&mut self, ssi: u32, reason: &str) {
        if let Some(mut link) = self.links.remove(&ssi) {
            tracing::info!("LLC: advanced link of ISSI {} closed: {}", ssi, reason);
            link.clear_buffers(&mut self.out);
            self.out.push(AlOutput::Event {
                ssi,
                event: AlEvent::LinkDown,
            });
        }
    }

    /// An answer that belongs to no link. A request repeated while the answer to it still waits in
    /// the MAC is not answered twice.
    fn answer(&mut self, to: AlPeer, pdu: BitBuffer) {
        let bits = pdu.to_bitstr();
        if let Some((waiting, receipt)) = self.answers.get(&to.addr.ssi)
            && *waiting == bits
            && receipt.get_state() == TxState::Pending
        {
            return;
        }
        let receipt = TxReporter::new_unacked();
        self.answers.insert(to.addr.ssi, (bits, receipt.clone()));
        self.out.push(AlOutput::Pdu { to, pdu, receipt });
    }

    fn answer_disc(&mut self, to: AlPeer, acknowledged: bool, link_number: u8, report: AlDiscReport) {
        let disc = AlDisc {
            acknowledged,
            link_number,
            report,
        };
        tracing::debug!("-> {} to {}", disc, to.addr);
        let mut pdu = BitBuffer::new_autoexpand(16);
        disc.to_bitbuf(&mut pdu);
        pdu.seek(0);
        self.answer(to, pdu);
    }

    fn rx_setup(&mut self, now: TdmaTime, from: AlPeer, setup: AlSetup, enabled: bool) {
        let ssi = from.addr.ssi;
        if !enabled || !setup.acknowledged {
            // Clause 22.3.3.1.2
            self.answer_disc(from, setup.acknowledged, setup.link_number, AlDiscReport::ServiceNotSupported);
            return;
        }

        match setup.report {
            AlSetupReport::Success | AlSetupReport::SuccessQosIncomplete => match self.links.get_mut(&ssi) {
                Some(link) if link.is_connected() => {
                    // Second answer to a repeated AL-SETUP of ours
                    tracing::debug!("LLC: advanced link of {} is already set up", from.addr);
                }
                Some(link) if link.waits_for_answer() => link.set_up_complete(&mut self.out),
                Some(link) if link.is_starting_set_up() => {
                    // Our AL-SETUP is still in the MAC, this answers an earlier one. The MS will
                    // answer the one to come, and both sides start their numbering from there.
                    tracing::debug!("LLC: AL-SETUP to {} not transmitted yet, answer ignored", from.addr);
                }
                _ => {
                    // Clause 22.3.3.1.2 note 2: start a normal set-up
                    let mut own = acceptable(&setup, self.max_timeslots);
                    own.report = AlSetupReport::ServiceDefinition;
                    self.start_set_up(now, from, own, 0);
                }
            },
            // Clauses 22.3.3.1.2 to 22.3.3.1.4: in every state a new start with empty buffers
            AlSetupReport::ServiceDefinition | AlSetupReport::ServiceChange | AlSetupReport::Reset => {
                let mut own = acceptable(&setup, self.max_timeslots);
                own.report = setup.report;
                let changed = own != setup;
                own.report = if changed {
                    AlSetupReport::ServiceChange
                } else {
                    AlSetupReport::Success
                };

                let mut negotiations = 0;
                if let Some(link) = self.links.get_mut(&ssi) {
                    if link.is_answering_with(&own) {
                        // Repeated before our answer went out
                        return;
                    }
                    if link.waits_for_answer() && setup.report == AlSetupReport::ServiceChange {
                        negotiations = link.negotiations + 1;
                    }
                }
                if changed && negotiations > N262_AL_MAX_CONNECTION_SETUP_RETRIES {
                    // Clause 22.3.3.1.1 g: no suitable parameters
                    self.answer_disc(from, true, setup.link_number, AlDiscReport::ServiceNotSupported);
                    self.drop_link(ssi, "no agreement on the parameters");
                    return;
                }
                self.start_set_up(now, from, own, negotiations);
            }
        }
    }

    /// Replaces the link of this MS, if any, with a new one that starts by sending `setup`
    fn start_set_up(&mut self, now: TdmaTime, from: AlPeer, setup: AlSetup, negotiations: u32) {
        let ssi = from.addr.ssi;
        self.drop_link(ssi, "new set-up");
        if self.links.len() >= MAX_LINKS
            && let Some(oldest) = self
                .links
                .iter()
                .max_by_key(|(_, link)| now.diff(link.last_heard))
                .map(|(&ssi, _)| ssi)
        {
            self.drop_link(oldest, "too many links");
        }
        tracing::info!("LLC: advanced link of {}: {}", from.addr, setup);
        let mut link = Link::new(now, from, setup, negotiations);
        link.send_setup(&mut self.out);
        self.links.insert(ssi, link);
    }

    fn rx_data(&mut self, from: AlPeer, header: AlData, segment: BitBuffer) {
        match self.links.get_mut(&from.addr.ssi) {
            Some(link) if link.is_connected() => link.rx_segment(header, segment, &mut self.out),
            // Clause 22.3.3.2.7 note 5
            Some(_) => tracing::debug!("LLC: advanced link of {} is being set up, {} discarded", from.addr, header),
            // The MS believes in a link this station does not know, for example after a restart
            // (clause 22.3.3.1.0 note 2). The PDU names no link; without extended links it is
            // number 1 (note 3).
            None => self.answer_disc(from, true, 0, AlDiscReport::Close),
        }
    }

    fn rx_ack(&mut self, now: TdmaTime, from: AlPeer, ack: AlAck) {
        match self.links.get_mut(&from.addr.ssi) {
            Some(link) if link.is_connected() => link.rx_ack(now, &ack, &mut self.out),
            _ => tracing::debug!("LLC: no advanced link of {} in data transfer, {} ignored", from.addr, ack),
        }
    }

    fn rx_disc(&mut self, from: AlPeer, disc: AlDisc) {
        if disc.report == AlDiscReport::Close {
            // Clause 22.3.3.3.2, also without a link
            self.answer_disc(from, disc.acknowledged, disc.link_number, AlDiscReport::Success);
        }
        if disc.acknowledged {
            self.drop_link(from.addr.ssi, "disconnected by the MS");
        }
    }

    /// Clause 28.3.4.4: links do not follow an MS from one cell to the next. After "reject" the MS sets
    /// up a new one.
    fn rx_reconnect(&mut self, from: AlPeer, reconnect: AlReconnect) {
        if reconnect.report != AlReconnectReport::Propose {
            return;
        }
        self.drop_link(from.addr.ssi, "reconnection rejected");
        let answer = AlReconnect {
            report: AlReconnectReport::Reject,
            ..reconnect
        };
        tracing::debug!("-> {} to {}", answer, from.addr);
        let mut pdu = BitBuffer::new_autoexpand(16);
        answer.to_bitbuf(&mut pdu);
        pdu.seek(0);
        self.answer(from, pdu);
    }
}

/// The parameters of a proposal this station can work with: the original link on at most
/// `max_timeslots` timeslots, the same number in both directions. A proposal without a number of
/// timeslots, or with one, stays as it is (table 21.23 notes 1 to 3).
fn acceptable(proposal: &AlSetup, max_timeslots: u8) -> AlSetup {
    let mut setup = proposal.clone();
    // The field holds one less than the number
    let wanted = proposal.timeslots.max(proposal.timeslots_dl).unwrap_or(0) + 1;
    if wanted > 1 && proposal.throughput != AL_THROUGHPUT_UNSPECIFIED {
        setup.timeslots = (max_timeslots > 1).then(|| wanted.min(max_timeslots) - 1);
        setup.timeslots_dl = None;
    }
    if proposal.window.is_extended() {
        setup.window = AlWindow::Original(proposal.window.size().min(3));
    }
    setup
}

/// TL-DATA confirm
fn report_success(receipt: &Option<TxReporter>) {
    if let Some(receipt) = receipt {
        if receipt.get_state() == TxState::Pending {
            receipt.mark_transmitted();
        }
        if receipt.get_state() == TxState::Transmitted {
            receipt.mark_acknowledged();
        }
    }
}

/// TL-REPORT indication "failed transfer"
fn report_failure(receipt: &Option<TxReporter>) {
    if let Some(receipt) = receipt {
        match receipt.get_state() {
            TxState::Pending => receipt.mark_discarded(),
            TxState::Transmitted => receipt.mark_lost(),
            _ => {}
        }
    }
}

enum LinkState {
    /// WAIT_IN_CONNECT: our AL-SETUP "success" is in the MAC
    WaitInConnect(TxReporter),
    /// WAIT_OUT_CONNECT: our AL-SETUP is in the MAC, or it has been sent and T.261 runs
    WaitOutConnect {
        receipt: TxReporter,
        t261: Option<TdmaTime>,
        retries_left: u32,
    },
    Connected,
}

struct Link {
    peer: AlPeer,
    last_heard: TdmaTime,
    registered: bool,
    state: LinkState,
    /// Our last AL-SETUP, with the parameters of the link
    setup: AlSetup,
    /// "Service change" exchanges in a row that led to this set-up
    negotiations: u32,
    receiver: Receiver,
    sender: Sender,
    /// Back in IDLE state: to be removed
    closed: bool,
}

impl Link {
    fn new(now: TdmaTime, peer: AlPeer, setup: AlSetup, negotiations: u32) -> Self {
        Link {
            peer,
            last_heard: now,
            registered: false,
            // Replaced by `send_setup`
            state: LinkState::Connected,
            receiver: Receiver::new(&setup),
            sender: Sender::new(&setup),
            setup,
            negotiations,
            closed: false,
        }
    }

    fn heard(&mut self, now: TdmaTime, from: AlPeer) {
        self.last_heard = now;
        self.peer = from;
    }

    fn is_connected(&self) -> bool {
        matches!(self.state, LinkState::Connected)
    }

    fn is_starting_set_up(&self) -> bool {
        matches!(self.state, LinkState::WaitOutConnect { .. })
    }

    /// WAIT_OUT_CONNECT, and the MS has been sent the AL-SETUP it now can answer
    fn waits_for_answer(&self) -> bool {
        matches!(&self.state, LinkState::WaitOutConnect { receipt, .. } if receipt.is_transmitted())
    }

    /// This very AL-SETUP is still in the MAC
    fn is_answering_with(&self, setup: &AlSetup) -> bool {
        let receipt = match &self.state {
            LinkState::WaitInConnect(receipt) | LinkState::WaitOutConnect { receipt, .. } => receipt,
            LinkState::Connected => return false,
        };
        self.setup == *setup && receipt.get_state() == TxState::Pending
    }

    /// Hands `self.setup` to the MAC and waits: for its transmission if it accepts the link,
    /// otherwise for the answer of the MS
    fn send_setup(&mut self, out: &mut Vec<AlOutput>) {
        let receipt = self.setup_to_mac(out);
        self.state = if self.setup.report == AlSetupReport::Success {
            LinkState::WaitInConnect(receipt)
        } else {
            LinkState::WaitOutConnect {
                receipt,
                t261: None,
                retries_left: N262_AL_MAX_CONNECTION_SETUP_RETRIES,
            }
        };
    }

    fn setup_to_mac(&self, out: &mut Vec<AlOutput>) -> TxReporter {
        tracing::debug!("-> {} to {}", self.setup, self.peer.addr);
        let mut pdu = BitBuffer::new_autoexpand(40);
        self.setup.to_bitbuf(&mut pdu);
        pdu.seek(0);
        let receipt = TxReporter::new_unacked();
        out.push(AlOutput::Pdu {
            to: self.peer,
            pdu,
            receipt: receipt.clone(),
        });
        receipt
    }

    fn set_up_complete(&mut self, out: &mut Vec<AlOutput>) {
        tracing::info!("LLC: advanced link of {} set up", self.peer.addr);
        self.state = LinkState::Connected;
        self.negotiations = 0;
        out.push(AlOutput::Event {
            ssi: self.peer.addr.ssi,
            event: AlEvent::LinkUp,
        });
    }

    /// WAIT_IN_CONNECT ends when our AL-SETUP "success" has been transmitted (clause 22.3.3.1.2 g, h)
    fn poll_answer(&mut self, out: &mut Vec<AlOutput>) {
        if let LinkState::WaitInConnect(receipt) = &self.state {
            match receipt.get_state() {
                TxState::Pending => {}
                TxState::Discarded => self.closed = true,
                _ => self.set_up_complete(out),
            }
        }
    }

    /// WAIT_OUT_CONNECT: T.261 and N.262 (clause 22.3.3.1.1 c, e)
    fn poll_set_up_timer(&mut self, now: TdmaTime, out: &mut Vec<AlOutput>) {
        let LinkState::WaitOutConnect {
            receipt,
            t261,
            retries_left,
        } = &mut self.state
        else {
            return;
        };
        let Some(started) = *t261 else {
            if receipt.get_state() != TxState::Pending {
                *t261 = Some(now);
            }
            return;
        };
        if (now.diff(started) as u32) < T261_SETUP_WAITING_TIMER {
            return;
        }
        if *retries_left == 0 {
            self.closed = true;
            return;
        }
        let retries_left = *retries_left - 1;
        self.state = LinkState::WaitOutConnect {
            receipt: self.setup_to_mac(out),
            t261: None,
            retries_left,
        };
    }

    fn tick(&mut self, now: TdmaTime, width: u8, out: &mut Vec<AlOutput>) {
        self.poll_answer(out);
        self.poll_set_up_timer(now, out);
        if !self.is_connected() || self.closed {
            return;
        }
        // Acknowledgements first: they free the window of the MS
        self.receiver.send_ack(&self.peer, out);
        if self.sender.tick(now, width, &self.peer, out).is_err() {
            self.reset(out);
        }
    }

    /// Clause 22.3.3.2.6 note 1: after a failed transfer the link has to be reset, as the two sides
    /// may count differently
    fn reset(&mut self, out: &mut Vec<AlOutput>) {
        tracing::info!("LLC: transfer to {} failed, resetting the advanced link", self.peer.addr);
        self.clear_buffers(out);
        self.setup.report = AlSetupReport::Reset;
        self.send_setup(out);
    }

    /// Clause 22.3.3.1.3 i: what was being sent or received is lost
    fn clear_buffers(&mut self, out: &mut Vec<AlOutput>) {
        self.receiver = Receiver::new(&self.setup);
        let sender = std::mem::replace(&mut self.sender, Sender::new(&self.setup));
        for receipt in sender.into_receipts() {
            report_failure(&receipt);
            out.push(AlOutput::Event {
                ssi: self.peer.addr.ssi,
                event: AlEvent::SduFailed,
            });
        }
    }

    fn queue_sdu(&mut self, sdu: &BitBuffer, encrypted: bool, receipt: &Option<TxReporter>) -> Result<(), &'static str> {
        if !self.is_connected() {
            return Err("the advanced link is being set up");
        }
        self.sender.queue_sdu(sdu, encrypted, receipt)
    }

    fn rx_segment(&mut self, header: AlData, segment: BitBuffer, out: &mut Vec<AlOutput>) {
        self.receiver.rx_segment(&self.peer, header, segment, out);
    }

    fn rx_ack(&mut self, now: TdmaTime, ack: &AlAck, out: &mut Vec<AlOutput>) {
        if self.sender.rx_ack(now, self.peer.addr.ssi, ack, out).is_err() {
            self.reset(out);
        }
    }
}

/// A TL-SDU being received
#[derive(Default)]
struct RxSdu {
    /// By S(S), up to the highest one received
    segments: Vec<Option<BitBuffer>>,
    /// S(S) of the AL-FINAL, once received
    last: Option<usize>,
    bits: usize,
    /// Everything was there but the FCS was wrong: the MS has to send all of it again
    failed: bool,
    /// Complete and correct, without FCS. Waits for older TL-SDUs.
    complete: Option<BitBuffer>,
}

impl RxSdu {
    fn fail(&mut self) {
        *self = RxSdu {
            failed: true,
            ..RxSdu::default()
        };
    }

    /// Status for an acknowledgement block (clause 21.2.3.1)
    fn status(&self) -> AckStatus {
        if self.complete.is_some() {
            return AckStatus::SduReceived;
        }
        // Without a gap this is the segment after the highest one received
        let missing = self.segments.iter().position(Option::is_none).unwrap_or(self.segments.len());
        if self.failed || missing >= SR_REST_RECEIVED as usize {
            return AckStatus::RepeatSdu;
        }
        let after = self.segments.get(missing + 1..).unwrap_or_default();
        AckStatus::Segments {
            sr: missing as u8,
            bitmap: after.iter().take(AckStatus::MAX_BITMAP_LEN).map(Option::is_some).collect(),
        }
    }
}

/// AL_RX_READY (clause 22.3.3.2.7)
struct Receiver {
    /// N(S) of the oldest TL-SDU not delivered yet: the lower edge of the window
    vr: u8,
    /// N.272
    window: u8,
    /// N.271 in bits
    max_bits: usize,
    /// By N(S)
    sdus: [RxSdu; NUM_NS as usize],
    /// TL-SDUs delivered on this link, counted up to the window size
    delivered: u8,
    /// By N(S): completely received and the MS has been told so
    acknowledged: [bool; NUM_NS as usize],
    /// N(S) of the acknowledgement requests not answered yet
    asked: Vec<u8>,
    /// The AL-ACK in the MAC, and the TL-SDUs it acknowledges as received
    ack_in_mac: Option<(TxReporter, Vec<u8>)>,
}

impl Receiver {
    fn new(setup: &AlSetup) -> Self {
        Receiver {
            vr: 0,
            window: setup.window.size(),
            max_bits: setup.max_tl_sdu_octets() * 8,
            sdus: Default::default(),
            delivered: 0,
            acknowledged: Default::default(),
            asked: Vec::new(),
            ack_in_mac: None,
        }
    }

    /// Position of a TL-SDU relative to the lower edge of the window: 0 and up inside it, negative
    /// for one that has been delivered. `None` if it can be neither.
    fn offset(&self, ns: u8) -> Option<i8> {
        let ahead = ns.wrapping_sub(self.vr) % NUM_NS;
        let behind = NUM_NS - ahead;
        if ahead < self.window {
            Some(ahead as i8)
        } else if behind <= self.delivered {
            Some(-(behind as i8))
        } else {
            None
        }
    }

    fn ns_at(&self, offset: i8) -> u8 {
        self.vr.wrapping_add_signed(offset) % NUM_NS
    }

    fn rx_segment(&mut self, from: &AlPeer, header: AlData, segment: BitBuffer, out: &mut Vec<AlOutput>) {
        let ssi = from.addr.ssi;
        let Some(offset) = self.offset(header.ns) else {
            tracing::warn!("LLC: {} from {} is outside the window at {}, discarded", header, from.addr, self.vr);
            return;
        };

        if offset < 0 {
            // Clause 22.3.3.2.7 note 6: our acknowledgement was lost. Discard, but say so again.
            out.push(AlOutput::Event {
                ssi,
                event: AlEvent::SegmentReceived { again: true },
            });
            self.ask(header.ns);
        } else {
            out.push(AlOutput::Receiving { from: *from });
            self.store(from, header, segment, out);
            if header.ack_requested {
                self.ask(header.ns);
            }
            self.deliver(from, out);
        }
    }

    fn ask(&mut self, ns: u8) {
        if !self.asked.contains(&ns) {
            self.asked.push(ns);
        }
    }

    fn store(&mut self, from: &AlPeer, header: AlData, segment: BitBuffer, out: &mut Vec<AlOutput>) {
        let ssi = from.addr.ssi;
        let sdu = &mut self.sdus[header.ns as usize];
        let index = header.ss as usize;

        let again = sdu.complete.is_some() || sdu.segments.get(index).is_some_and(Option::is_some);
        out.push(AlOutput::Event {
            ssi,
            event: AlEvent::SegmentReceived { again },
        });
        if again {
            return;
        }

        // Segments are numbered without gaps and the AL-FINAL is the last one
        let contradicts = match sdu.last {
            Some(last) => index > last || header.is_final,
            None => header.is_final && index < sdu.segments.len(),
        };
        if contradicts || sdu.bits + segment.get_len() > self.max_bits {
            tracing::warn!(
                "LLC: {} from {} does not fit the TL-SDU, asking for all of it again",
                header,
                from.addr
            );
            sdu.fail();
            return;
        }

        sdu.failed = false;
        sdu.bits += segment.get_len();
        if sdu.segments.len() <= index {
            sdu.segments.resize_with(index + 1, || None);
        }
        sdu.segments[index] = Some(segment);
        if header.is_final {
            sdu.last = Some(index);
        }
        if sdu.last.is_none() || sdu.segments.iter().any(Option::is_none) {
            return;
        }

        let mut whole = BitBuffer::new(sdu.bits);
        for part in sdu.segments.iter_mut().flatten() {
            part.seek(0);
            let len = part.get_len();
            whole.copy_bits(part, len);
        }
        whole.seek(0);
        if !fcs::check_fcs(&whole) {
            tracing::info!("LLC: TL-SDU {} from {} has a wrong FCS, asking for it again", header.ns, from.addr);
            out.push(AlOutput::Event {
                ssi,
                event: AlEvent::FcsError,
            });
            sdu.fail();
            return;
        }
        whole.set_raw_end(whole.get_raw_end() - FCS_BITS);
        out.push(AlOutput::Event {
            ssi,
            event: AlEvent::SduReceived {
                octets: whole.get_len().div_ceil(8),
            },
        });
        *sdu = RxSdu {
            complete: Some(whole),
            ..RxSdu::default()
        };
        self.acknowledged[header.ns as usize] = false;
    }

    /// TL-SDUs are delivered in the order of their N(S) (clause 22.3.3.2.2)
    fn deliver(&mut self, from: &AlPeer, out: &mut Vec<AlOutput>) {
        while let Some(sdu) = self.sdus[self.vr as usize].complete.take() {
            out.push(AlOutput::Data {
                from: *from,
                sdu,
                max_octets: (self.max_bits - FCS_BITS) / 8,
            });
            self.vr = (self.vr + 1) % NUM_NS;
            self.delivered = (self.delivered + 1).min(self.window);
        }
    }

    fn status_at(&self, offset: i8) -> AckStatus {
        if offset < 0 {
            AckStatus::SduReceived
        } else {
            self.sdus[self.ns_at(offset) as usize].status()
        }
    }

    /// The answer to the acknowledgement requests (clause 22.3.3.2.3): the TL-SDUs asked for, and
    /// before them every older one that is not complete or whose reception the MS has not been told.
    fn build_ack(&self) -> Option<AlAck> {
        let asked: Vec<i8> = self.asked.iter().filter_map(|&ns| self.offset(ns)).collect();
        let newest = *asked.iter().max()?;
        // Clause 22.3.3.2.7 note 6: also the more recent ones below the window
        let last = newest.max(-1);
        let unknown_to_peer =
            |&offset: &i8| self.status_at(offset) != AckStatus::SduReceived || !self.acknowledged[self.ns_at(offset) as usize];
        let first = (-(self.delivered as i8)..newest)
            .find(|offset| asked.contains(offset) || unknown_to_peer(offset))
            .unwrap_or(newest);

        // At most one block per TL-SDU, and N.272 of them (table 21.12)
        let mut ack = AlAck {
            receiver_ready: true,
            blocks: Vec::new(),
        };
        for offset in (first..=last).take(self.window as usize) {
            let mut block = AckBlock {
                nr: self.ns_at(offset),
                status: self.status_at(offset),
            };
            let room = PDU_MAX_BITS - ack.compute_len();
            if block.compute_len() > room {
                // The oldest segments count, the MS asks again after sending those
                match &mut block.status {
                    AckStatus::Segments { bitmap, .. } if block_len_without_bitmap(block.nr) <= room => {
                        bitmap.truncate(room - block_len_without_bitmap(block.nr))
                    }
                    _ => break,
                }
            }
            ack.blocks.push(block);
        }
        Some(ack)
    }

    /// Answers the acknowledgement requests. One AL-ACK at a time: it "shall reflect the actual
    /// situation at the data receiver at the transmission time" (clause 22.3.3.2.5), so the next one
    /// is built when the one before has left the MAC.
    fn send_ack(&mut self, to: &AlPeer, out: &mut Vec<AlOutput>) {
        if let Some((receipt, received)) = &self.ack_in_mac {
            match receipt.get_state() {
                TxState::Pending => return,
                // The MS is not on the channel; it asks again
                TxState::Discarded => {}
                _ => {
                    for &ns in received {
                        self.acknowledged[ns as usize] = true;
                    }
                }
            }
            self.ack_in_mac = None;
        }

        let ack = self.build_ack();
        self.asked.clear();
        let Some(ack) = ack else {
            return;
        };
        tracing::debug!("-> {} to {}", ack, to.addr);
        let mut pdu = BitBuffer::new_autoexpand(PDU_MAX_BITS);
        ack.to_bitbuf(&mut pdu);
        pdu.seek(0);
        let receipt = TxReporter::new_unacked();
        let received = ack
            .blocks
            .iter()
            .filter(|b| b.status == AckStatus::SduReceived)
            .map(|b| b.nr)
            .collect();
        self.ack_in_mac = Some((receipt.clone(), received));
        out.push(AlOutput::Pdu { to: *to, pdu, receipt });
    }
}

fn block_len_without_bitmap(nr: u8) -> usize {
    AckBlock {
        nr,
        status: AckStatus::Segments { sr: 0, bitmap: Vec::new() },
    }
    .compute_len()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TxSegmentState {
    /// Not sent, or to be sent again with the whole TL-SDU
    Unsent,
    /// In the MAC, or sent and nothing known about it
    Sent,
    /// Sent, and the MS has not received it
    Bad,
    Received,
}

struct TxSegment {
    bits: BitBuffer,
    state: TxSegmentState,
    /// Counts up to N.274
    retransmissions: u8,
}

/// The TL-SDU being sent
struct TxSdu {
    /// The segmentation never changes (clause 22.3.3.2.1)
    segments: Vec<TxSegment>,
    encrypted: bool,
    receipt: Option<TxReporter>,
    octets: usize,
    /// Counts up to N.273
    retransmissions: u8,
    started: TdmaTime,
}

struct QueuedSdu {
    /// With FCS
    bits: BitBuffer,
    encrypted: bool,
    receipt: Option<TxReporter>,
}

/// A segment in the MAC
struct SegmentInMac {
    receipt: TxReporter,
    index: usize,
    ack_requested: bool,
}

/// The transfer has failed and the link cannot be used any more
struct FailedTransfer;

/// AL_TX_READY (clause 22.3.3.2.6). One TL-SDU at a time and an acknowledgement request with its last
/// segment, whatever window the MS offers.
struct Sender {
    /// N(S) of the current or next TL-SDU
    vs: u8,
    /// N.271 in bits
    max_bits: usize,
    /// N.273
    max_sdu_retransmissions: u8,
    /// N.274
    max_segment_retransmissions: u8,
    queue: VecDeque<QueuedSdu>,
    current: Option<TxSdu>,
    /// In the order they go out: as many as the channel has timeslots
    in_mac: VecDeque<SegmentInMac>,
    /// T.252: when the last acknowledgement request went out, and with which segment
    t252: Option<(TdmaTime, usize)>,
    /// T.271: since when the MS takes no new TL-SDU
    t271: Option<TdmaTime>,
    /// Segments in a row the MAC did not take, and since when we wait before the next try
    refusals: u8,
    refused_at: Option<TdmaTime>,
}

impl Sender {
    fn new(setup: &AlSetup) -> Self {
        Sender {
            vs: 0,
            max_bits: setup.max_tl_sdu_octets() * 8,
            max_sdu_retransmissions: setup.max_sdu_retransmissions,
            max_segment_retransmissions: setup.max_segment_retransmissions,
            queue: VecDeque::new(),
            current: None,
            in_mac: VecDeque::new(),
            t252: None,
            t271: None,
            refusals: 0,
            refused_at: None,
        }
    }

    /// The receipts of everything not acknowledged yet
    fn into_receipts(self) -> impl Iterator<Item = Option<TxReporter>> {
        self.current
            .map(|sdu| sdu.receipt)
            .into_iter()
            .chain(self.queue.into_iter().map(|sdu| sdu.receipt))
    }

    fn queue_sdu(&mut self, sdu: &BitBuffer, encrypted: bool, receipt: &Option<TxReporter>) -> Result<(), &'static str> {
        let len = sdu.get_len();
        if len + FCS_BITS > self.max_bits {
            return Err("longer than the MS accepts on this link");
        }
        if self.queue.len() >= MAX_QUEUED_SDUS {
            return Err("too much is waiting already");
        }
        let mut source = BitBuffer::from_bitbuffer(sdu);
        source.seek(0);
        let mut bits = BitBuffer::new(len + FCS_BITS);
        bits.copy_bits(&mut source, len);
        let fcs = fcs::compute_fcs(&bits, 0, len);
        bits.write_bits(fcs as u64, FCS_BITS);
        bits.seek(0);
        self.queue.push_back(QueuedSdu {
            bits,
            encrypted,
            receipt: receipt.clone(),
        });
        Ok(())
    }

    /// Drops what the MS has not seen anything of. An error if there is more.
    fn cancel(&mut self, ssi: u32, out: &mut Vec<AlOutput>) -> Result<(), FailedTransfer> {
        let untouched = |sdu: &TxSdu| sdu.retransmissions == 0 && sdu.segments.iter().all(|s| s.state == TxSegmentState::Unsent);
        if self.current.as_ref().is_some_and(|sdu| !untouched(sdu)) {
            return Err(FailedTransfer);
        }
        let current = self.current.take().map(|sdu| sdu.receipt);
        for receipt in current.into_iter().chain(self.queue.drain(..).map(|sdu| sdu.receipt)) {
            report_failure(&receipt);
            out.push(AlOutput::Event {
                ssi,
                event: AlEvent::SduFailed,
            });
        }
        Ok(())
    }

    fn tick(&mut self, now: TdmaTime, width: u8, to: &AlPeer, out: &mut Vec<AlOutput>) -> Result<(), FailedTransfer> {
        self.poll_mac(now, to.addr.ssi, out)?;
        if self.in_mac.is_empty() {
            self.send_next(now, to, out)?;
        }
        // The other timeslots of the channel take the segments that follow in the same TL-SDU
        while !self.in_mac.is_empty()
            && self.in_mac.len() < width as usize
            && self.t252.is_none()
            && self.current.as_ref().is_some_and(|sdu| sdu.next_segment().is_some())
        {
            self.send_next(now, to, out)?;
        }
        Ok(())
    }

    /// Hands the next segment to the MAC, if there is one to send now
    fn send_next(&mut self, now: TdmaTime, to: &AlPeer, out: &mut Vec<AlOutput>) -> Result<(), FailedTransfer> {
        if let Some(refused_at) = self.refused_at {
            if (now.diff(refused_at) as u32) < T252_ACK_WAITING_TIMER {
                return Ok(());
            }
            self.refused_at = None;
        }

        if self.current.is_none() {
            // Clause 22.3.3.2.5: only new TL-SDUs wait for the MS to become ready
            if self
                .t271
                .is_some_and(|since| (now.diff(since) as u32) < T271_RECEIVER_NOT_READY_FOR_TX_TIMER)
            {
                return Ok(());
            }
            self.t271 = None;
            let Some(sdu) = self.queue.pop_front() else {
                return Ok(());
            };
            self.current = Some(TxSdu::new(now, sdu));
        }

        if let Some((since, index)) = self.t252 {
            if (now.diff(since) as u32) < T252_ACK_WAITING_TIMER {
                return Ok(());
            }
            // Clause 22.3.3.2.3: repeat the request with a segment that has been sent already
            tracing::debug!("LLC: no acknowledgement of TL-SDU {} from {} within T.252", self.vs, to.addr);
            self.t252 = None;
            self.mark_bad(&[index])?;
        }

        let Some(sdu) = self.current.as_mut() else {
            return Ok(());
        };
        let Some(index) = sdu.next_segment() else {
            // Everything is sent and nothing reported missing, but no request is running: the MS has
            // acknowledged what it had when the last segment was still on its way. Ask again.
            self.t252 = Some((now, sdu.segments.len() - 1));
            return Ok(());
        };

        let segment = &mut sdu.segments[index];
        let again = segment.retransmissions > 0 || sdu.retransmissions > 0;
        segment.state = TxSegmentState::Sent;
        let mut bits = segment.bits.clone();
        let ack_requested = sdu.next_segment().is_none();
        let header = AlData {
            is_final: index + 1 == sdu.segments.len(),
            ack_requested,
            ns: self.vs,
            ss: index as u8,
        };
        tracing::debug!(
            "-> {} to {} segment {} bits{}",
            header,
            to.addr,
            bits.get_len(),
            if again { ", again" } else { "" }
        );
        let mut pdu = BitBuffer::new_autoexpand(PDU_MAX_BITS);
        header.to_bitbuf(&mut pdu);
        let len = bits.get_len();
        pdu.copy_bits(&mut bits, len);
        pdu.seek(0);
        let receipt = TxReporter::new_unacked();
        self.in_mac.push_back(SegmentInMac {
            receipt: receipt.clone(),
            index,
            ack_requested,
        });
        out.push(AlOutput::Pdu {
            to: AlPeer {
                encrypted: sdu.encrypted,
                ..*to
            },
            pdu,
            receipt,
        });
        Ok(())
    }

    /// TMA-REPORT indications for the segments in the MAC
    fn poll_mac(&mut self, now: TdmaTime, ssi: u32, out: &mut Vec<AlOutput>) -> Result<(), FailedTransfer> {
        let mut refused = false;
        while self.in_mac.front().is_some_and(|in_mac| in_mac.receipt.get_state() != TxState::Pending) {
            if let Some(in_mac) = self.in_mac.pop_front() {
                refused |= !self.segment_left_mac(now, ssi, &in_mac, out);
            }
        }
        if refused { self.segments_refused(now, ssi, out) } else { Ok(()) }
    }

    /// Returns false if the MAC did not send the segment.
    fn segment_left_mac(&mut self, now: TdmaTime, ssi: u32, in_mac: &SegmentInMac, out: &mut Vec<AlOutput>) -> bool {
        let state = in_mac.receipt.get_state();
        let (index, ack_requested) = (in_mac.index, in_mac.ack_requested);
        let Some(sdu) = self.current.as_mut() else {
            // Acknowledged completely while its last segment was repeated
            return true;
        };

        if state != TxState::Discarded {
            self.refusals = 0;
            let again = sdu.segments[index].retransmissions > 0 || sdu.retransmissions > 0;
            out.push(AlOutput::Event {
                ssi,
                event: AlEvent::SegmentSent { again },
            });
            if ack_requested {
                self.t252 = Some((now, index));
                if let Some(receipt) = &sdu.receipt
                    && receipt.get_state() == TxState::Pending
                {
                    receipt.mark_transmitted();
                }
            }
            return true;
        }

        // The MS is not on a packet data channel at the moment
        let segment = &mut sdu.segments[index];
        segment.state = if segment.retransmissions > 0 {
            TxSegmentState::Bad
        } else {
            TxSegmentState::Unsent
        };
        false
    }

    /// The MAC has refused one or more segments
    fn segments_refused(&mut self, now: TdmaTime, ssi: u32, out: &mut Vec<AlOutput>) -> Result<(), FailedTransfer> {
        let Some(sdu) = self.current.as_mut() else {
            return Ok(());
        };
        self.refusals += 1;
        self.refused_at = Some(now);
        if self.refusals < MAX_REFUSALS {
            return Ok(());
        }
        self.refusals = 0;
        self.refused_at = None;
        if sdu.retransmissions > 0 || sdu.segments.iter().any(|s| s.state != TxSegmentState::Unsent) {
            return Err(FailedTransfer);
        }
        // The MS has seen nothing of this TL-SDU, so the link itself is still in order
        tracing::info!("LLC: ISSI {} is not on a packet data channel, TL-SDU dropped", ssi);
        report_failure(&sdu.receipt);
        self.current = None;
        out.push(AlOutput::Event {
            ssi,
            event: AlEvent::SduFailed,
        });
        Ok(())
    }

    /// Segments have to be sent again: on their own as long as N.274 allows, then with the whole
    /// TL-SDU as long as N.273 allows (clause 22.3.3.2.6 b)
    fn mark_bad(&mut self, indices: &[usize]) -> Result<(), FailedTransfer> {
        let Some(sdu) = self.current.as_mut() else {
            return Ok(());
        };
        if indices
            .iter()
            .any(|&index| sdu.segments[index].retransmissions >= self.max_segment_retransmissions)
        {
            return self.repeat_sdu();
        }
        for &index in indices {
            sdu.segments[index].retransmissions += 1;
            sdu.segments[index].state = TxSegmentState::Bad;
        }
        Ok(())
    }

    fn repeat_sdu(&mut self) -> Result<(), FailedTransfer> {
        let Some(sdu) = self.current.as_mut() else {
            return Ok(());
        };
        if sdu.retransmissions >= self.max_sdu_retransmissions {
            return Err(FailedTransfer);
        }
        sdu.retransmissions += 1;
        for segment in sdu.segments.iter_mut() {
            segment.state = TxSegmentState::Unsent;
            segment.retransmissions = 0;
        }
        Ok(())
    }

    /// AL-ACK or AL-RNR (clauses 22.3.3.2.3 and 22.3.3.2.5)
    fn rx_ack(&mut self, now: TdmaTime, ssi: u32, ack: &AlAck, out: &mut Vec<AlOutput>) -> Result<(), FailedTransfer> {
        self.poll_mac(now, ssi, out)?;
        self.t271 = if ack.receiver_ready { None } else { Some(now) };

        let blocks: Vec<&AckStatus> = ack.blocks.iter().filter(|b| b.nr == self.vs).map(|b| &b.status).collect();
        let (Some(first), Some(sdu)) = (blocks.first(), self.current.as_mut()) else {
            // About a TL-SDU that is done, or flow control only
            return Ok(());
        };
        match first {
            AckStatus::SduReceived => {
                if sdu.retransmissions == 0 && sdu.segments.iter().any(|s| s.state == TxSegmentState::Unsent) {
                    tracing::debug!("LLC: ISSI {} acknowledges TL-SDU {} before it is sent, ignored", ssi, self.vs);
                    return Ok(());
                }
                report_success(&sdu.receipt);
                out.push(AlOutput::Event {
                    ssi,
                    event: AlEvent::SduConfirmed {
                        octets: sdu.octets,
                        timeslots: now.diff(sdu.started) as u32,
                    },
                });
                self.current = None;
                self.t252 = None;
                self.vs = (self.vs + 1) % NUM_NS;
                Ok(())
            }
            AckStatus::RepeatSdu => {
                self.t252 = None;
                self.repeat_sdu()
            }
            AckStatus::Segments { .. } => {
                self.t252 = None;
                self.rx_segment_status(&blocks)
            }
        }
    }

    /// Selective acknowledgement of the current TL-SDU in one or more blocks (table 21.13)
    fn rx_segment_status(&mut self, blocks: &[&AckStatus]) -> Result<(), FailedTransfer> {
        let Some(sdu) = self.current.as_mut() else {
            return Ok(());
        };
        let count = sdu.segments.len();
        let mut received = vec![None; count];
        // First segment the blocks so far say nothing about
        let mut next = 0;
        for block in blocks {
            let AckStatus::Segments { sr, bitmap } = block else {
                break;
            };
            // Everything between the blocks, and before the first one, has arrived
            let missing = if *sr == SR_REST_RECEIVED { count } else { *sr as usize };
            for status in received.iter_mut().take(missing.min(count)).skip(next) {
                *status = Some(true);
            }
            for (index, ok) in std::iter::once(false).chain(bitmap.iter().copied()).enumerate() {
                if let Some(status) = received.get_mut(missing + index) {
                    *status = Some(ok);
                }
            }
            next = missing + 1 + bitmap.len();
        }

        // What is in the MAC right now is newer than this report
        let in_mac: Vec<usize> = self.in_mac.iter().map(|s| s.index).collect();
        let mut bad = Vec::new();
        for (index, status) in received.into_iter().enumerate() {
            let segment = &mut sdu.segments[index];
            match status {
                Some(true) => segment.state = TxSegmentState::Received,
                Some(false) if segment.state == TxSegmentState::Sent && !in_mac.contains(&index) => bad.push(index),
                _ => {}
            }
        }
        self.mark_bad(&bad)
    }
}

impl TxSdu {
    fn new(now: TdmaTime, sdu: QueuedSdu) -> Self {
        let mut bits = sdu.bits;
        let octets = (bits.get_len() - FCS_BITS).div_ceil(8);
        let mut segments = Vec::with_capacity(bits.get_len().div_ceil(SEGMENT_BITS));
        while bits.get_len_remaining() > 0 {
            let len = bits.get_len_remaining().min(SEGMENT_BITS);
            let mut part = BitBuffer::new(len);
            part.copy_bits(&mut bits, len);
            part.seek(0);
            segments.push(TxSegment {
                bits: part,
                state: TxSegmentState::Unsent,
                retransmissions: 0,
            });
        }
        TxSdu {
            segments,
            encrypted: sdu.encrypted,
            receipt: sdu.receipt,
            octets,
            retransmissions: 0,
            started: now,
        }
    }

    /// Oldest segment to be repeated, otherwise the next new one
    fn next_segment(&self) -> Option<usize> {
        let find = |state| self.segments.iter().position(|s| s.state == state);
        find(TxSegmentState::Bad).or_else(|| find(TxSegmentState::Unsent))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ISSI: u32 = 2320972;
    /// AL-SETUP of an MTP6650 in the field: acknowledged, link 1, 2 048 octets, one timeslot, window
    /// 3, N.273 = 0, N.274 = 3, "service definition"
    const SETUP: &str = "100010011000111110000011001";
    const SETUP_SUCCESS: &str = "100010011000111110000011000";

    fn peer(ssi: u32) -> AlPeer {
        AlPeer {
            addr: TetraAddress::issi(ssi),
            carrier_num: 1521,
            ts: 4,
            encrypted: false,
        }
    }

    /// One side of the link with its MAC queue
    #[derive(Default)]
    struct Side {
        links: AdvancedLinks,
        registered: bool,
        width: u8,
        now: TdmaTime,
        mac: VecDeque<(AlPeer, BitBuffer, TxReporter)>,
        delivered: Vec<(u32, String)>,
        receiving: usize,
        events: Vec<AlEvent>,
    }

    impl Side {
        /// The station with the link of the radio in data transfer state
        fn connected() -> Side {
            Side::connected_with(SETUP)
        }

        fn connected_with(setup: &str) -> Side {
            let mut side = Side::default();
            side.rx(setup);
            side.tick();
            assert_eq!(side.sent(), Some(setup[..setup.len() - 3].to_owned() + "000"));
            side.tick();
            assert_eq!(side.events, [AlEvent::LinkUp]);
            side.events.clear();
            side
        }

        fn collect(&mut self) {
            for output in self.links.take_output() {
                match output {
                    AlOutput::Pdu { to, pdu, receipt } => self.mac.push_back((to, pdu, receipt)),
                    AlOutput::Data { from, sdu, .. } => self.delivered.push((from.addr.ssi, sdu.to_bitstr())),
                    AlOutput::Receiving { .. } => self.receiving += 1,
                    AlOutput::Event { event, .. } => self.events.push(event),
                }
            }
        }

        fn rx(&mut self, bits: &str) {
            self.links.rx_pdu(self.now, peer(ISSI), BitBuffer::from_bitstr(bits), true);
            self.collect();
        }

        fn tick(&mut self) {
            self.ticks(1);
        }

        fn ticks(&mut self, timeslots: u32) {
            for _ in 0..timeslots {
                self.now = self.now.add_timeslots(1);
                self.links.tick(self.now, |_| self.registered, |_| self.width);
                self.collect();
            }
        }

        /// The next PDU in the MAC goes out
        fn sent(&mut self) -> Option<String> {
            let (_, pdu, receipt) = self.mac.pop_front()?;
            receipt.mark_transmitted();
            Some(pdu.to_bitstr())
        }

        fn refuse(&mut self) {
            self.mac.pop_front().expect("a PDU in the MAC").2.mark_discarded();
        }

        fn send(&mut self, bits: &str) -> TxReporter {
            let receipt = TxReporter::new();
            self.links.send(
                TetraAddress::issi(ISSI),
                &BitBuffer::from_bitstr(bits),
                false,
                Some(receipt.clone()),
            );
            self.collect();
            receipt
        }

        /// Sends all segments the link has to offer, one per frame; returns N(S), S(S), FINAL, AR
        fn send_segments(&mut self) -> Vec<(u8, u8, bool, bool)> {
            let mut segments = Vec::new();
            self.tick();
            while let Some(pdu) = self.sent() {
                let header = AlData::from_bitbuf(&mut BitBuffer::from_bitstr(&pdu)).expect("AL-DATA or AL-FINAL");
                segments.push((header.ns, header.ss, header.is_final, header.ack_requested));
                self.ticks(4);
            }
            segments
        }
    }

    fn data(ns: u8, ss: u8, is_final: bool, ack_requested: bool, segment: &str) -> String {
        let mut buf = BitBuffer::new_autoexpand(64);
        AlData {
            is_final,
            ack_requested,
            ns,
            ss,
        }
        .to_bitbuf(&mut buf);
        buf.to_bitstr() + segment
    }

    fn with_fcs(sdu: &str) -> String {
        let buf = BitBuffer::from_bitstr(sdu);
        format!("{}{:032b}", sdu, fcs::compute_fcs(&buf, 0, sdu.len()))
    }

    /// The segments of a TL-SDU as the MS would send them, `len` bits each
    fn segments(ns: u8, sdu: &str, len: usize) -> Vec<String> {
        let sdu = with_fcs(sdu);
        let count = sdu.len().div_ceil(len);
        (0..count)
            .map(|i| {
                let last = i + 1 == count;
                data(ns, i as u8, last, last, &sdu[i * len..((i + 1) * len).min(sdu.len())])
            })
            .collect()
    }

    fn pattern(len: usize, seed: u32) -> String {
        let mut x = seed.wrapping_mul(2654435761) | 1;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                if x & 1 == 1 { '1' } else { '0' }
            })
            .collect()
    }

    fn setup(change: impl FnOnce(&mut AlSetup)) -> String {
        let mut setup = AlSetup::from_bitbuf(&mut BitBuffer::from_bitstr(SETUP)).unwrap();
        change(&mut setup);
        let mut buf = BitBuffer::new_autoexpand(40);
        setup.to_bitbuf(&mut buf);
        buf.to_bitstr()
    }

    const DISC_NOT_SUPPORTED: &str = "1111100011";

    #[test]
    fn set_up_is_accepted_with_the_same_parameters() {
        let mut station = Side::default();
        station.rx(SETUP);
        station.tick();
        assert_eq!(station.mac.len(), 1);

        // Not connected before the answer is on the air: data can only be about an older link
        station.rx(&segments(0, "1010", 40)[0]);
        station.ticks(20);
        assert!(station.delivered.is_empty() && station.events.is_empty());

        assert_eq!(station.sent().unwrap(), SETUP_SUCCESS);
        // No tick in between: the first segment may be as quick as that
        station.rx(&segments(0, "1010", 40)[0]);
        assert_eq!(station.delivered, [(ISSI, "1010".to_owned())]);
        assert_eq!(station.events[0], AlEvent::LinkUp);
    }

    #[test]
    fn repeated_set_up_gets_one_answer_while_it_waits_and_a_new_one_afterwards() {
        let mut station = Side::default();
        station.rx(SETUP);
        station.ticks(16);
        station.rx(SETUP);
        station.tick();
        assert_eq!(station.sent().unwrap(), SETUP_SUCCESS);
        assert_eq!(station.sent(), None);

        // The MS has missed it
        station.ticks(16);
        station.rx(SETUP);
        station.tick();
        assert_eq!(station.sent().unwrap(), SETUP_SUCCESS);
    }

    #[test]
    fn set_up_the_mac_does_not_transmit_leaves_no_link() {
        let mut station = Side::default();
        station.rx(SETUP);
        station.refuse();
        station.tick();
        assert!(station.links.links.is_empty());
        assert_eq!(station.events, [AlEvent::LinkDown]);
    }

    #[test]
    fn unspecified_and_single_timeslot_proposals_are_accepted_as_they_are() {
        for proposal in [
            setup(|s| {
                s.timeslots = Some(3);
                s.throughput = AL_THROUGHPUT_UNSPECIFIED;
            }),
            setup(|s| s.throughput = AL_THROUGHPUT_UNSPECIFIED),
            setup(|s| s.timeslots = Some(0)),
            setup(|s| s.max_tl_sdu_len = 7),
            setup(|s| s.report = AlSetupReport::Reset),
            setup(|s| s.report = AlSetupReport::ServiceChange),
        ] {
            Side::connected_with(&proposal);
        }
    }

    #[test]
    fn more_than_one_timeslot_or_an_extended_link_is_changed() {
        let changed = setup(|s| s.report = AlSetupReport::ServiceChange);
        for (proposal, success) in [
            (setup(|s| s.timeslots = Some(1)), SETUP_SUCCESS.to_owned()),
            (
                setup(|s| {
                    s.timeslots = Some(0);
                    s.timeslots_dl = Some(2);
                }),
                SETUP_SUCCESS.to_owned(),
            ),
            (
                setup(|s| s.window = AlWindow::AugmentedExtended { size: 9, reserved: 0 }),
                SETUP_SUCCESS.to_owned(),
            ),
        ] {
            let mut station = Side::default();
            station.rx(&proposal);
            station.tick();
            assert_eq!(station.sent().unwrap(), changed, "proposal {}", proposal);
            station.ticks(6);
            assert!(station.events.is_empty());
            // The MS agrees: the link is up without another PDU
            station.rx(&success);
            assert_eq!(station.events, [AlEvent::LinkUp]);
            station.ticks(40);
            assert_eq!(station.sent(), None);
        }
    }

    #[test]
    fn as_many_timeslots_as_the_station_offers_are_accepted() {
        // The field in the PDU holds one less than the number
        for (offered, asked, answered) in [(2, 1, Some(1)), (3, 1, Some(1)), (2, 3, Some(1)), (3, 3, Some(2)), (1, 3, None)] {
            let mut station = Side::default();
            station.links.offer_timeslots(offered);
            station.rx(&setup(|s| s.timeslots = Some(asked)));
            station.tick();
            let expected = setup(|s| {
                s.timeslots = answered;
                s.report = if answered == Some(asked) { AlSetupReport::Success } else { AlSetupReport::ServiceChange };
            });
            assert_eq!(station.sent().unwrap(), expected, "{asked} of {offered}");
        }
    }

    #[test]
    fn a_wide_channel_gets_a_segment_for_each_of_its_timeslots() {
        for width in [0, 1, 2, 3] {
            let mut station = Side::connected();
            station.width = width;
            station.send(&"10".repeat(500));
            station.ticks(8);
            assert_eq!(station.mac.len(), width.max(1) as usize);
            // One goes out, the next one follows
            assert!(station.sent().unwrap().starts_with("1001"));
            station.tick();
            assert_eq!(station.mac.len(), width.max(1) as usize);
        }
    }

    #[test]
    fn negotiation_ends_when_the_ms_insists() {
        let mut station = Side::default();
        station.rx(&setup(|s| s.timeslots = Some(2)));
        let insist = setup(|s| {
            s.timeslots = Some(2);
            s.report = AlSetupReport::ServiceChange;
        });
        let mut answers = Vec::new();
        for _ in 0..6 {
            station.tick();
            answers.extend(station.sent());
            station.ticks(4);
            if answers.last().is_some_and(|a| a == DISC_NOT_SUPPORTED) {
                break;
            }
            station.rx(&insist);
        }
        let changes = 1 + N262_AL_MAX_CONNECTION_SETUP_RETRIES as usize;
        assert_eq!(answers.len(), changes + 1, "{:?}", answers);
        assert_eq!(answers.last().unwrap(), DISC_NOT_SUPPORTED);
        assert!(station.links.links.is_empty());
    }

    #[test]
    fn our_set_up_is_repeated_and_given_up() {
        let mut station = Side::default();
        station.rx(&setup(|s| s.timeslots = Some(2)));
        let mut sent = 0;
        for _ in 0..200 {
            station.tick();
            sent += station.sent().is_some() as u32;
        }
        assert_eq!(sent, 1 + N262_AL_MAX_CONNECTION_SETUP_RETRIES);
        assert_eq!(station.events, [AlEvent::LinkDown]);
    }

    #[test]
    fn unsupported_services_are_refused() {
        // Unacknowledged service: the AL-DISC says so too
        let mut station = Side::connected();
        let unacknowledged = setup(|s| {
            s.acknowledged = false;
            s.ns = Some(0);
        });
        station.rx(&unacknowledged);
        assert_eq!(station.sent().unwrap(), "1111000011");
        // The acknowledged link is another one and stays
        assert_eq!(station.links.links.len(), 1);

        // Packet data switched off
        station.links.rx_pdu(station.now, peer(ISSI), BitBuffer::from_bitstr(SETUP), false);
        station.collect();
        assert_eq!(station.sent().unwrap(), DISC_NOT_SUPPORTED);
        assert!(station.links.links.is_empty());
    }

    #[test]
    fn success_out_of_the_blue_starts_a_normal_set_up() {
        let mut station = Side::default();
        station.rx(SETUP_SUCCESS);
        assert_eq!(station.sent().unwrap(), SETUP);
        station.tick();
        station.rx(SETUP_SUCCESS);
        assert_eq!(station.events, [AlEvent::LinkUp]);
        // Once more in data transfer state: nothing
        station.rx(SETUP_SUCCESS);
        station.ticks(40);
        assert_eq!(station.sent(), None);
    }

    #[test]
    fn set_up_in_data_transfer_state_empties_the_buffers_and_restarts_the_numbering() {
        let mut station = Side::connected();
        station.rx(&segments(0, "1100", 40)[0]);
        let receipt = station.send(&pattern(1000, 1));
        station.tick();
        // Half of TL-SDU 1 is there
        station.rx(&segments(1, &pattern(60, 1), 40)[0]);

        station.rx(SETUP);
        assert_eq!(receipt.get_state(), TxState::Discarded);
        while let Some(pdu) = station.sent() {
            if pdu == SETUP_SUCCESS {
                break;
            }
        }
        station.tick();
        assert_eq!(station.sent(), None);
        for pdu in segments(0, "0011", 20) {
            station.rx(&pdu);
        }
        assert_eq!(station.delivered.last().unwrap().1, "0011");
        station.tick();
        assert_eq!(station.sent().unwrap(), "10111000000000");
        let receipt = station.send("1111");
        assert_eq!(station.send_segments(), vec![(0, 0, true, true)]);
        assert_eq!(receipt.get_state(), TxState::Transmitted);
    }

    #[test]
    fn received_segments_are_reassembled_and_acknowledged_on_request() {
        let mut station = Side::connected();
        let sdu = pattern(500, 7);
        let pdus = segments(0, &sdu, 200);
        assert_eq!(pdus.len(), 3);
        for pdu in &pdus[..2] {
            station.rx(pdu);
            station.ticks(4);
        }
        // No request, no acknowledgement
        assert_eq!(station.sent(), None);
        assert!(station.delivered.is_empty());
        station.rx(&pdus[2]);
        assert_eq!(station.delivered, [(ISSI, sdu)]);
        assert_eq!(station.receiving, 3);
        station.tick();
        assert_eq!(station.sent().unwrap(), "10111".to_owned() + "000" + "000000");
        station.ticks(40);
        assert_eq!(station.sent(), None);
        assert_eq!(station.events.last(), Some(&AlEvent::SduReceived { octets: 63 }));
    }

    #[test]
    fn missing_segments_are_reported() {
        let mut station = Side::connected();
        let sdu = pattern(300, 3);
        let pdus = segments(0, &sdu, 50);
        assert_eq!(pdus.len(), 7);
        let ask = |pdu: &str| pdu[..5].to_owned() + "1" + &pdu[6..];

        // No gap, the last segment not seen: the one after the highest received
        station.rx(&pdus[0]);
        station.rx(&ask(&pdus[1]));
        station.tick();
        assert_eq!(station.sent().unwrap(), ["1011", "1", "000", "000001", "00000010"].concat());
        station.tick();

        // Gaps: from the first missing one up to the highest received, 3 and 5 missing
        station.rx(&pdus[2]);
        station.rx(&pdus[4]);
        station.rx(&pdus[6]);
        station.tick();
        assert_eq!(station.sent().unwrap(), ["1011", "1", "000", "000100", "00000011", "101"].concat());
        station.tick();

        station.rx(&pdus[3]);
        station.rx(&ask(&pdus[5]));
        assert_eq!(station.delivered, [(ISSI, sdu)]);
        station.tick();
        assert_eq!(station.sent().unwrap(), ["1011", "1", "000", "000000"].concat());
    }

    #[test]
    fn long_gaps_do_not_overflow_the_acknowledgement() {
        // The largest TL-SDU in the smallest segments of 256, only the first and the last missing
        let mut station = Side::connected_with(&setup(|s| s.max_tl_sdu_len = 7));
        let len = 4096 * 8 - FCS_BITS;
        let pdus = segments(0, &pattern(len, 5), 128);
        assert_eq!(pdus.len(), 256);
        for pdu in &pdus[1..255] {
            station.rx(pdu);
        }
        station.rx(&(pdus[254][..5].to_owned() + "1" + &pdus[254][6..]));
        station.tick();
        let ack = station.sent().unwrap();
        assert_eq!(ack, ["1011", "1", "000", "111110", "00000000", &"1".repeat(61)].concat());
        station.tick();
        station.rx(&pdus[0]);
        station.rx(&pdus[255]);
        assert_eq!(station.delivered[0].1.len(), len);
    }

    #[test]
    fn wrong_fcs_asks_for_the_whole_sdu_and_takes_it_again() {
        let mut station = Side::connected();
        let sdu = pattern(80, 9);
        let pdus = segments(0, &sdu, 60);
        let flipped = pdus[0][..20].to_owned() + if &pdus[0][20..21] == "1" { "0" } else { "1" } + &pdus[0][21..];
        station.rx(&flipped);
        station.rx(&pdus[1]);
        assert!(station.delivered.is_empty());
        assert!(station.events.contains(&AlEvent::FcsError));
        station.tick();
        assert_eq!(station.sent().unwrap(), ["1011", "1", "000", "111111"].concat());
        station.tick();
        for pdu in &pdus {
            station.rx(pdu);
        }
        assert_eq!(station.delivered, [(ISSI, sdu)]);
        station.tick();
        assert_eq!(station.sent().unwrap(), ["1011", "1", "000", "000000"].concat());
    }

    #[test]
    fn contradicting_and_oversized_segments_are_not_put_together() {
        let mut station = Side::connected_with(&setup(|s| s.max_tl_sdu_len = 0));
        // 32 octets including the FCS are allowed
        let sdu = pattern(256 - FCS_BITS, 2);
        for pdu in segments(0, &sdu, 100) {
            station.rx(&pdu);
        }
        assert_eq!(station.delivered.len(), 1);
        for pdu in segments(1, &pattern(257 - FCS_BITS, 2), 100) {
            station.rx(&pdu);
        }
        assert_eq!(station.delivered.len(), 1);

        // A segment behind the last one, a last one before others, a second last one
        let repeat = ["1011", "1", "000", "111111"].concat();
        for (first, second) in [
            (data(0, 1, true, false, "10"), data(0, 2, false, true, "10")),
            (data(0, 2, false, false, "10"), data(0, 1, true, true, "10")),
            (data(0, 2, true, false, "10"), data(0, 1, true, true, "10")),
        ] {
            let mut station = Side::connected();
            station.rx(&first);
            station.rx(&second);
            station.tick();
            assert_eq!(station.sent().unwrap(), repeat);
        }
    }

    #[test]
    fn sdus_are_delivered_in_order_and_older_ones_are_acknowledged_with_the_newest() {
        let mut station = Side::connected();
        let without_request = |pdu: &str| pdu[..5].to_owned() + "0" + &pdu[6..];
        let first = segments(0, "0001", 20);
        assert_eq!(first.len(), 2);
        // TL-SDU 0 lacks its last segment, 1 is complete, 2 asks
        station.rx(&first[0]);
        station.rx(&without_request(&segments(1, "0010", 40)[0]));
        station.rx(&segments(2, "0100", 40)[0]);
        assert!(station.delivered.is_empty());
        station.tick();
        assert_eq!(
            station.sent().unwrap(),
            ["1011", "1", "000", "000001", "00000001", "001", "000000", "010", "000000"].concat()
        );
        station.tick();
        station.rx(&first[1]);
        let delivered: Vec<&str> = station.delivered.iter().map(|(_, sdu)| sdu.as_str()).collect();
        assert_eq!(delivered, ["0001", "0010", "0100"]);
        // 1 and 2 have been acknowledged; the request was for 0, more recent ones are added
        station.tick();
        assert_eq!(
            station.sent().unwrap(),
            ["1011", "1", "000", "000000", "001", "000000", "010", "000000"].concat()
        );
    }

    #[test]
    fn sdu_received_twice_is_acknowledged_again_but_not_delivered_again() {
        let mut station = Side::connected();
        for ns in 0..20u8 {
            let pdu = segments(ns % 8, &pattern(30, ns as u32), 200);
            station.rx(&pdu[0]);
            station.tick();
            assert!(station.sent().is_some());
            // The acknowledgement got lost
            station.ticks(36);
            station.rx(&pdu[0]);
            station.tick();
            assert_eq!(station.sent().unwrap(), format!("10111{:03b}000000", ns % 8));
            station.tick();
            assert_eq!(station.delivered.len(), ns as usize + 1);
        }
        // Outside of the window: neither expected nor just delivered (next is 4)
        station.rx(&segments(7, "1111", 200)[0]);
        station.rx(&segments(0, "1111", 200)[0]);
        station.ticks(4);
        assert_eq!(station.sent(), None);
        assert_eq!(station.delivered.len(), 20);
    }

    #[test]
    fn older_acknowledgement_that_was_not_transmitted_is_repeated_with_the_next() {
        let mut station = Side::connected();
        station.rx(&segments(0, "0001", 40)[0]);
        station.tick();
        station.refuse();
        station.rx(&segments(1, "0010", 40)[0]);
        station.tick();
        assert_eq!(station.sent().unwrap(), ["1011", "1", "000", "000000", "001", "000000"].concat());
    }

    #[test]
    fn segments_fit_one_block_and_carry_the_whole_sdu_with_fcs() {
        for len in [1, SEGMENT_BITS - FCS_BITS, SEGMENT_BITS - FCS_BITS + 1, 4700] {
            let mut station = Side::connected();
            let sdu = pattern(len, len as u32);
            let receipt = station.send(&sdu);
            let mut whole = String::new();
            let mut expected_ss = 0;
            loop {
                station.tick();
                // One segment at a time in the MAC
                assert_eq!(station.mac.len(), 1);
                station.ticks(3);
                assert_eq!(station.mac.len(), 1);
                let pdu = station.sent().unwrap();
                assert!(pdu.len() <= PDU_MAX_BITS);
                let header = AlData::from_bitbuf(&mut BitBuffer::from_bitstr(&pdu)).unwrap();
                assert_eq!((header.ns, header.ss), (0, expected_ss));
                assert_eq!(header.is_final, header.ack_requested);
                expected_ss += 1;
                whole += &pdu[AlData::HEADER_LEN..];
                if header.is_final {
                    break;
                }
                assert_eq!(pdu.len(), PDU_MAX_BITS);
                assert_eq!(receipt.get_state(), TxState::Pending);
            }
            assert_eq!(whole, with_fcs(&sdu));
            station.tick();
            assert_eq!(receipt.get_state(), TxState::Transmitted);
            station.rx("10111000000000");
            assert!(receipt.is_acknowledged());
        }
    }

    #[test]
    fn numbering_continues_from_sdu_to_sdu() {
        let mut station = Side::connected();
        let receipts: Vec<TxReporter> = (0..8).map(|_| station.send("1010")).collect();
        // The ninth is one too many as long as none is in transfer
        assert_eq!(station.send("1010").get_state(), TxState::Discarded);
        for (i, receipt) in receipts.iter().enumerate() {
            assert_eq!(station.send_segments(), vec![(i as u8, 0, true, true)]);
            assert_eq!(receipt.get_state(), TxState::Transmitted);
            // An older one again does not count
            if i > 0 {
                station.rx(&format!("10111{:03b}000000", i - 1));
                assert_eq!(receipt.get_state(), TxState::Transmitted);
            }
            station.rx(&format!("10111{:03b}000000", i));
            assert!(receipt.is_acknowledged());
        }
        station.send("1010");
        assert_eq!(station.send_segments(), vec![(0, 0, true, true)]);
    }

    #[test]
    fn missing_segments_are_sent_again_oldest_first() {
        let mut station = Side::connected();
        let receipt = station.send(&pattern(6 * SEGMENT_BITS - FCS_BITS, 1));
        let all = station.send_segments();
        assert_eq!(all.len(), 6);
        assert_eq!(all[5], (0, 5, true, true));
        // 1 and 3 are missing, 5 is there
        station.rx(&["1011", "1", "000", "000101", "00000001", "1011"].concat());
        assert_eq!(station.send_segments(), vec![(0, 1, false, false), (0, 3, false, true)]);
        // 3 still missing
        station.rx(&["1011", "1", "000", "000011", "00000011", "11"].concat());
        assert_eq!(station.send_segments(), vec![(0, 3, false, true)]);
        assert_eq!(receipt.get_state(), TxState::Transmitted);
        station.rx("10111000000000");
        assert!(receipt.is_acknowledged());
        let again = station
            .events
            .iter()
            .filter(|e| **e == AlEvent::SegmentSent { again: true })
            .count();
        assert_eq!(again, 3);
        assert!(matches!(station.events.last(), Some(AlEvent::SduConfirmed { octets: 143, .. })));
    }

    #[test]
    fn two_blocks_for_one_sdu_leave_the_segments_between_them_received() {
        // Clause 21.2.3.1, example b: 60 segments, only 0 and 58 are missing
        let mut station = Side::connected();
        station.send(&pattern(60 * SEGMENT_BITS - FCS_BITS, 1));
        assert_eq!(station.send_segments().len(), 60);
        station.rx(&["1011", "1", "000", "000001", "00000000", "000", "000001", "00111010"].concat());
        assert_eq!(station.send_segments(), vec![(0, 0, false, false), (0, 58, false, true)]);
        // Then only 0, "rest of SDU correctly received"
        station.rx(&["1011", "1", "000", "000001", "00000000", "000", "000001", "11111010"].concat());
        assert_eq!(station.send_segments(), vec![(0, 0, false, true)]);
    }

    #[test]
    fn unanswered_request_is_repeated_with_the_last_segment_and_then_the_link_is_reset() {
        let mut station = Side::connected();
        let receipt = station.send(&pattern(300, 1));
        assert_eq!(station.send_segments(), vec![(0, 0, false, false), (0, 1, true, true)]);
        // N.274 = 3, T.252 = 9 frames
        for _ in 0..3 {
            station.ticks(T252_ACK_WAITING_TIMER - 6);
            assert_eq!(station.sent(), None);
            assert_eq!(station.send_segments().len(), 0);
            station.ticks(6);
            assert_eq!(station.send_segments(), vec![(0, 1, true, true)]);
            assert_eq!(receipt.get_state(), TxState::Transmitted);
        }
        // N.273 = 0
        station.ticks(T252_ACK_WAITING_TIMER);
        assert_eq!(receipt.get_state(), TxState::Lost);
        assert_eq!(station.sent().unwrap(), setup(|s| s.report = AlSetupReport::Reset));
        station.tick();
        station.rx(SETUP_SUCCESS);
        assert_eq!(station.events.last(), Some(&AlEvent::LinkUp));
        station.send("1");
        assert_eq!(station.send_segments(), vec![(0, 0, true, true)]);
    }

    #[test]
    fn whole_sdu_is_sent_again_as_often_as_agreed() {
        let mut station = Side::connected_with(&setup(|s| s.max_sdu_retransmissions = 2));
        let receipt = station.send(&pattern(300, 1));
        let repeat = "10111000111111";
        for _ in 0..3 {
            assert_eq!(station.send_segments(), vec![(0, 0, false, false), (0, 1, true, true)]);
            assert_eq!(receipt.get_state(), TxState::Transmitted);
            station.rx(repeat);
        }
        assert_eq!(receipt.get_state(), TxState::Lost);
        assert_eq!(station.sent().unwrap()[24..], *"011");
    }

    #[test]
    fn receiver_not_ready_holds_back_new_sdus_only() {
        let mut station = Side::connected();
        let first = station.send(&pattern(300, 1));
        let second = station.send("11");
        station.send_segments();
        // Not ready, segment 0 missing: the one in transfer goes on
        station.rx(&["1011", "0", "000", "000010", "00000000", "1"].concat());
        assert_eq!(station.send_segments(), vec![(0, 0, false, true)]);
        station.rx("10110000000000");
        assert!(first.is_acknowledged());
        station.ticks(T271_RECEIVER_NOT_READY_FOR_TX_TIMER - 1);
        assert_eq!(station.sent(), None);
        // T.271 is over
        assert_eq!(station.send_segments(), vec![(1, 0, true, true)]);
        station.rx("10110001000000");
        assert!(second.is_acknowledged());
        station.send("11");
        station.tick();
        assert_eq!(station.sent(), None);
        // Ready again, about the last one
        station.rx("10111001000000");
        assert_eq!(station.send_segments(), vec![(2, 0, true, true)]);
    }

    #[test]
    fn sdu_that_cannot_be_transmitted_is_dropped_and_the_link_stays() {
        let mut station = Side::connected();
        let receipt = station.send(&pattern(300, 1));
        for _ in 0..MAX_REFUSALS {
            station.ticks(T252_ACK_WAITING_TIMER + 1);
            station.refuse();
        }
        station.tick();
        assert_eq!(receipt.get_state(), TxState::Discarded);
        assert_eq!(station.links.links.len(), 1);
        station.ticks(T252_ACK_WAITING_TIMER * 2);
        assert_eq!(station.sent(), None);
        // The same number is used for the next one, the MS has never seen it
        station.send("1");
        assert_eq!(station.send_segments(), vec![(0, 0, true, true)]);
        station.rx("10111000000000");

        // Half of it is with the MS: the link has to be reset, and without an answer it is gone
        let receipt = station.send(&pattern(300, 1));
        station.tick();
        station.sent();
        for _ in 0..200 {
            station.tick();
            if !station.mac.is_empty() {
                station.refuse();
            }
        }
        assert_eq!(receipt.get_state(), TxState::Discarded);
        assert!(station.links.links.is_empty());
    }

    #[test]
    fn cancelling_drops_what_waits_and_gives_up_a_link_in_the_middle_of_a_transfer() {
        let mut station = Side::connected();
        station.links.cancel(ISSI);
        let waiting = [station.send("1"), station.send("0")];
        station.links.cancel(ISSI);
        assert!(waiting.iter().all(TxReporter::is_discarded));
        station.ticks(8);
        assert_eq!(station.sent(), None);
        assert_eq!(station.links.links.len(), 1);

        let halfway = station.send(&pattern(300, 1));
        let waiting = station.send("1");
        station.tick();
        station.sent();
        station.links.cancel(ISSI);
        assert!(halfway.is_discarded() && waiting.is_discarded());
        assert!(station.links.links.is_empty());
        station.ticks(8);
        assert_eq!(station.sent(), None);
        // The MS comes back and is told to start again
        station.rx(&segments(0, "1010", 40)[0]);
        assert_eq!(station.sent().unwrap(), "1111100001");
    }

    #[test]
    fn disconnection_and_reconnection_are_answered_with_and_without_a_link() {
        for connected in [true, false] {
            let mut station = if connected { Side::connected() } else { Side::default() };
            station.rx("1111100001");
            assert_eq!(station.sent().unwrap(), "1111100000");
            assert_eq!(station.sent(), None);
            assert!(station.links.links.is_empty());

            let mut station = if connected { Side::connected() } else { Side::default() };
            station.rx("110010000");
            assert_eq!(station.sent().unwrap(), "110010001");
            assert!(station.links.links.is_empty());
        }
        // An answer needs no answer
        let mut station = Side::connected();
        station.rx("1111100000");
        assert!(station.links.links.is_empty());
        station.ticks(8);
        assert_eq!(station.sent(), None);
    }

    #[test]
    fn data_on_an_unknown_link_is_answered_with_a_disconnection_once_at_a_time() {
        let mut station = Side::default();
        for pdu in segments(3, &pattern(500, 1), 100) {
            station.rx(&pdu);
        }
        assert_eq!(station.sent().unwrap(), "1111100001");
        assert_eq!(station.sent(), None);
        assert!(station.delivered.is_empty());
        station.tick();
        station.rx(&segments(3, "1", 100)[0]);
        assert_eq!(station.sent().unwrap(), "1111100001");
        // Acknowledgements for a link that does not exist need no answer
        station.tick();
        station.rx("10111000000000");
        assert_eq!(station.sent(), None);
        station.tick();
        assert!(station.links.is_empty());
    }

    #[test]
    fn what_a_link_may_use_is_limited() {
        // Refused: without a link, longer than N.271
        let mut station = Side::default();
        assert_eq!(station.send("1").get_state(), TxState::Discarded);
        let mut station = Side::connected_with(&setup(|s| s.max_tl_sdu_len = 0));
        assert_eq!(station.send(&pattern(257 - FCS_BITS, 1)).get_state(), TxState::Discarded);
        assert_eq!(station.send(&pattern(256 - FCS_BITS, 1)).get_state(), TxState::Pending);

        // The link unused for longest goes first
        let mut station = Side::default();
        for ssi in 1..=MAX_LINKS as u32 + 1 {
            station.links.rx_pdu(station.now, peer(ssi), BitBuffer::from_bitstr(SETUP), true);
            station.tick();
            station.sent();
        }
        assert_eq!(station.links.links.len(), MAX_LINKS);
        assert!(!station.links.links.contains_key(&1));

        station.ticks(IDLE_TIMEOUT + 1);
        assert!(station.links.is_empty());
    }

    #[test]
    fn link_ends_with_the_registration() {
        // Not registered (after a restart of the station) is no reason to refuse it
        let mut station = Side::connected();
        station.ticks(8);
        assert_eq!(station.links.links.len(), 1);
        station.registered = true;
        station.ticks(8);
        assert_eq!(station.links.links.len(), 1);
        let receipt = station.send("1");
        station.registered = false;
        station.tick();
        assert!(station.links.links.is_empty());
        assert_eq!(receipt.get_state(), TxState::Discarded);
        assert!(station.events.contains(&AlEvent::LinkDown));
    }

    #[test]
    fn garbage_is_survived() {
        let mut station = Side::connected();
        for (i, len) in (1..300).cycle().take(20_000).enumerate() {
            let head = ["1000", "1001", "1010", "1011", "1100", "1111"][i % 6];
            station.rx(&(head.to_owned() + &pattern(len, i as u32)));
            station.tick();
            while station.sent().is_some() {}
        }
    }

    /// Loses, and sometimes damages, PDUs on the way between two sides
    struct Channel {
        x: u32,
        lost: u32,
        damaged: u32,
    }

    impl Channel {
        fn chance(&mut self, of_1000: u32) -> bool {
            self.x ^= self.x << 13;
            self.x ^= self.x >> 17;
            self.x ^= self.x << 5;
            self.x % 1000 < of_1000
        }

        /// One frame: each side transmits at most one PDU. `ssi` is how `to` knows `from`.
        fn carry(&mut self, from: &mut Side, to: &mut Side, ssi: u32) {
            let Some(bits) = from.sent() else {
                return;
            };
            if self.chance(self.lost) {
                return;
            }
            let mut bits = bits.into_bytes();
            // Damage behind the header, where only the FCS can tell
            if bits.starts_with(b"1001") && bits.len() > AlData::HEADER_LEN && self.chance(self.damaged) {
                let at = AlData::HEADER_LEN + self.x as usize % (bits.len() - AlData::HEADER_LEN);
                bits[at] ^= 1;
            }
            let pdu = BitBuffer::from_bitstr(std::str::from_utf8(&bits).unwrap());
            to.links.rx_pdu(to.now, peer(ssi), pdu, true);
            to.collect();
        }
    }

    /// Both directions at once over a bad channel, with this code on both sides
    fn transfer(seed: u32, lost: u32, damaged: u32) {
        let (mut ms, mut station) = (Side::default(), Side::default());
        // Good until the link is up: a repeated AL-SETUP empties the buffers, as it should
        let mut channel = Channel {
            x: seed.wrapping_mul(2654435761) | 1,
            lost: 0,
            damaged: 0,
        };
        // As many retransmissions as can be agreed, so that no transfer is given up
        let proposal = AlSetup::from_bitbuf(&mut BitBuffer::from_bitstr(&setup(|s| {
            s.max_sdu_retransmissions = 7;
            s.max_segment_retransmissions = 15;
        })))
        .unwrap();
        ms.links.start_set_up(ms.now, peer(ISSI), proposal, 0);
        ms.collect();
        while [&ms, &station].iter().any(|side| side.events.last() != Some(&AlEvent::LinkUp)) {
            channel.carry(&mut ms, &mut station, ISSI);
            channel.carry(&mut station, &mut ms, ISSI);
            ms.ticks(4);
            station.ticks(4);
        }
        (channel.lost, channel.damaged) = (lost, damaged);

        let sdus: Vec<String> = (0..12)
            .map(|i| pattern(20 + (seed as usize * 977 + i * 1311) % 4600, seed + i as u32))
            .collect();
        let mut receipts = [Vec::new(), Vec::new()];
        for frame in 0.. {
            assert!(frame < 12_000, "seed {} lost {}: not finished", seed, lost);
            for (side, receipts) in [&mut ms, &mut station].into_iter().zip(&mut receipts) {
                let open = receipts.iter().filter(|r: &&TxReporter| !r.is_in_final_state()).count();
                if receipts.len() < sdus.len() && open < 3 {
                    receipts.push(side.send(&sdus[receipts.len()]));
                }
                side.ticks(4);
            }
            channel.carry(&mut ms, &mut station, ISSI);
            channel.carry(&mut station, &mut ms, ISSI);
            if receipts
                .iter()
                .all(|r| r.len() == sdus.len() && r.iter().all(TxReporter::is_in_final_state))
            {
                break;
            }
        }
        for (side, receipts) in [&station, &ms].into_iter().zip(&receipts) {
            // As positions in `sdus`, to keep a failure readable
            let delivered: Vec<Option<usize>> = side
                .delivered
                .iter()
                .map(|(_, sdu)| sdus.iter().position(|sent| sent == sdu))
                .collect();
            assert_eq!(
                delivered,
                (0..sdus.len()).map(Some).collect::<Vec<_>>(),
                "seed {} lost {}",
                seed,
                lost
            );
            assert!(receipts.iter().all(TxReporter::is_acknowledged), "seed {} lost {}", seed, lost);
        }
    }

    #[test]
    fn everything_arrives_once_and_in_order_over_a_bad_channel() {
        for seed in 1..=6 {
            transfer(seed, 0, 0);
            transfer(seed, 100, 5);
            transfer(seed, 250, 10);
        }
    }
}
