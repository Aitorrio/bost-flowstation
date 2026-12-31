use std::collections::{HashMap, HashSet, VecDeque};

use crate::{MessageQueue, TetraEntityTrait};
use tetra_config::bluestation::SharedConfig;
use tetra_core::tetra_entities::TetraEntity;
use tetra_core::{BitBuffer, Layer2Service, Sap, SsiType, TdmaTime, TetraAddress, TxReporter, TxState};
use tetra_saps::lcmc::fields::chan_alloc_req::CmceChanAllocReq;
use tetra_saps::tla::{TlaTlDataIndAl, TlaTlDataIndBl, TlaTlReceiveInd, TlaTlUnitdataIndBl};
use tetra_saps::tma::TmaUnitdataReq;
use tetra_saps::{SapMsg, SapMsgInner};

use crate::llc::advanced_link::{AdvancedLinks, AlOutput, AlPeer};
use crate::llc::components::fcs;
use tetra_core::frames;
use tetra_pdus::llc::consts::consts::N252_BL_MAX_TLSDU_RETRANSMITS_ACKED;
use tetra_pdus::llc::consts::timers::{ACK_GRACE_WINDOW, T251_SENDER_RETRY_TIMER};
use tetra_pdus::llc::enums::llc_pdu_type::LlcPduType;
use tetra_pdus::llc::pdus::bl_ack::BlAck;
use tetra_pdus::llc::pdus::bl_adata::BlAdata;
use tetra_pdus::llc::pdus::bl_data::BlData;
use tetra_pdus::llc::pdus::bl_udata::BlUdata;

/// CMCE repeats the D-SETUP of a group call about every 5 s. In timeslots, with a margin: a call whose
/// last one is not older is still going on.
const GROUP_CALL_REPEATED: i32 = 6 * 71;
/// Longer than a message waits for its acknowledgement, in timeslots
const GROUP_CALL_MEMORY: i32 = 60 * 71;

/// Struct that maintains state expected acknowledgement data for a transmitted message.
/// Aka, we still expect an ack for this.
pub struct ExpectedInAck {
    /// Carrier on which the original message was sent
    pub carrier_num: u16,
    /// Timeslot on which the original message was sent
    pub ts: u8,
    /// Address to which the message was sent
    pub addr: TetraAddress,

    /// Expected ack sequence number for the original message
    pub ns: u8,

    pub bl_type: Layer2Service,

    /// Time this message was received from the MLE
    pub t_first: TdmaTime,
    /// Time this message was actually passed down to the Umac. If a previous message on the basic link is already
    /// submitted, the message has to wait until that previous message was sent and acknowledged, or lost.
    pub t_submitted_to_umac: Option<TdmaTime>,
    /// Time the RxReporter signalled the message was fully transmitted. Also set if the Umac discarded the message
    /// This helps attempting to retransmit the message after a brief delay.
    pub t_umac_done: Option<TdmaTime>,
    /// TxReporter struct. Used by Umac to signal Tx time to Llc, so llc can do retransmissions if needed.
    /// Also used by Llc to signal Ack to upper layer (if appliccable)
    pub tx_reporter: TxReporter,

    // Optional retransmission buffer, to allow for automatic retransmission of the PDU if no acknowledgement is received
    pub retransmission_buf: SapMsg,
    /// Number of retransmissions performed so far
    pub retransmit_count: u8,
    /// Set when the on-air retransmit budget (N.252) is spent and the entry enters the ACK grace
    /// window: it is kept alive (no further airtime) until the window closes, so a late BL-ACK from
    /// an energy-economy / slow radio is still honoured instead of discarded as "unexpected".
    pub retransmits_exhausted_at: Option<TdmaTime>,
}

/// Struct that maintains state for an ACK we still need to send back.
pub struct ScheduledOutAck {
    pub rx_ack: tetra_core::tx_receipt::RxAck,
    pub encrypted: bool,
    pub addr: TetraAddress,
    pub t_start: TdmaTime,
    /// Received sequence number
    pub nr: u8,
    /// Carrier on which the original message was received
    pub carrier_num: u16,
    /// Timeslot on which the original message was received
    pub ts: u8,
}

pub struct Llc {
    config: SharedConfig,
    dltime: TdmaTime,

    /// When we receive a message, and it needs to be acknowledged, we store it here for later
    /// integration into a response message, or we will make a separate BL-ACK for it.
    scheduled_out_acks: VecDeque<ScheduledOutAck>,

    /// Outbound messages, that are either already submitted to the Umac, and wait for ack,
    /// or, messages that can't be sent until previous messages for the same SSI have been
    /// acknowledged, first.
    outbound_messages: VecDeque<ExpectedInAck>,
    outbound_udata_messages: VecDeque<SapMsg>,

    /// Per-link send sequence variable per SSI. Alternates between 0 and 1.
    link_send_seq: HashMap<u32, u8>,

    /// When a group was last sent to a traffic channel. During a call that is repeated.
    group_calls: HashMap<u32, TdmaTime>,

    /// Everything above belongs to the basic link; packet data goes over these.
    advanced_links: AdvancedLinks,
}

impl Llc {
    pub fn new(config: SharedConfig) -> Self {
        Self {
            dltime: TdmaTime::default(),
            config,
            scheduled_out_acks: VecDeque::new(),
            outbound_messages: VecDeque::new(),
            outbound_udata_messages: VecDeque::new(),
            link_send_seq: HashMap::new(),
            group_calls: HashMap::new(),
            advanced_links: AdvancedLinks::default(),
        }
    }

    fn main_carrier(&self) -> u16 {
        self.config.config().cell.main_carrier
    }

    /// Carrier a downlink PDU goes out on: the traffic channel it steals from, else the carrier of
    /// its channel allocation, else the main carrier. A channel allocation for another cell
    /// (announced type 1 cell reselection) names a carrier of that cell, not one of ours.
    fn preferred_carrier(&self, stealing_slot: Option<(u16, u8)>, chan_alloc: Option<&CmceChanAllocReq>) -> u16 {
        stealing_slot
            .map(|(carrier, _)| carrier)
            .or_else(|| chan_alloc.filter(|ca| !ca.cell_change).and_then(|ca| ca.carrier))
            .unwrap_or_else(|| self.main_carrier())
    }

    /// Resolve the mode when accepting the SDU, not when a later retry is sent.
    fn default_encrypted(&self, addr: TetraAddress) -> bool {
        match addr.ssi_type {
            SsiType::Issi | SsiType::Ssi => self.config.state_read().subscribers.encrypted(addr.ssi).unwrap_or(false),
            SsiType::Gssi if addr.ssi != 0xFF_FFFF => {
                crate::aie::effective(&self.config.config()).is_some_and(|aie| !aie.is_clear_group(addr.ssi))
            }
            _ => false,
        }
    }

    /// Schedule an ACK to be sent at a later time
    pub fn schedule_outgoing_ack(&mut self, dltime: TdmaTime, addr: TetraAddress, carrier_num: u16, ts: u8, ns: u8, encrypted: bool) -> tetra_core::tx_receipt::RxAck {
        let rx_ack = tetra_core::tx_receipt::RxAck::default();
        self.scheduled_out_acks.push_back(ScheduledOutAck {
            rx_ack: rx_ack.clone(),
            encrypted,
            t_start: dltime,
            nr: ns,
            addr,
            carrier_num,
            ts,
        });
        rx_ack
    }

    /// Returns details for outstanding to-be-sent ACK, if any. Returned u8 is the sequence number.
    /// ETSI 22.3.2.3 case d: when a waiting ACK and outgoing TL-DATA exist for the same link, the
    /// LLC shall emit a combined BL-ADATA PDU. We match by SSI plus carrier because the ACK must
    /// stay on the same traffic/signalling carrier as the original uplink.
    fn get_out_ack_seq_if_any(&mut self, addr: TetraAddress, carrier_num: u16, encrypted: bool) -> Option<u8> {
        for i in 0..self.scheduled_out_acks.len() {
            if !self.scheduled_out_acks[i].rx_ack.is_standalone() && self.scheduled_out_acks[i].addr.ssi == addr.ssi && self.scheduled_out_acks[i].carrier_num == carrier_num && self.scheduled_out_acks[i].encrypted == encrypted {
                let n = self.scheduled_out_acks[i].nr;
                self.scheduled_out_acks.remove(i);
                return Some(n);
            }
        }
        None
    }

    /// The message sends an MS to its packet data channel or back, and since then, or shortly before, one
    /// of its groups had a call. The MS has gone there instead (TS 100 392-2 clause 28.3.4.2 e).
    fn is_in_group_call_instead(&self, ack: &ExpectedInAck) -> bool {
        let SapMsgInner::TmaUnitdataReq(req) = &ack.retransmission_buf.msg else {
            return false;
        };
        if !req.chan_alloc.as_ref().is_some_and(|alloc| alloc.usage.is_none() && !alloc.cell_change) {
            return false;
        }
        let state = self.config.state_read();
        self.group_calls
            .iter()
            .any(|(&gssi, at)| ack.t_first.diff(*at) < GROUP_CALL_REPEATED && state.subscribers.is_attached_to(ack.addr.ssi, gssi))
    }

    /// Returns the next send sequence number V(S) for this link, then toggles it.
    /// Each link independently starts at 0 and alternates 0,1,0,1,...
    fn get_next_send_seq(&mut self, addr: &TetraAddress) -> u8 {
        let vs = self.link_send_seq.entry(addr.ssi).or_insert(0);
        let ns = *vs;
        *vs ^= 1;
        ns
    }

    /// Returns and removes the expected ACK entry for the given SSI, if any
    fn take_expected_ack_for_ssi(&mut self, ssi: u32, carrier_num: u16) -> Option<ExpectedInAck> {
        for i in 0..self.outbound_messages.len() {
            let msg = &self.outbound_messages[i];
            if msg.addr.ssi == ssi && msg.carrier_num == carrier_num && msg.t_submitted_to_umac.is_some() {
                return self.outbound_messages.remove(i);
            }
        }
        None
    }

    /// Process incoming ACK per ETSI 22.3.2.3(k).
    /// Matches by SSI and N(R) so that retransmitted BL-DATA entries are matched correctly.
    fn process_incoming_ack(&mut self, addr: TetraAddress, carrier_num: u16, nr: u8) {
        // Get the expected ACK entry
        let Some(expected_ack) = self.take_expected_ack_for_ssi(addr.ssi, carrier_num) else {
            // Nothing waits for an acknowledgement on this link: a repeated or late BL-ACK, or the
            // N(R) of a BL-ADATA. Clause 22.3.2.3 j) treats that as normal (deliver any contained
            // TL-SDU, nothing else), so it is no warning.
            tracing::debug!("received ACK for SSI {} carrier {} N(R) {} with no TL-SDU awaiting acknowledgement", addr.ssi, carrier_num, nr);
            return;
        };

        // Only a fully transmitted attempt may be acknowledged. t_umac_done
        // also records discards and is only sampled at tick_end; it can both
        // authorize an unsent PDU and miss a real ACK arriving before that poll.
        if expected_ack.tx_reporter.get_state() != TxState::Transmitted {
            // This may be an old retransmission of an ack for the before-last basic link message
            // Let's push the ack back into the head of the queue (not tail)..
            tracing::warn!(
                "received ACK for SSI {} carrier {} N(R) {} that was not yet transmitted by Umac. Ignoring",
                addr.ssi,
                carrier_num,
                nr
            );
            self.outbound_messages.push_front(expected_ack);
            return;
        }

        // Check N(R)
        if expected_ack.ns == nr {
            // Successful ACK: N(R) matches N(S)
            tracing::debug!("received ACK for SSI {} carrier {} N(R) {}", addr.ssi, carrier_num, expected_ack.ns);
            expected_ack.tx_reporter.mark_acknowledged();
            return;
        } else {
            // N(R) mismatch — per ETSI 22.3.2.3(k), not a successful ACK. Maybe a retransmission?
            // Let's push it back into the queue head (not the tail) and see if an ack arrives later
            tracing::warn!(
                "received unexpected ACK for SSI {} carrier {}: N(R)={}, expected N(S)={}. Ignoring",
                addr.ssi,
                carrier_num,
                nr,
                expected_ack.ns
            );
            self.outbound_messages.push_front(expected_ack);
            return;
        }

        // The expected_ack is confirmed as matched and goes out of scope here
    }

    fn rx_tma_prim(&mut self, queue: &mut MessageQueue, message: SapMsg) {
        tracing::trace!("rx_tma_prim");
        match message.msg {
            SapMsgInner::TmaUnitdataInd(_) => {
                self.rx_tma_unitdata_ind(queue, message);
            }
            SapMsgInner::TmaReportInd(_) => {
                self.rx_tma_report_ind(queue, message);
            }
            _ => {
                tracing::error!("BUG: unexpected message or state -- routing error");
                return;
            }
        }
    }

    fn rx_tla_tlunitdata_req_bl(&mut self, _queue: &mut MessageQueue, message: SapMsg) {
        tracing::trace!("rx_tla_tlunitdata_req_bl");
        let SapMsgInner::TlaTlUnitdataReqBl(mut prim) = message.msg else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };

        prim.air_interface_encryption = Some(prim.air_interface_encryption
            .unwrap_or_else(|| self.default_encrypted(prim.main_address) as _));

        let mut pdu_buf = BitBuffer::new_autoexpand(32);
        let pdu = BlUdata { has_fcs: false };
        pdu.to_bitbuf(&mut pdu_buf);
        let sdu_len = prim.tl_sdu.get_len_remaining();
        pdu_buf.copy_bits(&mut prim.tl_sdu, sdu_len);
        pdu_buf.seek(0);
        tracing::debug!("-> {:?} sdu {}", pdu, pdu_buf.dump_bin());

        let preferred_carrier = self.preferred_carrier(prim.stealing_slot, prim.chan_alloc.as_ref());
        let sapmsg = SapMsg {
            sap: Sap::TmaSap,
            src: self.entity(),
            dest: TetraEntity::Umac,
            msg: SapMsgInner::TmaUnitdataReq(TmaUnitdataReq {
                carrier_num: Some(preferred_carrier),
                req_handle: prim.req_handle,
                pdu: pdu_buf,
                main_address: prim.main_address,
                link_id: prim.link_id,
                endpoint_id: prim.endpoint_id,
                stealing_permission: prim.stealing_permission,
                subscriber_class: prim.subscriber_class,
                air_interface_encryption: prim.air_interface_encryption,
                stealing_repeats_flag: None, // fixme
                data_category: prim.data_class_info,
                chan_alloc: prim.chan_alloc,
                stealing_slot: prim.stealing_slot,
                tx_reporter: prim.tx_reporter.take(),
            }),
        };

        if let SapMsgInner::TmaUnitdataReq(req) = &sapmsg.msg
            && req.main_address.ssi_type == SsiType::Gssi
            && req.chan_alloc.as_ref().is_some_and(|alloc| alloc.usage.is_some())
        {
            let now = self.dltime;
            self.group_calls.retain(|_, at| now.diff(*at) < GROUP_CALL_MEMORY);
            self.group_calls.insert(req.main_address.ssi, now);
        }

        // Put into transmit queue
        self.outbound_udata_messages.push_back(sapmsg);
    }

    /// Schedules a message that was not acked in time for a retransmission
    fn submit_for_acknowledged_transmission(queue: &mut MessageQueue, ack: &mut ExpectedInAck, dltime: TdmaTime) {
        // Clone the sapmsg. Make sure we set (or for retransmission: reset) timers properly
        let sapmsg = ack.retransmission_buf.clone();
        ack.t_submitted_to_umac = Some(dltime);
        ack.t_umac_done = None;
        ack.tx_reporter.reset();

        // Send the message
        queue.push_back(sapmsg);
    }

    /// See Clause 22.3.2.3 for Acknowledged data transmission in basic link
    fn rx_tla_tldata_req_bl(&mut self, _queue: &mut MessageQueue, message: SapMsg) {
        tracing::trace!("rx_tla_tldata_req_bl");
        let SapMsgInner::TlaTlDataReqBl(mut prim) = message.msg else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };

        prim.air_interface_encryption = Some(prim.air_interface_encryption
            .unwrap_or_else(|| self.default_encrypted(prim.main_address) as _));

        let preferred_carrier = self.preferred_carrier(prim.stealing_slot, prim.chan_alloc.as_ref());

        // Traffic-channel responses may carry the TL-SDU on the BL-ACK itself.
        // This is required for U-Alert and other BL response payloads.
        if prim.stealing_permission {
            if let Some(out_ack_n) = self.get_out_ack_seq_if_any(prim.main_address, preferred_carrier, prim.air_interface_encryption.unwrap_or(0) != 0) {
                let mut pdu_buf = BitBuffer::new_autoexpand(32);
                let pdu = BlAck {
                    has_fcs: prim.fcs_flag,
                    nr: out_ack_n,
                };
                pdu.to_bitbuf(&mut pdu_buf);
                let sdu_len = prim.tl_sdu.get_len_remaining();
                pdu_buf.copy_bits(&mut prim.tl_sdu, sdu_len);
                pdu_buf.seek(0);
                tracing::debug!(ts=%self.dltime, "-> {:?} piggyback sdu {}", pdu, pdu_buf.dump_bin());

                let sapmsg = SapMsg {
                    sap: Sap::TmaSap,
                    src: self.entity(),
                    dest: TetraEntity::Umac,
                    msg: SapMsgInner::TmaUnitdataReq(TmaUnitdataReq {
                        carrier_num: Some(preferred_carrier),
                        req_handle: prim.req_handle,
                        pdu: pdu_buf,
                        main_address: prim.main_address,
                        link_id: prim.link_id,
                        endpoint_id: prim.endpoint_id,
                        stealing_permission: prim.stealing_permission,
                        subscriber_class: prim.subscriber_class,
                        air_interface_encryption: prim.air_interface_encryption,
                        stealing_repeats_flag: prim.stealing_repeats_flag,
                        data_category: prim.data_class_info,
                        chan_alloc: prim.chan_alloc,
                        stealing_slot: prim.stealing_slot,
                        tx_reporter: prim.tx_reporter.take(),
                    }),
                };
                self.outbound_udata_messages.push_back(sapmsg);
                return;
            }
        }

        // Group signalling and STCH requests without an ACK to piggyback should
        // go out as BL-UDATA instead of being dropped.
        if prim.stealing_permission || prim.main_address.ssi_type == SsiType::Gssi {
            let mut pdu_buf = BitBuffer::new_autoexpand(32);
            let pdu = BlUdata { has_fcs: false };
            pdu.to_bitbuf(&mut pdu_buf);
            let sdu_len = prim.tl_sdu.get_len_remaining();
            pdu_buf.copy_bits(&mut prim.tl_sdu, sdu_len);
            pdu_buf.seek(0);
            tracing::debug!(ts=%self.dltime, "-> {:?} sdu {}", pdu, pdu_buf.dump_bin());

            let sapmsg = SapMsg {
                sap: Sap::TmaSap,
                src: self.entity(),
                dest: TetraEntity::Umac,
                msg: SapMsgInner::TmaUnitdataReq(TmaUnitdataReq {
                    carrier_num: Some(preferred_carrier),
                    req_handle: prim.req_handle,
                    pdu: pdu_buf,
                    main_address: prim.main_address,
                    link_id: 0,
                    endpoint_id: prim.endpoint_id,
                    stealing_permission: prim.stealing_permission,
                    subscriber_class: prim.subscriber_class,
                    air_interface_encryption: prim.air_interface_encryption,
                    stealing_repeats_flag: prim.stealing_repeats_flag,
                    data_category: prim.data_class_info,
                    chan_alloc: prim.chan_alloc,
                    stealing_slot: prim.stealing_slot,
                    tx_reporter: prim.tx_reporter.take(),
                }),
            };
            self.outbound_udata_messages.push_back(sapmsg);
            return;
        }

        // If an ack still needs to be sent, get the relevant expected sequence number
        let out_ack_n = self.get_out_ack_seq_if_any(prim.main_address, preferred_carrier, prim.air_interface_encryption.unwrap_or(0) != 0);

        // Get per-link send sequence number N(S) = V(S), then toggle V(S)
        let ns = self.get_next_send_seq(&prim.main_address);

        // Construct PDU, write header
        let mut pdu_buf = BitBuffer::new_autoexpand(32);

        // Determine message type and build
        if let Some(out_ack_n) = out_ack_n {
            // BL-ADATA (acknowledged, with or without FCS)
            let pdu = BlAdata {
                has_fcs: prim.fcs_flag,
                nr: out_ack_n,
                ns,
            };
            pdu.to_bitbuf(&mut pdu_buf);
            // Append SDU
            let sdu_len = prim.tl_sdu.get_len_remaining();
            pdu_buf.copy_bits(&mut prim.tl_sdu, sdu_len);
            pdu_buf.seek(0);
            tracing::debug!(ts=%self.dltime, "-> {:?} sdu {}", pdu, pdu_buf.dump_bin());
        } else {
            // BL-DATA (acknowledged, with or without FCS) — ETSI Clause 22.3.2.3
            let pdu = BlData {
                has_fcs: prim.fcs_flag,
                ns,
            };
            pdu.to_bitbuf(&mut pdu_buf);
            // Append SDU
            let sdu_len = prim.tl_sdu.get_len_remaining();
            pdu_buf.copy_bits(&mut prim.tl_sdu, sdu_len);
            pdu_buf.seek(0);
            tracing::debug!(ts=%self.dltime, "-> {:?} sdu {}", pdu, pdu_buf.dump_bin());
        }

        // Derive the timeslot from chan_alloc (first set timeslot in [bool;4]), defaulting to 1.
        // Must be done before chan_alloc is moved into TmaUnitdataReq below.
        let derived_ts: u8 = prim
            .chan_alloc
            .as_ref()
            .and_then(|ca| ca.timeslots.iter().enumerate().find(|&(_, &set)| set).map(|(i, _)| (i + 1) as u8))
            .unwrap_or(1);

        // Either take tx_reporter passed down or create a new one
        let tx_reporter = prim.tx_reporter.take().unwrap_or_else(|| TxReporter::new());

        let sapmsg = SapMsg {
            sap: Sap::TmaSap,
            src: self.entity(),
            dest: TetraEntity::Umac,
            msg: SapMsgInner::TmaUnitdataReq(TmaUnitdataReq {
                carrier_num: Some(preferred_carrier),
                req_handle: prim.req_handle,
                pdu: pdu_buf,
                main_address: prim.main_address,
                link_id: 0,
                endpoint_id: prim.endpoint_id,
                stealing_permission: prim.stealing_permission,
                subscriber_class: prim.subscriber_class,
                air_interface_encryption: prim.air_interface_encryption,
                stealing_repeats_flag: prim.stealing_repeats_flag,
                data_category: prim.data_class_info,
                chan_alloc: prim.chan_alloc,
                stealing_slot: prim.stealing_slot,
                tx_reporter: Some(tx_reporter.clone()),
            }),
        };

        // Register that we expect an ACK for this message on the derived timeslot
        tracing::trace!("setting expected ack for carrier {} ts{}", preferred_carrier, derived_ts);
        self.outbound_messages.push_back(ExpectedInAck {
            carrier_num: preferred_carrier,
            ns,
            addr: prim.main_address,
            ts: derived_ts,
            bl_type: Layer2Service::Acknowledged,
            tx_reporter,
            t_first: self.dltime,
            t_submitted_to_umac: None,
            t_umac_done: None,
            retransmission_buf: sapmsg, // Clone the message to keep a copy for potential retransmission
            retransmit_count: 0,
            retransmits_exhausted_at: None,
        });

        // The message will now be picked up for transmission at end-of-tick, if the ssi does not yet have
        // a pending message waiting for an ack.
    }

    fn rx_tla_prim(&mut self, queue: &mut MessageQueue, message: SapMsg) {
        tracing::trace!("rx_tla_prim");
        match &message.msg {
            SapMsgInner::TlaTlDataReqBl(_) => {
                self.rx_tla_tldata_req_bl(queue, message);
            }
            SapMsgInner::TlaTlUnitdataReqBl(_) => {
                self.rx_tla_tlunitdata_req_bl(queue, message);
            }
            SapMsgInner::TlaTlDataReqAl(_) => {
                self.rx_tla_tldata_req_al(queue, message);
            }
            SapMsgInner::TlaTlCancelReqAl(prim) => {
                self.advanced_links.cancel(prim.main_address.ssi);
                self.submit_advanced_link_output(queue);
            }
            _ => {
                tracing::warn!("unhandled match variant, ignoring");
            }
        }
    }

    fn rx_tma_report_ind(&mut self, _queue: &mut MessageQueue, mut _message: SapMsg) {
        tracing::trace!("rx_tma_report_ind, ignoring");
    }

    /// Clause 20.4.1.1.4 TMA-UNITDATA primitive
    /// TMA-UNITDATA indication: this primitive shall be used by the MAC to deliver a received TM-SDU. This primitive
    /// may also be used with no TM-SDU if the MAC needs to inform the higher layers of a channel allocation received
    /// without an associated TM-SDU.
    fn rx_tma_unitdata_ind(&mut self, queue: &mut MessageQueue, mut message: SapMsg) {
        tracing::trace!("rx_tma_unitdata_ind");

        // Determine which type of TL-SDU we have
        let pdu_type = if let SapMsgInner::TmaUnitdataInd(prim) = &mut message.msg {
            let Some(pdu) = prim.pdu.as_ref() else {
                tracing::warn!("LLC: rx_tma_unitdata_ind received message with no pdu, ignoring");
                return;
            };
            let Some(bits) = pdu.peek_bits(4) else {
                tracing::warn!("insufficient bits: {}", pdu.dump_bin());
                return;
            };
            let Ok(pdu_type) = LlcPduType::try_from(bits) else {
                tracing::warn!("invalid pdu type: {} in {}", bits, pdu.dump_bin());
                return;
            };

            pdu_type
        } else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };

        // Call handler function
        match pdu_type {
            // All Basic Link types can be handled by the same function
            LlcPduType::BlAdata
            | LlcPduType::BlAdataFcs
            | LlcPduType::BlData
            | LlcPduType::BlDataFcs
            | LlcPduType::BlUdata
            | LlcPduType::BlUdataFcs
            | LlcPduType::BlAck
            | LlcPduType::BlAckFcs => {
                self.rx_tma_unitdata_ind_bl(queue, message);
            }

            LlcPduType::AlSetup
            | LlcPduType::AlDataAlFinal
            | LlcPduType::AlAlUdataAlUfinal
            | LlcPduType::AlAckAlRnr
            | LlcPduType::AlReconnect
            | LlcPduType::AlDisc => {
                self.rx_tma_unitdata_ind_al(queue, message);
            }

            LlcPduType::SuppLlcPdu | LlcPduType::L2SigPdu => {
                // Extended links, data priority and the like: optional services this station does not offer
                tracing::debug!("LLC: received {}, not supported, ignored", pdu_type);
            }
        }
    }

    fn rx_tma_unitdata_ind_al(&mut self, queue: &mut MessageQueue, message: SapMsg) {
        let SapMsgInner::TmaUnitdataInd(prim) = message.msg else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };
        let Some(pdu) = prim.pdu else {
            return;
        };
        let from = AlPeer {
            addr: prim.main_address,
            carrier_num: prim.carrier_num,
            ts: self.dltime.add_timeslots(-2).t, // Msg on uplink was sent two timeslots ago.
            encrypted: prim.air_interface_encryption != 0,
        };
        let (enabled, timeslots) = {
            let config = self.config.config();
            (config.cell.wap_enabled(), config.cell.wap_ip.map_or(1, |wap| wap.timeslots))
        };
        self.advanced_links.offer_timeslots(timeslots);
        self.advanced_links.rx_pdu(self.dltime, from, pdu, enabled);
        self.submit_advanced_link_output(queue);
    }

    /// See clause 22.3.3.2 for acknowledged data transmission on the advanced link
    fn rx_tla_tldata_req_al(&mut self, queue: &mut MessageQueue, message: SapMsg) {
        let SapMsgInner::TlaTlDataReqAl(prim) = message.msg else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };
        let encrypted = match prim.air_interface_encryption {
            Some(mode) => mode != 0,
            None => self.default_encrypted(prim.main_address),
        };
        self.advanced_links.send(prim.main_address, &prim.tl_sdu, encrypted, prim.tx_reporter);
        self.submit_advanced_link_output(queue);
    }

    /// Timers of the advanced links, their acknowledgements and next segments
    fn tick_advanced_links(&mut self, queue: &mut MessageQueue) -> bool {
        if !self.advanced_links.is_empty() {
            let state = self.config.state_read();
            self.advanced_links.tick(
                self.dltime,
                |ssi| state.subscribers.is_registered(ssi),
                |ssi| state.packet_channel_widths.get(&ssi).copied().unwrap_or(1),
            );
        }
        self.submit_advanced_link_output(queue)
    }

    fn submit_advanced_link_output(&mut self, queue: &mut MessageQueue) -> bool {
        let output = self.advanced_links.take_output();
        let had_activity = !output.is_empty();
        for item in output {
            queue.push_back(match item {
                AlOutput::Pdu { to, pdu, receipt } => SapMsg {
                    sap: Sap::TmaSap,
                    src: TetraEntity::Llc,
                    dest: TetraEntity::Umac,
                    msg: SapMsgInner::TmaUnitdataReq(TmaUnitdataReq {
                        carrier_num: Some(to.carrier_num),
                        req_handle: 0, // TODO FIXME
                        pdu,
                        main_address: to.addr,
                        link_id: to.ts as u32,
                        endpoint_id: 0, // todo fixme
                        stealing_permission: false,
                        subscriber_class: 0, // TODO FIXME
                        air_interface_encryption: Some(to.encrypted as _),
                        stealing_repeats_flag: None,
                        data_category: None,
                        chan_alloc: None,
                        stealing_slot: None,
                        tx_reporter: Some(receipt),
                    }),
                },
                AlOutput::Data { from, sdu, max_octets } => SapMsg {
                    sap: Sap::TlaSap,
                    src: TetraEntity::Llc,
                    dest: TetraEntity::Mle,
                    msg: SapMsgInner::TlaTlDataIndAl(TlaTlDataIndAl {
                        main_address: from.addr,
                        link_id: from.ts as u32,
                        endpoint_id: 0,
                        tl_sdu: sdu,
                        air_interface_encryption: from.encrypted as _,
                        max_tl_sdu_octets: max_octets,
                    }),
                },
                AlOutput::Receiving { from } => SapMsg {
                    sap: Sap::TlaSap,
                    src: TetraEntity::Llc,
                    dest: TetraEntity::Mle,
                    msg: SapMsgInner::TlaTlReceiveInd(TlaTlReceiveInd {
                        main_address: from.addr,
                        endpoint_id: 0,
                    }),
                },
                AlOutput::Event { ssi, event } => {
                    crate::packet_data::on_link_event(ssi, event);
                    continue;
                }
            });
        }
        had_activity
    }

    fn rx_tma_unitdata_ind_bl(&mut self, queue: &mut MessageQueue, mut message: SapMsg) {
        tracing::trace!("rx_tma_unitdata_ind_bl");

        // Get header bits (again) and prepare MLE message
        let SapMsgInner::TmaUnitdataInd(prim) = &mut message.msg else {
            tracing::error!("BUG: unexpected message or state -- routing error");
            return;
        };
        let Some(mut pdu) = prim.pdu.take() else {
            tracing::warn!("LLC: rx_tma_unitdata_ind_bl received message with no pdu, ignoring");
            return;
        };
        let Some(bits) = pdu.peek_bits(4) else {
            tracing::warn!("insufficient bits: {}", pdu.dump_bin());
            return;
        };
        let Ok(pdu_type) = LlcPduType::try_from(bits) else {
            tracing::warn!("invalid pdu type: {} in {}", bits, pdu.dump_bin());
            return;
        };

        let (has_fcs, ns, nr) = match pdu_type {
            LlcPduType::BlAdata | LlcPduType::BlAdataFcs => match BlAdata::from_bitbuf(&mut pdu) {
                Ok(pdu) => {
                    tracing::debug!(ts=%self.dltime, "<- {:?}", pdu);
                    (pdu.has_fcs, Some(pdu.ns), Some(pdu.nr))
                }
                Err(e) => {
                    tracing::warn!("Failed parsing BlAdata: {:?} {}", e, pdu.dump_bin());
                    return;
                }
            },

            LlcPduType::BlData | LlcPduType::BlDataFcs => match BlData::from_bitbuf(&mut pdu) {
                Ok(pdu) => {
                    tracing::debug!(ts=%self.dltime, "<- {:?}", pdu);
                    (pdu.has_fcs, Some(pdu.ns), None)
                }
                Err(e) => {
                    tracing::warn!("Failed parsing BlData: {:?} {}", e, pdu.dump_bin());
                    return;
                }
            },
            LlcPduType::BlAck | LlcPduType::BlAckFcs => match BlAck::from_bitbuf(&mut pdu) {
                Ok(pdu) => {
                    tracing::debug!(ts=%self.dltime, "<- {:?}", pdu);
                    (pdu.has_fcs, None, Some(pdu.nr))
                }
                Err(e) => {
                    tracing::warn!("Failed parsing BlAck: {:?} {}", e, pdu.dump_bin());
                    return;
                }
            },
            LlcPduType::BlUdata | LlcPduType::BlUdataFcs => match BlUdata::from_bitbuf(&mut pdu) {
                Ok(pdu) => {
                    tracing::debug!(ts=%self.dltime, "<- {:?}", pdu);
                    (pdu.has_fcs, None, None)
                }
                Err(e) => {
                    tracing::warn!("Failed parsing BlUdata: {:?} {}", e, pdu.dump_bin());
                    return;
                }
            },
            _ => {
                tracing::error!("BUG: unexpected message or state -- routing error");
                return;
            }
        };

        // If FCS is present, check it. If wrong, we bail here
        if has_fcs && !fcs::check_fcs(&pdu) {
            tracing::warn!("FCS check failed");
            return;
        }

        // If ns is present, we need to send an ACK
        let msg_dltime = self.dltime.add_timeslots(-2); // Msg on uplink was sent two timeslots ago. 
        let mut rx_ack = None;
        if let Some(ns) = ns {
            // Send ACK
            rx_ack = Some(self.schedule_outgoing_ack(msg_dltime, prim.main_address, prim.carrier_num, msg_dltime.t, ns, prim.air_interface_encryption != 0));
        }

        // if nr is present, we have received an ACK on a previous message
        if let Some(nr) = nr {
            self.process_incoming_ack(prim.main_address, prim.carrier_num, nr);
        }

        if pdu_type == LlcPduType::BlAck || pdu_type == LlcPduType::BlAckFcs {
            if pdu.get_len_remaining() == 0 {
                return;
            }
            tracing::debug!("BL-ACK PDU carrying a payload: {}", pdu.dump_bin());
            pdu.set_raw_start(pdu.get_raw_pos());
            let m = TlaTlDataIndBl {
                rx_ack,
                main_address: prim.main_address,
                link_id: 0,
                endpoint_id: prim.endpoint_id,
                new_endpoint_id: prim.new_endpoint_id,
                css_endpoint_id: prim.css_endpoint_id,
                tl_sdu: Some(pdu),
                scrambling_code: prim.scrambling_code,
                fcs_flag: has_fcs,
                air_interface_encryption: prim.air_interface_encryption,
                chan_change_resp_req: prim.chan_change_response_req,
                chan_change_handle: prim.chan_change_handle,
                chan_info: prim.chan_info,
                req_handle: 0, // TODO FIXME
            };
            queue.push_back(SapMsg {
                sap: Sap::TlaSap,
                src: TetraEntity::Llc,
                dest: TetraEntity::Mle,
                msg: SapMsgInner::TlaTlDataIndBl(m),
            });
            return;
        }

        // If unacknowledged data transfer service, we send a TL-UNITDATA indication
        // to MLE. If acknowledged data transfer service, we send a TL-DATA indication
        pdu.set_raw_start(pdu.get_raw_pos());
        let s = if pdu_type == LlcPduType::BlUdata || pdu_type == LlcPduType::BlUdataFcs {
            // Unacknowledged data transfer service
            let m = TlaTlUnitdataIndBl {
                // address_type: 0, // TODO FIXME
                main_address: prim.main_address,
                link_id: 0,
                endpoint_id: prim.endpoint_id,
                new_endpoint_id: prim.new_endpoint_id,
                css_endpoint_id: prim.css_endpoint_id,
                tl_sdu: if pdu.get_len_remaining() > 0 { Some(pdu) } else { None },
                scrambling_code: prim.scrambling_code,
                fcs_flag: has_fcs,
                air_interface_encryption: prim.air_interface_encryption,
                chan_change_resp_req: prim.chan_change_response_req,
                chan_change_handle: prim.chan_change_handle,
                chan_info: prim.chan_info,
                report: None, // TODO FIXME
            };
            SapMsg {
                sap: Sap::TlaSap,
                src: TetraEntity::Llc,
                dest: TetraEntity::Mle,
                msg: SapMsgInner::TlaTlUnitdataIndBl(m),
            }
        } else {
            // Acknowledged data transfer service
            let m = TlaTlDataIndBl {
                rx_ack,
                // address_type: 0, // TODO FIXME
                main_address: prim.main_address,
                link_id: prim.link_id,
                endpoint_id: prim.endpoint_id,
                new_endpoint_id: prim.new_endpoint_id,
                css_endpoint_id: prim.css_endpoint_id,
                tl_sdu: if pdu.get_len_remaining() > 0 { Some(pdu) } else { None },
                scrambling_code: prim.scrambling_code,
                fcs_flag: has_fcs,
                air_interface_encryption: prim.air_interface_encryption,
                chan_change_resp_req: prim.chan_change_response_req,
                chan_change_handle: prim.chan_change_handle,
                chan_info: prim.chan_info,
                req_handle: 0, // TODO FIXME
            };
            SapMsg {
                sap: Sap::TlaSap,
                src: TetraEntity::Llc,
                dest: TetraEntity::Mle,
                msg: SapMsgInner::TlaTlDataIndBl(m),
            }
        };

        queue.push_back(s);
    }

    /// How long (in timeslots) to keep an acknowledged-mode entry alive after its on-air retransmit
    /// budget (N.252) is spent, so a late BL-ACK can still confirm it rather than being discarded as
    /// "unexpected". Flat `ACK_GRACE_WINDOW` for every radio, plus the radio's own energy-economy
    /// monitoring cycle for one that only wakes periodically (`ee_cycle` = frames between wakes,
    /// `None` = always awake / StayAlive).
    fn ack_grace_window(ee_cycle: Option<u8>) -> u32 {
        ACK_GRACE_WINDOW + ee_cycle.map(|c| frames!(c as u32)).unwrap_or(0)
    }

    fn submit_retransmissions_to_umac(&mut self, queue: &mut MessageQueue) -> bool {
        let mut had_activity = false;
        let dltime = self.dltime;
        let mut removals: Option<Vec<(u32, u16)>> = None;

        // if !self.outbound_messages.is_empty() {
        //     tracing::error!("{}", Self::format_expected_ack_list(&self.outbound_messages));
        // }

        // Snapshot each target's ACK grace window (sized by its granted energy-economy cycle)
        // before the mutable borrow below, so shared state is not borrowed inside the loop.
        let grace_windows: HashMap<u32, u32> = {
            let state = self.config.state_read();
            self.outbound_messages
                .iter()
                .map(|ack| (ack.addr.ssi, Self::ack_grace_window(state.subscribers.ee_cycle_frames(ack.addr.ssi))))
                .collect()
        };
        let grace_for = |ssi: u32| grace_windows.get(&ssi).copied().unwrap_or(ACK_GRACE_WINDOW);

        for ack in self.outbound_messages.iter_mut() {
            // First, check which have newly been txed, or discarded by Umac. If so, start t_umac_done.
            if ack.t_umac_done.is_none() && (ack.tx_reporter.is_transmitted() || ack.tx_reporter.is_discarded()) {
                // TxReporter has now marked it as txed or dropped, so we can set t_umac_done
                ack.t_umac_done = Some(self.dltime);
                tracing::trace!("schedule_retransmissions: {} umac_done at {}", ack.addr.ssi, dltime);
            }

            // If we don't have a t_umac_done, there is no need for a retransmission in any case
            let Some(t_umac_done) = ack.t_umac_done else {
                continue;
            };

            // If the on-air retransmit budget is already spent, the entry is lingering in its ACK
            // grace window: no further airtime, just wait for a late BL-ACK (from an energy-economy
            // or slow radio) until the window closes. Discarding that ACK is what forced the
            // re-registration churn, so we hold the entry here instead of giving up at budget.
            if let Some(exhausted_at) = ack.retransmits_exhausted_at {
                if dltime.diff(exhausted_at) as u32 >= grace_for(ack.addr.ssi) {
                    removals.get_or_insert(Vec::new()).push((ack.addr.ssi, ack.carrier_num));
                }
                continue;
            }

            // Retransmit scenario 1: it was transmitted but no ack received within the expected window (ETSI T.251 / N.252)
            // Retransmission scenario 2: it has been dropped by Umac due to congestion. Retransmit after same window
            let age = dltime.diff(t_umac_done); // Never fails
            if age as u32 >= T251_SENDER_RETRY_TIMER {
                // Time for either retransmitting or entering the ACK grace window
                if ack.retransmit_count < N252_BL_MAX_TLSDU_RETRANSMITS_ACKED {
                    // Retransmit
                    ack.retransmit_count += 1;
                    tracing::info!(
                        "retransmitting SSI {} N(S) {} attempt {}",
                        ack.addr.ssi,
                        ack.ns,
                        ack.retransmit_count
                    );

                    Self::submit_for_acknowledged_transmission(queue, ack, self.dltime.forward_to_timeslot(ack.t_first.t));
                    had_activity = true;
                } else {
                    // On-air budget spent. Linger in the ACK grace window instead of discarding
                    // immediately, so a late BL-ACK still confirms the SDU.
                    ack.retransmits_exhausted_at = Some(dltime);
                    tracing::info!(
                        "SSI {} N(S) {} retransmits exhausted — awaiting late ACK for up to {} timeslots",
                        ack.addr.ssi,
                        ack.ns,
                        grace_for(ack.addr.ssi),
                    );
                }
            }
        }

        // Remove any expired entries
        if let Some(removals) = removals {
            for (ssi, carrier_num) in removals {
                // ssi was just collected from expected_acks above, so the entry exists.
                // Use if-let rather than unwrap so a future refactor of the collection
                // logic can't panic the LLC worker here.
                let Some(ack) = self.take_expected_ack_for_ssi(ssi, carrier_num) else {
                    tracing::debug!(
                        "schedule_retransmissions: expected ACK for SSI {} carrier {} already gone, skipping",
                        ssi,
                        carrier_num
                    );
                    continue;
                };
                if self.is_in_group_call_instead(&ack) {
                    tracing::info!(
                        "schedule_retransmissions: SSI {} carrier {} N(S) {} unanswered, the radio has gone to a group call",
                        ack.addr.ssi,
                        ack.carrier_num,
                        ack.ns
                    );
                } else if ack.tx_reporter.loss_is_expected() {
                    // A check of a radio that is already marked unavailable or has just moved to
                    // another station: no answer is the normal case, not a fault.
                    tracing::info!(
                        "schedule_retransmissions: SSI {} carrier {} N(S) {} unanswered, as expected for a radio that is unavailable or has left",
                        ack.addr.ssi,
                        ack.carrier_num,
                        ack.ns
                    );
                } else {
                    tracing::warn!(
                        "schedule_retransmissions: SSI {} carrier {} N(S) {} exhausted retransmissions and ACK grace window",
                        ack.addr.ssi,
                        ack.carrier_num,
                        ack.ns
                    );
                }
                match ack.tx_reporter.get_state() {
                    TxState::Transmitted => ack.tx_reporter.mark_lost(),
                    TxState::Discarded => {
                        tracing::warn!(
                            "schedule_retransmissions: SSI {} carrier {} N(S) {} expired after repeated UMAC discards; leaving reporter discarded",
                            ack.addr.ssi,
                            ack.carrier_num,
                            ack.ns
                        );
                    }
                    state => {
                        tracing::warn!(
                            "schedule_retransmissions: SSI {} carrier {} N(S) {} expired in unexpected reporter state {:?}",
                            ack.addr.ssi,
                            ack.carrier_num,
                            ack.ns,
                            state
                        );
                    }
                }
            }
            // The ack expires here
        }

        had_activity
    }

    fn submit_free_messages_to_umac(&mut self, queue: &mut MessageQueue) -> bool {
        let mut had_activity = false;
        let mut ssi_blocked: HashSet<u32> = HashSet::new();
        for ack in self.outbound_messages.iter_mut() {
            // Check if already submitted to umac
            if ack.t_submitted_to_umac.is_some() {
                // This ssi currently waits for an ack, and is thus blocked
                ssi_blocked.insert(ack.addr.ssi);
                continue;
            }

            // Not submitted; check if blocked
            if ssi_blocked.contains(&ack.addr.ssi) {
                // This SSI already has an unacked message in flight, so this one must wait —
                // strict per-link ordering is normal acknowledged-mode flow control
                // (ETSI EN 300 392-2 §22.3.2.3). Logged at trace, NOT debug: when a radio goes
                // away with several queued acknowledged SDS, this branch fires on every tick for
                // every queued message until the backlog drains, which floods the log
                // (FH-BUG-042 — one departed radio produced 3403 of 4149 lines). The queue still
                // drains correctly; only the per-tick noise was the defect.
                tracing::trace!(
                    "SSI {} N(S) {} still blocked by previous message, cannot submit next message",
                    ack.addr.ssi,
                    ack.ns
                );
                continue;
            }

            // Not submitted and not blocked. We can submit it now.
            // tracing::debug!("submitting message for SSI {} N(S) {} to umac", ack.addr.ssi, ack.ns);
            tracing::debug!(
                "submitting message for SSI {} N(S) {} to umac: {:?}",
                ack.addr.ssi,
                ack.ns,
                ack.retransmission_buf.msg
            );
            Self::submit_for_acknowledged_transmission(queue, ack, self.dltime.forward_to_timeslot(ack.t_first.t));
            ssi_blocked.insert(ack.addr.ssi);
            had_activity = true;
        }

        had_activity
    }

    /// Pops all elements from the scheduled_out_acks queue, prepares BL-ACK messages, and send them down
    fn submit_ack_replies_to_umac(&mut self, queue: &mut MessageQueue) -> bool {
        let had_activity = !self.scheduled_out_acks.is_empty();
        while let Some(ack) = self.scheduled_out_acks.pop_front() {
            tracing::debug!(
                "auto-ack for ssi: {}, carrier: {}, n: {}, ts: {}",
                ack.addr.ssi,
                ack.carrier_num,
                ack.nr,
                ack.ts
            );

            // Send BL-ACK via FACCH (stealing) on the traffic timeslot if the original
            // message arrived on a traffic channel (TS2-4), otherwise via MCCH (TS1).
            let steal = matches!(ack.ts, 2..=4);
            let mut pdu_buf = BitBuffer::new_autoexpand(5);
            let pdu = BlAck {
                has_fcs: false,
                nr: ack.nr,
            };
            pdu.to_bitbuf(&mut pdu_buf);
            pdu_buf.seek(0);
            tracing::debug!(ts=%self.dltime, "-> {:?} {}", pdu, pdu_buf.dump_bin());

            // The slot to steal from is named as such, not as a channel allocation: on a packet data
            // channel there is no traffic to steal from, and the MS would be sent an allocation of
            // the channel it is on together with the ACK.
            let sapmsg = SapMsg {
                sap: Sap::TmaSap,
                src: TetraEntity::Llc,
                dest: TetraEntity::Umac,
                msg: SapMsgInner::TmaUnitdataReq(TmaUnitdataReq {
                    carrier_num: Some(ack.carrier_num),
                    req_handle: 0, // TODO FIXME
                    pdu: pdu_buf,
                    main_address: ack.addr,
                    link_id: if steal { ack.ts as u32 } else { 0 },
                    endpoint_id: 0, // todo fixme
                    stealing_permission: steal,
                    subscriber_class: 0,            // TODO FIXME
                    air_interface_encryption: Some(ack.encrypted as _),
                    stealing_repeats_flag: None,    // TODO FIXME
                    data_category: None,            // TODO FIXME
                    chan_alloc: None,
                    stealing_slot: steal.then_some((ack.carrier_num, ack.ts)),
                    tx_reporter: Some(ack.rx_ack.transmitted), // MM may wait for this ACK before changing DCK
                }),
            };
            queue.push_back(sapmsg);
        }
        had_activity
    }

    /// Pops all elements from the scheduled_out_acks queue, prepares BL-ACK messages, and send them down
    fn submit_udata_msgs_to_umac(&mut self, queue: &mut MessageQueue) -> bool {
        let had_activity = !self.outbound_udata_messages.is_empty();
        while let Some(msg) = self.outbound_udata_messages.pop_front() {
            tracing::debug!("submitting udata msg to umac: {:?}", msg.msg);
            queue.push_back(msg);
        }
        had_activity
    }

    fn format_expected_ack_list(ack_list: &VecDeque<ExpectedInAck>) -> String {
        let mut ret = String::new();
        ret.push_str("Expected in acks:\n");
        for ack in ack_list {
            ret.push_str(&format!(
                "  ssi: {}, carrier: {}, n: {}, retransmissions: {}, t_first: {:?}, t_umac_done: {:?}, state: {:?}\n",
                ack.addr.ssi,
                ack.carrier_num,
                ack.ns,
                ack.retransmit_count,
                ack.t_first,
                ack.t_umac_done,
                ack.tx_reporter.get_state()
            ));
        }
        ret
    }

    fn format_scheduled_ack_list(ack_list: &Vec<ScheduledOutAck>) -> String {
        let mut ret = String::new();
        ret.push_str("Scheduled out acks:\n");
        for ack in ack_list {
            ret.push_str(&format!(
                "  t_start: {}, ssi: {}, carrier: {}, n: {}\n",
                ack.t_start.t, ack.addr.ssi, ack.carrier_num, ack.nr
            ));
        }
        ret
    }
}

impl TetraEntityTrait for Llc {
    fn entity(&self) -> TetraEntity {
        TetraEntity::Llc
    }

    fn set_config(&mut self, config: SharedConfig) {
        self.config = config;
    }

    fn rx_prim(&mut self, queue: &mut MessageQueue, message: SapMsg) {
        tracing::debug!("rx_prim: {:?}", message);
        // tracing::debug!(ts=%message.dltime, "rx_prim: {:?}", message);

        match message.sap {
            Sap::TmaSap => {
                self.rx_tma_prim(queue, message);
            }

            // TMB-SAP and TMC-SAP are skipped and passed straight between MAC and MLE
            Sap::TlaSap => {
                self.rx_tla_prim(queue, message);
            }
            _ => {
                tracing::warn!("unhandled match variant, ignoring");
            }
        }
    }

    fn tick_start(&mut self, _queue: &mut MessageQueue, ts: TdmaTime) {
        self.dltime = ts;
    }

    fn tick_end(&mut self, queue: &mut MessageQueue, _ts: TdmaTime) -> bool {
        let mut had_activity = false;

        // Step 1 / 5: Check if we have any transmitted messages that were not acked within the expected window
        // Schedule a retransmission if appropriate.
        had_activity |= self.submit_retransmissions_to_umac(queue);

        // Step 2 / 5: Check if there are any messages that were not yet sent down, that we can now send down the stack
        // Messages may be kept since the target SSI has not yet acked them . If the link is now free, we can send the message down and register that we expect an ACK for it.
        had_activity |= self.submit_free_messages_to_umac(queue);

        // Step 3 / 5: Check if any unsent ACKs are still here
        // Take oldest element from scheduled_out_acks, and remove it from the list
        had_activity |= self.submit_ack_replies_to_umac(queue);

        // Step 4 / 5: Send any U-DATA messages
        had_activity |= self.submit_udata_msgs_to_umac(queue);

        // Step 5 / 5: Whatever is due on the advanced links
        had_activity |= self.tick_advanced_links(queue);

        had_activity
    }
}

#[cfg(test)]
mod reattach_tests {
    use super::*;
    use tetra_saps::{tma::TmaUnitdataInd, tla::TlaTlDataReqBl};

    fn station() -> Llc {
        let cfg = tetra_config::bluestation::from_toml_str(include_str!("../../../../example_config/config.toml")).unwrap();
        let shared = SharedConfig::from_parts(cfg, None);
        shared.state_write().subscribers.register(100);
        Llc::new(shared)
    }

    fn uplink(encrypted: bool) -> SapMsg {
        let mut pdu = BitBuffer::new_autoexpand(16);
        BlData { has_fcs: false, ns: 1 }.to_bitbuf(&mut pdu);
        pdu.write_bits(0b0010000, 7); // MM discriminator + MM PDU prefix
        pdu.seek(0);
        SapMsg { sap: Sap::TmaSap, src: TetraEntity::Umac, dest: TetraEntity::Llc,
            msg: SapMsgInner::TmaUnitdataInd(TmaUnitdataInd {
                carrier_num: 1521, pdu: Some(pdu), main_address: TetraAddress::issi(100),
                scrambling_code: 0, link_id: 0, endpoint_id: 0, new_endpoint_id: None,
                css_endpoint_id: None, air_interface_encryption: encrypted as _,
                chan_change_response_req: false, chan_change_handle: None, chan_info: None,
            }) }
    }

    fn downlink(mode: Option<bool>) -> SapMsg {
        SapMsg { sap: Sap::TlaSap, src: TetraEntity::Mle, dest: TetraEntity::Llc,
            msg: SapMsgInner::TlaTlDataReqBl(TlaTlDataReqBl {
                main_address: TetraAddress::issi(100), link_id: 0, endpoint_id: 0,
                tl_sdu: BitBuffer::from_bitstr("00100000"), stealing_permission: false,
                subscriber_class: 0, fcs_flag: false, air_interface_encryption: mode.map(|v| v as _),
                stealing_repeats_flag: None, data_class_info: None, req_handle: 0,
                graceful_degradation: None, chan_alloc: None, stealing_slot: None, tx_reporter: None,
            }) }
    }

    #[test]
    fn r4_upper_layer_can_wait_for_separate_ack_transmission() {
        let mut llc=station(); let mut q=MessageQueue::new();
        llc.rx_tma_unitdata_ind(&mut q,uplink(true));
        let SapMsgInner::TlaTlDataIndBl(ind)=q.pop_front().unwrap().msg else {panic!("indication")};
        let ack=ind.rx_ack.unwrap(); ack.require_standalone();
        assert!(!ack.transmitted.is_transmitted());
        assert_eq!(llc.get_out_ack_seq_if_any(TetraAddress::issi(100),1521,true),None);
        llc.submit_ack_replies_to_umac(&mut q);
        let SapMsgInner::TmaUnitdataReq(req)=q.pop_front().unwrap().msg else {panic!("ACK")};
        assert_eq!(req.air_interface_encryption,Some(1));
        req.tx_reporter.unwrap().mark_transmitted();
        assert_eq!(ack.transmitted.get_state(),tetra_core::tx_receipt::TxState::Transmitted);
    }

    #[test]
    fn r3_ack_after_discard_or_before_transmission_cannot_confirm_an_unsent_pdu() {
        for discard in [false, true] {
            let mut llc = station();
            let mut q = MessageQueue::new();
            llc.rx_tla_tldata_req_bl(&mut q, downlink(Some(false)));
            llc.submit_free_messages_to_umac(&mut q);
            let ack = llc.outbound_messages.front_mut().unwrap();
            let receipt = ack.tx_reporter.clone();
            let (carrier, nr) = (ack.carrier_num, ack.ns);
            if discard { receipt.mark_discarded(); }
            llc.submit_retransmissions_to_umac(&mut q);
            llc.process_incoming_ack(TetraAddress::issi(100), carrier, nr);
            assert_eq!(receipt.get_state(), if discard { TxState::Discarded } else { TxState::Pending });
            assert_eq!(llc.outbound_messages.len(), 1);
        }
    }

    #[test]
    fn r3_genuine_ack_before_the_next_timer_poll_is_accepted() {
        let mut llc = station();
        let mut q = MessageQueue::new();
        llc.rx_tla_tldata_req_bl(&mut q, downlink(Some(false)));
        llc.submit_free_messages_to_umac(&mut q);
        let ack = llc.outbound_messages.front().unwrap();
        let receipt = ack.tx_reporter.clone();
        let (carrier, nr) = (ack.carrier_num, ack.ns);
        assert!(ack.t_umac_done.is_none());
        receipt.mark_transmitted();
        llc.process_incoming_ack(TetraAddress::issi(100), carrier, nr ^ 1);
        assert_eq!(receipt.get_state(), TxState::Transmitted);
        llc.process_incoming_ack(TetraAddress::issi(100), carrier, nr);
        assert!(receipt.is_acknowledged());
        assert!(llc.outbound_messages.is_empty());
    }

    #[test]
    fn r2_ack_uses_received_mode_despite_opposite_registration_state() {
        for encrypted in [false, true] {
            let mut llc = station();
            llc.config.state_write().subscribers.set_encrypted(100, !encrypted);
            let mut q = MessageQueue::new();
            llc.rx_tma_unitdata_ind_bl(&mut q, uplink(encrypted));
            let mut mle = crate::mle::mle_bs::MleBs::new(llc.config.clone());
            let mut up = MessageQueue::new();
            mle.rx_prim(&mut up, q.pop_front().unwrap());
            let SapMsgInner::LmmMleUnitdataInd(ind) = up.pop_front().unwrap().msg else { panic!("MM indication") };
            assert_eq!(ind.encrypted, encrypted);
            llc.submit_ack_replies_to_umac(&mut q);
            let SapMsgInner::TmaUnitdataReq(mut req) = q.pop_front().unwrap().msg else { panic!("ACK") };
            assert_eq!(req.air_interface_encryption, Some(encrypted as _));
            assert_eq!(BlAck::from_bitbuf(&mut req.pdu).unwrap().nr, 1);
        }
    }

    #[test]
    fn r2_piggyback_requires_matching_encryption_modes() {
        for received in [false, true] {
            for sent in [false, true] {
                let mut llc = station();
                let mut q = MessageQueue::new();
                llc.rx_tma_unitdata_ind_bl(&mut q, uplink(received));
                q.pop_front();
                llc.rx_tla_tldata_req_bl(&mut q, downlink(Some(sent)));
                llc.submit_free_messages_to_umac(&mut q);
                llc.submit_ack_replies_to_umac(&mut q);
                let SapMsgInner::TmaUnitdataReq(req) = q.pop_front().unwrap().msg else { panic!("data") };
                assert_eq!(req.air_interface_encryption, Some(sent as _));
                let expected = if received == sent { LlcPduType::BlAdata } else { LlcPduType::BlData };
                assert_eq!(LlcPduType::try_from(req.pdu.peek_bits(4).unwrap()).unwrap(), expected);
                if received != sent {
                    let SapMsgInner::TmaUnitdataReq(req) = q.pop_front().unwrap().msg else { panic!("separate ACK") };
                    assert_eq!(req.air_interface_encryption, Some(received as _));
                }
                assert!(q.pop_front().is_none());
            }
        }
    }

    #[test]
    fn r2_queued_data_keeps_mode_across_registration_change_and_retry() {
        let mut llc = station();
        let mut q = MessageQueue::new();
        llc.rx_tla_tldata_req_bl(&mut q, downlink(None));
        llc.config.state_write().subscribers.set_encrypted(100, true);
        llc.submit_free_messages_to_umac(&mut q);
        let ack = llc.outbound_messages.front_mut().unwrap();
        Llc::submit_for_acknowledged_transmission(&mut q, ack, TdmaTime::default());
        for _ in 0..2 {
            let SapMsgInner::TmaUnitdataReq(req) = q.pop_front().unwrap().msg else { panic!("data") };
            assert_eq!(req.air_interface_encryption, Some(0));
        }
    }

    #[test]
    fn r2_mle_passes_explicit_mm_mode_to_llc() {
        let llc = station();
        let mut mle = crate::mle::mle_bs::MleBs::new(llc.config);
        for encrypted in [false, true] {
            let mut q = MessageQueue::new();
            mle.rx_prim(&mut q, SapMsg { sap: Sap::LmmSap, src: TetraEntity::Mm, dest: TetraEntity::Mle,
                msg: SapMsgInner::LmmMleUnitdataReq(tetra_saps::lmm::LmmMleUnitdataReq {
                    sdu: BitBuffer::from_bitstr("000000"), handle: 0, address: TetraAddress::issi(100),
                    layer2service: Layer2Service::Acknowledged, stealing_permission: false,
                    stealing_repeats_flag: false, encryption_flag: false, encryption_override: Some(encrypted),
                    is_null_pdu: false, tx_reporter: None,
                }) });
            let SapMsgInner::TlaTlDataReqBl(req) = q.pop_front().unwrap().msg else { panic!("LLC request") };
            assert_eq!(req.air_interface_encryption, Some(encrypted as _));
        }
    }

    /// Drives one acknowledged-mode message through its full on-air retransmit budget (ETSI N.252)
    /// until it enters the ACK grace window, without any ACK. Returns the shared receipt plus the
    /// carrier and N(S) needed to acknowledge it. The entry is still present (not yet lost).
    fn drive_to_grace_window(llc: &mut Llc, q: &mut MessageQueue) -> (TxReporter, u16, u8) {
        llc.rx_tla_tldata_req_bl(q, downlink(Some(false)));
        llc.submit_free_messages_to_umac(q);
        let ack = llc.outbound_messages.front().unwrap();
        let receipt = ack.tx_reporter.clone();
        let (carrier, ns) = (ack.carrier_num, ack.ns);

        // N252 on-air attempts, then one further poll that trips into the grace window.
        for _ in 0..(N252_BL_MAX_TLSDU_RETRANSMITS_ACKED as usize + 1) {
            receipt.mark_transmitted();
            // Tick A: records t_umac_done for the (re)transmission.
            llc.dltime = llc.dltime.add_timeslots(1);
            llc.submit_retransmissions_to_umac(q);
            // Tick B, a full T251 later: retransmit, or — once the budget is spent — enter the grace window.
            llc.dltime = llc.dltime.add_timeslots(T251_SENDER_RETRY_TIMER as i32 + 1);
            llc.submit_retransmissions_to_umac(q);
        }
        (receipt, carrier, ns)
    }

    #[test]
    fn late_ack_within_grace_window_is_honoured() {
        let mut llc = station();
        let mut q = MessageQueue::new();
        let (receipt, carrier, ns) = drive_to_grace_window(&mut llc, &mut q);

        // The on-air budget is spent, but the entry lingers — not yet declared lost.
        assert_eq!(llc.outbound_messages.len(), 1);
        assert_eq!(receipt.get_state(), TxState::Transmitted);

        // A late BL-ACK arriving inside the grace window still confirms the SDU, instead of being
        // discarded as "unexpected" (which is what forced the re-registration churn).
        llc.process_incoming_ack(TetraAddress::issi(100), carrier, ns);
        assert!(receipt.is_acknowledged());
        assert!(llc.outbound_messages.is_empty());
    }

    #[test]
    fn no_ack_within_grace_window_is_declared_lost() {
        let mut llc = station();
        let mut q = MessageQueue::new();
        let (receipt, _carrier, _ns) = drive_to_grace_window(&mut llc, &mut q);
        assert_eq!(llc.outbound_messages.len(), 1);

        // Once the grace window closes with no ACK, the SDU is given up and MM is told it is lost.
        llc.dltime = llc.dltime.add_timeslots(Llc::ack_grace_window(None) as i32 + 1);
        llc.submit_retransmissions_to_umac(&mut q);
        assert!(llc.outbound_messages.is_empty());
        assert_eq!(receipt.get_state(), TxState::Lost);
    }

    #[test]
    fn ack_grace_window_scales_with_energy_economy_cycle() {
        // An always-awake radio gets the flat window; a radio that wakes every N frames gets N
        // frames of headroom on top, since it can only ACK when it next wakes.
        assert_eq!(Llc::ack_grace_window(None), ACK_GRACE_WINDOW);
        assert_eq!(Llc::ack_grace_window(Some(2)), ACK_GRACE_WINDOW + frames!(2));
        assert!(Llc::ack_grace_window(Some(6)) > Llc::ack_grace_window(Some(2)));
    }
}
